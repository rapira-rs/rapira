//! Redis and Valkey KV storage driver backed by `redis` (`redis-rs`).

mod config;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::future::{select_ok, try_join_all};
use rapira_kv_driver::{
    KV_KEY_INLINE_CAP, KvBytes, KvDriver, KvDriverFactory, KvEntry, KvError, KvKey, KvStep,
    PreparedStorage, StorageLimits,
};
use redis::aio::{ConnectionLike, ConnectionManager, ConnectionManagerConfig};
use redis::cluster::{ClusterClient, ClusterClientBuilder};
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{
    MultipleNodeRoutingInfo, ResponsePolicy, RoutingInfo, SingleNodeRoutingInfo, Slot,
};
use redis::io::tcp::TcpSettings;
use redis::sentinel::{SentinelClient, SentinelNodeConnectionInfo, SentinelServerType};
use redis::{
    AsyncConnectionConfig, Client, Cmd, ConnectionAddr, ConnectionInfo, ErrorKind, ProtocolVersion,
    RedisConnectionInfo, RedisError, RedisResult, ServerErrorKind, Value,
};
use tokio::runtime::Handle;
use tokio::sync::{Mutex, RwLock, watch};

pub use config::{Section, Settings, Topology};

const SCAN_COUNT: usize = 500;
const CLUSTER_SLOTS: usize = 16_384;
const SENTINEL_REFRESH_COOLDOWN: Duration = Duration::from_millis(500);
const CLUSTER_REFRESH_COOLDOWN: Duration = Duration::from_secs(1);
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

struct SentinelState {
    manager: ConnectionManager,
    primary_addr: ConnectionAddr,
    generation: u64,
}

struct SentinelLease {
    manager: ConnectionManager,
    generation: u64,
}

struct SentinelRefreshTask {
    active: bool,
    running_force_gen: Option<u64>,
    pending_force_gen: Option<u64>,
    last_lookup: Option<Instant>,
    last_reconnect: Option<Instant>,
}

struct SentinelRefreshOutcome {
    did_lookup: bool,
    did_reconnect: bool,
    addr_changed: bool,
}

struct ClusterState {
    conn: Option<ClusterConnection>,
    generation: u64,
}

struct ClusterLease {
    conn: ClusterConnection,
    generation: u64,
}

struct ClusterRefreshGuard {
    active: bool,
    last_attempt: Option<Instant>,
}

enum ClusterRefreshStart {
    InFlight(watch::Receiver<u64>),
    Skipped,
}

struct ClusterSeedConfig {
    nodes: Vec<ConnectionInfo>,
    database_id: i64,
    username: Option<String>,
    password: Option<String>,
    resp3: bool,
    connect_timeout: Duration,
}

struct ClusterConn {
    state: RwLock<ClusterState>,
    generation: AtomicU64,
    refresh: std::sync::Mutex<ClusterRefreshGuard>,
    recovery_tx: watch::Sender<u64>,
    seeds: ClusterSeedConfig,
    io: Handle,
}

struct ClusterRefreshActive<'a>(&'a ClusterConn);

impl Drop for ClusterRefreshActive<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self.0.refresh.lock().unwrap_or_else(|e| e.into_inner());
            guard.active = false;
            guard.last_attempt = Some(Instant::now());
        }
        self.0
            .recovery_tx
            .send_modify(|seq| *seq = seq.wrapping_add(1));
    }
}

struct SentinelTaskGuard<'a> {
    conn: &'a SentinelConn,
    armed: bool,
}

impl Drop for SentinelTaskGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut task = self.conn.task.lock().unwrap_or_else(|e| e.into_inner());
        task.active = false;
        task.running_force_gen = None;
    }
}

struct SentinelConn {
    state: RwLock<SentinelState>,
    generation: AtomicU64,
    refresh_client: Mutex<SentinelClient>,
    task: std::sync::Mutex<SentinelRefreshTask>,
    config: ConnectionManagerConfig,
    connect_timeout: Duration,
    io: Handle,
}

fn is_sentinel_failover_error(err: &RedisError) -> bool {
    err.is_unrecoverable_error()
        || err.is_timeout()
        || matches!(
            err.kind(),
            ErrorKind::Server(ServerErrorKind::ReadOnly | ServerErrorKind::MasterDown)
        )
}

fn is_cluster_recovery_error(err: &RedisError) -> bool {
    err.kind() == ErrorKind::ClusterConnectionNotFound || err.is_unrecoverable_error()
}

fn should_skip_refresh(
    current_gen: u64,
    failed_gen: u64,
    last_attempt: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    current_gen != failed_gen
        || last_attempt.is_some_and(|at| now.saturating_duration_since(at) < cooldown)
}

fn resolve_cluster_database_id(nodes: &[ConnectionInfo]) -> Result<i64> {
    let first = nodes
        .first()
        .ok_or_else(|| anyhow!("cluster node list must not be empty"))?;
    let db = first.redis_settings().db();
    for node in &nodes[1..] {
        let node_db = node.redis_settings().db();
        if node_db != 0 && node_db != db {
            return Err(anyhow!("Cannot use different database among initial nodes"));
        }
    }
    Ok(db)
}

impl ClusterSeedConfig {
    fn build_client(&self, nodes: Vec<ConnectionInfo>) -> Result<ClusterClient> {
        // Omit response_timeout so RedisDriver::run() enforces the effective deadline without
        // early cutoffs or silent redis-rs retries on longer withTimeout() values. Keepalive
        // and Linux TCP_USER_TIMEOUT detect dead peers during topology recovery.
        let mut builder = ClusterClientBuilder::new(nodes)
            .connection_timeout(self.connect_timeout)
            .tcp_settings(redis_tcp_settings(self.connect_timeout))
            .database_id(self.database_id);
        if let Some(u) = &self.username {
            builder = builder.username(u);
        }
        if let Some(p) = &self.password {
            builder = builder.password(p);
        }
        if self.resp3 {
            builder = builder.use_protocol(ProtocolVersion::RESP3);
        }
        builder.build().context("building Redis Cluster client")
    }

    async fn probe_seed(&self, idx: usize, node: ConnectionInfo) -> Result<usize> {
        let mut redis = node.redis_settings().clone().set_db(self.database_id);
        if let Some(u) = &self.username {
            redis = redis.set_username(u);
        }
        if let Some(p) = &self.password {
            redis = redis.set_password(p);
        }
        if self.resp3 {
            redis = redis.set_protocol(ProtocolVersion::RESP3);
        }
        let info = node
            .set_redis_settings(redis)
            .set_tcp_settings(redis_tcp_settings(self.connect_timeout));
        let client = Client::open(info).context("building Redis Cluster seed probe client")?;
        let cfg = AsyncConnectionConfig::new()
            .set_connection_timeout(Some(self.connect_timeout))
            .set_response_timeout(Some(self.connect_timeout));
        let mut conn = client
            .get_multiplexed_async_connection_with_config(&cfg)
            .await
            .context("connecting to Redis Cluster seed node")?;
        let _: Value = redis::cmd("CLUSTER")
            .arg("SLOTS")
            .query_async(&mut conn)
            .await
            .context("probing Redis Cluster seed with CLUSTER SLOTS")?;
        Ok(idx)
    }

    async fn connect(&self) -> Result<ClusterConnection> {
        if self.nodes.len() == 1 {
            return self
                .build_client(self.nodes.clone())?
                .get_async_connection()
                .await
                .context("opening Redis Cluster connection");
        }
        let mut pending: Vec<_> = self
            .nodes
            .iter()
            .cloned()
            .enumerate()
            .map(|(idx, node)| Box::pin(self.probe_seed(idx, node)))
            .collect();
        let mut last_err = None;
        while !pending.is_empty() {
            match select_ok(pending).await {
                Ok((idx, remaining)) => {
                    pending = remaining;
                    let client = match self.build_client(vec![self.nodes[idx].clone()]) {
                        Ok(c) => c,
                        Err(e) => {
                            last_err = Some(e);
                            continue;
                        }
                    };
                    match client.get_async_connection().await {
                        Ok(conn) => return Ok(conn),
                        Err(e) => {
                            last_err = Some(
                                anyhow::Error::from(e).context("opening Redis Cluster connection"),
                            );
                        }
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("all Redis Cluster seed nodes failed")))
    }
}

impl ClusterConn {
    async fn get(self: &Arc<Self>) -> Result<ClusterLease, KvError> {
        {
            let state = self.state.read().await;
            if let Some(conn) = &state.conn {
                return Ok(ClusterLease {
                    conn: conn.clone(),
                    generation: state.generation,
                });
            }
            let generation = state.generation;
            drop(state);
            match self.trigger_refresh(generation) {
                ClusterRefreshStart::InFlight(mut rx) => {
                    let _ = rx.changed().await;
                }
                ClusterRefreshStart::Skipped => {}
            }
        }
        let state = self.state.read().await;
        if let Some(conn) = &state.conn {
            return Ok(ClusterLease {
                conn: conn.clone(),
                generation: state.generation,
            });
        }
        Err(KvError::Backend(
            "Redis cluster connection recovery in progress".to_owned(),
        ))
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn maybe_refresh(self: &Arc<Self>, failed_gen: u64, err: &RedisError) {
        if is_cluster_recovery_error(err) {
            let _ = self.trigger_refresh(failed_gen);
        }
    }

    /// Checks generation and cooldown before spawning at most one background cluster rebuild.
    fn trigger_refresh(self: &Arc<Self>, failed_gen: u64) -> ClusterRefreshStart {
        let rx = {
            let mut guard = self.refresh.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active {
                return ClusterRefreshStart::InFlight(self.recovery_tx.subscribe());
            }
            let current_gen = self.generation.load(Ordering::Acquire);
            if should_skip_refresh(
                current_gen,
                failed_gen,
                guard.last_attempt,
                Instant::now(),
                CLUSTER_REFRESH_COOLDOWN,
            ) {
                return ClusterRefreshStart::Skipped;
            }
            guard.active = true;
            self.recovery_tx.subscribe()
        };
        let this = Arc::clone(self);
        self.io.spawn(async move {
            let _guard = ClusterRefreshActive(&this);
            this.refresh_connection(failed_gen).await;
        });
        ClusterRefreshStart::InFlight(rx)
    }

    async fn clear_if_wedged(&self, failed_gen: u64) {
        let existing = {
            let state = self.state.read().await;
            if state.generation != failed_gen {
                return;
            }
            state.conn.clone()
        };
        let Some(mut conn) = existing else {
            return;
        };
        let probe_timeout = self.seeds.connect_timeout.min(Duration::from_millis(500));
        let alive = tokio::time::timeout(
            probe_timeout,
            conn.route_command(
                redis::cmd("PING"),
                RoutingInfo::MultiNode((
                    MultipleNodeRoutingInfo::AllMasters,
                    Some(ResponsePolicy::OneSucceeded),
                )),
            ),
        )
        .await;
        if matches!(alive, Ok(Ok(_))) {
            return;
        }
        let mut state = self.state.write().await;
        if state.generation == failed_gen {
            state.conn = None;
        }
    }

    async fn refresh_connection(&self, failed_gen: u64) {
        let existing = {
            let state = self.state.read().await;
            if state.generation != failed_gen {
                return;
            }
            state.conn.clone()
        };
        let timeout = self.seeds.connect_timeout;
        if let Some(mut conn) = existing {
            let healthy = tokio::time::timeout(
                timeout,
                conn.route_command(
                    redis::cmd("PING"),
                    RoutingInfo::MultiNode((
                        MultipleNodeRoutingInfo::AllMasters,
                        Some(ResponsePolicy::AllSucceeded),
                    )),
                ),
            )
            .await;
            if matches!(healthy, Ok(Ok(_))) {
                return;
            }
        }
        match tokio::time::timeout(timeout, self.seeds.connect()).await {
            Ok(Ok(fresh)) => {
                let mut state = self.state.write().await;
                state.conn = Some(fresh);
                state.generation = state.generation.wrapping_add(1);
                self.generation.store(state.generation, Ordering::Release);
            }
            Ok(Err(e)) => {
                tracing::warn!(target: "kv", "redis cluster connection refresh failed: {e:#}");
                self.clear_if_wedged(failed_gen).await;
            }
            Err(_) => {
                tracing::warn!(
                    target: "kv",
                    "redis cluster connection refresh timed out after {}",
                    format_timeout_duration(timeout)
                );
                self.clear_if_wedged(failed_gen).await;
            }
        }
    }
}

impl SentinelConn {
    async fn get(&self) -> SentinelLease {
        let state = self.state.read().await;
        SentinelLease {
            manager: state.manager.clone(),
            generation: state.generation,
        }
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn maybe_refresh(self: &Arc<Self>, failed_gen: u64, err: &RedisError) {
        if is_sentinel_failover_error(err) {
            self.trigger_refresh(failed_gen, true);
        }
    }

    /// Spawns at most one background primary lookup outside the caller's command timeout.
    fn trigger_refresh(self: &Arc<Self>, failed_gen: u64, force_reconnect: bool) {
        {
            let mut task = self.task.lock().unwrap_or_else(|e| e.into_inner());
            let current_gen = self.generation.load(Ordering::Acquire);
            if current_gen != failed_gen {
                return;
            }
            if task.active {
                if force_reconnect && task.running_force_gen != Some(failed_gen) {
                    task.pending_force_gen = Some(failed_gen);
                }
                return;
            }
            let last_attempt = if force_reconnect {
                task.last_reconnect
            } else {
                task.last_lookup
            };
            if should_skip_refresh(
                current_gen,
                failed_gen,
                last_attempt,
                Instant::now(),
                SENTINEL_REFRESH_COOLDOWN,
            ) {
                return;
            }
            task.active = true;
            task.running_force_gen = force_reconnect.then_some(failed_gen);
        }
        let this = Arc::clone(self);
        self.io.spawn(async move {
            let mut guard = SentinelTaskGuard {
                conn: &this,
                armed: true,
            };
            let mut target_gen = failed_gen;
            let mut force = force_reconnect;
            loop {
                let outcome = this.refresh_primary(target_gen, force).await;
                let finished_at = Instant::now();
                let mut task = this.task.lock().unwrap_or_else(|e| e.into_inner());
                if outcome.did_lookup {
                    task.last_lookup = Some(finished_at);
                }
                if outcome.addr_changed {
                    task.last_reconnect = None;
                } else if outcome.did_reconnect {
                    task.last_reconnect = Some(finished_at);
                }
                let current_gen = this.generation.load(Ordering::Acquire);
                if let Some(pending_gen) = task.pending_force_gen.take()
                    && !should_skip_refresh(
                        current_gen,
                        pending_gen,
                        task.last_reconnect,
                        finished_at,
                        SENTINEL_REFRESH_COOLDOWN,
                    )
                {
                    target_gen = pending_gen;
                    force = true;
                    task.running_force_gen = Some(pending_gen);
                    continue;
                }
                task.active = false;
                task.running_force_gen = None;
                guard.armed = false;
                break;
            }
        });
    }

    async fn refresh_primary(
        &self,
        failed_gen: u64,
        force_reconnect: bool,
    ) -> SentinelRefreshOutcome {
        let mut outcome = SentinelRefreshOutcome {
            did_lookup: false,
            did_reconnect: false,
            addr_changed: false,
        };
        let mut client_guard = self.refresh_client.lock().await;
        let (current_gen, current_addr, current_manager) = {
            let state = self.state.read().await;
            (
                state.generation,
                state.primary_addr.clone(),
                state.manager.clone(),
            )
        };
        if current_gen != failed_gen {
            return outcome;
        }
        outcome.did_lookup = true;
        let timeout = self.connect_timeout;
        let client = match tokio::time::timeout(timeout, client_guard.async_get_client()).await {
            Ok(Ok(client)) => client,
            Ok(Err(e)) => {
                tracing::warn!(
                    target: "kv",
                    "redis sentinel primary refresh failed: resolving Redis primary from Sentinel: {e:#}"
                );
                return outcome;
            }
            Err(_) => {
                tracing::warn!(
                    target: "kv",
                    "redis sentinel primary refresh timed out after {}",
                    format_timeout_duration(timeout)
                );
                return outcome;
            }
        };
        let addr = client.get_connection_info().addr().clone();
        if !force_reconnect && addr == current_addr {
            let mut probe = current_manager;
            let alive =
                tokio::time::timeout(timeout, redis::cmd("PING").query_async::<()>(&mut probe))
                    .await;
            if matches!(alive, Ok(Ok(()))) {
                return outcome;
            }
        }
        outcome.did_reconnect = true;
        match tokio::time::timeout(
            timeout,
            ConnectionManager::new_with_config(client, self.config.clone()),
        )
        .await
        {
            Ok(Ok(fresh)) => {
                let mut state = self.state.write().await;
                outcome.addr_changed = state.primary_addr != addr;
                state.manager = fresh;
                state.primary_addr = addr;
                state.generation = state.generation.wrapping_add(1);
                self.generation.store(state.generation, Ordering::Release);
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    target: "kv",
                    "redis sentinel primary refresh failed: connecting to Redis Sentinel primary: {e:#}"
                );
            }
            Err(_) => {
                tracing::warn!(
                    target: "kv",
                    "redis sentinel primary refresh timed out after {}",
                    format_timeout_duration(timeout)
                );
            }
        }
        outcome
    }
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

fn redis_tcp_settings(connect_timeout: Duration) -> TcpSettings {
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
        } => {
            let database_id = resolve_cluster_database_id(nodes)?;
            let seeds = ClusterSeedConfig {
                nodes: nodes.clone(),
                database_id,
                username: username.clone(),
                password: password.clone(),
                resp3: *resp3,
                connect_timeout: settings.connect_timeout,
            };
            let conn = seeds.connect().await?;
            let (recovery_tx, _) = watch::channel(0u64);
            Ok(RedisBackend::Cluster(Arc::new(ClusterConn {
                state: RwLock::new(ClusterState {
                    conn: Some(conn),
                    generation: 0,
                }),
                generation: AtomicU64::new(0),
                refresh: std::sync::Mutex::new(ClusterRefreshGuard {
                    active: false,
                    last_attempt: None,
                }),
                recovery_tx,
                seeds,
                io,
            })))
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
            let mut node_info = SentinelNodeConnectionInfo::default()
                .set_redis_connection_info(redis_info)
                .set_tcp_settings(redis_tcp_settings(settings.connect_timeout));
            if let Some(mode) = *tls_mode {
                node_info = node_info.set_tls_mode(mode);
            }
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
            let primary_addr = client.get_connection_info().addr().clone();
            let cfg = manager_config(settings);
            let mgr = ConnectionManager::new_with_config(client, cfg.clone())
                .await
                .context("connecting to Redis Sentinel primary")?;
            Ok(RedisBackend::Sentinel(Arc::new(SentinelConn {
                state: RwLock::new(SentinelState {
                    manager: mgr,
                    primary_addr,
                    generation: 0,
                }),
                generation: AtomicU64::new(0),
                refresh_client: Mutex::new(sentinel),
                task: std::sync::Mutex::new(SentinelRefreshTask {
                    active: false,
                    running_force_gen: None,
                    pending_force_gen: None,
                    last_lookup: None,
                    last_reconnect: None,
                }),
                config: cfg,
                connect_timeout: settings.connect_timeout,
                io,
            })))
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

fn timeout_error(timeout: Duration) -> KvError {
    KvError::Timeout(format!(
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
        (target, generation)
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
                if let Some((target, generation)) = armed {
                    match target {
                        RefreshTarget::Sentinel {
                            conn,
                            force_reconnect,
                        } => conn.trigger_refresh(generation, force_reconnect),
                        RefreshTarget::Cluster(conn) => {
                            let _ = conn.trigger_refresh(generation);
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

/// Passes `prefix + key` to `f`, using a stack buffer up to `STACK_KEY_CAP` bytes to avoid heap allocation.
fn with_prefixed_key<R>(prefix: &[u8], key: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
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

pub(crate) fn prefix_key(prefix: &[u8], key: &KvKey) -> KvKey {
    if prefix.is_empty() {
        return key.clone();
    }
    let total = prefix.len() + key.len();
    if total <= KV_KEY_INLINE_CAP {
        let mut buf = [0u8; KV_KEY_INLINE_CAP];
        buf[..prefix.len()].copy_from_slice(prefix);
        buf[prefix.len()..total].copy_from_slice(key.as_slice());
        KvKey::copy_from_slice(&buf[..total])
    } else {
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(prefix);
        buf.extend_from_slice(key.as_slice());
        KvKey::from(buf)
    }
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

/// Groups prefixed entries by Redis Cluster hash slot (`crc16::XMODEM % 16384`).
pub(crate) fn group_by_slot(entries: Vec<KvEntry>) -> HashMap<Slot, Vec<KvEntry>> {
    let mut groups: HashMap<Slot, Vec<KvEntry>> = HashMap::new();
    for entry in entries {
        groups
            .entry(Slot::for_key(&entry.key))
            .or_default()
            .push(entry);
    }
    groups
}

/// Groups prefixed keys by Redis Cluster hash slot so every batch targets one primary.
pub(crate) fn group_keys_by_slot<K: AsRef<[u8]>>(keys: Vec<K>) -> HashMap<Slot, Vec<K>> {
    let mut groups: HashMap<Slot, Vec<K>> = HashMap::new();
    for key in keys {
        groups
            .entry(Slot::for_key(key.as_ref()))
            .or_default()
            .push(key);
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
            let mut lease = s.get().await;
            match cmd.query_async(&mut lease.manager).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    s.maybe_refresh(lease.generation, &err);
                    Err(map_redis_error(err))
                }
            }
        }
        RedisBackend::Cluster(cluster) => {
            let mut lease = cluster.get().await?;
            match cmd.query_async(&mut lease.conn).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    cluster.maybe_refresh(lease.generation, &err);
                    Err(map_redis_error(err))
                }
            }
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
            let mut lease = s.get().await;
            match pipe.query_async(&mut lease.manager).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    s.maybe_refresh(lease.generation, &err);
                    Err(map_redis_error(err))
                }
            }
        }
        RedisBackend::Cluster(cluster) => {
            let mut lease = cluster.get().await?;
            match pipe.query_async(&mut lease.conn).await {
                Ok(val) => Ok(val),
                Err(err) => {
                    cluster.maybe_refresh(lease.generation, &err);
                    Err(map_redis_error(err))
                }
            }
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

struct NodeEndpoint<'a> {
    host: &'a str,
    port: u16,
}

fn unexpected_reply(msg: &'static str) -> RedisError {
    (ErrorKind::UnexpectedReturnType, msg).into()
}

fn split_node_addr(addr: &str) -> RedisResult<NodeEndpoint<'_>> {
    let (host, port_str) = addr
        .rsplit_once(':')
        .ok_or_else(|| unexpected_reply("malformed cluster node address"))?;
    if host.is_empty() {
        return Err(unexpected_reply("malformed cluster node address"));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| unexpected_reply("malformed cluster node port"))?;
    Ok(NodeEndpoint { host, port })
}

fn parse_slot_index(val: &Value, msg: &'static str) -> RedisResult<usize> {
    let Value::Int(raw) = val else {
        return Err(unexpected_reply(msg));
    };
    let idx = usize::try_from(*raw).map_err(|_| unexpected_reply(msg))?;
    if idx >= CLUSTER_SLOTS {
        return Err(unexpected_reply("CLUSTER SLOTS range out of bounds"));
    }
    Ok(idx)
}

fn parse_primary_addr(node: Value, answering_host: &str) -> RedisResult<String> {
    let Value::Array(mut parts) = node else {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary entry"));
    };
    if parts.len() < 2 {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary entry"));
    }
    let host_raw = match parts.remove(0) {
        Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Value::SimpleString(s) => s,
        Value::Nil => String::new(),
        _ => return Err(unexpected_reply("malformed CLUSTER SLOTS primary host")),
    };
    if host_raw == "?" {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster slot range has unknown primary",
        )
            .into());
    }
    let host = if host_raw.is_empty() || host_raw == "0.0.0.0" || host_raw == "::" {
        answering_host
    } else {
        host_raw.trim_start_matches('[').trim_end_matches(']')
    };
    if host.is_empty() {
        return Err(unexpected_reply("empty CLUSTER SLOTS primary host"));
    }
    let Value::Int(port_raw) = parts.remove(0) else {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary port"));
    };
    let port = u16::try_from(port_raw)
        .ok()
        .filter(|&p| p != 0)
        .ok_or_else(|| unexpected_reply("invalid CLUSTER SLOTS primary port"))?;
    Ok(format!("{host}:{port}"))
}

/// Parses `CLUSTER SLOTS` into the set of primary `host:port` keys matching `redis-rs`'s `AllMasters`
/// map keys, verifying full coverage of all 16384 slots so `clear()` never silently skips a shard.
fn parse_cluster_slot_primaries(
    slots_val: Value,
    answering_host: &str,
) -> RedisResult<HashSet<String>> {
    let Value::Array(ranges) = slots_val else {
        return Err(unexpected_reply("unexpected CLUSTER SLOTS response shape"));
    };
    let mut covered = [false; CLUSTER_SLOTS];
    let mut primaries = HashSet::new();
    for range in ranges {
        let Value::Array(mut items) = range else {
            return Err(unexpected_reply("malformed CLUSTER SLOTS range entry"));
        };
        if items.len() < 3 {
            return Err(unexpected_reply("malformed CLUSTER SLOTS range entry"));
        }
        let start = parse_slot_index(&items[0], "invalid CLUSTER SLOTS range start")?;
        let end = parse_slot_index(&items[1], "invalid CLUSTER SLOTS range end")?;
        if start > end {
            return Err(unexpected_reply("CLUSTER SLOTS range out of bounds"));
        }
        primaries.insert(parse_primary_addr(items.swap_remove(2), answering_host)?);
        covered[start..=end].fill(true);
    }
    if !covered.iter().all(|&c| c) {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster slot coverage is incomplete",
        )
            .into());
    }
    Ok(primaries)
}

async fn cluster_expected_primaries(conn: &mut ClusterConnection) -> RedisResult<HashSet<String>> {
    let reply = conn
        .route_command(
            redis::cmd("CLUSTER").arg("SLOTS").clone(),
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
        )
        .await?;
    let Value::Map(entries) = reply else {
        return Err(unexpected_reply("unexpected CLUSTER SLOTS response shape"));
    };
    let Some((addr_val, slots_val)) = entries.into_iter().next() else {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "no reachable cluster primaries for CLUSTER SLOTS",
        )
            .into());
    };
    let addr_str: String = redis::from_redis_value(addr_val)?;
    let answering = split_node_addr(&addr_str)?;
    let slots_val = slots_val.extract_error()?;
    parse_cluster_slot_primaries(slots_val, answering.host)
}

/// Sends one single-slot `UNLINK` per hash slot concurrently so an unreachable primary always errors.
async fn unlink_cluster_keys<K: AsRef<[u8]>>(
    cluster: &ClusterConnection,
    keys: Vec<K>,
) -> RedisResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let groups = group_keys_by_slot(keys);
    let futs = groups.into_values().map(|batch| {
        let mut conn = cluster.clone();
        async move {
            let mut del = redis::cmd("UNLINK");
            for key in &batch {
                del.arg(key.as_ref());
            }
            let _: i64 = del.query_async(&mut conn).await?;
            Ok::<(), RedisError>(())
        }
    });
    try_join_all(futs).await?;
    Ok(())
}

struct ScannedNode {
    addr: String,
    reply: Value,
}

async fn clear_cluster(conn: &mut ClusterConnection, prefix: &[u8]) -> RedisResult<()> {
    let expected = cluster_expected_primaries(conn).await?;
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

    let mut seen = HashSet::with_capacity(nodes.len());
    let mut scanned = Vec::with_capacity(nodes.len());
    for (addr_val, resp_val) in nodes {
        let reply = resp_val.extract_error()?;
        let addr: String = redis::from_redis_value(addr_val)?;
        seen.insert(addr.clone());
        scanned.push(ScannedNode { addr, reply });
    }
    if !expected.iter().all(|addr| seen.contains(addr)) {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster primary is unreachable during clear",
        )
            .into());
    }

    for node in scanned {
        let (mut cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(node.reply)?;
        unlink_cluster_keys(conn, keys).await?;

        if cursor == b"0" {
            continue;
        }
        let endpoint = split_node_addr(&node.addr)?;

        while cursor != b"0" {
            let next = conn
                .route_command(
                    build_scan_cmd(&cursor, pattern.as_deref()),
                    RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                        host: endpoint.host.to_owned(),
                        port: endpoint.port,
                    }),
                )
                .await?
                .extract_error()?;
            let (next_cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(next)?;
            unlink_cluster_keys(conn, keys).await?;
            cursor = next_cursor;
        }
    }

    Ok(())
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
            let val: Option<Vec<u8>> = exec_cmd(&backend, cmd).await?;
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
            let values: Vec<Option<Vec<u8>>> = exec_cmd(&backend, cmd).await?;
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
            let count: i64 = exec_cmd(&backend, cmd).await?;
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
            let _: () = exec_cmd(&backend, cmd).await?;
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
            RedisBackend::Standalone(_) | RedisBackend::Sentinel(_) => match ttl {
                None => {
                    let mut cmd = redis::cmd("MSET");
                    for entry in &entries {
                        with_prefixed_key(&self.prefix, entry.key.as_slice(), |pk| {
                            cmd.arg(pk);
                        });
                        cmd.arg(entry.value.as_slice());
                    }
                    self.run(timeout, async move {
                        let _: () = exec_cmd(&backend, cmd).await?;
                        Ok(())
                    })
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
                    self.run(timeout, async move {
                        let _: () = exec_pipeline(&backend, pipe).await?;
                        Ok(())
                    })
                }
            },
            RedisBackend::Cluster(cluster) => {
                let cluster = Arc::clone(cluster);
                let prefix = Arc::clone(&self.prefix);
                self.run(timeout, async move {
                    let lease = cluster.get().await?;
                    let prefixed: Vec<KvEntry> = entries
                        .into_iter()
                        .map(|entry| KvEntry {
                            key: prefix_key(&prefix, &entry.key),
                            value: entry.value,
                        })
                        .collect();
                    let groups = group_by_slot(prefixed);
                    let px_ms = ttl.map(ttl_to_px_ms);
                    let futs = groups.into_values().map(|batch| {
                        let mut conn = lease.conn.clone();
                        async move {
                            match px_ms {
                                None => {
                                    let mut cmd = redis::cmd("MSET");
                                    for entry in &batch {
                                        cmd.arg(entry.key.as_slice()).arg(entry.value.as_slice());
                                    }
                                    let _: () = cmd.query_async(&mut conn).await?;
                                }
                                Some(ms) => {
                                    let mut pipe = redis::pipe();
                                    for entry in &batch {
                                        pipe.cmd("SET")
                                            .arg(entry.key.as_slice())
                                            .arg(entry.value.as_slice())
                                            .arg("PX")
                                            .arg(ms)
                                            .ignore();
                                    }
                                    let _: () = pipe.query_async(&mut conn).await?;
                                }
                            }
                            Ok::<(), RedisError>(())
                        }
                    });
                    if let Err(err) = try_join_all(futs).await {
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
            let _: i64 = exec_cmd(&backend, cmd).await?;
            Ok(())
        })
    }

    fn delete_many(&self, timeout: Option<Duration>, keys: Vec<KvKey>) -> KvStep<()> {
        if keys.is_empty() {
            return KvStep::Ready(Ok(()));
        }
        let backend = self.backend.clone();
        match &backend {
            RedisBackend::Standalone(_) | RedisBackend::Sentinel(_) => {
                let mut cmd = redis::cmd("UNLINK");
                for key in &keys {
                    with_prefixed_key(&self.prefix, key.as_slice(), |pk| {
                        cmd.arg(pk);
                    });
                }
                self.run(timeout, async move {
                    let _: i64 = exec_cmd(&backend, cmd).await?;
                    Ok(())
                })
            }
            RedisBackend::Cluster(cluster) => {
                let cluster = Arc::clone(cluster);
                let prefix = Arc::clone(&self.prefix);
                self.run(timeout, async move {
                    let lease = cluster.get().await?;
                    let prefixed: Vec<KvKey> =
                        keys.iter().map(|k| prefix_key(&prefix, k)).collect();
                    if let Err(err) = unlink_cluster_keys(&lease.conn, prefixed).await {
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
                    let updated: i64 = exec_cmd(&backend, cmd).await?;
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
                    let (exists, _persisted): (i64, i64) = exec_pipeline(&backend, pipe).await?;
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
                    let mut lease = s.get().await;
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
                    if let Err(err) = clear_cluster(&mut lease.conn, &prefix).await {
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
        let groups = group_by_slot(entries);
        let tenant_slot = Slot::for_key(b"{tenant}:a");
        assert_eq!(groups[&tenant_slot].len(), 2);
        let total: usize = groups.values().map(Vec::len).sum();
        assert_eq!(total, 3);

        let key_groups = group_keys_by_slot(vec![
            KvKey::copy_from_slice(b"{tenant}:a"),
            KvKey::copy_from_slice(b"{tenant}:b"),
            KvKey::copy_from_slice(b"{other}:c"),
        ]);
        assert_eq!(key_groups[&tenant_slot].len(), 2);
    }

    #[test]
    fn split_node_addr_handles_ipv4_ipv6_and_rejects_malformed() {
        let v4 = split_node_addr("127.0.0.1:6379").unwrap();
        assert_eq!(v4.host, "127.0.0.1");
        assert_eq!(v4.port, 6379);

        let v6 = split_node_addr("dead::beef:30001").unwrap();
        assert_eq!(v6.host, "dead::beef");
        assert_eq!(v6.port, 30001);

        assert!(split_node_addr("no-port").is_err());
        assert!(split_node_addr(":6379").is_err());
        assert!(split_node_addr("127.0.0.1:bad").is_err());
    }

    #[test]
    fn parse_cluster_slot_primaries_validates_full_coverage_and_hosts() {
        fn slot_range(start: i64, end: i64, host: Value, port: i64) -> Value {
            Value::Array(vec![
                Value::Int(start),
                Value::Int(end),
                Value::Array(vec![host, Value::Int(port)]),
            ])
        }

        let complete = Value::Array(vec![
            slot_range(0, 5460, Value::BulkString(b"10.0.0.1".to_vec()), 7001),
            slot_range(5461, 10922, Value::BulkString(b"0.0.0.0".to_vec()), 7002),
            slot_range(10923, 16383, Value::BulkString(b"[::1]".to_vec()), 7003),
        ]);
        let primaries = parse_cluster_slot_primaries(complete, "10.0.0.9").unwrap();
        assert_eq!(
            primaries,
            HashSet::from([
                "10.0.0.1:7001".to_owned(),
                "10.0.0.9:7002".to_owned(),
                "::1:7003".to_owned(),
            ])
        );

        let incomplete = Value::Array(vec![slot_range(
            0,
            10000,
            Value::BulkString(b"10.0.0.1".to_vec()),
            7001,
        )]);
        assert!(parse_cluster_slot_primaries(incomplete, "10.0.0.9").is_err());

        let unknown_primary = Value::Array(vec![slot_range(
            0,
            16383,
            Value::BulkString(b"?".to_vec()),
            7001,
        )]);
        assert!(parse_cluster_slot_primaries(unknown_primary, "10.0.0.9").is_err());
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
    fn resolve_cluster_database_id_validates_seed_databases() {
        use redis::IntoConnectionInfo;
        struct Case {
            urls: &'static [&'static str],
            want: Option<i64>,
        }
        let cases = [
            Case {
                urls: &["redis://a:7001/0", "redis://b:7002/0"],
                want: Some(0),
            },
            Case {
                urls: &["redis://a:7001/4", "redis://b:7002"],
                want: Some(4),
            },
            Case {
                urls: &["redis://a:7001/4", "redis://b:7002/4"],
                want: Some(4),
            },
            Case {
                urls: &["redis://a:7001", "redis://b:7002/4"],
                want: None,
            },
            Case {
                urls: &["redis://a:7001/4", "redis://b:7002/5"],
                want: None,
            },
        ];
        for case in cases {
            let nodes: Vec<ConnectionInfo> = case
                .urls
                .iter()
                .map(|u| (*u).into_connection_info().unwrap())
                .collect();
            let got = resolve_cluster_database_id(&nodes).ok();
            assert_eq!(got, case.want, "{:?}", case.urls);
        }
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
            Err(KvError::Timeout(
                "Redis operation timed out after 50ms".to_owned()
            ))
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
            Err(KvError::Timeout(
                "Redis operation timed out after 50ms".to_owned()
            ))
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
            Err(KvError::Timeout(
                "Redis operation timed out after 500us".to_owned()
            ))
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
