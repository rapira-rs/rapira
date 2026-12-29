//! Redis Sentinel primary discovery and background failover recovery.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::stream::{self, StreamExt};
use redis::aio::{ConnectionManager, ConnectionManagerConfig, MultiplexedConnection};
use redis::io::tcp::TcpSettings;
use redis::{
    AsyncConnectionConfig, Client, Cmd, ConnectionAddr, ConnectionInfo, ErrorKind,
    IntoConnectionInfo, ProtocolVersion, RedisConnectionInfo, RedisError, RedisResult, Role,
    ServerErrorKind, TlsMode,
};
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use super::{format_timeout_duration, redis_tcp_settings, should_skip_refresh};

pub(crate) const SENTINEL_REFRESH_COOLDOWN: Duration = Duration::from_millis(500);
const MAX_CONCURRENT_SENTINEL_LOOKUPS: usize = 3;
const MIN_SENTINEL_LOOKUP_TIMEOUT: Duration = Duration::from_millis(50);

fn sentinel_lookup_timeout(connect_timeout: Duration, sentinel_count: usize) -> Duration {
    let waves = sentinel_count
        .div_ceil(MAX_CONCURRENT_SENTINEL_LOOKUPS)
        .max(1);
    if waves == 1 {
        return connect_timeout;
    }
    let per_wave = connect_timeout / u32::try_from(waves).unwrap_or(u32::MAX);
    per_wave.max(MIN_SENTINEL_LOOKUP_TIMEOUT.min(connect_timeout))
}

fn next_sentinel_start(start: usize, sentinel_count: usize) -> usize {
    if sentinel_count == 0 {
        return 0;
    }
    (start + MAX_CONCURRENT_SENTINEL_LOOKUPS) % sentinel_count
}

enum SentinelLookupResult {
    Found(Box<ConnectionInfo>),
    MasterErr(RedisError),
    SentinelOrMissingErr(RedisError),
}

struct SentinelState {
    manager: ConnectionManager,
    primary_addr: ConnectionAddr,
    generation: u64,
}

pub(crate) struct SentinelLease {
    pub(crate) manager: ConnectionManager,
    pub(crate) generation: u64,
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

pub(crate) struct SentinelConnectConfig<'a> {
    pub(crate) sentinels: &'a [ConnectionInfo],
    pub(crate) service_name: String,
    pub(crate) username: Option<&'a str>,
    pub(crate) password: Option<&'a str>,
    pub(crate) db: i64,
    pub(crate) resp3: bool,
    pub(crate) tls_mode: Option<TlsMode>,
    pub(crate) connect_timeout: Duration,
}

struct PrimaryTemplate {
    service_name: String,
    redis_info: RedisConnectionInfo,
    tls_mode: Option<TlsMode>,
    tcp_settings: TcpSettings,
}

impl PrimaryTemplate {
    fn build_primary_info(&self, ip: String, port: u16) -> RedisResult<ConnectionInfo> {
        let addr = match self.tls_mode {
            None => ConnectionAddr::Tcp(ip, port),
            Some(TlsMode::Secure) => ConnectionAddr::TcpTls {
                host: ip,
                port,
                insecure: false,
                tls_params: None,
            },
            Some(TlsMode::Insecure) => ConnectionAddr::TcpTls {
                host: ip,
                port,
                insecure: true,
                tls_params: None,
            },
            Some(_) => {
                return Err((ErrorKind::InvalidClientConfig, "unsupported Redis TLS mode").into());
            }
        };
        Ok(addr
            .into_connection_info()?
            .set_redis_settings(self.redis_info.clone())
            .set_tcp_settings(self.tcp_settings.clone()))
    }

    async fn find_valid_master(
        &self,
        masters: Vec<HashMap<String, String>>,
        cfg: &AsyncConnectionConfig,
    ) -> RedisResult<ConnectionInfo> {
        for mut info in masters {
            if !is_master_valid(&info, &self.service_name) {
                continue;
            }
            let ip = info.remove("ip").expect("checked in is_master_valid");
            let port: u16 = info["port"].parse().expect("checked in is_master_valid");
            let primary_info = self.build_primary_info(ip, port)?;
            if verify_primary_role(&primary_info, cfg).await? {
                return Ok(primary_info);
            }
        }
        Err((
            ErrorKind::MasterNameNotFoundBySentinel,
            "Master with given name not found in sentinel",
        )
            .into())
    }
}

/// Resolves the primary Redis endpoint from configured Sentinels while applying `tcp_settings`
/// and `connect_timeout` to both Sentinel and primary ROLE connections.
struct SentinelResolver {
    sentinels: Vec<ConnectionInfo>,
    cached_conns: Vec<Option<MultiplexedConnection>>,
    primary: PrimaryTemplate,
    connect_timeout: Duration,
    next_start: usize,
}

impl SentinelResolver {
    fn new(spec: SentinelConnectConfig<'_>) -> Self {
        let tcp_settings = redis_tcp_settings(spec.connect_timeout);
        let sentinels: Vec<ConnectionInfo> = spec
            .sentinels
            .iter()
            .cloned()
            .map(|info| info.set_tcp_settings(tcp_settings.clone()))
            .collect();
        let mut redis_info = RedisConnectionInfo::default().set_db(spec.db);
        if let Some(u) = spec.username {
            redis_info = redis_info.set_username(u);
        }
        if let Some(p) = spec.password {
            redis_info = redis_info.set_password(p);
        }
        if spec.resp3 {
            redis_info = redis_info.set_protocol(ProtocolVersion::RESP3);
        }
        let cached_conns = vec![None; sentinels.len()];
        Self {
            sentinels,
            cached_conns,
            primary: PrimaryTemplate {
                service_name: spec.service_name,
                redis_info,
                tls_mode: spec.tls_mode,
                tcp_settings,
            },
            connect_timeout: spec.connect_timeout,
            next_start: 0,
        }
    }

    fn conn_config(timeout: Duration) -> AsyncConnectionConfig {
        // Enforce one per-lookup deadline in resolve_primary across Sentinel and primary ROLE calls.
        AsyncConnectionConfig::new()
            .set_connection_timeout(Some(timeout))
            .set_response_timeout(None)
    }

    async fn resolve_primary(&mut self) -> RedisResult<Client> {
        let len = self.sentinels.len();
        if len == 0 {
            return Err((
                ErrorKind::MasterNameNotFoundBySentinel,
                "Master with given name not found in sentinel",
            )
                .into());
        }
        let start = self.next_start % len;
        self.next_start = next_sentinel_start(start, len);

        let lookup_timeout = sentinel_lookup_timeout(self.connect_timeout, len);
        let cfg = Self::conn_config(lookup_timeout);
        let primary = &self.primary;
        let (head_info, tail_info) = self.sentinels.split_at(start);
        let (head_cached, tail_cached) = self.cached_conns.split_at_mut(start);
        let lookups: Vec<_> = tail_info
            .iter()
            .zip(tail_cached.iter_mut())
            .chain(head_info.iter().zip(head_cached.iter_mut()))
            .map(|(info, cached)| {
                let cfg = cfg.clone();
                async move {
                    let lookup = async {
                        let mut cmd = Cmd::new();
                        cmd.arg("SENTINEL").arg("MASTERS");
                        let masters: Vec<HashMap<String, String>> =
                            match query_single_sentinel(cmd, info, cached, &cfg).await {
                                Ok(masters) => masters,
                                Err(err) => return SentinelLookupResult::SentinelOrMissingErr(err),
                            };
                        match primary.find_valid_master(masters, &cfg).await {
                            Ok(primary_info) => SentinelLookupResult::Found(Box::new(primary_info)),
                            Err(err) if err.kind() == ErrorKind::MasterNameNotFoundBySentinel => {
                                SentinelLookupResult::SentinelOrMissingErr(err)
                            }
                            Err(err) => SentinelLookupResult::MasterErr(err),
                        }
                    };
                    match tokio::time::timeout(lookup_timeout, lookup).await {
                        Ok(res) => res,
                        Err(_) => SentinelLookupResult::SentinelOrMissingErr(RedisError::from(
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "sentinel lookup timed out",
                            ),
                        )),
                    }
                }
            })
            .collect();

        let mut stream = stream::iter(lookups).buffer_unordered(MAX_CONCURRENT_SENTINEL_LOOKUPS);
        let mut master_err = None;
        let mut last_err = None;
        while let Some(res) = stream.next().await {
            match res {
                SentinelLookupResult::Found(info) => return Client::open(*info),
                SentinelLookupResult::MasterErr(err) => master_err = Some(err),
                SentinelLookupResult::SentinelOrMissingErr(err) => last_err = Some(err),
            }
        }

        Err(master_err.or(last_err).unwrap_or_else(|| {
            (
                ErrorKind::MasterNameNotFoundBySentinel,
                "Master with given name not found in sentinel",
            )
                .into()
        }))
    }
}

fn is_master_valid(info: &HashMap<String, String>, service_name: &str) -> bool {
    info.get("name").map(String::as_str) == Some(service_name)
        && info.contains_key("ip")
        && info.get("port").is_some_and(|p| p.parse::<u16>().is_ok())
        && info.get("flags").is_some_and(|flags| {
            flags.contains("master") && !flags.contains("s_down") && !flags.contains("o_down")
        })
}

async fn connect_sentinel(
    info: &ConnectionInfo,
    cfg: &AsyncConnectionConfig,
) -> RedisResult<MultiplexedConnection> {
    let client = Client::open(info.clone())?;
    let mut conn = client
        .get_multiplexed_async_connection_with_config(cfg)
        .await?;
    let role: Role = redis::cmd("ROLE").query_async(&mut conn).await?;
    if !matches!(role, Role::Sentinel { .. }) {
        return Err((
            ErrorKind::InvalidClientConfig,
            "Connected node is not a Redis Sentinel",
        )
            .into());
    }
    Ok(conn)
}

async fn query_single_sentinel<T: redis::FromRedisValue>(
    cmd: Cmd,
    info: &ConnectionInfo,
    cached: &mut Option<MultiplexedConnection>,
    cfg: &AsyncConnectionConfig,
) -> RedisResult<T> {
    let mut conn = match cached.take() {
        Some(conn) => conn,
        None => connect_sentinel(info, cfg).await?,
    };
    match cmd.query_async(&mut conn).await {
        Ok(val) => {
            *cached = Some(conn);
            Ok(val)
        }
        Err(err) if err.is_unrecoverable_error() || err.is_io_error() => {
            let mut fresh = connect_sentinel(info, cfg).await?;
            let val = cmd.query_async(&mut fresh).await?;
            *cached = Some(fresh);
            Ok(val)
        }
        Err(err) => {
            *cached = Some(conn);
            Err(err)
        }
    }
}

async fn verify_primary_role(
    info: &ConnectionInfo,
    cfg: &AsyncConnectionConfig,
) -> RedisResult<bool> {
    let client = Client::open(info.clone())?;
    let mut conn = client
        .get_multiplexed_async_connection_with_config(cfg)
        .await?;
    match redis::cmd("ROLE").query_async::<Role>(&mut conn).await {
        Ok(role) => Ok(matches!(role, Role::Primary { .. })),
        Err(role_err)
            if role_err.is_timeout()
                || role_err.is_io_error()
                || role_err.is_unrecoverable_error() =>
        {
            Err(role_err)
        }
        Err(role_err) => {
            let info_text: String = match redis::cmd("INFO")
                .arg("REPLICATION")
                .query_async(&mut conn)
                .await
            {
                Ok(text) => text,
                Err(_) => return Err(role_err),
            };
            Ok(info_text.lines().any(|line| line.trim() == "role:master"))
        }
    }
}

pub(crate) struct SentinelConn {
    state: RwLock<SentinelState>,
    resolver: Mutex<SentinelResolver>,
    task: std::sync::Mutex<SentinelRefreshTask>,
    config: ConnectionManagerConfig,
    connect_timeout: Duration,
    io: Handle,
}

pub(crate) fn is_sentinel_failover_error(err: &RedisError) -> bool {
    err.is_unrecoverable_error()
        || err.is_timeout()
        || matches!(
            err.kind(),
            ErrorKind::Server(ServerErrorKind::ReadOnly | ServerErrorKind::MasterDown)
        )
}

impl SentinelConn {
    pub(crate) async fn connect(
        spec: SentinelConnectConfig<'_>,
        cfg: ConnectionManagerConfig,
        io: Handle,
    ) -> Result<Arc<Self>> {
        let connect_timeout = spec.connect_timeout;
        let mut resolver = SentinelResolver::new(spec);
        let client = resolver
            .resolve_primary()
            .await
            .context("resolving Redis primary from Sentinel")?;
        let primary_addr = client.get_connection_info().addr().clone();
        let manager = ConnectionManager::new_with_config(client, cfg.clone())
            .await
            .context("connecting to Redis Sentinel primary")?;
        Ok(Arc::new(Self {
            state: RwLock::new(SentinelState {
                manager,
                primary_addr,
                generation: 0,
            }),
            resolver: Mutex::new(resolver),
            task: std::sync::Mutex::new(SentinelRefreshTask {
                active: false,
                running_force_gen: None,
                pending_force_gen: None,
                last_lookup: None,
                last_reconnect: None,
            }),
            config: cfg,
            connect_timeout,
            io,
        }))
    }

    pub(crate) fn get(&self) -> SentinelLease {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        SentinelLease {
            manager: state.manager.clone(),
            generation: state.generation,
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    pub(crate) fn maybe_refresh(self: &Arc<Self>, failed_gen: u64, err: &RedisError) {
        if is_sentinel_failover_error(err) {
            self.trigger_refresh(failed_gen, true);
        }
    }

    /// Spawns at most one background primary lookup outside the caller's command timeout.
    pub(crate) fn trigger_refresh(self: &Arc<Self>, failed_gen: u64, force_reconnect: bool) {
        {
            let mut task = self.task.lock().unwrap_or_else(|e| e.into_inner());
            let current_gen = self.generation();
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
                let current_gen = this.generation();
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
        let mut resolver = self.resolver.lock().await;
        let (current_gen, current_addr, current_manager) = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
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
        let client = match tokio::time::timeout(timeout, resolver.resolve_primary()).await {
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
                let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
                outcome.addr_changed = state.primary_addr != addr;
                state.manager = fresh;
                state.primary_addr = addr;
                state.generation = state.generation.wrapping_add(1);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_master_valid_checks_service_name_address_and_flags() {
        struct Case {
            name: &'static str,
            fields: &'static [(&'static str, &'static str)],
            service_name: &'static str,
            want: bool,
        }
        let cases = [
            Case {
                name: "healthy master",
                fields: &[
                    ("name", "mymaster"),
                    ("ip", "127.0.0.1"),
                    ("port", "6379"),
                    ("flags", "master"),
                ],
                service_name: "mymaster",
                want: true,
            },
            Case {
                name: "s_down flag rejected",
                fields: &[
                    ("name", "mymaster"),
                    ("ip", "127.0.0.1"),
                    ("port", "6379"),
                    ("flags", "master,s_down"),
                ],
                service_name: "mymaster",
                want: false,
            },
            Case {
                name: "o_down flag rejected",
                fields: &[
                    ("name", "mymaster"),
                    ("ip", "127.0.0.1"),
                    ("port", "6379"),
                    ("flags", "master,o_down"),
                ],
                service_name: "mymaster",
                want: false,
            },
            Case {
                name: "non-master role rejected",
                fields: &[
                    ("name", "mymaster"),
                    ("ip", "127.0.0.1"),
                    ("port", "6379"),
                    ("flags", "slave"),
                ],
                service_name: "mymaster",
                want: false,
            },
            Case {
                name: "missing flags rejected",
                fields: &[("name", "mymaster"), ("ip", "127.0.0.1"), ("port", "6379")],
                service_name: "mymaster",
                want: false,
            },
            Case {
                name: "different service name rejected",
                fields: &[
                    ("name", "other"),
                    ("ip", "127.0.0.1"),
                    ("port", "6379"),
                    ("flags", "master"),
                ],
                service_name: "mymaster",
                want: false,
            },
            Case {
                name: "missing ip rejected",
                fields: &[("name", "mymaster"), ("port", "6379"), ("flags", "master")],
                service_name: "mymaster",
                want: false,
            },
            Case {
                name: "invalid port rejected",
                fields: &[
                    ("name", "mymaster"),
                    ("ip", "127.0.0.1"),
                    ("port", "70000"),
                    ("flags", "master"),
                ],
                service_name: "mymaster",
                want: false,
            },
            Case {
                name: "missing port rejected",
                fields: &[
                    ("name", "mymaster"),
                    ("ip", "127.0.0.1"),
                    ("flags", "master"),
                ],
                service_name: "mymaster",
                want: false,
            },
        ];

        for case in cases {
            let map: HashMap<String, String> = case
                .fields
                .iter()
                .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            assert_eq!(
                is_master_valid(&map, case.service_name),
                case.want,
                "case: {}",
                case.name
            );
        }
    }

    #[test]
    fn primary_template_builds_tcp_and_tls_connection_info() {
        struct Case {
            name: &'static str,
            tls_mode: Option<TlsMode>,
            want_addr: ConnectionAddr,
        }
        let cases = [
            Case {
                name: "plain tcp",
                tls_mode: None,
                want_addr: ConnectionAddr::Tcp("10.0.0.5".to_owned(), 6380),
            },
            Case {
                name: "verified tls",
                tls_mode: Some(TlsMode::Secure),
                want_addr: ConnectionAddr::TcpTls {
                    host: "10.0.0.5".to_owned(),
                    port: 6380,
                    insecure: false,
                    tls_params: None,
                },
            },
            Case {
                name: "insecure tls",
                tls_mode: Some(TlsMode::Insecure),
                want_addr: ConnectionAddr::TcpTls {
                    host: "10.0.0.5".to_owned(),
                    port: 6380,
                    insecure: true,
                    tls_params: None,
                },
            },
        ];

        let redis_info = RedisConnectionInfo::default()
            .set_db(3)
            .set_username("app")
            .set_password("secret")
            .set_protocol(ProtocolVersion::RESP3);
        let tcp_settings = redis_tcp_settings(Duration::from_secs(2));

        for case in cases {
            let template = PrimaryTemplate {
                service_name: "mymaster".to_owned(),
                redis_info: redis_info.clone(),
                tls_mode: case.tls_mode,
                tcp_settings: tcp_settings.clone(),
            };
            let info = template
                .build_primary_info("10.0.0.5".to_owned(), 6380)
                .expect(case.name);
            assert_eq!(*info.addr(), case.want_addr, "case: {}", case.name);
            assert_eq!(info.redis_settings().db(), 3, "case: {}", case.name);
            assert_eq!(
                info.redis_settings().username(),
                Some("app"),
                "case: {}",
                case.name
            );
            assert_eq!(
                info.redis_settings().password(),
                Some("secret"),
                "case: {}",
                case.name
            );
            assert_eq!(
                info.redis_settings().protocol(),
                ProtocolVersion::RESP3,
                "case: {}",
                case.name
            );
            #[cfg(not(target_family = "wasm"))]
            assert!(
                info.tcp_settings().keepalive().is_some(),
                "case: {}",
                case.name
            );
        }
    }

    #[test]
    fn sentinel_lookup_timeout_keeps_single_wave_exact_and_divides_multi_wave() {
        struct Case {
            name: &'static str,
            connect_timeout: Duration,
            sentinel_count: usize,
            want: Duration,
        }
        let cases = [
            Case {
                name: "zero sentinels keeps connect timeout",
                connect_timeout: Duration::from_millis(2000),
                sentinel_count: 0,
                want: Duration::from_millis(2000),
            },
            Case {
                name: "one sentinel keeps exact connect timeout",
                connect_timeout: Duration::from_millis(2000),
                sentinel_count: 1,
                want: Duration::from_millis(2000),
            },
            Case {
                name: "single wave below floor keeps exact connect timeout",
                connect_timeout: Duration::from_millis(30),
                sentinel_count: 2,
                want: Duration::from_millis(30),
            },
            Case {
                name: "three sentinels form one wave",
                connect_timeout: Duration::from_millis(2000),
                sentinel_count: 3,
                want: Duration::from_millis(2000),
            },
            Case {
                name: "four sentinels divide across two waves",
                connect_timeout: Duration::from_millis(2000),
                sentinel_count: 4,
                want: Duration::from_millis(1000),
            },
            Case {
                name: "six sentinels divide across two waves",
                connect_timeout: Duration::from_millis(600),
                sentinel_count: 6,
                want: Duration::from_millis(300),
            },
            Case {
                name: "seven sentinels divide across three waves",
                connect_timeout: Duration::from_millis(900),
                sentinel_count: 7,
                want: Duration::from_millis(300),
            },
            Case {
                name: "multi-wave timeout applies minimum floor",
                connect_timeout: Duration::from_millis(80),
                sentinel_count: 4,
                want: Duration::from_millis(50),
            },
            Case {
                name: "multi-wave floor never exceeds connect timeout",
                connect_timeout: Duration::from_millis(30),
                sentinel_count: 4,
                want: Duration::from_millis(30),
            },
            Case {
                name: "many sentinels stay at minimum floor",
                connect_timeout: Duration::from_millis(100),
                sentinel_count: 10,
                want: Duration::from_millis(50),
            },
        ];

        for case in cases {
            assert_eq!(
                sentinel_lookup_timeout(case.connect_timeout, case.sentinel_count),
                case.want,
                "case: {}",
                case.name
            );
        }
    }

    #[test]
    fn next_sentinel_start_rotates_by_wave_width() {
        struct Case {
            name: &'static str,
            sentinel_count: usize,
            want_starts: &'static [usize],
        }
        let cases = [
            Case {
                name: "empty list stays at zero",
                sentinel_count: 0,
                want_starts: &[0, 0],
            },
            Case {
                name: "one sentinel stays at zero",
                sentinel_count: 1,
                want_starts: &[0, 0],
            },
            Case {
                name: "two sentinels alternate",
                sentinel_count: 2,
                want_starts: &[0, 1, 0],
            },
            Case {
                name: "three sentinels stay in single wave",
                sentinel_count: 3,
                want_starts: &[0, 0],
            },
            Case {
                name: "four sentinels rotate through index 3 first",
                sentinel_count: 4,
                want_starts: &[0, 3, 2, 1, 0],
            },
            Case {
                name: "five sentinels visit every start index",
                sentinel_count: 5,
                want_starts: &[0, 3, 1, 4, 2, 0],
            },
            Case {
                name: "six sentinels alternate both waves",
                sentinel_count: 6,
                want_starts: &[0, 3, 0],
            },
            Case {
                name: "seven sentinels advance wave by wave",
                sentinel_count: 7,
                want_starts: &[0, 3, 6, 2, 5, 1, 4, 0],
            },
        ];

        for case in cases {
            let mut cur = 0;
            let mut got = Vec::with_capacity(case.want_starts.len());
            for _ in 0..case.want_starts.len() {
                got.push(cur);
                cur = next_sentinel_start(cur, case.sentinel_count);
            }
            assert_eq!(got, case.want_starts, "case: {}", case.name);
        }
    }
}
