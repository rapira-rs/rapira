//! Process-wide shared in-memory KV driver backed by `quick_cache`.

mod config;

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering, fence};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use quick_cache::sync::{Cache, DefaultLifecycle, EntryAction, EntryResult};
use quick_cache::{DefaultHashBuilder, OptionsBuilder, Weighter};
use rapira_kv_driver::{
    KvBytes, KvDriver, KvDriverFactory, KvEntry, KvKey, KvStep, PreparedStorage, StorageLimits,
};
use tokio::runtime::Handle;
use tokio::sync::watch;

use config::{Section, Settings};

/// Fixed per-entry accounting overhead in bytes so empty keys and values keep non-zero weight.
pub(crate) const ENTRY_OVERHEAD: u64 = 128;

/// No finite-TTL entries are known to exist, so the sweeper skips shard scans.
const SWEEP_CLEAN: u8 = 0;
/// At least one finite-TTL entry may exist, so the next sweep tick scans shards.
const SWEEP_DIRTY: u8 = 1;
/// A background sweep is scanning shards. Writers that finish during the scan set `SWEEP_DIRTY`.
const SWEEP_SWEEPING: u8 = 2;

/// Marks the cache dirty for background TTL sweeps without bouncing the shared cache line once dirty.
#[inline]
fn mark_expiring(sweep_state: &AtomicU8) {
    // Pairs with `sweep_shards`'s `SeqCst` transition to `SWEEP_SWEEPING` before `cache.retain()`.
    // Any writer that locks a shard after `retain()` visited it observes `SWEEP_SWEEPING` or
    // `SWEEP_CLEAN` and writes `SWEEP_DIRTY`.
    fence(Ordering::SeqCst);
    if sweep_state.load(Ordering::Relaxed) != SWEEP_DIRTY {
        sweep_state.store(SWEEP_DIRTY, Ordering::Release);
    }
}

#[inline]
fn duration_to_ns(d: Duration) -> u64 {
    d.as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(d.subsec_nanos()))
}

#[inline]
fn instant_to_ns(epoch: Instant, now: Instant) -> u64 {
    duration_to_ns(now.saturating_duration_since(epoch)).max(1)
}

#[inline]
fn deadline_ns(epoch: Instant, now: Instant, ttl: Duration) -> u64 {
    instant_to_ns(epoch, now)
        .saturating_add(duration_to_ns(ttl))
        .max(1)
}

#[derive(Clone)]
struct MemoryEntry {
    value: KvBytes,
    /// Nanoseconds since `MemoryDriver.epoch`; `0` marks a persistent entry with no expiration.
    expires_at_ns: u64,
}

impl MemoryEntry {
    #[inline]
    fn is_expired(&self, now: u64) -> bool {
        self.expires_at_ns != 0 && self.expires_at_ns <= now
    }
}

#[derive(Clone, Default)]
struct MemoryWeighter;

impl Weighter<KvKey, MemoryEntry> for MemoryWeighter {
    #[inline]
    fn weight(&self, key: &KvKey, val: &MemoryEntry) -> u64 {
        ENTRY_OVERHEAD
            .saturating_add(key.len() as u64)
            .saturating_add(val.value.len() as u64)
    }
}

type InnerCache = Cache<
    KvKey,
    MemoryEntry,
    MemoryWeighter,
    DefaultHashBuilder,
    DefaultLifecycle<KvKey, MemoryEntry>,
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
            spawn_sweeper(
                Arc::downgrade(&driver.cache),
                Arc::clone(&driver.sweep_state),
                driver.epoch,
                interval,
                io,
                stop,
            );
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

/// Scans all shards to remove expired entries and resets `sweep_state` to `SWEEP_CLEAN` when no
/// finite-TTL entries remain and no concurrent writer marked the cache dirty during the scan.
fn sweep_shards(cache: &InnerCache, sweep_state: &AtomicU8, now: u64) {
    if sweep_state
        .compare_exchange(
            SWEEP_DIRTY,
            SWEEP_SWEEPING,
            Ordering::SeqCst,
            Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let has_remaining = std::cell::Cell::new(false);
    cache.retain(|_, v| {
        if v.is_expired(now) {
            false
        } else {
            if v.expires_at_ns != 0 {
                has_remaining.set(true);
            }
            true
        }
    });
    if has_remaining.get() {
        sweep_state.store(SWEEP_DIRTY, Ordering::Release);
    } else {
        let _ = sweep_state.compare_exchange(
            SWEEP_SWEEPING,
            SWEEP_CLEAN,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }
}

fn spawn_sweeper(
    cache: Weak<InnerCache>,
    sweep_state: Arc<AtomicU8>,
    epoch: Instant,
    interval: Duration,
    io: &Handle,
    mut stop: watch::Receiver<bool>,
) {
    io.spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    if sweep_state.load(Ordering::Acquire) != SWEEP_DIRTY {
                        continue;
                    }
                    let Some(cache) = cache.upgrade() else {
                        break;
                    };
                    let state = Arc::clone(&sweep_state);
                    let _ = tokio::task::spawn_blocking(move || {
                        let now = instant_to_ns(epoch, Instant::now());
                        sweep_shards(&cache, &state, now);
                    })
                    .await;
                }
            }
        }
    });
}

/// Process-wide in-memory KV backend shared across all ZTS workers.
pub(crate) struct MemoryDriver {
    cache: Arc<InnerCache>,
    /// Three-state sweep coordination (`SWEEP_CLEAN`, `SWEEP_DIRTY`, `SWEEP_SWEEPING`).
    sweep_state: Arc<AtomicU8>,
    epoch: Instant,
    limits: StorageLimits,
}

impl MemoryDriver {
    pub(crate) fn new(settings: Settings) -> Self {
        let options = OptionsBuilder::new()
            .shards(settings.shards)
            .estimated_items_capacity((settings.shards * 16).max(1024))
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
            sweep_state: Arc::new(AtomicU8::new(SWEEP_CLEAN)),
            epoch: Instant::now(),
            limits: settings.limits,
        }
    }

    fn get_checked(&self, key: &[u8], now: &mut Option<u64>) -> Option<KvBytes> {
        let entry = self.cache.get(key)?;
        if entry.expires_at_ns != 0 {
            let t = *now.get_or_insert_with(|| instant_to_ns(self.epoch, Instant::now()));
            if entry.expires_at_ns <= t {
                self.cache.remove_if(key, |v| v.is_expired(t));
                return None;
            }
        }
        Some(entry.value)
    }

    fn has_checked(&self, key: &[u8], now: &mut Option<u64>) -> bool {
        let Some(entry) = self.cache.peek(key) else {
            return false;
        };
        if entry.expires_at_ns != 0 {
            let t = *now.get_or_insert_with(|| instant_to_ns(self.epoch, Instant::now()));
            if entry.expires_at_ns <= t {
                self.cache.remove_if(key, |v| v.is_expired(t));
                return false;
            }
        }
        true
    }

    fn set_ttl_checked(&self, key: &[u8], ttl: Option<Duration>, now: &mut Option<u64>) -> bool {
        // Avoid allocating and dropping a quick_cache placeholder under two write locks on misses.
        if !self.cache.contains_key(key) {
            return false;
        }
        let lookup = KvKey::copy_from_slice(key);
        let retained = matches!(
            self.cache.entry(&lookup, None, |_k, entry| {
                if entry.expires_at_ns != 0 {
                    let t = *now.get_or_insert_with(|| instant_to_ns(self.epoch, Instant::now()));
                    if entry.expires_at_ns <= t {
                        return EntryAction::Remove;
                    }
                }
                entry.expires_at_ns = match ttl {
                    Some(d) => {
                        let t =
                            *now.get_or_insert_with(|| instant_to_ns(self.epoch, Instant::now()));
                        t.saturating_add(duration_to_ns(d)).max(1)
                    }
                    None => 0,
                };
                EntryAction::Retain(())
            }),
            EntryResult::Retained(())
        );
        if retained && ttl.is_some() {
            mark_expiring(&self.sweep_state);
        }
        retained
    }
}

impl KvDriver for MemoryDriver {
    fn limits(&self) -> StorageLimits {
        self.limits
    }

    fn get(&self, _timeout: Option<Duration>, key: &[u8]) -> KvStep<Option<KvBytes>> {
        let mut now = None;
        KvStep::Ready(Ok(self.get_checked(key, &mut now)))
    }

    fn get_many(&self, _timeout: Option<Duration>, keys: Vec<KvKey>) -> KvStep<Vec<KvEntry>> {
        let mut now = None;
        let mut found = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(value) = self.get_checked(key.as_slice(), &mut now) {
                found.push(KvEntry { key, value });
            }
        }
        KvStep::Ready(Ok(found))
    }

    fn has(&self, _timeout: Option<Duration>, key: &[u8]) -> KvStep<bool> {
        let mut now = None;
        KvStep::Ready(Ok(self.has_checked(key, &mut now)))
    }

    fn set(
        &self,
        _timeout: Option<Duration>,
        key: &[u8],
        value: &[u8],
        ttl: Option<Duration>,
    ) -> KvStep<()> {
        let expires_at_ns = ttl.map_or(0, |d| deadline_ns(self.epoch, Instant::now(), d));
        self.cache.insert(
            KvKey::copy_from_slice(key),
            MemoryEntry {
                value: KvBytes::copy_from_slice(value),
                expires_at_ns,
            },
        );
        if expires_at_ns != 0 {
            mark_expiring(&self.sweep_state);
        }
        KvStep::Ready(Ok(()))
    }

    fn set_many(
        &self,
        _timeout: Option<Duration>,
        entries: Vec<KvEntry>,
        ttl: Option<Duration>,
    ) -> KvStep<()> {
        let count = entries.len();
        let expires_at_ns = ttl.map_or(0, |d| deadline_ns(self.epoch, Instant::now(), d));
        for entry in entries {
            self.cache.insert(
                entry.key,
                MemoryEntry {
                    value: entry.value,
                    expires_at_ns,
                },
            );
        }
        if expires_at_ns != 0 && count > 0 {
            mark_expiring(&self.sweep_state);
        }
        KvStep::Ready(Ok(()))
    }

    fn delete(&self, _timeout: Option<Duration>, key: &[u8]) -> KvStep<()> {
        self.cache.remove(key);
        KvStep::Ready(Ok(()))
    }

    fn delete_many(&self, _timeout: Option<Duration>, keys: &[&[u8]]) -> KvStep<()> {
        for key in keys {
            self.cache.remove(*key);
        }
        KvStep::Ready(Ok(()))
    }

    fn set_ttl(
        &self,
        _timeout: Option<Duration>,
        key: &[u8],
        ttl: Option<Duration>,
    ) -> KvStep<bool> {
        let mut now = None;
        KvStep::Ready(Ok(self.set_ttl_checked(key, ttl, &mut now)))
    }

    fn clear(&self, _timeout: Option<Duration>) -> KvStep<()> {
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
                key_limit_bytes: None,
                value_limit_mb: None,
                sweep_interval_sec: Some(0),
            },
        )
        .unwrap();
        MemoryDriver::new(settings)
    }

    #[test]
    fn basic_crud_empty_values_and_immediate_clear() {
        let drv = driver_with_mb(4);
        assert_eq!(unwrap_ready(drv.get(None, b"missing")), None);
        assert!(!unwrap_ready(drv.has(None, b"missing")));

        // Empty string is a stored value distinct from absent.
        unwrap_ready(drv.set(Some(Duration::from_micros(1)), b"empty", b"", None));
        assert_eq!(
            unwrap_ready(drv.get(Some(Duration::from_micros(1)), b"empty")),
            Some(KvBytes::copy_from_slice(b""))
        );
        assert!(unwrap_ready(drv.has(None, b"empty")));

        unwrap_ready(drv.set_many(
            None,
            vec![
                KvEntry {
                    key: KvKey::copy_from_slice(b"k1"),
                    value: KvBytes::copy_from_slice(b"v1"),
                },
                KvEntry {
                    key: KvKey::copy_from_slice(b"k2"),
                    value: KvBytes::copy_from_slice(b"v2"),
                },
                KvEntry {
                    key: KvKey::copy_from_slice(b"k3"),
                    value: KvBytes::copy_from_slice(b"v3"),
                },
            ],
            None,
        ));
        assert_eq!(
            unwrap_ready(drv.get_many(
                None,
                vec![
                    KvKey::copy_from_slice(b"k3"),
                    KvKey::copy_from_slice(b"nope"),
                    KvKey::copy_from_slice(b"k1"),
                ]
            )),
            vec![
                KvEntry {
                    key: KvKey::copy_from_slice(b"k3"),
                    value: KvBytes::copy_from_slice(b"v3"),
                },
                KvEntry {
                    key: KvKey::copy_from_slice(b"k1"),
                    value: KvBytes::copy_from_slice(b"v1"),
                },
            ]
        );

        unwrap_ready(drv.delete(None, b"k1"));
        unwrap_ready(drv.delete(None, b"never-existed"));
        assert!(!unwrap_ready(drv.has(None, b"k1")));

        unwrap_ready(drv.delete_many(None, &[b"k2", b"absent"]));
        assert!(!unwrap_ready(drv.has(None, b"k2")));
        assert!(unwrap_ready(drv.has(None, b"k3")));

        // Rapid set and clear must be immediately visible.
        unwrap_ready(drv.set(None, b"hot", b"1", None));
        unwrap_ready(drv.clear(None));
        assert_eq!(unwrap_ready(drv.get(None, b"hot")), None);
        assert_eq!(unwrap_ready(drv.get(None, b"k3")), None);
        assert!(!unwrap_ready(drv.has(None, b"empty")));
    }

    #[test]
    fn ttl_expiry_and_set_ttl_transitions() {
        let drv = driver_with_mb(4);
        let key = b"session";
        let t0 = instant_to_ns(drv.epoch, Instant::now());
        let sec = |s: u64| t0 + s * 1_000_000_000;

        assert!(!drv.set_ttl_checked(key, Some(Duration::from_secs(10)), &mut Some(t0)));
        assert!(drv.cache.is_empty());
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_CLEAN);

        drv.cache.insert(
            KvKey::copy_from_slice(key),
            MemoryEntry {
                value: KvBytes::copy_from_slice(b"payload"),
                expires_at_ns: sec(5),
            },
        );
        assert_eq!(
            drv.get_checked(key, &mut Some(sec(4))),
            Some(KvBytes::copy_from_slice(b"payload"))
        );
        // Extending TTL preserves value without rewriting it.
        assert!(drv.set_ttl_checked(key, Some(Duration::from_secs(30)), &mut Some(sec(4))));
        assert_eq!(
            drv.get_checked(key, &mut Some(sec(10))),
            Some(KvBytes::copy_from_slice(b"payload"))
        );
        // Clearing TTL (None) makes key persistent.
        assert!(drv.set_ttl_checked(key, None, &mut Some(sec(10))));
        assert_eq!(
            drv.get_checked(key, &mut Some(sec(1_000))),
            Some(KvBytes::copy_from_slice(b"payload"))
        );
        // Setting finite TTL on persistent key and letting it expire.
        assert!(drv.set_ttl_checked(key, Some(Duration::from_secs(2)), &mut Some(sec(1_000))));
        assert!(!drv.set_ttl_checked(key, Some(Duration::from_secs(10)), &mut Some(sec(1_002))));
        assert!(!drv.has_checked(key, &mut Some(sec(1_002))));
        assert_eq!(drv.get_checked(key, &mut Some(sec(1_002))), None);

        // Separate fresh expired entry verifies has_checked evicts on expiry boundary too.
        let expired_for_has = b"expired-has";
        drv.cache.insert(
            KvKey::copy_from_slice(expired_for_has),
            MemoryEntry {
                value: KvBytes::copy_from_slice(b"v"),
                expires_at_ns: sec(1),
            },
        );
        assert!(!drv.has_checked(expired_for_has, &mut Some(sec(1))));
        assert_eq!(drv.get_checked(expired_for_has, &mut Some(sec(1))), None);
    }

    #[test]
    fn sweep_state_reconciles_across_sweeps_clear_and_concurrent_writes() {
        let drv = driver_with_mb(4);
        unwrap_ready(drv.set(None, b"persist", b"p", None));
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_CLEAN);

        let t0 = instant_to_ns(drv.epoch, Instant::now());
        unwrap_ready(drv.set(None, b"short", b"s", Some(Duration::from_secs(1))));
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_DIRTY);

        // Sweep before expiry keeps the entry and leaves sweep_state dirty.
        sweep_shards(&drv.cache, &drv.sweep_state, t0);
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_DIRTY);
        assert!(unwrap_ready(drv.has(None, b"short")));

        // Sweep after expiry removes only the expired entry and transitions to clean.
        let future_ns = t0 + 10 * 1_000_000_000;
        sweep_shards(&drv.cache, &drv.sweep_state, future_ns);
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_CLEAN);
        assert!(!unwrap_ready(drv.has(None, b"short")));
        assert_eq!(
            unwrap_ready(drv.get(None, b"persist")),
            Some(KvBytes::copy_from_slice(b"p"))
        );

        // A writer finishing while a sweep is active resets state from SWEEP_SWEEPING to SWEEP_DIRTY.
        drv.sweep_state.store(SWEEP_SWEEPING, Ordering::Release);
        unwrap_ready(drv.clear(None));
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_SWEEPING);
        unwrap_ready(drv.set_many(
            None,
            vec![
                KvEntry {
                    key: KvKey::copy_from_slice(b"e1"),
                    value: KvBytes::copy_from_slice(b"1"),
                },
                KvEntry {
                    key: KvKey::copy_from_slice(b"e2"),
                    value: KvBytes::copy_from_slice(b"2"),
                },
            ],
            Some(Duration::from_secs(60)),
        ));
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_DIRTY);

        // clear() discards entries without blocking, and the next sweep returns state to clean.
        unwrap_ready(drv.clear(None));
        assert!(!unwrap_ready(drv.has(None, b"e1")));
        assert!(!unwrap_ready(drv.has(None, b"e2")));
        sweep_shards(&drv.cache, &drv.sweep_state, future_ns);
        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_CLEAN);
    }

    #[test]
    fn concurrent_writers_clear_and_sweeper_never_lose_expiring_sweep() {
        let drv = Arc::new(MemoryDriver::new(Settings {
            memory_limit_bytes: 1024 * 1024,
            shards: 4,
            limits: StorageLimits {
                max_key_len: 64,
                max_value_len: 1024,
            },
            sweep_interval: None,
        }));
        let rounds = 24usize;
        let t0 = instant_to_ns(drv.epoch, Instant::now());

        std::thread::scope(|scope| {
            for worker in 0..2usize {
                let drv = Arc::clone(&drv);
                scope.spawn(move || {
                    for i in 0..rounds {
                        let key = format!("w{worker}-k{i}");
                        unwrap_ready(drv.set(
                            None,
                            key.as_bytes(),
                            b"v",
                            Some(Duration::from_secs(60)),
                        ));
                        if i % 7 == 0 {
                            unwrap_ready(drv.clear(None));
                        }
                    }
                });
            }
            let sweeper = Arc::clone(&drv);
            scope.spawn(move || {
                for _ in 0..rounds {
                    sweep_shards(&sweeper.cache, &sweeper.sweep_state, t0);
                }
            });
        });

        let mut remaining_live = false;
        for worker in 0..2usize {
            for i in 0..rounds {
                let key = format!("w{worker}-k{i}");
                if unwrap_ready(drv.has(None, key.as_bytes())) {
                    remaining_live = true;
                }
            }
        }
        if remaining_live {
            assert_eq!(
                drv.sweep_state.load(Ordering::Acquire),
                SWEEP_DIRTY,
                "live TTL entries must keep sweep_state dirty"
            );
            sweep_shards(&drv.cache, &drv.sweep_state, u64::MAX);
        } else if drv.sweep_state.load(Ordering::Acquire) == SWEEP_DIRTY {
            sweep_shards(&drv.cache, &drv.sweep_state, u64::MAX);
        }

        assert_eq!(drv.sweep_state.load(Ordering::Acquire), SWEEP_CLEAN);
        for worker in 0..2usize {
            for i in 0..rounds {
                let key = format!("w{worker}-k{i}");
                assert!(!unwrap_ready(drv.has(None, key.as_bytes())));
            }
        }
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
        let big = vec![b'x'; limits.max_value_len];
        unwrap_ready(drv.set(None, b"big", &big, None));
        assert_eq!(
            unwrap_ready(drv.get(None, b"big")),
            Some(KvBytes::copy_from_slice(&big))
        );

        // Writing far more than 2048 bytes must evict older entries and stay bounded.
        let chunk = vec![b'a'; 256];
        for i in 0..24u32 {
            let key = format!("k{i}");
            unwrap_ready(drv.set(None, key.as_bytes(), &chunk, None));
        }
        let mut live = 0usize;
        for i in 0..24u32 {
            let key = format!("k{i}");
            if unwrap_ready(drv.has(None, key.as_bytes())) {
                live += 1;
            }
        }
        assert!(
            live > 0 && live < 12,
            "expected eviction, got {live} live keys"
        );
    }
}
