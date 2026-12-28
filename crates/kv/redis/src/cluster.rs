//! Redis Cluster connection management and background topology recovery.

use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::future::select_ok;
use rapira_kv_driver::KvError;
use redis::cluster::ClusterClientBuilder;
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{MultipleNodeRoutingInfo, ResponsePolicy, RoutingInfo};
use redis::{ConnectionAddr, ConnectionInfo, ErrorKind, ProtocolVersion, RedisError};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::{format_timeout_duration, redis_tcp_settings, should_skip_refresh};

pub(crate) const CLUSTER_REFRESH_COOLDOWN: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct PrimaryEndpoint {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl PrimaryEndpoint {
    fn from_addr(addr: &ConnectionAddr) -> Option<Self> {
        match addr {
            ConnectionAddr::Tcp(host, port) | ConnectionAddr::TcpTls { host, port, .. } => {
                Some(Self {
                    host: host.clone(),
                    port: *port,
                })
            }
            _ => None,
        }
    }
}

pub(crate) struct ClusterSeedConfig {
    pub(crate) nodes: Vec<ConnectionInfo>,
    pub(crate) database_id: i64,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) resp3: Option<bool>,
    pub(crate) connect_timeout: Duration,
}

struct ClusterState {
    conn: Option<ClusterConnection>,
    primary_hint: Option<PrimaryEndpoint>,
    generation: u64,
}

pub(crate) struct ClusterLease {
    pub(crate) conn: ClusterConnection,
    pub(crate) generation: u64,
}

struct ClusterRefreshGuard {
    active: bool,
    last_attempt: Option<Instant>,
}

pub(crate) enum ClusterRefreshStart {
    InFlight(watch::Receiver<u64>),
    StaleGeneration,
    Cooldown,
}

pub(crate) struct ClusterConn {
    state: RwLock<ClusterState>,
    refresh: Mutex<ClusterRefreshGuard>,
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

pub(crate) fn is_cluster_recovery_error(err: &RedisError) -> bool {
    err.kind() == ErrorKind::ClusterConnectionNotFound || err.is_unrecoverable_error()
}

fn apply_cluster_auth_and_protocol(
    mut builder: ClusterClientBuilder,
    username: Option<&str>,
    password: Option<&str>,
    resp3: Option<bool>,
) -> ClusterClientBuilder {
    if let Some(u) = username {
        builder = builder.username(u);
    }
    if let Some(p) = password {
        builder = builder.password(p);
    }
    match resp3 {
        Some(true) => builder.use_protocol(ProtocolVersion::RESP3),
        Some(false) => builder.use_protocol(ProtocolVersion::RESP2),
        None => builder,
    }
}

impl ClusterSeedConfig {
    async fn connect_seed(
        &self,
        node: ConnectionInfo,
    ) -> Result<(ClusterConnection, Option<PrimaryEndpoint>)> {
        let hint = PrimaryEndpoint::from_addr(node.addr());
        // Omit response_timeout so RedisDriver::run() enforces the effective deadline without
        // early cutoffs on longer withTimeout() values. Keepalive and Linux TCP_USER_TIMEOUT
        // detect dead peers during topology recovery.
        let builder = ClusterClientBuilder::new([node])
            .connection_timeout(self.connect_timeout)
            .tcp_settings(redis_tcp_settings(self.connect_timeout))
            .database_id(self.database_id);
        let conn = apply_cluster_auth_and_protocol(
            builder,
            self.username.as_deref(),
            self.password.as_deref(),
            self.resp3,
        )
        .build()
        .context("building Redis Cluster client")?
        .get_async_connection()
        .await
        .context("opening Redis Cluster connection")?;
        Ok((conn, hint))
    }

    /// Races per-seed connections across all configured seeds.
    ///
    /// `redis` 1.8 `create_initial_connections` waits for every initial node to finish or hit
    /// `connection_timeout` before querying `CLUSTER SLOTS`, so passing all seeds to one
    /// `ClusterClientBuilder` stalls startup on a silent seed or poisoned topology seed.
    /// `ClusterConn::refresh_connection` retains all configured seeds for failover recovery.
    pub(crate) async fn connect(&self) -> Result<(ClusterConnection, Option<PrimaryEndpoint>)> {
        if self.nodes.len() == 1 {
            return self.connect_seed(self.nodes[0].clone()).await;
        }
        let pending: Vec<_> = self
            .nodes
            .iter()
            .cloned()
            .map(|node| Box::pin(self.connect_seed(node)))
            .collect();
        // Dropping losing futures aborts their background ClusterConnection setup tasks.
        select_ok(pending).await.map(|(res, _remaining)| res)
    }
}

impl ClusterConn {
    pub(crate) async fn connect(seeds: ClusterSeedConfig, io: Handle) -> Result<Arc<Self>> {
        let (conn, primary_hint) = seeds.connect().await?;
        let (recovery_tx, _) = watch::channel(0u64);
        Ok(Arc::new(Self {
            state: RwLock::new(ClusterState {
                conn: Some(conn),
                primary_hint,
                generation: 0,
            }),
            refresh: Mutex::new(ClusterRefreshGuard {
                active: false,
                last_attempt: None,
            }),
            recovery_tx,
            seeds,
            io,
        }))
    }

    pub(crate) async fn get(self: &Arc<Self>) -> Result<ClusterLease, KvError> {
        let generation = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            if let Some(conn) = &state.conn {
                return Ok(ClusterLease {
                    conn: conn.clone(),
                    generation: state.generation,
                });
            }
            state.generation
        };

        match self.trigger_refresh(generation) {
            ClusterRefreshStart::InFlight(mut rx) => {
                let _ = rx.changed().await;
            }
            ClusterRefreshStart::StaleGeneration => {}
            ClusterRefreshStart::Cooldown => {
                return Err(KvError::new("Redis cluster connection is unavailable"));
            }
        }

        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = &state.conn {
            return Ok(ClusterLease {
                conn: conn.clone(),
                generation: state.generation,
            });
        }
        Err(KvError::new("Redis cluster connection is unavailable"))
    }

    pub(crate) fn primary_hint(&self) -> Option<PrimaryEndpoint> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .primary_hint
            .clone()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    pub(crate) fn maybe_refresh(self: &Arc<Self>, failed_gen: u64, err: &RedisError) {
        if is_cluster_recovery_error(err) {
            let _ = self.trigger_refresh(failed_gen);
        }
    }

    /// Checks generation and cooldown before spawning at most one background cluster rebuild.
    pub(crate) fn trigger_refresh(self: &Arc<Self>, failed_gen: u64) -> ClusterRefreshStart {
        let rx = {
            let mut guard = self.refresh.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active {
                return ClusterRefreshStart::InFlight(self.recovery_tx.subscribe());
            }
            let current_gen = self.generation();
            if current_gen != failed_gen {
                return ClusterRefreshStart::StaleGeneration;
            }
            if should_skip_refresh(
                current_gen,
                failed_gen,
                guard.last_attempt,
                Instant::now(),
                CLUSTER_REFRESH_COOLDOWN,
            ) {
                return ClusterRefreshStart::Cooldown;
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
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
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
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.generation == failed_gen {
            state.conn = None;
        }
    }

    async fn refresh_connection(&self, failed_gen: u64) {
        let existing = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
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
            Ok(Ok((fresh, hint))) => {
                let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
                state.conn = Some(fresh);
                state.primary_hint = hint;
                state.generation = state.generation.wrapping_add(1);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cluster_get_during_cooldown_reports_unavailable_not_recovery_in_progress() {
        let (recovery_tx, _) = watch::channel(0u64);
        let conn = Arc::new(ClusterConn {
            state: RwLock::new(ClusterState {
                conn: None,
                primary_hint: None,
                generation: 0,
            }),
            refresh: Mutex::new(ClusterRefreshGuard {
                active: false,
                last_attempt: Some(Instant::now()),
            }),
            recovery_tx,
            seeds: ClusterSeedConfig {
                nodes: Vec::new(),
                database_id: 0,
                username: None,
                password: None,
                resp3: None,
                connect_timeout: Duration::from_secs(1),
            },
            io: Handle::current(),
        });

        let err = match conn.get().await {
            Ok(_) => panic!("expected unavailable error during cooldown"),
            Err(err) => err,
        };
        assert_eq!(err.to_string(), "Redis cluster connection is unavailable");
    }
}
