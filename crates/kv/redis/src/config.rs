//! Configuration resolution for `driver = "redis"`.

use std::fmt;
use std::num::NonZero;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rapira_config::capped_timeout_ms;
use rapira_kv_driver::StorageLimits;
use redis::{ConnectionAddr, ConnectionInfo, IntoConnectionInfo, ProtocolVersion, TlsMode};
use serde::Deserialize;

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 2_000;
const DEFAULT_KEY_LIMIT_BYTES: usize = 512 * 1024;
const REDIS_VALUE_LIMIT_MB: usize = 512;
const MIB: usize = 1024 * 1024;

/// Driver-specific keys of a `[kv.<name>]` table with `driver = "redis"`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Section {
    pub(crate) url: Option<String>,
    pub(crate) cluster: Option<Vec<String>>,
    pub(crate) sentinel: Option<Vec<String>>,
    pub(crate) service_name: Option<String>,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) db: Option<i64>,
    pub(crate) prefix: Option<String>,
    pub(crate) timeout_ms: Option<NonZero<u64>>,
    pub(crate) connect_timeout_ms: Option<NonZero<u64>>,
    pub(crate) resp3: Option<bool>,
    pub(crate) key_limit_bytes: Option<NonZero<usize>>,
    pub(crate) value_limit_mb: Option<NonZero<usize>>,
}

#[derive(Clone)]
pub(crate) enum Topology {
    Standalone(ConnectionInfo),
    Cluster {
        nodes: Vec<ConnectionInfo>,
        username: Option<String>,
        password: Option<String>,
        resp3: Option<bool>,
        database_id: i64,
    },
    Sentinel {
        sentinels: Vec<ConnectionInfo>,
        service_name: String,
        username: Option<String>,
        password: Option<String>,
        db: i64,
        resp3: bool,
        tls_mode: Option<TlsMode>,
    },
}

impl fmt::Debug for Topology {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Standalone(info) => f.debug_tuple("Standalone").field(info).finish(),
            Self::Cluster {
                nodes,
                username,
                password,
                resp3,
                database_id,
            } => f
                .debug_struct("Cluster")
                .field("nodes", nodes)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "<redacted>"))
                .field("resp3", resp3)
                .field("database_id", database_id)
                .finish(),
            Self::Sentinel {
                sentinels,
                service_name,
                username,
                password,
                db,
                resp3,
                tls_mode,
            } => f
                .debug_struct("Sentinel")
                .field("sentinels", sentinels)
                .field("service_name", service_name)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "<redacted>"))
                .field("db", db)
                .field("resp3", resp3)
                .field("tls_mode", tls_mode)
                .finish(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) topology: Topology,
    pub(crate) prefix: Vec<u8>,
    pub(crate) timeout: Duration,
    pub(crate) connect_timeout: Duration,
    pub(crate) limits: StorageLimits,
}

fn parse_ms(table: &str, key: &str, value: Option<NonZero<u64>>, default: u64) -> Result<Duration> {
    capped_timeout_ms(table, key, value.map_or(default, NonZero::get))
}

fn parse_url(table: &str, key: &str, raw: &str) -> Result<ConnectionInfo> {
    ensure!(!raw.is_empty(), "{table}.{key} must not be empty");
    raw.into_connection_info()
        .with_context(|| format!("invalid {table}.{key}"))
}

fn addr_tls_mode(addr: &ConnectionAddr) -> Option<TlsMode> {
    match addr {
        ConnectionAddr::TcpTls { insecure: true, .. } => Some(TlsMode::Insecure),
        ConnectionAddr::TcpTls {
            insecure: false, ..
        } => Some(TlsMode::Secure),
        _ => None,
    }
}

fn sentinel_tls_mode(table: &str, sentinels: &[ConnectionInfo]) -> Result<Option<TlsMode>> {
    let first = sentinels
        .first()
        .and_then(|info| addr_tls_mode(info.addr()));
    for info in sentinels.iter().skip(1) {
        ensure!(
            addr_tls_mode(info.addr()) == first,
            "{table}.sentinel URLs must use the same TLS mode"
        );
    }
    Ok(first)
}

fn validate_cluster_nodes(
    table: &str,
    nodes: &[ConnectionInfo],
    username_override: Option<&str>,
    password_override: Option<&str>,
    resp3_override: Option<bool>,
) -> Result<i64> {
    let first = &nodes[0];
    let first_tls = addr_tls_mode(first.addr());
    let first_settings = first.redis_settings();
    let database_id = first_settings.db();

    for node in nodes {
        if matches!(node.addr(), ConnectionAddr::Unix(_)) {
            bail!("invalid {table}.cluster: cannot use unix socket");
        }
        ensure!(
            addr_tls_mode(node.addr()) == first_tls,
            "invalid {table}.cluster: Cannot use different TLS modes among initial nodes"
        );
        let settings = node.redis_settings();
        if resp3_override.is_none() {
            ensure!(
                settings.protocol() == first_settings.protocol(),
                "invalid {table}.cluster: Cannot use different protocol among initial nodes"
            );
        }
        if username_override.is_none() {
            ensure!(
                settings.username() == first_settings.username(),
                "invalid {table}.cluster: Cannot use different username among initial nodes"
            );
        }
        if password_override.is_none() {
            ensure!(
                settings.password() == first_settings.password(),
                "invalid {table}.cluster: Cannot use different password among initial nodes"
            );
        }
        let db = settings.db();
        ensure!(
            db == 0 || db == database_id,
            "invalid {table}.cluster: Cannot use different database among initial nodes"
        );
    }
    Ok(database_id)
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
    match resp3 {
        Some(true) => redis = redis.set_protocol(ProtocolVersion::RESP3),
        Some(false) => redis = redis.set_protocol(ProtocolVersion::RESP2),
        None => {}
    }
    info = info.set_redis_settings(redis);
    info
}

pub(crate) fn resolve(storage_name: &str, section: Section) -> Result<Settings> {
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
        .key_limit_bytes
        .map_or(DEFAULT_KEY_LIMIT_BYTES, NonZero::get);
    let value_limit_mb = section
        .value_limit_mb
        .map_or(REDIS_VALUE_LIMIT_MB, NonZero::get);
    ensure!(
        value_limit_mb <= REDIS_VALUE_LIMIT_MB,
        "{table}.value_limit_mb {value_limit_mb} exceeds Redis string limit ({REDIS_VALUE_LIMIT_MB})"
    );
    let max_value_len = value_limit_mb * MIB;

    let topology = if let Some(url) = section.url {
        ensure!(
            section.service_name.is_none(),
            "{table}.service_name applies to sentinel mode only"
        );
        let info = parse_url(&table, "url", &url)?;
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
        for (idx, raw) in cluster.iter().enumerate() {
            nodes.push(parse_url(&table, &format!("cluster[{idx}]"), raw)?);
        }
        let database_id = validate_cluster_nodes(
            &table,
            &nodes,
            section.username.as_deref(),
            section.password.as_deref(),
            section.resp3,
        )?;
        Topology::Cluster {
            nodes,
            username: section.username,
            password: section.password,
            resp3: section.resp3,
            database_id,
        }
    } else {
        let sentinel = section.sentinel.expect("checked mode_count == 1");
        ensure!(!sentinel.is_empty(), "{table}.sentinel must not be empty");
        let service_name = match section.service_name {
            Some(s) if !s.is_empty() => s,
            _ => bail!("{table}.service_name is required in sentinel mode"),
        };
        let mut sentinels = Vec::with_capacity(sentinel.len());
        for (idx, raw) in sentinel.iter().enumerate() {
            sentinels.push(parse_url(&table, &format!("sentinel[{idx}]"), raw)?);
        }
        let tls_mode = sentinel_tls_mode(&table, &sentinels)?;
        Topology::Sentinel {
            sentinels,
            service_name,
            username: section.username,
            password: section.password,
            db: section.db.unwrap_or(0),
            resp3: section.resp3.unwrap_or(false),
            tls_mode,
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
            want_limits: Option<StorageLimits>,
        }
        let cases = [
            Case {
                name: "standalone url with defaults",
                toml: "url = \"redis://127.0.0.1:6379/1\"\nprefix = \"sess:\"\n",
                want_err: None,
                want_limits: Some(StorageLimits {
                    max_key_len: DEFAULT_KEY_LIMIT_BYTES,
                    max_value_len: REDIS_VALUE_LIMIT_MB * MIB,
                }),
            },
            Case {
                name: "explicit key and value limits",
                toml: "url = \"redis://127.0.0.1:6379\"\nkey_limit_bytes = 256\nvalue_limit_mb = 4\n",
                want_err: None,
                want_limits: Some(StorageLimits {
                    max_key_len: 256,
                    max_value_len: 4 * MIB,
                }),
            },
            Case {
                name: "tls url with resp3 and overrides",
                toml: "url = \"rediss://cache.example.com:6379\"\nusername = \"app\"\npassword = \"pw\"\ndb = 2\nresp3 = true\ntimeout_ms = 2000\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "unix socket url",
                toml: "url = \"redis+unix:///run/redis.sock\"\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "cluster mode",
                toml: "cluster = [\"redis://127.0.0.1:7001\", \"redis://127.0.0.1:7002\"]\nprefix = \"cat:\"\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "cluster accepts matching tls seeds",
                toml: "cluster = [\"rediss://127.0.0.1:7001\", \"rediss://127.0.0.1:7002\"]\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "cluster accepts matching insecure tls seeds",
                toml: "cluster = [\"rediss://127.0.0.1:7001/#insecure\", \"rediss://127.0.0.1:7002/#insecure\"]\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "cluster accepts matching resp3 seeds",
                toml: "cluster = [\"redis://127.0.0.1:7001/?protocol=resp3\", \"redis://127.0.0.1:7002/?protocol=resp3\"]\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "cluster explicit credentials override mixed url credentials",
                toml: "cluster = [\"redis://u1:p1@127.0.0.1:7001\", \"redis://u2:p2@127.0.0.1:7002\"]\nusername = \"app\"\npassword = \"pw\"\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "cluster rejects mixed plain and tls seeds",
                toml: "cluster = [\"redis://127.0.0.1:7001\", \"rediss://127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different TLS modes among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects mixed secure and insecure tls seeds",
                toml: "cluster = [\"rediss://127.0.0.1:7001\", \"rediss://127.0.0.1:7002/#insecure\"]\n",
                want_err: Some("Cannot use different TLS modes among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects mixed url protocols when resp3 is unset",
                toml: "cluster = [\"redis://127.0.0.1:7001/?protocol=resp3\", \"redis://127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different protocol among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects unix socket seed",
                toml: "cluster = [\"redis+unix:///run/redis.sock\"]\n",
                want_err: Some("cannot use unix socket"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects mixed usernames when unset",
                toml: "cluster = [\"redis://u1@127.0.0.1:7001\", \"redis://u2@127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different username among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects username only on first seed when unset",
                toml: "cluster = [\"redis://u1@127.0.0.1:7001\", \"redis://127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different username among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects username only on later seed when unset",
                toml: "cluster = [\"redis://127.0.0.1:7001\", \"redis://u2@127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different username among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects mixed passwords when unset",
                toml: "cluster = [\"redis://app:p1@127.0.0.1:7001\", \"redis://app:p2@127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different password among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects password only on first seed when unset",
                toml: "cluster = [\"redis://app:p1@127.0.0.1:7001\", \"redis://app@127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different password among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects password only on later seed when unset",
                toml: "cluster = [\"redis://app@127.0.0.1:7001\", \"redis://app:p2@127.0.0.1:7002\"]\n",
                want_err: Some("Cannot use different password among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects db only on later seed",
                toml: "cluster = [\"redis://a:7001\", \"redis://b:7002/4\"]\n",
                want_err: Some("Cannot use different database among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "cluster rejects different seed databases",
                toml: "cluster = [\"redis://a:7001/4\", \"redis://b:7002/5\"]\n",
                want_err: Some("Cannot use different database among initial nodes"),
                want_limits: None,
            },
            Case {
                name: "sentinel mode",
                toml: "sentinel = [\"redis://127.0.0.1:26379\"]\nservice_name = \"mymaster\"\ndb = 3\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "sentinel tls mode",
                toml: "sentinel = [\"rediss://s1:26379\", \"rediss://s2:26379\"]\nservice_name = \"mymaster\"\n",
                want_err: None,
                want_limits: None,
            },
            Case {
                name: "sentinel rejects mixed tls and plain urls",
                toml: "sentinel = [\"rediss://s1:26379\", \"redis://s2:26379\"]\nservice_name = \"mymaster\"\n",
                want_err: Some("kv.sessions.sentinel URLs must use the same TLS mode"),
                want_limits: None,
            },
            Case {
                name: "sentinel rejects mixed secure and insecure tls urls",
                toml: "sentinel = [\"rediss://s1:26379\", \"rediss://s2:26379/#insecure\"]\nservice_name = \"mymaster\"\n",
                want_err: Some("kv.sessions.sentinel URLs must use the same TLS mode"),
                want_limits: None,
            },
            Case {
                name: "missing topology",
                toml: "prefix = \"a:\"\n",
                want_err: Some("kv.sessions requires one of `url`, `cluster`, or `sentinel`"),
                want_limits: None,
            },
            Case {
                name: "conflicting topologies",
                toml: "url = \"redis://127.0.0.1:6379\"\ncluster = [\"redis://127.0.0.1:7001\"]\n",
                want_err: Some(
                    "kv.sessions must configure only one of `url`, `cluster`, or `sentinel`",
                ),
                want_limits: None,
            },
            Case {
                name: "cluster rejects db",
                toml: "cluster = [\"redis://127.0.0.1:7001\"]\ndb = 1\n",
                want_err: Some("kv.sessions.db is not supported in cluster mode"),
                want_limits: None,
            },
            Case {
                name: "sentinel requires service_name",
                toml: "sentinel = [\"redis://127.0.0.1:26379\"]\n",
                want_err: Some("kv.sessions.service_name is required in sentinel mode"),
                want_limits: None,
            },
            Case {
                name: "standalone rejects service_name",
                toml: "url = \"redis://127.0.0.1:6379\"\nservice_name = \"mymaster\"\n",
                want_err: Some("kv.sessions.service_name applies to sentinel mode only"),
                want_limits: None,
            },
            Case {
                name: "negative db rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\ndb = -1\n",
                want_err: Some("kv.sessions.db must be greater than or equal to 0"),
                want_limits: None,
            },
            Case {
                name: "value_limit_mb above 512 rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\nvalue_limit_mb = 513\n",
                want_err: Some("kv.sessions.value_limit_mb 513 exceeds Redis string limit (512)"),
                want_limits: None,
            },
            Case {
                name: "timeout_ms above cap rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\ntimeout_ms = 86400001\n",
                want_err: Some("kv.sessions.timeout_ms 86400001 is too large (max 86400000)"),
                want_limits: None,
            },
            Case {
                name: "unknown key rejected",
                toml: "url = \"redis://127.0.0.1:6379\"\nbogus = 1\n",
                want_err: Some("unknown field `bogus`"),
                want_limits: None,
            },
        ];

        for case in cases {
            let res = toml::from_str::<Section>(case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|s| resolve("sessions", s));
            match (res, case.want_err) {
                (Ok(got), None) => {
                    if let Some(want) = case.want_limits {
                        assert_eq!(got.limits, want, "{}", case.name);
                    }
                }
                (Err(err), Some(want)) => {
                    let text = format!("{err:#}");
                    assert!(text.contains(want), "{}: {text}", case.name);
                }
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn sentinel_derives_tls_mode_and_resp3_false_overrides_url() {
        let secure: Section = toml::from_str(
            "sentinel = [\"rediss://s1:26379\", \"rediss://s2:26379\"]\nservice_name = \"m\"\n",
        )
        .unwrap();
        let secure_settings = resolve("sessions", secure).unwrap();
        assert!(matches!(
            secure_settings.topology,
            Topology::Sentinel {
                tls_mode: Some(TlsMode::Secure),
                ..
            }
        ));

        let insecure: Section =
            toml::from_str("sentinel = [\"rediss://s1:26379/#insecure\"]\nservice_name = \"m\"\n")
                .unwrap();
        let insecure_settings = resolve("sessions", insecure).unwrap();
        assert!(matches!(
            insecure_settings.topology,
            Topology::Sentinel {
                tls_mode: Some(TlsMode::Insecure),
                ..
            }
        ));

        let plain: Section =
            toml::from_str("sentinel = [\"redis://s1:26379\"]\nservice_name = \"m\"\n").unwrap();
        let plain_settings = resolve("sessions", plain).unwrap();
        assert!(matches!(
            plain_settings.topology,
            Topology::Sentinel { tls_mode: None, .. }
        ));

        let resp2_override: Section =
            toml::from_str("url = \"redis://127.0.0.1:6379/?protocol=resp3\"\nresp3 = false\n")
                .unwrap();
        let resp2_settings = resolve("sessions", resp2_override).unwrap();
        match resp2_settings.topology {
            Topology::Standalone(info) => {
                assert_eq!(info.redis_settings().protocol(), ProtocolVersion::RESP2);
            }
            other => panic!("expected standalone topology, got {other:?}"),
        }
    }

    #[test]
    fn cluster_derives_database_id_and_resp3_overrides() {
        struct Case {
            name: &'static str,
            toml: &'static str,
            want_db: i64,
            want_resp3: Option<bool>,
        }
        let cases = [
            Case {
                name: "first seed db with default second seed",
                toml: "cluster = [\"redis://a:7001/4\", \"redis://b:7002\"]\n",
                want_db: 4,
                want_resp3: None,
            },
            Case {
                name: "resp3 true overrides mixed url protocols",
                toml: "cluster = [\"redis://a:7001/?protocol=resp3\", \"redis://b:7002\"]\nresp3 = true\n",
                want_db: 0,
                want_resp3: Some(true),
            },
            Case {
                name: "resp3 false overrides mixed url protocols",
                toml: "cluster = [\"redis://a:7001/?protocol=resp3\", \"redis://b:7002\"]\nresp3 = false\n",
                want_db: 0,
                want_resp3: Some(false),
            },
        ];
        for case in cases {
            let section: Section = toml::from_str(case.toml).unwrap();
            let settings = resolve("sessions", section).unwrap();
            match settings.topology {
                Topology::Cluster {
                    database_id, resp3, ..
                } => {
                    assert_eq!(database_id, case.want_db, "{}", case.name);
                    assert_eq!(resp3, case.want_resp3, "{}", case.name);
                }
                other => panic!("{}: expected cluster topology, got {other:?}", case.name),
            }
        }
    }

    #[test]
    fn redis_errors_and_debug_never_expose_passwords() {
        let secret = "super-secret-kv-pass";
        let bad_cases = [
            (
                format!("url = \"redis://app:{secret}@127.0.0.1:6379/notadb\"\n"),
                "invalid kv.sessions.url",
            ),
            (
                format!(
                    "cluster = [\"redis://127.0.0.1:7001\", \"redis://app:{secret}@127.0.0.1:7002/bad\"]\n"
                ),
                "invalid kv.sessions.cluster[1]",
            ),
            (
                format!(
                    "cluster = [\"redis://app:{secret}@127.0.0.1:7001\", \"redis://app:other@127.0.0.1:7002\"]\n"
                ),
                "Cannot use different password among initial nodes",
            ),
            (
                format!(
                    "sentinel = [\"redis://127.0.0.1:26379\", \"redis://app:{secret}@127.0.0.1:26380/bad\"]\nservice_name = \"m\"\n"
                ),
                "invalid kv.sessions.sentinel[1]",
            ),
        ];
        for (raw, want) in bad_cases {
            let section: Section = toml::from_str(&raw).unwrap();
            let err = resolve("sessions", section).unwrap_err();
            let display = format!("{err:#}");
            let debug = format!("{err:?}");
            assert!(display.contains(want), "display: {display}");
            assert!(
                !display.contains(secret),
                "leaked secret in display: {display}"
            );
            assert!(!debug.contains(secret), "leaked secret in debug: {debug}");
        }

        let topologies = [
            format!("url = \"redis://app:{secret}@127.0.0.1:6379\"\n"),
            format!("cluster = [\"redis://127.0.0.1:7001\"]\npassword = \"{secret}\"\n"),
            format!(
                "sentinel = [\"redis://127.0.0.1:26379\"]\nservice_name = \"m\"\npassword = \"{secret}\"\n"
            ),
        ];
        for raw in topologies {
            let section: Section = toml::from_str(&raw).unwrap();
            let settings = resolve("sessions", section).unwrap();
            let debug = format!("{settings:?}");
            assert!(!debug.contains(secret), "leaked secret in Debug: {debug}");
        }
    }
}
