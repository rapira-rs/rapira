//! Redis and Valkey KV storage driver backed by `redis` (`redis-rs`).

mod config;

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bytes::{Bytes, BytesMut};
use futures_util::future::try_join_all;
use rapira_kv_driver::{
    KvDriver, KvDriverFactory, KvError, KvStep, PreparedStorage, StorageLimits,
};
use redis::aio::{ConnectionLike, ConnectionManager, ConnectionManagerConfig};
use redis::cluster::ClusterClientBuilder;
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{MultipleNodeRoutingInfo, RoutingInfo, SingleNodeRoutingInfo, Slot};
use redis::sentinel::{SentinelClient, SentinelNodeConnectionInfo, SentinelServerType};
use redis::{
    Client, Cmd, ErrorKind, ProtocolVersion, RedisConnectionInfo, RedisError, RedisResult,
    ServerErrorKind, Value,
};
use tokio::runtime::Handle;
use tokio::sync::{Mutex, RwLock, watch};

pub use config::{Section, Settings, Topology};

const SCAN_COUNT: usize = 500;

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
        config_dir: &Path,
    ) -> Result<Box<dyn PreparedStorage>> {
        let section: Section = table
            .try_into()
            .map_err(|e| anyhow!("kv.{storage_name}: {e}"))?;
        let settings = config::resolve(storage_name, section, config_dir)?;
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
        let backend = io
            .block_on(connect_backend(&settings))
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

#[derive(Clone)]
struct SentinelConn {
    manager: Arc<RwLock<ConnectionManager>>,
    sentinel: Arc<Mutex<SentinelClient>>,
    config: ConnectionManagerConfig,
}

impl SentinelConn {
    async fn get(&self) -> ConnectionManager {
        self.manager.read().await.clone()
    }

    async fn maybe_refresh(&self, err: &RedisError) {
        let failover_hint = err.is_unrecoverable_error()
            || matches!(err.kind(), ErrorKind::Server(ServerErrorKind::ReadOnly));
        if !failover_hint {
            return;
        }
        let mut sentinel = self.sentinel.lock().await;
        match sentinel.async_get_client().await {
            Ok(client) => {
                match ConnectionManager::new_with_config(client, self.config.clone()).await {
                    Ok(fresh) => {
                        *self.manager.write().await = fresh;
                    }
                    Err(e) => {
                        tracing::warn!(target: "kv", "redis sentinel primary reconnect failed: {e}");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "kv", "redis sentinel primary lookup failed: {e}");
            }
        }
    }
}

#[derive(Clone)]
enum RedisBackend {
    Standalone(ConnectionManager),
    Sentinel(SentinelConn),
    Cluster(ClusterConnection),
}

fn manager_config(settings: &Settings) -> ConnectionManagerConfig {
    ConnectionManagerConfig::new()
        .set_connection_timeout(Some(settings.connect_timeout))
        .set_response_timeout(Some(settings.timeout))
}

async fn connect_backend(settings: &Settings) -> Result<RedisBackend> {
    match &settings.topology {
        Topology::Standalone(info) => {
            let client = Client::open(info.clone()).context("building Redis client")?;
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
        } => {
            let mut builder = ClusterClientBuilder::new(nodes.clone())
                .connection_timeout(settings.connect_timeout)
                .response_timeout(settings.timeout);
            if let Some(u) = username {
                builder = builder.username(u);
            }
            if let Some(p) = password {
                builder = builder.password(p);
            }
            if *resp3 {
                builder = builder.use_protocol(ProtocolVersion::RESP3);
            }
            let client = builder.build().context("building Redis Cluster client")?;
            let conn = client
                .get_async_connection()
                .await
                .context("opening Redis Cluster connection")?;
            Ok(RedisBackend::Cluster(conn))
        }
        Topology::Sentinel {
            sentinels,
            service_name,
            username,
            password,
            db,
            resp3,
        } => {
            let mut redis_info = RedisConnectionInfo::default().set_db(*db);
            if let Some(u) = username {
                redis_info = redis_info.set_username(u);
            }
            if let Some(p) = password {
                redis_info = redis_info.set_password(p);
            }
            if *resp3 {
                redis_info = redis_info.set_protocol(ProtocolVersion::RESP3);
            }
            let node_info =
                SentinelNodeConnectionInfo::default().set_redis_connection_info(redis_info);
            let mut sentinel = SentinelClient::build(
                sentinels.clone(),
                service_name.clone(),
                Some(node_info),
                SentinelServerType::Master,
            )
            .context("building Redis Sentinel client")?;
            let client = sentinel
                .async_get_client()
                .await
                .context("resolving Redis primary from Sentinel")?;
            let cfg = manager_config(settings);
            let mgr = ConnectionManager::new_with_config(client, cfg.clone())
                .await
                .context("connecting to Redis Sentinel primary")?;
            Ok(RedisBackend::Sentinel(SentinelConn {
                manager: Arc::new(RwLock::new(mgr)),
                sentinel: Arc::new(Mutex::new(sentinel)),
                config: cfg,
            }))
        }
    }
}

/// Redis / Valkey KV storage backend.
pub struct RedisDriver {
    backend: RedisBackend,
    prefix: Arc<[u8]>,
    timeout: Duration,
    limits: StorageLimits,
}

impl RedisDriver {
    fn run<T, F>(&self, fut: F) -> KvStep<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, KvError>> + Send + 'static,
    {
        let timeout = self.timeout;
        KvStep::Pending(Box::pin(async move {
            match tokio::time::timeout(timeout, fut).await {
                Ok(res) => res,
                Err(_) => Err(KvError::Timeout(format!(
                    "Redis operation timed out after {}ms",
                    timeout.as_millis()
                ))),
            }
        }))
    }
}

fn map_redis_error(err: RedisError) -> KvError {
    if err.is_timeout() || err.kind() == ErrorKind::Io && err.to_string().contains("timed out") {
        KvError::Timeout(err.to_string())
    } else {
        KvError::Backend(err.to_string())
    }
}

/// Rounds a positive microsecond TTL up to whole milliseconds (never 0, which deletes in Redis).
pub(crate) fn ttl_to_px_ms(ttl: Duration) -> u64 {
    let ms = ttl.as_micros().div_ceil(1_000).max(1);
    u64::try_from(ms).unwrap_or(u64::MAX)
}

pub(crate) fn prefix_key(prefix: &[u8], key: &Bytes) -> Bytes {
    if prefix.is_empty() {
        return key.clone();
    }
    let mut buf = BytesMut::with_capacity(prefix.len() + key.len());
    buf.extend_from_slice(prefix);
    buf.extend_from_slice(key);
    buf.freeze()
}

/// Escapes Redis `SCAN MATCH` glob metacharacters (`\`, `*`, `?`, `[`, `]`) in `prefix` and appends `*`.
pub(crate) fn escape_glob_prefix(prefix: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 1);
    for &b in prefix {
        if matches!(b, b'\\' | b'*' | b'?' | b'[' | b']') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'*');
    out
}

/// Groups prefixed `(key, value)` entries by Redis Cluster hash slot (`crc16::XMODEM % 16384`).
pub(crate) fn group_by_slot(entries: Vec<(Bytes, Bytes)>) -> HashMap<Slot, Vec<(Bytes, Bytes)>> {
    let mut groups: HashMap<Slot, Vec<(Bytes, Bytes)>> = HashMap::new();
    for (pk, val) in entries {
        groups
            .entry(Slot::for_key(&pk))
            .or_default()
            .push((pk, val));
    }
    groups
}

async fn exec_cmd<T>(backend: &RedisBackend, cmd: Cmd) -> Result<T, KvError>
where
    T: redis::FromRedisValue,
{
    match backend {
        RedisBackend::Standalone(mgr) => {
            let mut conn = mgr.clone();
            cmd.query_async(&mut conn).await.map_err(map_redis_error)
        }
        RedisBackend::Sentinel(s) => {
            let mut conn = s.get().await;
            match cmd.query_async(&mut conn).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    s.maybe_refresh(&err).await;
                    Err(map_redis_error(err))
                }
            }
        }
        RedisBackend::Cluster(cluster) => {
            let mut conn = cluster.clone();
            cmd.query_async(&mut conn).await.map_err(map_redis_error)
        }
    }
}

async fn exec_pipeline<T>(backend: &RedisBackend, pipe: redis::Pipeline) -> Result<T, KvError>
where
    T: redis::FromRedisValue,
{
    match backend {
        RedisBackend::Standalone(mgr) => {
            let mut conn = mgr.clone();
            pipe.query_async(&mut conn).await.map_err(map_redis_error)
        }
        RedisBackend::Sentinel(s) => {
            let mut conn = s.get().await;
            match pipe.query_async(&mut conn).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    s.maybe_refresh(&err).await;
                    Err(map_redis_error(err))
                }
            }
        }
        RedisBackend::Cluster(cluster) => {
            let mut conn = cluster.clone();
            pipe.query_async(&mut conn).await.map_err(map_redis_error)
        }
    }
}

async fn clear_standalone_with_prefix<C: ConnectionLike>(
    conn: &mut C,
    prefix: &[u8],
) -> RedisResult<()> {
    let pattern = escape_glob_prefix(prefix);
    let mut cursor = b"0".to_vec();
    loop {
        let (next_cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::cmd("SCAN")
            .arg(&cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(SCAN_COUNT)
            .query_async(conn)
            .await?;
        if !keys.is_empty() {
            let mut del = redis::cmd("UNLINK");
            for key in &keys {
                del.arg(key);
            }
            let _: i64 = del.query_async(conn).await?;
        }
        if next_cursor == b"0" {
            break;
        }
        cursor = next_cursor;
    }
    Ok(())
}

fn build_scan_cmd(cursor: &[u8], pattern: Option<&[u8]>) -> Cmd {
    let mut cmd = redis::cmd("SCAN");
    cmd.arg(cursor);
    if let Some(pat) = pattern {
        cmd.arg("MATCH").arg(pat);
    }
    cmd.arg("COUNT").arg(SCAN_COUNT);
    cmd
}

async fn unlink_cluster_keys(conn: &mut ClusterConnection, keys: &[Vec<u8>]) -> RedisResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut del = redis::cmd("UNLINK");
    for key in keys {
        del.arg(key);
    }
    let _: i64 = del.query_async(conn).await?;
    Ok(())
}

async fn clear_cluster(conn: &mut ClusterConnection, prefix: &[u8]) -> RedisResult<()> {
    let pattern = (!prefix.is_empty()).then(|| escape_glob_prefix(prefix));
    let initial = conn
        .route_command(
            build_scan_cmd(b"0", pattern.as_deref()),
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
        )
        .await?;

    let Value::Map(nodes) = initial else {
        return Err((
            ErrorKind::UnexpectedReturnType,
            "unexpected cluster SCAN response shape",
        )
            .into());
    };

    for (addr_val, resp_val) in nodes {
        let resp_val = resp_val.extract_error()?;
        let addr_str: String = redis::from_redis_value(addr_val)?;
        let (mut cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(resp_val)?;
        unlink_cluster_keys(conn, &keys).await?;

        if cursor == b"0" {
            continue;
        }
        let (host, port_str) = addr_str.rsplit_once(':').ok_or_else(|| {
            RedisError::from((
                ErrorKind::UnexpectedReturnType,
                "malformed cluster node address",
            ))
        })?;
        let port: u16 = port_str.parse().map_err(|_| {
            RedisError::from((
                ErrorKind::UnexpectedReturnType,
                "malformed cluster node port",
            ))
        })?;

        while cursor != b"0" {
            let next = conn
                .route_command(
                    build_scan_cmd(&cursor, pattern.as_deref()),
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                        host: host.to_owned(),
                        port,
                    }),
                )
                .await?;
            let (next_cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(next)?;
            unlink_cluster_keys(conn, &keys).await?;
            cursor = next_cursor;
        }
    }

    Ok(())
}

impl KvDriver for RedisDriver {
    fn limits(&self) -> StorageLimits {
        self.limits
    }

    fn get(&self, key: Bytes) -> KvStep<Option<Bytes>> {
        let backend = self.backend.clone();
        let pk = prefix_key(&self.prefix, &key);
        self.run(async move {
            let mut cmd = redis::cmd("GET");
            cmd.arg(pk.as_ref());
            let val: Option<Vec<u8>> = exec_cmd(&backend, cmd).await?;
            Ok(val.map(Bytes::from))
        })
    }

    fn get_many(&self, keys: Vec<Bytes>) -> KvStep<Vec<(Bytes, Bytes)>> {
        if keys.is_empty() {
            return KvStep::Ready(Ok(Vec::new()));
        }
        let backend = self.backend.clone();
        let prefix = Arc::clone(&self.prefix);
        self.run(async move {
            let mut cmd = redis::cmd("MGET");
            for key in &keys {
                let pk = prefix_key(&prefix, key);
                cmd.arg(pk.as_ref());
            }
            let values: Vec<Option<Vec<u8>>> = exec_cmd(&backend, cmd).await?;
            let mut out = Vec::with_capacity(values.len());
            for (key, maybe_val) in keys.into_iter().zip(values) {
                if let Some(val) = maybe_val {
                    out.push((key, Bytes::from(val)));
                }
            }
            Ok(out)
        })
    }

    fn has(&self, key: Bytes) -> KvStep<bool> {
        let backend = self.backend.clone();
        let pk = prefix_key(&self.prefix, &key);
        self.run(async move {
            let mut cmd = redis::cmd("EXISTS");
            cmd.arg(pk.as_ref());
            let count: i64 = exec_cmd(&backend, cmd).await?;
            Ok(count > 0)
        })
    }

    fn set(&self, key: Bytes, value: Bytes, ttl: Option<Duration>) -> KvStep<()> {
        let backend = self.backend.clone();
        let pk = prefix_key(&self.prefix, &key);
        self.run(async move {
            let mut cmd = redis::cmd("SET");
            cmd.arg(pk.as_ref()).arg(value.as_ref());
            if let Some(ttl) = ttl {
                cmd.arg("PX").arg(ttl_to_px_ms(ttl));
            }
            let _: () = exec_cmd(&backend, cmd).await?;
            Ok(())
        })
    }

    fn set_many(&self, entries: Vec<(Bytes, Bytes)>, ttl: Option<Duration>) -> KvStep<()> {
        if entries.is_empty() {
            return KvStep::Ready(Ok(()));
        }
        let backend = self.backend.clone();
        let prefix = Arc::clone(&self.prefix);
        self.run(async move {
            let Some(ttl) = ttl else {
                let mut cmd = redis::cmd("MSET");
                for (key, val) in &entries {
                    let pk = prefix_key(&prefix, key);
                    cmd.arg(pk.as_ref()).arg(val.as_ref());
                }
                let _: () = exec_cmd(&backend, cmd).await?;
                return Ok(());
            };

            let ms = ttl_to_px_ms(ttl);
            match &backend {
                RedisBackend::Standalone(_) | RedisBackend::Sentinel(_) => {
                    let mut pipe = redis::pipe();
                    for (key, val) in &entries {
                        let pk = prefix_key(&prefix, key);
                        pipe.cmd("SET")
                            .arg(pk.as_ref())
                            .arg(val.as_ref())
                            .arg("PX")
                            .arg(ms)
                            .ignore();
                    }
                    let _: () = exec_pipeline(&backend, pipe).await?;
                    Ok(())
                }
                RedisBackend::Cluster(cluster) => {
                    let prefixed: Vec<(Bytes, Bytes)> = entries
                        .into_iter()
                        .map(|(k, v)| (prefix_key(&prefix, &k), v))
                        .collect();
                    let groups = group_by_slot(prefixed);
                    let futs = groups.into_values().map(|batch| {
                        let mut conn = cluster.clone();
                        async move {
                            let mut pipe = redis::pipe();
                            for (pk, val) in &batch {
                                pipe.cmd("SET")
                                    .arg(pk.as_ref())
                                    .arg(val.as_ref())
                                    .arg("PX")
                                    .arg(ms)
                                    .ignore();
                            }
                            let _: () =
                                pipe.query_async(&mut conn).await.map_err(map_redis_error)?;
                            Ok::<(), KvError>(())
                        }
                    });
                    try_join_all(futs).await?;
                    Ok(())
                }
            }
        })
    }

    fn delete(&self, key: Bytes) -> KvStep<()> {
        let backend = self.backend.clone();
        let pk = prefix_key(&self.prefix, &key);
        self.run(async move {
            let mut cmd = redis::cmd("UNLINK");
            cmd.arg(pk.as_ref());
            let _: i64 = exec_cmd(&backend, cmd).await?;
            Ok(())
        })
    }

    fn delete_many(&self, keys: Vec<Bytes>) -> KvStep<()> {
        if keys.is_empty() {
            return KvStep::Ready(Ok(()));
        }
        let backend = self.backend.clone();
        let prefix = Arc::clone(&self.prefix);
        self.run(async move {
            let mut cmd = redis::cmd("UNLINK");
            for key in &keys {
                let pk = prefix_key(&prefix, key);
                cmd.arg(pk.as_ref());
            }
            let _: i64 = exec_cmd(&backend, cmd).await?;
            Ok(())
        })
    }

    fn set_ttl(&self, key: Bytes, ttl: Option<Duration>) -> KvStep<bool> {
        let backend = self.backend.clone();
        let pk = prefix_key(&self.prefix, &key);
        self.run(async move {
            match ttl {
                Some(ttl) => {
                    let mut cmd = redis::cmd("PEXPIRE");
                    cmd.arg(pk.as_ref()).arg(ttl_to_px_ms(ttl));
                    let updated: i64 = exec_cmd(&backend, cmd).await?;
                    Ok(updated == 1)
                }
                None => {
                    // PERSIST alone returns 0 both for missing keys and persistent keys.
                    // A single-key MULTI/EXEC checks existence atomically in 1 RTT (Cluster-safe).
                    let mut pipe = redis::pipe();
                    pipe.atomic()
                        .cmd("EXISTS")
                        .arg(pk.as_ref())
                        .cmd("PERSIST")
                        .arg(pk.as_ref());
                    let (exists, _persisted): (i64, i64) = exec_pipeline(&backend, pipe).await?;
                    Ok(exists > 0)
                }
            }
        })
    }

    fn clear(&self) -> KvStep<()> {
        let backend = self.backend.clone();
        let prefix = Arc::clone(&self.prefix);
        self.run(async move {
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
                    let mut conn = s.get().await;
                    let res = if prefix.is_empty() {
                        redis::cmd("FLUSHDB")
                            .arg("ASYNC")
                            .query_async::<()>(&mut conn)
                            .await
                    } else {
                        clear_standalone_with_prefix(&mut conn, &prefix).await
                    };
                    if let Err(err) = res {
                        s.maybe_refresh(&err).await;
                        return Err(map_redis_error(err));
                    }
                    Ok(())
                }
                RedisBackend::Cluster(cluster) => {
                    let mut conn = cluster.clone();
                    clear_cluster(&mut conn, &prefix)
                        .await
                        .map_err(map_redis_error)?;
                    Ok(())
                }
            }
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn escape_glob_prefix_escapes_scan_match_metacharacters() {
        struct Case {
            prefix: &'static [u8],
            want: &'static [u8],
        }
        let cases = [
            Case {
                prefix: b"sess:",
                want: b"sess:*",
            },
            Case {
                prefix: b"a*b?c[d]e\\f:",
                want: br"a\*b\?c\[d\]e\\f:*",
            },
            Case {
                prefix: b"",
                want: b"*",
            },
        ];
        for case in cases {
            assert_eq!(escape_glob_prefix(case.prefix), case.want);
        }
    }

    #[test]
    fn group_by_slot_keeps_hash_tagged_keys_in_one_slot() {
        let entries = vec![
            (Bytes::from_static(b"{tenant}:a"), Bytes::from_static(b"1")),
            (Bytes::from_static(b"{tenant}:b"), Bytes::from_static(b"2")),
            (Bytes::from_static(b"{other}:c"), Bytes::from_static(b"3")),
        ];
        let groups = group_by_slot(entries);
        let tenant_slot = Slot::for_key(b"{tenant}:a");
        assert_eq!(groups[&tenant_slot].len(), 2);
        let total: usize = groups.values().map(Vec::len).sum();
        assert_eq!(total, 3);
    }
}
