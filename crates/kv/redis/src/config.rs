//! Configuration resolution for `driver = "redis"`.

use std::num::NonZero;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rapira_kv_driver::StorageLimits;
use redis::{ConnectionAddr, ConnectionInfo, IntoConnectionInfo, ProtocolVersion};
use serde::Deserialize;

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 2_000;
const MAX_TIMEOUT_MS: u64 = 86_400_000;
const DEFAULT_MAX_KEY_BYTES: usize = 512 * 1024;
const REDIS_MAX_VALUE_MB: usize = 512;
const MIB: usize = 1024 * 1024;

/// Driver-specific keys of a `[kv.<name>]` table with `driver = "redis"`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub url: Option<String>,
    pub cluster: Option<Vec<String>>,
    pub sentinel: Option<Vec<String>>,
    pub service_name: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub db: Option<i64>,
    pub prefix: Option<String>,
    pub timeout_ms: Option<NonZero<u64>>,
    pub connect_timeout_ms: Option<NonZero<u64>>,
    pub resp3: Option<bool>,
    pub max_key_bytes: Option<NonZero<usize>>,
    pub max_value_mb: Option<NonZero<usize>>,
}

#[derive(Debug, Clone)]
pub enum Topology {
    Standalone(ConnectionInfo),
    Cluster {
        nodes: Vec<ConnectionInfo>,
        username: Option<String>,
        password: Option<String>,
        resp3: bool,
    },
    Sentinel {
        sentinels: Vec<ConnectionInfo>,
        service_name: String,
        username: Option<String>,
        password: Option<String>,
        db: i64,
        resp3: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub topology: Topology,
    pub prefix: Vec<u8>,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub limits: StorageLimits,
}

fn parse_ms(table: &str, key: &str, value: Option<NonZero<u64>>, default: u64) -> Result<Duration> {
    let ms = value.map_or(default, NonZero::get);
    ensure!(
        ms <= MAX_TIMEOUT_MS,
        "{table}.{key} {ms} is too large (max {MAX_TIMEOUT_MS})"
    );
    Ok(Duration::from_millis(ms))
}

fn parse_url(table: &str, key: &str, raw: &str, config_dir: &Path) -> Result<ConnectionInfo> {
    ensure!(!raw.is_empty(), "{table}.{key} must not be empty");
    let mut info = raw
        .into_connection_info()
        .with_context(|| format!("invalid {table}.{key} `{raw}`"))?;
    if let ConnectionAddr::Unix(path) = info.addr()
        && path.is_relative()
    {
        let abs = std::path::absolute(config_dir.join(path))
            .with_context(|| format!("resolving {table}.{key} path"))?;
        info = info.set_addr(ConnectionAddr::Unix(abs));
    }
    Ok(info)
}

fn apply_redis_overrides(
    mut info: ConnectionInfo,
    username: Option<&str>,
    password: Option<&str>,
    db: Option<i64>,
    resp3: Option<bool>,
) -> ConnectionInfo {
    let mut redis = info.redis_settings().clone();
    if let Some(u) = username {
        redis = redis.set_username(u);
    }
    if let Some(p) = password {
        redis = redis.set_password(p);
    }
    if let Some(db) = db {
        redis = redis.set_db(db);
    }
    if let Some(true) = resp3 {
        redis = redis.set_protocol(ProtocolVersion::RESP3);
    }
    info = info.set_redis_settings(redis);
    info
}

pub fn resolve(storage_name: &str, section: Section, config_dir: &Path) -> Result<Settings> {
    let table = format!("kv.{storage_name}");

    let mode_count = usize::from(section.url.is_some())
        + usize::from(section.cluster.is_some())
        + usize::from(section.sentinel.is_some());
    if mode_count == 0 {
        bail!("{table} requires one of `url`, `cluster`, or `sentinel`");
    }
    if mode_count > 1 {
        bail!("{table} must configure only one of `url`, `cluster`, or `sentinel`");
    }

    if let Some(db) = section.db {
        ensure!(db >= 0, "{table}.db must be greater than or equal to 0");
    }

    let timeout = parse_ms(&table, "timeout_ms", section.timeout_ms, DEFAULT_TIMEOUT_MS)?;
    let connect_timeout = parse_ms(
        &table,
        "connect_timeout_ms",
        section.connect_timeout_ms,
        DEFAULT_CONNECT_TIMEOUT_MS,
    )?;

    let max_key_len = section
        .max_key_bytes
        .map_or(DEFAULT_MAX_KEY_BYTES, NonZero::get);
    let max_value_mb = section
        .max_value_mb
        .map_or(REDIS_MAX_VALUE_MB, NonZero::get);
    ensure!(
        max_value_mb <= REDIS_MAX_VALUE_MB,
        "{table}.max_value_mb {max_value_mb} exceeds Redis string limit ({REDIS_MAX_VALUE_MB})"
    );
    let max_value_len = max_value_mb
        .checked_mul(MIB)
        .ok_or_else(|| anyhow!("{table}.max_value_mb {max_value_mb} is too large"))?;

    let topology = if let Some(url) = section.url {
        ensure!(
            section.service_name.is_none(),
            "{table}.service_name applies to sentinel mode only"
        );
        let info = parse_url(&table, "url", &url, config_dir)?;
        let info = apply_redis_overrides(
            info,
            section.username.as_deref(),
            section.password.as_deref(),
            section.db,
            section.resp3,
        );
        Topology::Standalone(info)
    } else if let Some(cluster) = section.cluster {
        ensure!(
            section.service_name.is_none(),
            "{table}.service_name applies to sentinel mode only"
        );
        ensure!(
            section.db.is_none(),
            "{table}.db is not supported in cluster mode"
        );
        ensure!(!cluster.is_empty(), "{table}.cluster must not be empty");
        let mut nodes = Vec::with_capacity(cluster.len());
        for raw in &cluster {
            nodes.push(parse_url(&table, "cluster", raw, config_dir)?);
        }
        Topology::Cluster {
            nodes,
            username: section.username,
            password: section.password,
            resp3: section.resp3.unwrap_or(false),
        }
    } else {
        let sentinel = section.sentinel.expect("checked mode_count == 1");
        ensure!(!sentinel.is_empty(), "{table}.sentinel must not be empty");
        let service_name = match section.service_name {
            Some(s) if !s.is_empty() => s,
            _ => bail!("{table}.service_name is required in sentinel mode"),
        };
        let mut sentinels = Vec::with_capacity(sentinel.len());
        for raw in &sentinel {
            sentinels.push(parse_url(&table, "sentinel", raw, config_dir)?);
        }
        Topology::Sentinel {
            sentinels,
            service_name,
            username: section.username,
            password: section.password,
            db: section.db.unwrap_or(0),
            resp3: section.resp3.unwrap_or(false),
        }
    };

    Ok(Settings {
        topology,
        prefix: section.prefix.unwrap_or_default().into_bytes(),
        timeout,
        connect_timeout,
        limits: StorageLimits {
            max_key_len,
            max_value_len,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redis_config_validates_topologies_and_limits() {
        struct Case {
            name: &'static str,
            toml: &'static str,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "standalone url with defaults",
                toml: "url = \"redis://127.0.0.1:6379/1\"\nprefix = \"sess:\"\n",
                want_err: None,
            },
            Case {
                name: "tls url with resp3 and overrides",
                toml: "url = \"rediss://cache.example.com:6379\"\nusername = \"app\"\npassword = \"pw\"\ndb = 2\nresp3 = true\ntimeout_ms = 2000\n",
                want_err: None,
            },
            Case {
                name: "unix socket url",
                toml: "url = \"redis+unix:///run/redis.sock\"\n",
                want_err: None,
            },
            Case {
                name: "cluster mode",
                toml: "cluster = [\"redis://127.0.0.1:7001\", \"redis://127.0.0.1:7002\"]\nprefix = \"cat:\"\n",
                want_err: None,
            },
            Case {
                name: "sentinel mode",
                toml: "sentinel = [\"redis://127.0.0.1:26379\"]\nservice_name = \"mymaster\"\ndb = 3\n",
                want_err: None,
            },
            Case {
                name: "missing topology",
                toml: "prefix = \"a:\"\n",
                want_err: Some("kv.sessions requires one of `url`, `cluster`, or `sentinel`"),
            },
            Case {
                name: "conflicting topologies",
                toml: "url = \"redis://127.0.0.1:6379\"\ncluster = [\"redis://127.0.0.1:7001\"]\n",
                want_err: Some(
                    "kv.sessions must configure only one of `url`, `cluster`, or `sentinel`",
                ),
            },
            Case {
                name: "cluster rejects db",
                toml: "cluster = [\"redis://127.0.0.1:7001\"]\ndb = 1\n",
                want_err: Some("kv.sessions.db is not supported in cluster mode"),
            },
            Case {
                name: "sentinel requires service_name",
                toml: "sentinel = [\"redis://127.0.0.1:26379\"]\n",
                want_err: Some("kv.sessions.service_name is required in sentinel mode"),
            },
            Case {
                name: "standalone rejects service_name",
                toml: "url = \"redis://127.0.0.1:6379\"\nservice_name = \"mymaster\"\n",
                want_err: Some("kv.sessions.service_name applies to sentinel mode only"),
            },
            Case {
                name: "negative db rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\ndb = -1\n",
                want_err: Some("kv.sessions.db must be greater than or equal to 0"),
            },
            Case {
                name: "max_value_mb above 512 rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\nmax_value_mb = 513\n",
                want_err: Some("kv.sessions.max_value_mb 513 exceeds Redis string limit (512)"),
            },
            Case {
                name: "unknown key rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\nbogus = 1\n",
                want_err: Some("unknown field `bogus`"),
            },
        ];

        for case in cases {
            let res = toml::from_str::<Section>(case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|s| resolve("sessions", s, Path::new("/w")));
            match (res, case.want_err) {
                (Ok(_), None) => {}
                (Err(err), Some(want)) => {
                    let text = format!("{err:#}");
                    assert!(text.contains(want), "{}: {text}", case.name);
                }
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }
}
