//! Configuration resolution for `driver = "memory"`.

use std::num::NonZero;
use std::time::Duration;

use anyhow::{Result, anyhow, bail, ensure};
use rapira_config::capped_timeout;
use rapira_kv_driver::StorageLimits;
use serde::Deserialize;

use crate::ENTRY_OVERHEAD;

const DEFAULT_MEMORY_LIMIT_MB: usize = 64;
const DEFAULT_KEY_LIMIT_BYTES: usize = 4096;
const DEFAULT_SWEEP_INTERVAL_SEC: u64 = 60;
const MIB: u64 = 1024 * 1024;
const MIN_DEFAULT_SHARD_ADMIT: u64 = MIB;

/// Driver-specific keys of a `[kv.<name>]` table with `driver = "memory"`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Section {
    pub(crate) memory_limit_mb: Option<NonZero<usize>>,
    pub(crate) key_limit_bytes: Option<NonZero<usize>>,
    pub(crate) value_limit_mb: Option<NonZero<usize>>,
    pub(crate) sweep_interval_sec: Option<u64>,
}

/// Resolved settings for one in-memory KV storage.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) memory_limit_bytes: u64,
    pub(crate) shards: usize,
    pub(crate) limits: StorageLimits,
    pub(crate) sweep_interval: Option<Duration>,
}

fn shard_admit_cap(memory_limit_bytes: u64, shards: usize) -> u64 {
    let shard_cap = memory_limit_bytes.div_ceil(shards as u64);
    // quick_cache uses hot_allocation = 0.97 by default; keep 5% margin so admitted writes never drop.
    (shard_cap / 100) * 95
}

pub(crate) fn resolve(storage_name: &str, section: Section) -> Result<Settings> {
    let table = format!("kv.{storage_name}");
    let memory_limit_mb = section
        .memory_limit_mb
        .map_or(DEFAULT_MEMORY_LIMIT_MB, NonZero::get);
    let memory_limit_bytes = (memory_limit_mb as u64)
        .checked_mul(MIB)
        .ok_or_else(|| anyhow!("{table}.memory_limit_mb {memory_limit_mb} is too large"))?;

    let max_key_len = section
        .key_limit_bytes
        .map_or(DEFAULT_KEY_LIMIT_BYTES, NonZero::get);

    let configured_value_limit = section
        .value_limit_mb
        .map(|mb| {
            let n = mb.get();
            (n as u64)
                .checked_mul(MIB)
                .ok_or_else(|| anyhow!("{table}.value_limit_mb {n} is too large"))
        })
        .transpose()?;

    let mut shards = std::thread::available_parallelism()
        .map(NonZero::get)
        .unwrap_or(1)
        .saturating_mul(4)
        .clamp(16, 128)
        .next_power_of_two();

    let key_and_overhead = ENTRY_OVERHEAD
        .checked_add(max_key_len as u64)
        .ok_or_else(|| anyhow!("{table}.key_limit_bytes {max_key_len} is too large"))?;

    let max_value_bytes = match configured_value_limit {
        Some(want) => {
            let need = key_and_overhead
                .checked_add(want)
                .ok_or_else(|| anyhow!("{table}.value_limit_mb is too large"))?;
            while shards > 1 && shard_admit_cap(memory_limit_bytes, shards) < need {
                shards /= 2;
            }
            ensure!(
                shard_admit_cap(memory_limit_bytes, shards) >= need,
                "{table}.value_limit_mb exceeds the per-entry capacity for memory_limit_mb = {memory_limit_mb}"
            );
            want
        }
        None => {
            let min_admit = MIN_DEFAULT_SHARD_ADMIT.max(key_and_overhead.saturating_add(1));
            while shards > 1 && shard_admit_cap(memory_limit_bytes, shards) < min_admit {
                shards /= 2;
            }
            let cap = shard_admit_cap(memory_limit_bytes, shards);
            if cap <= key_and_overhead {
                bail!(
                    "{table}.key_limit_bytes ({max_key_len}) exceeds the per-entry capacity for memory_limit_mb = {memory_limit_mb}"
                );
            }
            cap - key_and_overhead
        }
    };

    let max_value_len = usize::try_from(max_value_bytes).unwrap_or(usize::MAX);
    let sweep_sec = section
        .sweep_interval_sec
        .unwrap_or(DEFAULT_SWEEP_INTERVAL_SEC);
    let sweep_interval = if sweep_sec == 0 {
        None
    } else {
        Some(capped_timeout(&table, "sweep_interval_sec", sweep_sec)?)
    };

    Ok(Settings {
        memory_limit_bytes,
        shards,
        limits: StorageLimits {
            max_key_len,
            max_value_len,
        },
        sweep_interval,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_config_validates_and_resolves() {
        struct Case {
            name: &'static str,
            toml: &'static str,
            want_err: Option<&'static str>,
            want_limit_mb: u64,
            want_sweep: Option<Duration>,
            want_key_len: usize,
            want_value_len: Option<usize>,
        }
        let cases = [
            Case {
                name: "defaults",
                toml: "",
                want_err: None,
                want_limit_mb: 64,
                want_sweep: Some(Duration::from_secs(60)),
                want_key_len: DEFAULT_KEY_LIMIT_BYTES,
                want_value_len: None,
            },
            Case {
                name: "explicit memory limit and disabled sweep",
                toml: "memory_limit_mb = 16\nsweep_interval_sec = 0\n",
                want_err: None,
                want_limit_mb: 16,
                want_sweep: None,
                want_key_len: DEFAULT_KEY_LIMIT_BYTES,
                want_value_len: None,
            },
            Case {
                name: "explicit key and value limits",
                toml: "memory_limit_mb = 16\nkey_limit_bytes = 512\nvalue_limit_mb = 2\nsweep_interval_sec = 0\n",
                want_err: None,
                want_limit_mb: 16,
                want_sweep: None,
                want_key_len: 512,
                want_value_len: Some(2 * MIB as usize),
            },
            Case {
                name: "zero memory_limit_mb rejected",
                toml: "memory_limit_mb = 0\n",
                want_err: Some("expected a nonzero usize"),
                want_limit_mb: 0,
                want_sweep: None,
                want_key_len: 0,
                want_value_len: None,
            },
            Case {
                name: "value_limit_mb larger than memory_limit_mb rejected",
                toml: "memory_limit_mb = 1\nvalue_limit_mb = 2\n",
                want_err: Some("kv.cache.value_limit_mb exceeds the per-entry capacity"),
                want_limit_mb: 0,
                want_sweep: None,
                want_key_len: 0,
                want_value_len: None,
            },
            Case {
                name: "key_limit_bytes larger than shard capacity rejected",
                toml: "memory_limit_mb = 1\nkey_limit_bytes = 1048576\n",
                want_err: Some(
                    "kv.cache.key_limit_bytes (1048576) exceeds the per-entry capacity for memory_limit_mb = 1",
                ),
                want_limit_mb: 0,
                want_sweep: None,
                want_key_len: 0,
                want_value_len: None,
            },
            Case {
                name: "sweep_interval_sec above cap rejected",
                toml: "sweep_interval_sec = 86401\n",
                want_err: Some("kv.cache.sweep_interval_sec 86401 is too large (max 86400)"),
                want_limit_mb: 0,
                want_sweep: None,
                want_key_len: 0,
                want_value_len: None,
            },
            Case {
                name: "unknown key rejected",
                toml: "timeout_ms = 1000\n",
                want_err: Some("unknown field `timeout_ms`"),
                want_limit_mb: 0,
                want_sweep: None,
                want_key_len: 0,
                want_value_len: None,
            },
        ];

        for case in cases {
            let res = toml::from_str::<Section>(case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|s| resolve("cache", s));
            match (res, case.want_err) {
                (Ok(got), None) => {
                    assert_eq!(
                        got.memory_limit_bytes,
                        case.want_limit_mb * MIB,
                        "{}",
                        case.name
                    );
                    assert_eq!(got.sweep_interval, case.want_sweep, "{}", case.name);
                    assert_eq!(got.limits.max_key_len, case.want_key_len, "{}", case.name);
                    if let Some(want_value_len) = case.want_value_len {
                        assert_eq!(got.limits.max_value_len, want_value_len, "{}", case.name);
                    } else {
                        assert!(got.limits.max_value_len > 0, "{}", case.name);
                    }
                }
                (Err(err), Some(want)) => {
                    let text = err.to_string();
                    assert!(text.contains(want), "{}: {text}", case.name);
                }
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }
}
