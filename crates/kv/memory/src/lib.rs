//! Process-wide shared in-memory KV driver backed by `quick_cache`.

mod config;

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use quick_cache::sync::{Cache, DefaultLifecycle, EntryAction, EntryResult};
use quick_cache::{DefaultHashBuilder, OptionsBuilder, Weighter};
use rapira_kv_driver::{
    KvDriver, KvDriverFactory, KvEntry, KvStep, PreparedStorage, StorageLimits,
};
use tokio::runtime::Handle;
use tokio::sync::watch;

pub use config::{Section, Settings};

/// Fixed per-entry accounting overhead in bytes so empty keys/values still have non-zero weight.
pub(crate) const ENTRY_OVERHEAD: u64 = 128;

#[derive(Clone)]
struct MemoryEntry {
    value: Bytes,
    expires_at: Option<Instant>,
}

impl MemoryEntry {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }
}

#[derive(Clone, Default)]
struct MemoryWeighter;

impl Weighter<Bytes, MemoryEntry> for MemoryWeighter {
    #[inline]
    fn weight(&self, key: &Bytes, val: &MemoryEntry) -> u64 {
        ENTRY_OVERHEAD
            .saturating_add(key.len() as u64)
            .saturating_add(val.value.len() as u64)
    }
}

type InnerCache = Cache<
    Bytes,
    MemoryEntry,
    MemoryWeighter,
    DefaultHashBuilder,
    DefaultLifecycle<Bytes, MemoryEntry>,
>;

/// Factory for `driver = "memory"`.
pub struct MemoryDriverFactory;

impl KvDriverFactory for MemoryDriverFactory {
    fn driver_name(&self) -> &'static str {
        "memory"
    }

    fn needs_io_runtime(&self) -> bool {
        false
    }

    fn resolve(
        &self,
        storage_name: &str,
        table: toml::Table,
        _config_dir: &Path,
    ) -> anyhow::Result<Box<dyn PreparedStorage>> {
        let section: Section = table
            .try_into()
            .map_err(|e| anyhow::anyhow!("kv.{storage_name}: {e}"))?;
        let settings = config::resolve(storage_name, section)?;
        Ok(Box::new(PreparedMemory {
            storage_name: storage_name.to_owned(),
            settings,
        }))
    }
}

struct PreparedMemory {
    storage_name: String,
    settings: Settings,
}

impl PreparedStorage for PreparedMemory {
    fn start(
        self: Box<Self>,
        io: &Handle,
        stop: watch::Receiver<bool>,
    ) -> anyhow::Result<Arc<dyn KvDriver>> {
        let memory_limit_bytes = self.settings.memory_limit_bytes;
        let shards = self.settings.shards;
        let sweep_interval = self.settings.sweep_interval;
        let driver = MemoryDriver::new(self.settings);
        if let Some(interval) = sweep_interval {
            spawn_sweeper(Arc::downgrade(&driver.cache), interval, io, stop);
        }
        tracing::info!(
            target: "kv",
            storage = %self.storage_name,
            driver = "memory",
            memory_limit_bytes,
            shards,
            max_value_len = driver.limits.max_value_len,
            "started memory KV storage"
        );
        Ok(Arc::new(driver))
    }
}

fn spawn_sweeper(
    cache: Weak<InnerCache>,
    interval: Duration,
    io: &Handle,
    mut stop: watch::Receiver<bool>,
) {
    io.spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            // Simple fixed-interval sweeper: scans every shard on each tick.
            // Future optimization: track the earliest entry expiry deadline, compute the delta
            // to the sweep tick, and skip the cycle when no entry can expire before that tick.
            tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let Some(cache) = cache.upgrade() else {
                        break;
                    };
                    let _ = tokio::task::spawn_blocking(move || {
                        let now = Instant::now();
                        cache.retain(|_, v| !v.is_expired(now));
                    })
                    .await;
                }
            }
        }
    });
}

/// Process-wide in-memory KV backend shared across all ZTS workers.
pub struct MemoryDriver {
    cache: Arc<InnerCache>,
    limits: StorageLimits,
}

impl MemoryDriver {
    pub fn new(settings: Settings) -> Self {
        let options = OptionsBuilder::new()
            .shards(settings.shards)
            .estimated_items_capacity((settings.shards * 64).max(1024))
            .weight_capacity(settings.memory_limit_bytes)
            .build()
            .expect("validated memory KV options");
        let cache = Cache::with_options(
            options,
            MemoryWeighter,
            DefaultHashBuilder::default(),
            DefaultLifecycle::default(),
        );
        Self {
            cache: Arc::new(cache),
            limits: settings.limits,
        }
    }

    fn get_at(&self, key: &Bytes, now: Instant) -> Option<Bytes> {
        let entry = self.cache.get(key)?;
        if entry.is_expired(now) {
            self.cache.remove_if(key, |v| v.is_expired(now));
            return None;
        }
        Some(entry.value)
    }

    fn has_at(&self, key: &Bytes, now: Instant) -> bool {
        let Some(entry) = self.cache.peek(key) else {
            return false;
        };
        if entry.is_expired(now) {
            self.cache.remove_if(key, |v| v.is_expired(now));
            return false;
        }
        true
    }

    fn set_ttl_at(&self, key: &Bytes, ttl: Option<Duration>, now: Instant) -> bool {
        matches!(
            self.cache.entry(key, None, |_k, entry| {
                if entry.is_expired(now) {
                    EntryAction::Remove
                } else {
                    entry.expires_at = ttl.and_then(|d| now.checked_add(d));
                    EntryAction::Retain(())
                }
            }),
            EntryResult::Retained(())
        )
    }
}

impl KvDriver for MemoryDriver {
    fn limits(&self) -> StorageLimits {
        self.limits
    }

    fn get(&self, key: Bytes) -> KvStep<Option<Bytes>> {
        KvStep::Ready(Ok(self.get_at(&key, Instant::now())))
    }

    fn get_many(&self, keys: Vec<Bytes>) -> KvStep<Vec<KvEntry>> {
        let now = Instant::now();
        let mut found = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(value) = self.get_at(&key, now) {
                found.push(KvEntry { key, value });
            }
        }
        KvStep::Ready(Ok(found))
    }

    fn has(&self, key: Bytes) -> KvStep<bool> {
        KvStep::Ready(Ok(self.has_at(&key, Instant::now())))
    }

    fn set(&self, key: Bytes, value: Bytes, ttl: Option<Duration>) -> KvStep<()> {
        let expires_at = ttl.and_then(|d| Instant::now().checked_add(d));
        self.cache.insert(key, MemoryEntry { value, expires_at });
        KvStep::Ready(Ok(()))
    }

    fn set_many(&self, entries: Vec<KvEntry>, ttl: Option<Duration>) -> KvStep<()> {
        let expires_at = ttl.and_then(|d| Instant::now().checked_add(d));
        for entry in entries {
            self.cache.insert(
                entry.key,
                MemoryEntry {
                    value: entry.value,
                    expires_at,
                },
            );
        }
        KvStep::Ready(Ok(()))
    }

    fn delete(&self, key: Bytes) -> KvStep<()> {
        self.cache.remove(&key);
        KvStep::Ready(Ok(()))
    }

    fn delete_many(&self, keys: Vec<Bytes>) -> KvStep<()> {
        for key in keys {
            self.cache.remove(&key);
        }
        KvStep::Ready(Ok(()))
    }

    fn set_ttl(&self, key: Bytes, ttl: Option<Duration>) -> KvStep<bool> {
        KvStep::Ready(Ok(self.set_ttl_at(&key, ttl, Instant::now())))
    }

    fn clear(&self) -> KvStep<()> {
        self.cache.clear();
        KvStep::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unwrap_ready<T>(step: KvStep<T>) -> T {
        match step {
            KvStep::Ready(Ok(v)) => v,
            KvStep::Ready(Err(e)) => panic!("unexpected error: {e}"),
            KvStep::Pending(_) => panic!("expected synchronous memory completion"),
        }
    }

    fn driver_with_mb(memory_limit_mb: usize) -> MemoryDriver {
        let settings = config::resolve(
            "test",
            Section {
                memory_limit_mb: Some(std::num::NonZero::new(memory_limit_mb).unwrap()),
                max_key_bytes: None,
                max_value_mb: None,
                sweep_interval_sec: Some(0),
            },
        )
        .unwrap();
        MemoryDriver::new(settings)
    }

    #[test]
    fn basic_crud_empty_values_and_immediate_clear() {
        let drv = driver_with_mb(4);
        assert_eq!(unwrap_ready(drv.get(Bytes::from_static(b"missing"))), None);
        assert!(!unwrap_ready(drv.has(Bytes::from_static(b"missing"))));

        // Empty string is a stored value distinct from absent.
        unwrap_ready(drv.set(Bytes::from_static(b"empty"), Bytes::new(), None));
        assert_eq!(
            unwrap_ready(drv.get(Bytes::from_static(b"empty"))),
            Some(Bytes::new())
        );
        assert!(unwrap_ready(drv.has(Bytes::from_static(b"empty"))));

        unwrap_ready(drv.set_many(
            vec![
                KvEntry {
                    key: Bytes::from_static(b"k1"),
                    value: Bytes::from_static(b"v1"),
                },
                KvEntry {
                    key: Bytes::from_static(b"k2"),
                    value: Bytes::from_static(b"v2"),
                },
                KvEntry {
                    key: Bytes::from_static(b"k3"),
                    value: Bytes::from_static(b"v3"),
                },
            ],
            None,
        ));
        assert_eq!(
            unwrap_ready(drv.get_many(vec![
                Bytes::from_static(b"k3"),
                Bytes::from_static(b"nope"),
                Bytes::from_static(b"k1"),
            ])),
            vec![
                KvEntry {
                    key: Bytes::from_static(b"k3"),
                    value: Bytes::from_static(b"v3"),
                },
                KvEntry {
                    key: Bytes::from_static(b"k1"),
                    value: Bytes::from_static(b"v1"),
                },
            ]
        );

        unwrap_ready(drv.delete(Bytes::from_static(b"k1")));
        unwrap_ready(drv.delete(Bytes::from_static(b"never-existed")));
        assert!(!unwrap_ready(drv.has(Bytes::from_static(b"k1"))));

        unwrap_ready(drv.delete_many(vec![
            Bytes::from_static(b"k2"),
            Bytes::from_static(b"absent"),
        ]));
        assert!(!unwrap_ready(drv.has(Bytes::from_static(b"k2"))));
        assert!(unwrap_ready(drv.has(Bytes::from_static(b"k3"))));

        // Rapid set + clear must be immediately visible.
        unwrap_ready(drv.set(Bytes::from_static(b"hot"), Bytes::from_static(b"1"), None));
        unwrap_ready(drv.clear());
        assert_eq!(unwrap_ready(drv.get(Bytes::from_static(b"hot"))), None);
        assert_eq!(unwrap_ready(drv.get(Bytes::from_static(b"k3"))), None);
        assert!(!unwrap_ready(drv.has(Bytes::from_static(b"empty"))));
    }

    #[test]
    fn ttl_expiry_and_set_ttl_transitions() {
        let drv = driver_with_mb(4);
        let key = Bytes::from_static(b"session");
        let t0 = Instant::now();

        assert!(!drv.set_ttl_at(&key, Some(Duration::from_secs(10)), t0));

        drv.cache.insert(
            key.clone(),
            MemoryEntry {
                value: Bytes::from_static(b"payload"),
                expires_at: Some(t0 + Duration::from_secs(5)),
            },
        );
        assert_eq!(
            drv.get_at(&key, t0 + Duration::from_secs(4)),
            Some(Bytes::from_static(b"payload"))
        );
        // Extending TTL preserves value without rewriting it.
        assert!(drv.set_ttl_at(
            &key,
            Some(Duration::from_secs(30)),
            t0 + Duration::from_secs(4)
        ));
        assert_eq!(
            drv.get_at(&key, t0 + Duration::from_secs(10)),
            Some(Bytes::from_static(b"payload"))
        );
        // Clearing TTL (None) makes key persistent.
        assert!(drv.set_ttl_at(&key, None, t0 + Duration::from_secs(10)));
        assert_eq!(
            drv.get_at(&key, t0 + Duration::from_secs(1_000)),
            Some(Bytes::from_static(b"payload"))
        );
        // Setting finite TTL on persistent key and letting it expire.
        assert!(drv.set_ttl_at(
            &key,
            Some(Duration::from_secs(2)),
            t0 + Duration::from_secs(1_000)
        ));
        // Call set_ttl_at first on the fresh expired entry before any get/has lazily evicts it.
        assert!(!drv.set_ttl_at(
            &key,
            Some(Duration::from_secs(10)),
            t0 + Duration::from_secs(1_002)
        ));
        assert!(!drv.has_at(&key, t0 + Duration::from_secs(1_002)));
        assert_eq!(drv.get_at(&key, t0 + Duration::from_secs(1_002)), None);

        // Separate fresh expired entry verifies has_at evicts on expiry boundary too.
        let expired_for_has = Bytes::from_static(b"expired-has");
        drv.cache.insert(
            expired_for_has.clone(),
            MemoryEntry {
                value: Bytes::from_static(b"v"),
                expires_at: Some(t0 + Duration::from_secs(1)),
            },
        );
        assert!(!drv.has_at(&expired_for_has, t0 + Duration::from_secs(1)));
        assert_eq!(
            drv.get_at(&expired_for_has, t0 + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn memory_limit_evicts_and_admits_max_value_len() {
        let settings = Settings {
            memory_limit_bytes: 2048,
            shards: 1,
            limits: StorageLimits {
                max_key_len: 32,
                max_value_len: 1700,
            },
            sweep_interval: None,
        };
        let drv = MemoryDriver::new(settings);
        let limits = drv.limits();
        // A value right at max_value_len must be admitted without silent rejection.
        let big = Bytes::from(vec![b'x'; limits.max_value_len]);
        unwrap_ready(drv.set(Bytes::from_static(b"big"), big.clone(), None));
        assert_eq!(unwrap_ready(drv.get(Bytes::from_static(b"big"))), Some(big));

        // Writing far more than 2048 bytes must evict older entries and stay bounded.
        let chunk = Bytes::from(vec![b'a'; 256]);
        for i in 0..24u32 {
            unwrap_ready(drv.set(Bytes::from(format!("k{i}")), chunk.clone(), None));
        }
        let mut live = 0usize;
        for i in 0..24u32 {
            if unwrap_ready(drv.has(Bytes::from(format!("k{i}")))) {
                live += 1;
            }
        }
        assert!(
            live > 0 && live < 12,
            "expected eviction, got {live} live keys"
        );
    }
}
