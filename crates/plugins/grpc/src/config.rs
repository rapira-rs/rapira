//! The `[grpc]` settings, boot checks, interceptors and listener preparation.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use connectrpc::{ConnectionConfig, DeadlinePolicy};
use connectrpc_reflection::Reflector;
use rapira_config::{
    ListenAddr, Mode, PoolSection, PoolSettings, Stage, check_entrypoint, check_stages,
    nonzero_timeout, opt_path, parse_listen, resolve_pool,
};
use serde::Deserialize;

use crate::interceptors::auth;
use crate::schema::Source;
use crate::{Schema, Server};

/// The `[grpc]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub listen: Option<String>,
    pub descriptor_set: Option<String>,
    pub services: Option<Vec<String>>,
    pub reflection: Option<bool>,
    pub default_timeout_secs: Option<u64>,
    pub max_timeout_secs: Option<u64>,
    pub keepalive_interval_secs: Option<u64>,
    pub keepalive_timeout_secs: Option<u64>,
    pub tls: Option<rapira_net::tls::Section>,
    #[serde(default)]
    pub interceptors: Vec<String>,
    auth: Option<auth::Section>,
    #[serde(default)]
    pub pool: PoolSection,
}

/// One resolved interceptor in configured chain order.
#[derive(Debug)]
enum InterceptorSettings {
    Auth(auth::Settings),
}

#[derive(Debug)]
pub struct Settings {
    pub listen: ListenAddr,
    pub descriptor_set: Source,
    /// The services to serve out of the set; None serves the services of the files that no other file of the set imports.
    pub services: Option<Vec<String>>,
    pub reflection: bool,
    /// The deadline for a call that sends no timeout.
    pub default_timeout: Option<Duration>,
    /// The upper bound on the deadline that a client asks for.
    pub max_timeout: Option<Duration>,
    /// Idle time before the listener sends an HTTP/2 PING.
    pub keepalive_interval: Duration,
    /// The wait for the PING ACK before the listener closes the connection.
    pub keepalive_timeout: Duration,
    pub tls: Option<rapira_net::tls::Settings>,
    /// The configured order. The first interceptor runs first.
    interceptors: Vec<InterceptorSettings>,
    pub pool: PoolSettings,
}

/// Resolves `section` and runs the boot check of the entrypoint file and TLS files.
pub fn resolve(section: Section, dir: &Path) -> Result<Settings> {
    let settings = settings(section, dir)?;
    check_entrypoint("grpc.pool", &settings.pool.entrypoint)?;
    if let Some(tls) = &settings.tls {
        rapira_net::tls::validate_files(tls, "grpc")?;
    }
    Ok(settings)
}

/// The settings of `section`. Reads no file.
pub(crate) fn settings(section: Section, dir: &Path) -> Result<Settings> {
    let listen = parse_listen(
        dir,
        "grpc",
        section.listen.as_deref(),
        ListenAddr::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, 50051))),
    )?;

    let descriptor_set = match section.descriptor_set {
        Some(url) if url.starts_with("http://") || url.starts_with("https://") => Source::Url(url),
        path => match opt_path(dir, path.as_deref())? {
            Some(path) => Source::File(path),
            None => bail!("grpc.descriptor_set is required"),
        },
    };

    let services = section.services;
    if services.as_ref().is_some_and(Vec::is_empty) {
        bail!(
            "grpc.services must name at least one service; leave the key out to serve the services of the files that no other file imports"
        );
    }

    let default_timeout = optional_timeout("default_timeout_secs", section.default_timeout_secs)?;
    let max_timeout = optional_timeout("max_timeout_secs", section.max_timeout_secs)?;
    // The deadline policy returns the default without a clamp to the max.
    if let (Some(default), Some(max)) = (section.default_timeout_secs, section.max_timeout_secs)
        && default > max
    {
        bail!("grpc.default_timeout_secs ({default}) exceeds grpc.max_timeout_secs ({max})");
    }

    let keepalive_interval = nonzero_timeout(
        "grpc",
        "keepalive_interval_secs",
        section.keepalive_interval_secs.unwrap_or(10),
    )?;
    let keepalive_timeout = nonzero_timeout(
        "grpc",
        "keepalive_timeout_secs",
        section.keepalive_timeout_secs.unwrap_or(10),
    )?;

    let mut auth = section.auth.map(|s| auth::resolve(s, dir)).transpose()?;
    check_stages(
        "grpc",
        "interceptors",
        "interceptors",
        &section.interceptors,
        &[Stage {
            name: "auth",
            configured: auth.is_some(),
            requires_table: true,
        }],
    )?;
    let interceptors = section
        .interceptors
        .iter()
        .map(|name| match name.as_str() {
            "auth" => InterceptorSettings::Auth(
                auth.take()
                    .expect("check_stages requires [grpc.auth] when \"auth\" is listed"),
            ),
            other => unreachable!("check_stages rejected unknown interceptor `{other}`"),
        })
        .collect();

    let pool = resolve_pool(section.pool, "grpc.pool", dir)?;
    if pool.mode != Mode::Dispatcher {
        bail!(
            "grpc.pool.mode = {}: this plugin serves dispatcher",
            pool.mode
        );
    }
    let tls = section
        .tls
        .map(|tls| rapira_net::tls::parse(tls, dir, "grpc", &listen))
        .transpose()?;

    Ok(Settings {
        listen,
        descriptor_set,
        services,
        reflection: section.reflection.unwrap_or(false),
        default_timeout,
        max_timeout,
        keepalive_interval,
        keepalive_timeout,
        tls,
        interceptors,
        pool,
    })
}

fn optional_timeout(key: &str, secs: Option<u64>) -> Result<Option<Duration>> {
    secs.map(|secs| nonzero_timeout("grpc", key, secs))
        .transpose()
}

impl Server {
    /// Loads the schema and the interceptors, binds the listener and prepares the routes before PHP starts.
    pub fn from_settings(settings: Settings) -> Result<Self> {
        let interceptors: Vec<Arc<dyn connectrpc::Interceptor>> = settings
            .interceptors
            .iter()
            .map(|cfg| match cfg {
                InterceptorSettings::Auth(auth) => {
                    auth::Auth::load(auth).map(|a| Arc::new(a) as Arc<dyn connectrpc::Interceptor>)
                }
            })
            .collect::<Result<_>>()?;
        let schema = Arc::new(Schema::load(
            &settings.descriptor_set,
            settings.services.as_deref(),
        )?);
        let mut deadlines = DeadlinePolicy::new().with_enforce_on_streams(true);
        if let Some(timeout) = settings.default_timeout {
            deadlines = deadlines.with_default_timeout(timeout);
        }
        if let Some(max) = settings.max_timeout {
            deadlines = deadlines.with_max(max);
        }

        let tls = settings
            .tls
            .as_ref()
            .map(|t| {
                rapira_net::tls::TlsAcceptor::from_settings(t, &[b"h2", b"http/1.1"]).map(Arc::new)
            })
            .transpose()
            .context("plugin grpc: prepare failed")?;
        let listener = rapira_net::bind(&settings.listen).context("plugin grpc: prepare failed")?;
        let (mut router, health) =
            crate::health::install(schema.services().map(|s| s.full_name().to_owned()));
        if settings.reflection {
            let reflector = Reflector::from_descriptor_pool(Arc::clone(schema.pool()))
                .map_err(|e| anyhow!("building grpc reflection: {e}"))
                .context("plugin grpc: prepare failed")?
                .with_services(schema.services().map(|s| s.full_name()));
            router = connectrpc_reflection::install(router, reflector);
        }
        tracing::info!(target: "grpc", "listening on {}", listener.addr());
        Ok(Self {
            listener,
            schema,
            router,
            health,
            deadlines,
            connection: ConnectionConfig::new()
                .with_http2_keepalive_interval(settings.keepalive_interval)
                .with_http2_keepalive_timeout(settings.keepalive_timeout),
            interceptors,
            tls,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct Want {
        listen: ListenAddr,
        descriptor_set: Source,
        services: Option<Vec<String>>,
        reflection: bool,
        default_timeout: Option<Duration>,
        max_timeout: Option<Duration>,
        keepalive_interval: Duration,
        keepalive_timeout: Duration,
    }

    struct Case {
        name: &'static str,
        toml: String,
        expected: Result<Want, &'static str>,
    }

    /// A `[grpc]` table with the required key, `extra` lines in the table, and a dispatcher pool.
    fn toml(extra: &str) -> String {
        format!(
            "descriptor_set = \"a.binpb\"\n{extra}\
             [pool]\nentrypoint = \"g.php\"\n"
        )
    }

    /// What `toml("")` resolves to.
    fn base() -> Want {
        Want {
            listen: ListenAddr::Tcp(SocketAddr::from(([127, 0, 0, 1], 50051))),
            descriptor_set: Source::File("/w/a.binpb".into()),
            services: None,
            reflection: false,
            default_timeout: None,
            max_timeout: None,
            keepalive_interval: Duration::from_secs(10),
            keepalive_timeout: Duration::from_secs(10),
        }
    }

    #[test]
    fn grpc_table_resolves_and_validates() {
        let cases = [
            Case {
                name: "grpc only",
                toml: toml(""),
                expected: Ok(base()),
            },
            Case {
                name: "services narrow the set",
                toml: toml("services = [\"p.S\"]\n"),
                expected: Ok(Want {
                    services: Some(vec!["p.S".into()]),
                    ..base()
                }),
            },
            Case {
                name: "reflection on",
                toml: toml("reflection = true\n"),
                expected: Ok(Want {
                    reflection: true,
                    ..base()
                }),
            },
            Case {
                name: "descriptor_set missing",
                toml: "[pool]\nentrypoint = \"g.php\"\n".into(),
                expected: Err("grpc.descriptor_set is required"),
            },
            Case {
                name: "https URL stays as written",
                toml: "descriptor_set = \"https://example.com/sets/api.binpb\"\n[pool]\nentrypoint = \"g.php\"\n".into(),
                expected: Ok(Want {
                    descriptor_set: Source::Url("https://example.com/sets/api.binpb".into()),
                    ..base()
                }),
            },
            Case {
                name: "http URL stays as written",
                toml: "descriptor_set = \"http://example.com/sets/api.binpb\"\n[pool]\nentrypoint = \"g.php\"\n".into(),
                expected: Ok(Want {
                    descriptor_set: Source::Url("http://example.com/sets/api.binpb".into()),
                    ..base()
                }),
            },
            Case {
                name: "another scheme is a path",
                toml: "descriptor_set = \"ftp://example.com/api.binpb\"\n[pool]\nentrypoint = \"g.php\"\n".into(),
                expected: Ok(Want {
                    descriptor_set: Source::File("/w/ftp://example.com/api.binpb".into()),
                    ..base()
                }),
            },
            Case {
                name: "services empty",
                toml: toml("services = []\n"),
                expected: Err("grpc.services must name at least one service; leave the key out"),
            },
            Case {
                name: "bad listen",
                toml: toml("listen = \"x\"\n"),
                expected: Err("invalid grpc.listen `x`"),
            },
            Case {
                name: "zero default timeout",
                toml: toml("default_timeout_secs = 0\n"),
                expected: Err("grpc.default_timeout_secs must be at least 1"),
            },
            Case {
                name: "max timeout above the cap",
                toml: toml("max_timeout_secs = 100000\n"),
                expected: Err("grpc.max_timeout_secs 100000 is too large (max 86400)"),
            },
            Case {
                name: "default above max",
                toml: toml("default_timeout_secs = 60\nmax_timeout_secs = 10\n"),
                expected: Err("grpc.default_timeout_secs (60) exceeds grpc.max_timeout_secs (10)"),
            },
            Case {
                name: "timeouts resolve",
                toml: toml("default_timeout_secs = 5\nmax_timeout_secs = 30\n"),
                expected: Ok(Want {
                    default_timeout: Some(Duration::from_secs(5)),
                    max_timeout: Some(Duration::from_secs(30)),
                    ..base()
                }),
            },
            Case {
                name: "keepalive keys resolve",
                toml: toml("keepalive_interval_secs = 30\nkeepalive_timeout_secs = 5\n"),
                expected: Ok(Want {
                    keepalive_interval: Duration::from_secs(30),
                    keepalive_timeout: Duration::from_secs(5),
                    ..base()
                }),
            },
            Case {
                name: "zero keepalive interval",
                toml: toml("keepalive_interval_secs = 0\n"),
                expected: Err("grpc.keepalive_interval_secs must be at least 1"),
            },
            Case {
                name: "zero keepalive timeout",
                toml: toml("keepalive_timeout_secs = 0\n"),
                expected: Err("grpc.keepalive_timeout_secs must be at least 1"),
            },
            Case {
                name: "keepalive interval above the cap",
                toml: toml("keepalive_interval_secs = 86401\n"),
                expected: Err("grpc.keepalive_interval_secs 86401 is too large (max 86400)"),
            },
            Case {
                name: "unix listen",
                toml: toml("listen = \"unix:/run/g.sock\"\n"),
                expected: Ok(Want {
                    listen: ListenAddr::Unix(PathBuf::from("/run/g.sock")),
                    ..base()
                }),
            },
            Case {
                name: "unknown key",
                toml: toml("foo = 1\n"),
                expected: Err("unknown field `foo`"),
            },
            Case {
                name: "worker mode",
                toml: "descriptor_set = \"a.binpb\"\n[pool]\nentrypoint = \"g.php\"\nmode = \"worker\"\n".into(),
                expected: Err("grpc.pool.mode = worker: this plugin serves dispatcher"),
            },
        ];
        for case in cases {
            let got = toml::from_str::<Section>(&case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|section| settings(section, Path::new("/w")));
            match (got, case.expected) {
                (Ok(g), Ok(want)) => {
                    assert_eq!(g.listen, want.listen, "{}", case.name);
                    assert_eq!(g.descriptor_set, want.descriptor_set, "{}", case.name);
                    assert_eq!(g.services, want.services, "{}", case.name);
                    assert_eq!(g.reflection, want.reflection, "{}", case.name);
                    assert_eq!(g.default_timeout, want.default_timeout, "{}", case.name);
                    assert_eq!(g.max_timeout, want.max_timeout, "{}", case.name);
                    assert_eq!(
                        g.keepalive_interval, want.keepalive_interval,
                        "{}",
                        case.name
                    );
                    assert_eq!(g.keepalive_timeout, want.keepalive_timeout, "{}", case.name);
                }
                (Err(err), Err(want)) => {
                    let err = err.to_string();
                    assert!(err.contains(want), "{}: {err}", case.name);
                }
                (got, _) => panic!("{}: unexpected {got:?}", case.name),
            }
        }
    }

    /// Expected values: the four list-and-table rules of `[http].middleware`, applied to `[grpc].interceptors`. The rules cover a duplicate, an unknown name, an entry without a table and a table without an entry.
    #[test]
    fn interceptor_list_and_tables_must_agree() {
        struct Case {
            name: &'static str,
            toml: String,
            /// Ok holds the tokens file of each auth interceptor, in list order.
            expected: Result<&'static [&'static str], &'static str>,
        }
        let cases = [
            Case {
                name: "no interceptors",
                toml: toml(""),
                expected: Ok(&[]),
            },
            Case {
                name: "auth with its table",
                toml: toml("interceptors = [\"auth\"]\n[auth]\ntokens_file = \"t\"\n"),
                expected: Ok(&["/w/t"]),
            },
            Case {
                name: "auth listed twice",
                toml: toml("interceptors = [\"auth\", \"auth\"]\n[auth]\ntokens_file = \"t\"\n"),
                expected: Err("grpc.interceptors lists \"auth\" twice"),
            },
            Case {
                name: "unknown name",
                toml: toml("interceptors = [\"authz\"]\n"),
                expected: Err(
                    "grpc.interceptors entry \"authz\" is unknown; known interceptors: \"auth\"",
                ),
            },
            Case {
                name: "unknown name after auth",
                toml: toml("interceptors = [\"auth\", \"authz\"]\n[auth]\ntokens_file = \"t\"\n"),
                expected: Err(
                    "grpc.interceptors entry \"authz\" is unknown; known interceptors: \"auth\"",
                ),
            },
            Case {
                name: "duplicate before unknown name",
                toml: toml("interceptors = [\"authz\", \"auth\", \"auth\"]\n"),
                expected: Err("grpc.interceptors lists \"auth\" twice"),
            },
            Case {
                name: "missing auth table before unknown name",
                toml: toml("interceptors = [\"auth\", \"authz\"]\n"),
                expected: Err("grpc.interceptors lists \"auth\" but [grpc.auth] is missing"),
            },
            Case {
                name: "auth listed without its table",
                toml: toml("interceptors = [\"auth\"]\n"),
                expected: Err("grpc.interceptors lists \"auth\" but [grpc.auth] is missing"),
            },
            Case {
                name: "auth table without the entry",
                toml: toml("[auth]\ntokens_file = \"t\"\n"),
                expected: Err(
                    "[grpc.auth] is configured but grpc.interceptors does not list \"auth\"",
                ),
            },
            Case {
                name: "tokens_file missing",
                toml: toml("interceptors = [\"auth\"]\n[auth]\n"),
                expected: Err("grpc.auth.tokens_file is required"),
            },
            Case {
                name: "tokens_file empty",
                toml: toml("interceptors = [\"auth\"]\n[auth]\ntokens_file = \"\"\n"),
                expected: Err("grpc.auth.tokens_file is required"),
            },
            Case {
                name: "unknown key in the auth table",
                toml: toml(
                    "interceptors = [\"auth\"]\n[auth]\ntokens_file = \"t\"\nheader = \"x\"\n",
                ),
                expected: Err("unknown field `header`"),
            },
        ];
        for case in cases {
            let got = toml::from_str::<Section>(&case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|section| settings(section, Path::new("/w")));
            match (got, case.expected) {
                (Ok(g), Ok(want)) => {
                    let files: Vec<PathBuf> = g
                        .interceptors
                        .iter()
                        .map(|cfg| match cfg {
                            InterceptorSettings::Auth(auth) => auth.tokens_file.clone(),
                        })
                        .collect();
                    let want: Vec<PathBuf> = want.iter().map(PathBuf::from).collect();
                    assert_eq!(files, want, "{}", case.name);
                }
                (Err(e), Err(want)) => {
                    assert!(format!("{e:#}").contains(want), "{}: {e:#}", case.name)
                }
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn tls_section_validates_with_grpc_listen() {
        struct TlsCase {
            name: &'static str,
            toml: String,
            want_err: Option<&'static str>,
        }
        let cases = [
            TlsCase {
                name: "valid grpc.tls resolves cert and key",
                toml: toml("[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n"),
                want_err: None,
            },
            TlsCase {
                name: "unix listener rejects grpc.tls",
                toml: toml(
                    "listen = \"unix:/run/grpc.sock\"\n[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n",
                ),
                want_err: Some("grpc.tls is not supported on unix listeners"),
            },
            TlsCase {
                name: "optional client_auth requires client_ca",
                toml: toml(
                    "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\nclient_auth = \"optional\"\n",
                ),
                want_err: Some(
                    "grpc.tls.client_ca is required when grpc.tls.client_auth is \"optional\"",
                ),
            },
        ];
        for case in cases {
            let got = toml::from_str::<Section>(&case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|section| settings(section, Path::new("/w")));
            match case.want_err {
                None => {
                    let s = got.expect(case.name);
                    let tls = s.tls.expect("grpc tls settings present");
                    assert_eq!(tls.cert, PathBuf::from("/w/s.pem"), "{}", case.name);
                    assert_eq!(tls.key, PathBuf::from("/w/s.key"), "{}", case.name);
                }
                Some(needle) => {
                    let err = format!("{:#}", got.expect_err(case.name));
                    assert!(err.contains(needle), "{}: err={err}", case.name);
                }
            }
        }
    }
}
