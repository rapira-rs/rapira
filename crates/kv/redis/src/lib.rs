//! Redis and Valkey KV storage driver backed by `redis` (`redis-rs`).

mod clear;
mod cluster;
mod config;
mod sentinel;

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::future::try_join_all;
use rapira_kv_driver::{
    KvBytes, KvDriver, KvDriverFactory, KvEntry, KvError, KvKey, KvStep, PreparedStorage,
    StorageLimits,
};
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::cluster_routing::Slot;
use redis::io::tcp::TcpSettings;
use redis::{Client, Cmd, RedisError, RedisResult};
use tokio::runtime::Handle;
use tokio::sync::watch;

use clear::{
    build_slot_unlink_cmds, clear_cluster, clear_standalone_with_prefix, run_cluster_unlink_cmds,
};
use cluster::{ClusterConn, ClusterSeedConfig};
use config::{Section, Settings, Topology};
use sentinel::{SentinelConn, SentinelConnectConfig};

const MIN_TCP_KEEPIDLE_SECS: u64 = 1;
const MAX_TCP_KEEPIDLE_SECS: u64 = 32_767;
const TCP_KEEPALIVE_INTERVAL_SECS: u64 = 1;
#[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
const TCP_KEEPALIVE_PROBES_TOLERATED: u64 = 3;
const STACK_KEY_CAP: usize = 256;

/// Factory for `driver = "redis"`.
pub struct RedisDriverFactory;

impl KvDriverFactory for RedisDriverFactory {
    fn driver_name(&self) -> &'static str {
        "redis"
    }

    fn needs_io_runtime(&self) -> bool {
        true
    }

    fn resolve(
        &self,
        storage_name: &str,
        table: toml::Table,
        _config_dir: &Path,
    ) -> Result<Box<dyn PreparedStorage>> {
        let section: Section = table
            .try_into()
            .map_err(|e| anyhow!("kv.{storage_name}: {e}"))?;
        let settings = config::resolve(storage_name, section)?;
        Ok(Box::new(PreparedRedis {
            storage_name: storage_name.to_owned(),
            settings,
        }))
    }
}

struct PreparedRedis {
    storage_name: String,
    settings: Settings,
}

impl PreparedStorage for PreparedRedis {
    fn start(
        self: Box<Self>,
        io: &Handle,
        _stop: watch::Receiver<bool>,
    ) -> Result<Arc<dyn KvDriver>> {
        let storage_name = self.storage_name;
        let settings = self.settings;
        let connect_timeout = settings.connect_timeout;
        let backend = io
            .block_on(async {
                match tokio::time::timeout(connect_timeout, connect_backend(&settings, io.clone()))
                    .await
                {
                    Ok(res) => res,
                    Err(_) => Err(anyhow!(
                        "connect timed out after {}ms",
                        connect_timeout.as_millis()
                    )),
                }
            })
            .with_context(|| format!("connecting Redis KV storage \"{storage_name}\""))?;
        tracing::info!(
            target: "kv",
            storage = %storage_name,
            driver = "redis",
            timeout_ms = settings.timeout.as_millis() as u64,
            "started Redis KV storage"
        );
        Ok(Arc::new(RedisDriver {
            backend,
            prefix: Arc::from(settings.prefix),
            timeout: settings.timeout,
            limits: settings.limits,
        }))
    }
}

pub(crate) fn should_skip_refresh(
    current_gen: u64,
    failed_gen: u64,
    last_attempt: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    current_gen != failed_gen
        || last_attempt.is_some_and(|at| now.saturating_duration_since(at) < cooldown)
}

#[derive(Clone)]
enum RedisBackend {
    Standalone(ConnectionManager),
    Sentinel(Arc<SentinelConn>),
    Cluster(Arc<ClusterConn>),
}

fn keepalive_idle_secs(connect_timeout: Duration) -> u64 {
    connect_timeout.as_millis().div_ceil(1_000).clamp(
        u128::from(MIN_TCP_KEEPIDLE_SECS),
        u128::from(MAX_TCP_KEEPIDLE_SECS),
    ) as u64
}

pub(crate) fn redis_tcp_settings(connect_timeout: Duration) -> TcpSettings {
    let idle_secs = keepalive_idle_secs(connect_timeout);
    let settings = TcpSettings::default();
    #[cfg(not(target_family = "wasm"))]
    let settings = settings.set_keepalive(
        redis::io::tcp::socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(idle_secs))
            .with_interval(Duration::from_secs(TCP_KEEPALIVE_INTERVAL_SECS)),
    );
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let settings = settings.set_user_timeout(Duration::from_secs(
        idle_secs + TCP_KEEPALIVE_INTERVAL_SECS * TCP_KEEPALIVE_PROBES_TOLERATED,
    ));
    settings
}

fn manager_config(settings: &Settings) -> ConnectionManagerConfig {
    // Disable client-level response timeouts so RedisDriver::run() enforces the effective deadline
    // and longer withTimeout() values are not cut off early.
    ConnectionManagerConfig::new()
        .set_connection_timeout(Some(settings.connect_timeout))
        .set_response_timeout(None)
}

async fn connect_backend(settings: &Settings, io: Handle) -> Result<RedisBackend> {
    match &settings.topology {
        Topology::Standalone(info) => {
            let client = Client::open(
                info.clone()
                    .set_tcp_settings(redis_tcp_settings(settings.connect_timeout)),
            )
            .context("building Redis client")?;
            let mgr = ConnectionManager::new_with_config(client, manager_config(settings))
                .await
                .context("opening Redis connection")?;
            Ok(RedisBackend::Standalone(mgr))
        }
        Topology::Cluster {
            nodes,
            username,
            password,
            resp3,
            database_id,
        } => {
            let seeds = ClusterSeedConfig {
                nodes: nodes.clone(),
                database_id: *database_id,
                username: username.clone(),
                password: password.clone(),
                resp3: *resp3,
                connect_timeout: settings.connect_timeout,
            };
            let conn = ClusterConn::connect(seeds, io).await?;
            Ok(RedisBackend::Cluster(conn))
        }
        Topology::Sentinel {
            sentinels,
            service_name,
            username,
            password,
            db,
            resp3,
            tls_mode,
        } => {
            let conn = SentinelConn::connect(
                SentinelConnectConfig {
                    sentinels,
                    service_name: service_name.clone(),
                    username: username.as_deref(),
                    password: password.as_deref(),
                    db: *db,
                    resp3: *resp3,
                    tls_mode: *tls_mode,
                    connect_timeout: settings.connect_timeout,
                },
                manager_config(settings),
                io,
            )
            .await?;
            Ok(RedisBackend::Sentinel(conn))
        }
    }
}

/// Redis / Valkey KV storage backend.
pub(crate) struct RedisDriver {
    backend: RedisBackend,
    prefix: Arc<[u8]>,
    timeout: Duration,
    limits: StorageLimits,
}

pub(crate) fn format_timeout_duration(timeout: Duration) -> String {
    let us = timeout.as_micros();
    if us > 0 && us.is_multiple_of(1_000) {
        format!("{}ms", us / 1_000)
    } else {
        format!("{us}us")
    }
}

enum RefreshTarget {
    Sentinel {
        conn: Arc<SentinelConn>,
        force_reconnect: bool,
    },
    Cluster(Arc<ClusterConn>),
}

struct ArmedRefresh {
    target: RefreshTarget,
    generation: u64,
}

fn timeout_error(timeout: Duration) -> KvError {
    KvError::new(format!(
        "Redis operation timed out after {}",
        format_timeout_duration(timeout)
    ))
}

fn run_bounded<T, F>(timeout: Duration, refresh: Option<RefreshTarget>, fut: F) -> KvStep<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T, KvError>> + Send + 'static,
{
    // Capture the deadline at verb invocation so it runs from the call rather than await().
    // checked_add keeps PHP_INT_MAX microsecond values from overflowing Instant.
    let deadline = tokio::time::Instant::now().checked_add(timeout);
    let armed = refresh.map(|target| {
        let generation = match &target {
            RefreshTarget::Sentinel { conn, .. } => conn.generation(),
            RefreshTarget::Cluster(conn) => conn.generation(),
        };
        ArmedRefresh { target, generation }
    });
    KvStep::Pending(Box::pin(async move {
        if deadline.is_some_and(|at| tokio::time::Instant::now() >= at) {
            return Err(timeout_error(timeout));
        }
        let result = match deadline {
            Some(at) => tokio::time::timeout_at(at, fut).await,
            None => Ok(fut.await),
        };
        match result {
            Ok(res) => res,
            Err(_) => {
                if let Some(armed) = armed {
                    match armed.target {
                        RefreshTarget::Sentinel {
                            conn,
                            force_reconnect,
                        } => conn.trigger_refresh(armed.generation, force_reconnect),
                        RefreshTarget::Cluster(conn) => {
                            let _ = conn.trigger_refresh(armed.generation);
                        }
                    }
                }
                Err(timeout_error(timeout))
            }
        }
    }))
}

impl RedisDriver {
    fn run<T, F>(&self, timeout: Option<Duration>, fut: F) -> KvStep<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, KvError>> + Send + 'static,
    {
        let effective = timeout.unwrap_or(self.timeout);
        let refresh = match &self.backend {
            RedisBackend::Sentinel(s) => Some(RefreshTarget::Sentinel {
                conn: Arc::clone(s),
                force_reconnect: effective >= self.timeout,
            }),
            RedisBackend::Cluster(c) => Some(RefreshTarget::Cluster(Arc::clone(c))),
            RedisBackend::Standalone(_) => None,
        };
        run_bounded(effective, refresh, fut)
    }
}

fn map_redis_error(err: RedisError) -> KvError {
    KvError::new(err.to_string())
}

/// Rounds a positive microsecond TTL up to whole milliseconds (never 0, which deletes in Redis).
pub(crate) fn ttl_to_px_ms(ttl: Duration) -> u64 {
    let ms = ttl.as_micros().div_ceil(1_000).max(1);
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// Passes `prefix + key` to `f`, using a stack buffer up to `STACK_KEY_CAP` bytes to avoid heap allocation.
pub(crate) fn with_prefixed_key<R>(prefix: &[u8], key: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    if prefix.is_empty() {
        return f(key);
    }
    let total = prefix.len() + key.len();
    if total <= STACK_KEY_CAP {
        let mut buf = [0u8; STACK_KEY_CAP];
        buf[..prefix.len()].copy_from_slice(prefix);
        buf[prefix.len()..total].copy_from_slice(key);
        f(&buf[..total])
    } else {
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(prefix);
        buf.extend_from_slice(key);
        f(&buf)
    }
}

enum Query {
    Cmd(Cmd),
    Pipe(redis::Pipeline),
}

impl Query {
    async fn run_manager<T: redis::FromRedisValue>(
        self,
        conn: &mut ConnectionManager,
    ) -> RedisResult<T> {
        match self {
            // Call send_packed_command directly to avoid ConnectionLike's extra boxed future.
            Self::Cmd(cmd) => {
                let value = conn.send_packed_command(&cmd).await?;
                Ok(redis::from_redis_value(value)?)
            }
            Self::Pipe(pipe) => pipe.query_async(conn).await,
        }
    }

    async fn run_cluster<T: redis::FromRedisValue>(
        self,
        conn: &mut redis::cluster_async::ClusterConnection,
    ) -> RedisResult<T> {
        match self {
            Self::Cmd(cmd) => cmd.query_async(conn).await,
            Self::Pipe(pipe) => pipe.query_async(conn).await,
        }
    }
}

async fn exec<T>(backend: &RedisBackend, query: Query) -> Result<T, KvError>
where
    T: redis::FromRedisValue,
{
    match backend {
        RedisBackend::Standalone(mgr) => {
            let mut conn = mgr.clone();
            query.run_manager(&mut conn).await.map_err(map_redis_error)
        }
        RedisBackend::Sentinel(s) => {
            let mut lease = s.get();
            match query.run_manager(&mut lease.manager).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    s.maybe_refresh(lease.generation, &err);
                    Err(map_redis_error(err))
                }
            }
        }
        RedisBackend::Cluster(cluster) => {
            let mut lease = cluster.get().await?;
            match query.run_cluster(&mut lease.conn).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    cluster.maybe_refresh(lease.generation, &err);
                    Err(map_redis_error(err))
                }
            }
        }
    }
}

enum ClusterSetBatch {
    Mset(Vec<Cmd>),
    Pipelines(Vec<redis::Pipeline>),
}

fn build_cluster_set_batch(
    prefix: &[u8],
    entries: &[KvEntry],
    ttl: Option<Duration>,
) -> ClusterSetBatch {
    match ttl {
        None => {
            let mut by_slot: HashMap<Slot, Cmd> = HashMap::new();
            for entry in entries {
                with_prefixed_key(prefix, entry.key.as_slice(), |pk| {
                    by_slot
                        .entry(Slot::for_key(pk))
                        .or_insert_with(|| redis::cmd("MSET"))
                        .arg(pk)
                        .arg(entry.value.as_slice());
                });
            }
            ClusterSetBatch::Mset(by_slot.into_values().collect())
        }
        Some(ttl) => {
            let ms = ttl_to_px_ms(ttl);
            let mut by_slot: HashMap<Slot, redis::Pipeline> = HashMap::new();
            for entry in entries {
                with_prefixed_key(prefix, entry.key.as_slice(), |pk| {
                    by_slot
                        .entry(Slot::for_key(pk))
                        .or_default()
                        .cmd("SET")
                        .arg(pk)
                        .arg(entry.value.as_slice())
                        .arg("PX")
                        .arg(ms)
                        .ignore();
                });
            }
            ClusterSetBatch::Pipelines(by_slot.into_values().collect())
        }
    }
}

impl KvDriver for RedisDriver {
    fn limits(&self) -> StorageLimits {
        self.limits
    }

    fn get(&self, timeout: Option<Duration>, key: &[u8]) -> KvStep<Option<KvBytes>> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("GET");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        self.run(timeout, async move {
            let val: Option<Vec<u8>> = exec(&backend, Query::Cmd(cmd)).await?;
            Ok(val.map(KvBytes::from))
        })
    }

    fn get_many(&self, timeout: Option<Duration>, keys: Vec<KvKey>) -> KvStep<Vec<KvEntry>> {
        if keys.is_empty() {
            return KvStep::Ready(Ok(Vec::new()));
        }
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("MGET");
        for key in &keys {
            with_prefixed_key(&self.prefix, key.as_slice(), |pk| {
                cmd.arg(pk);
            });
        }
        self.run(timeout, async move {
            let values: Vec<Option<Vec<u8>>> = exec(&backend, Query::Cmd(cmd)).await?;
            let mut out = Vec::with_capacity(values.len());
            for (key, maybe_val) in keys.into_iter().zip(values) {
                if let Some(val) = maybe_val {
                    out.push(KvEntry {
                        key,
                        value: KvBytes::from(val),
                    });
                }
            }
            Ok(out)
        })
    }

    fn has(&self, timeout: Option<Duration>, key: &[u8]) -> KvStep<bool> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("EXISTS");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        self.run(timeout, async move {
            let count: i64 = exec(&backend, Query::Cmd(cmd)).await?;
            Ok(count > 0)
        })
    }

    fn set(
        &self,
        timeout: Option<Duration>,
        key: &[u8],
        value: &[u8],
        ttl: Option<Duration>,
    ) -> KvStep<()> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("SET");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        cmd.arg(value);
        if let Some(ttl) = ttl {
            cmd.arg("PX").arg(ttl_to_px_ms(ttl));
        }
        self.run(timeout, async move {
            let _: () = exec(&backend, Query::Cmd(cmd)).await?;
            Ok(())
        })
    }

    fn set_many(
        &self,
        timeout: Option<Duration>,
        entries: Vec<KvEntry>,
        ttl: Option<Duration>,
    ) -> KvStep<()> {
        if entries.is_empty() {
            return KvStep::Ready(Ok(()));
        }
        let backend = self.backend.clone();
        match &backend {
            RedisBackend::Standalone(_) | RedisBackend::Sentinel(_) => {
                let query = match ttl {
                    None => {
                        let mut cmd = redis::cmd("MSET");
                        for entry in &entries {
                            with_prefixed_key(&self.prefix, entry.key.as_slice(), |pk| {
                                cmd.arg(pk);
                            });
                            cmd.arg(entry.value.as_slice());
                        }
                        Query::Cmd(cmd)
                    }
                    Some(ttl) => {
                        let ms = ttl_to_px_ms(ttl);
                        let mut pipe = redis::pipe();
                        for entry in &entries {
                            with_prefixed_key(&self.prefix, entry.key.as_slice(), |pk| {
                                pipe.cmd("SET")
                                    .arg(pk)
                                    .arg(entry.value.as_slice())
                                    .arg("PX")
                                    .arg(ms)
                                    .ignore();
                            });
                        }
                        Query::Pipe(pipe)
                    }
                };
                self.run(timeout, async move {
                    let _: () = exec(&backend, query).await?;
                    Ok(())
                })
            }
            RedisBackend::Cluster(cluster) => {
                let cluster = Arc::clone(cluster);
                let batch = build_cluster_set_batch(&self.prefix, &entries, ttl);
                self.run(timeout, async move {
                    let lease = cluster.get().await?;
                    let res = match batch {
                        ClusterSetBatch::Mset(cmds) => {
                            try_join_all(cmds.into_iter().map(|cmd| {
                                let mut conn = lease.conn.clone();
                                async move {
                                    let _: () = cmd.query_async(&mut conn).await?;
                                    Ok::<(), RedisError>(())
                                }
                            }))
                            .await
                        }
                        ClusterSetBatch::Pipelines(pipes) => {
                            try_join_all(pipes.into_iter().map(|pipe| {
                                let mut conn = lease.conn.clone();
                                async move {
                                    let _: () = pipe.query_async(&mut conn).await?;
                                    Ok::<(), RedisError>(())
                                }
                            }))
                            .await
                        }
                    };
                    if let Err(err) = res {
                        cluster.maybe_refresh(lease.generation, &err);
                        return Err(map_redis_error(err));
                    }
                    Ok(())
                })
            }
        }
    }

    fn delete(&self, timeout: Option<Duration>, key: &[u8]) -> KvStep<()> {
        let backend = self.backend.clone();
        let mut cmd = redis::cmd("UNLINK");
        with_prefixed_key(&self.prefix, key, |pk| {
            cmd.arg(pk);
        });
        self.run(timeout, async move {
            let _: i64 = exec(&backend, Query::Cmd(cmd)).await?;
            Ok(())
        })
    }

    fn delete_many(&self, timeout: Option<Duration>, keys: &[&[u8]]) -> KvStep<()> {
        if keys.is_empty() {
            return KvStep::Ready(Ok(()));
        }
        let backend = self.backend.clone();
        match &backend {
            RedisBackend::Standalone(_) | RedisBackend::Sentinel(_) => {
                let mut cmd = redis::cmd("UNLINK");
                for key in keys {
                    with_prefixed_key(&self.prefix, key, |pk| {
                        cmd.arg(pk);
                    });
                }
                self.run(timeout, async move {
                    let _: i64 = exec(&backend, Query::Cmd(cmd)).await?;
                    Ok(())
                })
            }
            RedisBackend::Cluster(cluster) => {
                let cluster = Arc::clone(cluster);
                let cmds = build_slot_unlink_cmds(keys.iter().copied(), &self.prefix);
                self.run(timeout, async move {
                    let lease = cluster.get().await?;
                    if let Err(err) = run_cluster_unlink_cmds(&lease.conn, cmds).await {
                        cluster.maybe_refresh(lease.generation, &err);
                        return Err(map_redis_error(err));
                    }
                    Ok(())
                })
            }
        }
    }

    fn set_ttl(
        &self,
        timeout: Option<Duration>,
        key: &[u8],
        ttl: Option<Duration>,
    ) -> KvStep<bool> {
        let backend = self.backend.clone();
        match ttl {
            Some(ttl) => {
                let mut cmd = redis::cmd("PEXPIRE");
                with_prefixed_key(&self.prefix, key, |pk| {
                    cmd.arg(pk);
                });
                cmd.arg(ttl_to_px_ms(ttl));
                self.run(timeout, async move {
                    let updated: i64 = exec(&backend, Query::Cmd(cmd)).await?;
                    Ok(updated == 1)
                })
            }
            None => {
                // PERSIST alone returns 0 both for missing keys and persistent keys.
                // A single-key MULTI/EXEC checks existence atomically in 1 RTT (Cluster-safe).
                let mut pipe = redis::pipe();
                with_prefixed_key(&self.prefix, key, |pk| {
                    pipe.atomic().cmd("EXISTS").arg(pk).cmd("PERSIST").arg(pk);
                });
                self.run(timeout, async move {
                    let (exists, _persisted): (i64, i64) =
                        exec(&backend, Query::Pipe(pipe)).await?;
                    Ok(exists > 0)
                })
            }
        }
    }

    fn clear(&self, timeout: Option<Duration>) -> KvStep<()> {
        let backend = self.backend.clone();
        let prefix = Arc::clone(&self.prefix);
        self.run(timeout, async move {
            match &backend {
                RedisBackend::Standalone(mgr) => {
                    let mut conn = mgr.clone();
                    if prefix.is_empty() {
                        let _: () = redis::cmd("FLUSHDB")
                            .arg("ASYNC")
                            .query_async(&mut conn)
                            .await
                            .map_err(map_redis_error)?;
                    } else {
                        clear_standalone_with_prefix(&mut conn, &prefix)
                            .await
                            .map_err(map_redis_error)?;
                    }
                    Ok(())
                }
                RedisBackend::Sentinel(s) => {
                    let mut lease = s.get();
                    let res = if prefix.is_empty() {
                        redis::cmd("FLUSHDB")
                            .arg("ASYNC")
                            .query_async::<()>(&mut lease.manager)
                            .await
                    } else {
                        clear_standalone_with_prefix(&mut lease.manager, &prefix).await
                    };
                    if let Err(err) = res {
                        s.maybe_refresh(lease.generation, &err);
                        return Err(map_redis_error(err));
                    }
                    Ok(())
                }
                RedisBackend::Cluster(cluster) => {
                    let mut lease = cluster.get().await?;
                    if let Err(err) =
                        clear_cluster(&mut lease.conn, lease.primary_hint.as_ref(), &prefix).await
                    {
                        cluster.maybe_refresh(lease.generation, &err);
                        return Err(map_redis_error(err));
                    }
                    Ok(())
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use redis::{ErrorKind, ServerErrorKind};

    use super::*;
    use crate::cluster::{CLUSTER_REFRESH_COOLDOWN, is_cluster_recovery_error};
    use crate::sentinel::{SENTINEL_REFRESH_COOLDOWN, is_sentinel_failover_error};

    #[test]
    fn ttl_rounds_up_to_at_least_one_millisecond() {
        struct Case {
            us: u64,
            want_ms: u64,
        }
        let cases = [
            Case { us: 1, want_ms: 1 },
            Case {
                us: 999,
                want_ms: 1,
            },
            Case {
                us: 1_000,
                want_ms: 1,
            },
            Case {
                us: 1_001,
                want_ms: 2,
            },
            Case {
                us: 2_500,
                want_ms: 3,
            },
        ];
        for case in cases {
            assert_eq!(ttl_to_px_ms(Duration::from_micros(case.us)), case.want_ms);
        }
    }

    #[test]
    fn cluster_batch_builders_group_hash_tagged_keys_into_one_command() {
        let entries = vec![
            KvEntry {
                key: KvKey::copy_from_slice(b"{tenant}:a"),
                value: KvBytes::copy_from_slice(b"1"),
            },
            KvEntry {
                key: KvKey::copy_from_slice(b"{tenant}:b"),
                value: KvBytes::copy_from_slice(b"2"),
            },
            KvEntry {
                key: KvKey::copy_from_slice(b"{other}:c"),
                value: KvBytes::copy_from_slice(b"3"),
            },
        ];
        let ClusterSetBatch::Mset(mset_cmds) = build_cluster_set_batch(b"", &entries, None) else {
            panic!("expected MSET batch");
        };
        assert_eq!(mset_cmds.len(), 2);

        let ClusterSetBatch::Pipelines(pipes) =
            build_cluster_set_batch(b"p:", &entries, Some(Duration::from_secs(1)))
        else {
            panic!("expected Pipeline batch");
        };
        assert_eq!(pipes.len(), 2);

        let unlink_cmds = build_slot_unlink_cmds(
            [
                b"{tenant}:a".as_slice(),
                b"{tenant}:b".as_slice(),
                b"{other}:c".as_slice(),
            ],
            b"",
        );
        assert_eq!(unlink_cmds.len(), 2);
    }

    #[test]
    fn sentinel_failover_detection_and_refresh_deduplication() {
        let timeout_err = RedisError::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        ));
        let reset_err = RedisError::from(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        let readonly_err =
            RedisError::from((ErrorKind::Server(ServerErrorKind::ReadOnly), "READONLY"));
        let masterdown_err =
            RedisError::from((ErrorKind::Server(ServerErrorKind::MasterDown), "MASTERDOWN"));
        let generic_err = RedisError::from((
            ErrorKind::Server(ServerErrorKind::ResponseError),
            "ERR bad arg",
        ));

        assert!(is_sentinel_failover_error(&timeout_err));
        assert!(is_sentinel_failover_error(&reset_err));
        assert!(is_sentinel_failover_error(&readonly_err));
        assert!(is_sentinel_failover_error(&masterdown_err));
        assert!(!is_sentinel_failover_error(&generic_err));

        let cluster_missing_err = RedisError::from((
            ErrorKind::ClusterConnectionNotFound,
            "no cluster connection",
        ));
        assert!(is_cluster_recovery_error(&cluster_missing_err));
        assert!(is_cluster_recovery_error(&reset_err));
        assert!(!is_cluster_recovery_error(&generic_err));

        let t0 = Instant::now();
        assert!(!should_skip_refresh(
            0,
            0,
            None,
            t0,
            SENTINEL_REFRESH_COOLDOWN
        ));
        assert!(should_skip_refresh(
            1,
            0,
            None,
            t0,
            SENTINEL_REFRESH_COOLDOWN
        ));
        assert!(should_skip_refresh(
            0,
            0,
            Some(t0),
            t0 + Duration::from_millis(100),
            SENTINEL_REFRESH_COOLDOWN
        ));
        assert!(!should_skip_refresh(
            0,
            0,
            Some(t0),
            t0 + SENTINEL_REFRESH_COOLDOWN,
            SENTINEL_REFRESH_COOLDOWN
        ));
        assert!(should_skip_refresh(
            0,
            0,
            Some(t0),
            t0 + Duration::from_millis(500),
            CLUSTER_REFRESH_COOLDOWN
        ));
        assert!(!should_skip_refresh(
            0,
            0,
            Some(t0),
            t0 + CLUSTER_REFRESH_COOLDOWN,
            CLUSTER_REFRESH_COOLDOWN
        ));
    }

    #[test]
    fn cluster_tcp_settings_sets_keepalive_and_linux_user_timeout() {
        struct Case {
            connect_timeout: Duration,
            want_idle_secs: u64,
            #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
            want_user_timeout: Duration,
        }
        let cases = [
            Case {
                connect_timeout: Duration::from_millis(1),
                want_idle_secs: 1,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                want_user_timeout: Duration::from_secs(4),
            },
            Case {
                connect_timeout: Duration::from_millis(1_001),
                want_idle_secs: 2,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                want_user_timeout: Duration::from_secs(5),
            },
            Case {
                connect_timeout: Duration::from_secs(1),
                want_idle_secs: 1,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                want_user_timeout: Duration::from_secs(4),
            },
            Case {
                connect_timeout: Duration::from_secs(3),
                want_idle_secs: 3,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                want_user_timeout: Duration::from_secs(6),
            },
            Case {
                connect_timeout: Duration::from_secs(32_767),
                want_idle_secs: 32_767,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                want_user_timeout: Duration::from_secs(32_770),
            },
            Case {
                connect_timeout: Duration::from_secs(86_400),
                want_idle_secs: 32_767,
                #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
                want_user_timeout: Duration::from_secs(32_770),
            },
        ];
        for case in cases {
            assert_eq!(
                keepalive_idle_secs(case.connect_timeout),
                case.want_idle_secs,
                "{:?}",
                case.connect_timeout
            );
            let settings = redis_tcp_settings(case.connect_timeout);
            #[cfg(not(target_family = "wasm"))]
            assert!(settings.keepalive().is_some(), "{:?}", case.connect_timeout);
            #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
            assert_eq!(
                settings.user_timeout(),
                Some(case.want_user_timeout),
                "{:?}",
                case.connect_timeout
            );
        }
    }

    #[test]
    fn format_timeout_duration_formats_ms_and_us() {
        struct Case {
            us: u64,
            want: &'static str,
        }
        let cases = [
            Case { us: 1, want: "1us" },
            Case {
                us: 500,
                want: "500us",
            },
            Case {
                us: 999,
                want: "999us",
            },
            Case {
                us: 1_000,
                want: "1ms",
            },
            Case {
                us: 1_001,
                want: "1001us",
            },
            Case {
                us: 20_000,
                want: "20ms",
            },
            Case {
                us: 200_000,
                want: "200ms",
            },
        ];
        for case in cases {
            assert_eq!(
                format_timeout_duration(Duration::from_micros(case.us)),
                case.want
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn run_bounded_enforces_call_time_deadline_sub_ms_and_max_duration() {
        let start = tokio::time::Instant::now();
        let KvStep::Pending(call_time_fut) = run_bounded(
            Duration::from_millis(50),
            None,
            std::future::pending::<Result<(), KvError>>(),
        ) else {
            panic!("expected pending step");
        };
        tokio::time::advance(Duration::from_millis(30)).await;
        assert_eq!(
            call_time_fut.await,
            Err(KvError::new("Redis operation timed out after 50ms"))
        );
        assert_eq!(start.elapsed(), Duration::from_millis(50));

        let polled = Arc::new(AtomicBool::new(false));
        let polled_flag = Arc::clone(&polled);
        let KvStep::Pending(pre_expired_fut) =
            run_bounded(Duration::from_millis(50), None, async move {
                polled_flag.store(true, Ordering::Release);
                Ok::<i32, KvError>(1)
            })
        else {
            panic!("expected pending step");
        };
        tokio::time::advance(Duration::from_millis(60)).await;
        assert_eq!(
            pre_expired_fut.await,
            Err(KvError::new("Redis operation timed out after 50ms"))
        );
        assert!(!polled.load(Ordering::Acquire));

        let sub_start = tokio::time::Instant::now();
        let KvStep::Pending(sub_ms_fut) = run_bounded(
            Duration::from_micros(500),
            None,
            std::future::pending::<Result<(), KvError>>(),
        ) else {
            panic!("expected pending step");
        };
        assert_eq!(
            sub_ms_fut.await,
            Err(KvError::new("Redis operation timed out after 500us"))
        );
        assert!(sub_start.elapsed() < Duration::from_millis(5));

        let KvStep::Pending(fast_fut) = run_bounded(Duration::from_millis(50), None, async {
            Ok::<i32, KvError>(7)
        }) else {
            panic!("expected pending step");
        };
        assert_eq!(fast_fut.await, Ok(7));

        let KvStep::Pending(max_fut) =
            run_bounded(Duration::from_micros(i64::MAX as u64), None, async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok::<i32, KvError>(42)
            })
        else {
            panic!("expected pending step");
        };
        assert_eq!(max_fut.await, Ok(42));
    }
}
