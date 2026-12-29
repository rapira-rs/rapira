//! The `[http]` settings, boot checks and listener preparation.

use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rapira_config::{
    ListenAddr, Mode, PoolSection, PoolSettings, Stage, check_entrypoint, check_stages,
    nonzero_timeout, opt_path, parse_listen, resolve_pool,
};
use serde::Deserialize;

use crate::middleware::{self, MiddlewareChain, compress, static_files};
use crate::multipart::{Limits, Uploads};
use crate::{Config, Server};

/// The `[http]` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub listen: Option<String>,
    pub server_name: Option<String>,
    pub server_port: Option<u16>,
    pub max_body_size_mb: Option<NonZero<usize>>,
    pub write_timeout_secs: Option<u64>,
    pub keepalive_timeout_secs: Option<u64>,
    pub tls: Option<rapira_net::tls::Section>,
    pub uploads: Option<UploadsSection>,
    pub sendfile: Option<SendfileSection>,
    #[serde(default)]
    pub middleware: Vec<String>,
    pub r#static: Option<static_files::Section>,
    pub compress: Option<compress::Section>,
    #[serde(default)]
    pub pool: PoolSection,
}

/// The `[http.sendfile]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendfileSection {
    pub root: Option<String>,
}

/// The `[http.uploads]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadsSection {
    pub dir: Option<String>,
    pub max_file_size_mb: Option<NonZero<u64>>,
    pub max_field_size_kb: Option<NonZero<usize>>,
    pub max_files: Option<NonZero<usize>>,
    pub max_parts: Option<NonZero<usize>>,
    pub max_part_headers: Option<NonZero<usize>>,
}

#[derive(Debug)]
pub struct Settings {
    pub listen: ListenAddr,
    pub server_name: String,
    /// With None, the server port is the port of the bound address, or 80 on a unix socket.
    pub server_port: Option<u16>,
    pub max_body_size: usize,
    pub write_timeout: Duration,
    pub keepalive_timeout: Duration,
    pub tls: Option<rapira_net::tls::Settings>,
    /// The multipart limits of a dispatcher pool. It is None in the other modes.
    pub uploads: Option<Limits>,
    /// The containment root of sendFile() in dispatcher mode. It is None in the other modes.
    pub sendfile_root: Option<PathBuf>,
    middleware: Vec<Middleware>,
    pub pool: PoolSettings,
}

#[derive(Debug)]
enum Middleware {
    Static(static_files::Settings),
    Compress(compress::Settings),
}

/// Check the entrypoint, TLS files, sendfile root, and static root before the server starts.
pub fn resolve(section: Section, dir: &Path) -> Result<Settings> {
    let settings = settings(section, dir)?;
    check_entrypoint("http.pool", &settings.pool.entrypoint)?;
    if let Some(tls) = &settings.tls {
        rapira_net::tls::validate_files(tls, "http")?;
    }
    if let Some(root) = &settings.sendfile_root {
        check_dir_root("http.sendfile.root", root)?;
    }
    for stage in &settings.middleware {
        if let Middleware::Static(st) = stage {
            check_dir_root("http.static.root", &st.root)?;
        }
    }
    Ok(settings)
}

/// Returns the settings of `section`. It reads no file.
fn settings(section: Section, dir: &Path) -> Result<Settings> {
    let listen = parse_listen(
        dir,
        "http",
        section.listen.as_deref(),
        ListenAddr::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, 8000))),
    )?;

    let max_body_size_mb = section.max_body_size_mb.map_or(8, NonZero::get);
    let max_body_size = max_body_size_mb
        .checked_mul(1024 * 1024)
        .ok_or_else(|| anyhow!("http.max_body_size_mb {max_body_size_mb} is too large"))?;

    let write_timeout = nonzero_timeout(
        "http",
        "write_timeout_secs",
        section.write_timeout_secs.unwrap_or(30),
    )?;
    let keepalive_timeout = nonzero_timeout(
        "http",
        "keepalive_timeout_secs",
        section.keepalive_timeout_secs.unwrap_or(60),
    )?;
    let tls = section
        .tls
        .map(|tls| rapira_net::tls::parse(tls, dir, "http", &listen))
        .transpose()?;

    let pool = resolve_pool(section.pool, "http.pool", dir)?;
    let uploads = if pool.mode == Mode::Dispatcher {
        Some(resolve_uploads(section.uploads.unwrap_or_default(), dir)?)
    } else if section.uploads.is_some() {
        bail!(
            "http.uploads applies to dispatcher mode only (http.pool.mode = \"{}\")",
            pool.mode
        );
    } else {
        None
    };

    let sendfile_root = if pool.mode == Mode::Dispatcher {
        let configured = section.sendfile.as_ref().and_then(|s| s.root.as_deref());
        Some(match opt_path(dir, configured)? {
            Some(r) => r,
            None => pool
                .entrypoint
                .parent()
                .unwrap_or(Path::new("/"))
                .to_path_buf(),
        })
    } else if section.sendfile.is_some() {
        bail!(
            "http.sendfile applies to dispatcher mode only (http.pool.mode = \"{}\")",
            pool.mode
        );
    } else {
        None
    };

    let mut static_files = section
        .r#static
        .map(|s| static_files::resolve(s, dir))
        .transpose()?;
    let mut compress_table = section.compress.map(compress::resolve).transpose()?;
    check_stages(
        "http",
        "middleware",
        "middleware",
        &section.middleware,
        &[
            Stage {
                name: "static",
                configured: static_files.is_some(),
                requires_table: true,
            },
            Stage {
                name: "compress",
                configured: compress_table.is_some(),
                requires_table: false,
            },
        ],
    )?;
    let mut middleware = Vec::with_capacity(section.middleware.len());
    for name in &section.middleware {
        let stage = match name.as_str() {
            "static" => Middleware::Static(
                static_files
                    .take()
                    .expect("check_stages requires [http.static]"),
            ),
            "compress" => Middleware::Compress(compress_table.take().unwrap_or_default()),
            other => unreachable!("check_stages validated http.middleware entry \"{other}\""),
        };
        middleware.push(stage);
    }

    Ok(Settings {
        listen,
        server_name: section
            .server_name
            .unwrap_or_else(|| "localhost".to_owned()),
        server_port: section.server_port,
        max_body_size,
        write_timeout,
        keepalive_timeout,
        tls,
        uploads,
        sendfile_root,
        middleware,
        pool,
    })
}

fn resolve_uploads(section: UploadsSection, config_dir: &Path) -> Result<Limits> {
    // TMPDIR can be relative; resolve it once at startup so the upload directory is always absolute.
    let dir = match opt_path(config_dir, section.dir.as_deref())? {
        Some(dir) => dir,
        None => std::path::absolute(std::env::temp_dir())?,
    };
    let max_file_size_mb = section.max_file_size_mb.map_or(2, NonZero::get);
    let max_file_size = max_file_size_mb
        .checked_mul(1024 * 1024)
        .ok_or_else(|| anyhow!("http.uploads.max_file_size_mb {max_file_size_mb} is too large"))?;
    let max_field_size_kb = section.max_field_size_kb.map_or(256, NonZero::get);
    let max_field_size = max_field_size_kb.checked_mul(1024).ok_or_else(|| {
        anyhow!("http.uploads.max_field_size_kb {max_field_size_kb} is too large")
    })?;
    let max_parts = section.max_parts.map_or(1024, NonZero::get);
    let max_part_headers = section.max_part_headers.map_or(32, NonZero::get);
    let max_files = section.max_files.map_or(20, NonZero::get);
    Ok(Limits {
        dir,
        max_file_size,
        max_field_size,
        max_files,
        max_parts,
        max_part_headers,
    })
}

fn check_dir_root(key: &str, root: &Path) -> Result<()> {
    if let Some(res) = rapira_bundle::vfs_stat(root) {
        let meta = res.map_err(|e| anyhow!("{key} {} is not accessible: {e}", root.display()))?;
        ensure!(meta.is_dir, "{key} {} is not a directory", root.display());
        return Ok(());
    }
    // is_dir() returns false for every stat error, and metadata keeps the errno visible.
    let meta = std::fs::metadata(root)
        .map_err(|e| anyhow!("{key} {} is not accessible: {e}", root.display()))?;
    ensure!(meta.is_dir(), "{key} {} is not a directory", root.display());
    // Search permission on the root is required. A stat of the dot entry inside the root proves it.
    std::fs::metadata(root.join("."))
        .map_err(|e| anyhow!("{key} {} is not accessible: {e}", root.display()))?;
    Ok(())
}

impl Server {
    /// Prepares the HTTP listener and its settings before the workers start.
    pub fn from_settings(settings: Settings) -> Result<Self> {
        let mut middleware: Vec<std::sync::Arc<dyn middleware::Middleware>> =
            Vec::with_capacity(settings.middleware.len());
        for stage in settings.middleware {
            match stage {
                Middleware::Static(st) => {
                    tracing::info!(
                        target: "rapira",
                        "static files from {}, forbid {:?}",
                        st.root.display(),
                        st.forbid
                    );
                    middleware.push(std::sync::Arc::new(static_files::StaticFiles::new(
                        st.root, st.forbid,
                    )));
                }
                Middleware::Compress(c) => {
                    tracing::info!(
                        target: "rapira",
                        "response compression enabled (min_size={}, gzip_level={}, zstd_level={})",
                        c.min_size,
                        c.gzip_level,
                        c.zstd_level
                    );
                    middleware.push(std::sync::Arc::new(compress::Compress::new(c)));
                }
            }
        }

        // The spool sweep ends before the listener opens.
        let tls = settings
            .tls
            .as_ref()
            .map(|t| {
                rapira_net::tls::TlsAcceptor::from_settings(t, &[b"http/1.1"])
                    .map(std::sync::Arc::new)
            })
            .transpose()
            .context("plugin http: prepare failed")?;
        let uploads = settings
            .uploads
            .map(Uploads::prepare)
            .transpose()
            .context("plugin http: prepare failed")?;
        let prepared = rapira_net::bind(&settings.listen).context("plugin http: prepare failed")?;
        let config = Config {
            // The bound address, because the kernel picks the port for a listen port 0.
            listen: prepared.addr().clone(),
            server_name: settings.server_name,
            server_port: settings.server_port.unwrap_or(match prepared.addr() {
                ListenAddr::Tcp(addr) => addr.port(),
                ListenAddr::Unix(_) => 80,
            }),
            max_body_size: settings.max_body_size,
            write_timeout: settings.write_timeout,
            superglobals: settings.pool.mode != Mode::Dispatcher,
            keepalive_timeout: settings.keepalive_timeout,
            tls,
            middleware: MiddlewareChain::new(middleware),
            uploads,
            sendfile_root: settings.sendfile_root,
        };
        tracing::info!(target: "http", "listening on {}", prepared.addr());
        Ok(Self { config, prepared })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings of an `[http]` table in TOML, without the boot checks.
    fn settings_of(toml: &str) -> Result<Settings> {
        settings(toml::from_str(toml)?, Path::new("/w"))
    }

    struct Case {
        name: &'static str,
        toml: &'static str,
        error: &'static str,
    }

    /// The list turns a middleware on. Every configured section must be in the list. Every listed name must be known, configured and unique.
    #[test]
    fn middleware_list_and_tables_must_agree() {
        let cases = [
            Case {
                name: "unknown name",
                toml: "middleware = [\"staticc\"]\n[pool]\nentrypoint = \"w.php\"",
                error: "http.middleware entry \"staticc\" is unknown; known middleware: \"static\", \"compress\"",
            },
            Case {
                name: "listed without table",
                toml: "middleware = [\"static\"]\n[pool]\nentrypoint = \"w.php\"",
                error: "http.middleware lists \"static\" but [http.static] is missing",
            },
            Case {
                name: "table without listing",
                toml: "[static]\nroot = \".\"\n[pool]\nentrypoint = \"w.php\"",
                error: "[http.static] is configured but http.middleware does not list \"static\"",
            },
            Case {
                name: "duplicate",
                toml: "middleware = [\"static\", \"static\"]\n[static]\nroot = \".\"\n[pool]\nentrypoint = \"w.php\"",
                error: "http.middleware lists \"static\" twice",
            },
            Case {
                name: "duplicate precedes missing table",
                toml: "middleware = [\"static\", \"static\"]\n[pool]\nentrypoint = \"w.php\"",
                error: "http.middleware lists \"static\" twice",
            },
            Case {
                name: "duplicate precedes unknown name",
                toml: "middleware = [\"unknown\", \"static\", \"static\"]\n[pool]\nentrypoint = \"w.php\"",
                error: "http.middleware lists \"static\" twice",
            },
            Case {
                name: "missing table precedes later unknown name",
                toml: "middleware = [\"static\", \"unknown\"]\n[pool]\nentrypoint = \"w.php\"",
                error: "http.middleware lists \"static\" but [http.static] is missing",
            },
            Case {
                name: "unknown name precedes later missing table",
                toml: "middleware = [\"unknown\", \"static\"]\n[pool]\nentrypoint = \"w.php\"",
                error: "http.middleware entry \"unknown\" is unknown; known middleware: \"static\", \"compress\"",
            },
            Case {
                name: "compress table without listing",
                toml: "[compress]\nmin_size = 512\n[pool]\nentrypoint = \"w.php\"",
                error: "[http.compress] is configured but http.middleware does not list \"compress\"",
            },
        ];
        for case in cases {
            let err = settings_of(case.toml).expect_err(case.name).to_string();
            assert!(err.contains(case.error), "{}: {err}", case.name);
        }
    }

    /// Each refusal names the key or the value it refuses, so the operator can find it in the file.
    #[test]
    fn section_errors_name_the_key() {
        let cases = [
            Case {
                name: "max body size overflows",
                toml: "max_body_size_mb = 17592186044416\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.max_body_size_mb 17592186044416 is too large",
            },
            Case {
                name: "write timeout above the cap",
                toml: "write_timeout_secs = 100000\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.write_timeout_secs 100000 is too large (max 86400)",
            },
            Case {
                name: "keepalive timeout above the cap",
                toml: "keepalive_timeout_secs = 100000\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.keepalive_timeout_secs 100000 is too large (max 86400)",
            },
            Case {
                name: "zero max_files would 413 every file part",
                toml: "[pool]\nentrypoint = \"a.php\"\n[uploads]\nmax_files = 0\n",
                error: "expected a nonzero usize",
            },
            Case {
                name: "uploads under classic mode",
                toml: "[pool]\nentrypoint = \"a.php\"\nmode = \"classic\"\n[uploads]\nmax_files = 4\n",
                error: "http.uploads applies to dispatcher mode only (http.pool.mode = \"classic\")",
            },
            Case {
                name: "uploads under worker mode",
                toml: "[pool]\nentrypoint = \"a.php\"\nmode = \"worker\"\n[uploads]\nmax_files = 4\n",
                error: "http.uploads applies to dispatcher mode only (http.pool.mode = \"worker\")",
            },
            Case {
                name: "sendfile under classic mode",
                toml: "[pool]\nentrypoint = \"a.php\"\nmode = \"classic\"\n[sendfile]\nroot = \"files\"\n",
                error: "http.sendfile applies to dispatcher mode only (http.pool.mode = \"classic\")",
            },
            Case {
                name: "sendfile under worker mode",
                toml: "[pool]\nentrypoint = \"a.php\"\nmode = \"worker\"\n[sendfile]\nroot = \"files\"\n",
                error: "http.sendfile applies to dispatcher mode only (http.pool.mode = \"worker\")",
            },
            Case {
                name: "static without root",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\n",
                error: "http.static.root is required",
            },
            Case {
                name: "static with an empty root",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"\"\n",
                error: "http.static.root is required",
            },
            Case {
                name: "forbid entry without a dot",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"p\"\nforbid = [\"php\"]\n",
                error: "http.static.forbid entries must be extensions with a leading dot (`php`)",
            },
            Case {
                name: "empty forbid entry",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"p\"\nforbid = [\"\"]\n",
                error: "http.static.forbid entries must be extensions with a leading dot (``)",
            },
            Case {
                name: "forbid entry of a dot only",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"p\"\nforbid = [\".\"]\n",
                error: "http.static.forbid entries must be extensions with a leading dot (`.`)",
            },
            Case {
                name: "forbid entry with whitespace",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"p\"\nforbid = [\".php \"]\n",
                error: "http.static.forbid entries must be extensions with a leading dot (`.php `)",
            },
            Case {
                name: "forbid entry with a separator",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"p\"\nforbid = [\"./php\"]\n",
                error: "http.static.forbid entries must be extensions with a leading dot (`./php`)",
            },
            Case {
                name: "unknown static key",
                toml: "[pool]\nentrypoint = \"a.php\"\n[static]\nbogus = 1\n",
                error: "unknown field `bogus`",
            },
        ];
        for case in cases {
            let err = settings_of(case.toml).expect_err(case.name).to_string();
            assert!(err.contains(case.error), "{}: {err}", case.name);
        }
    }

    struct Want {
        listen: &'static str,
        max_body_size: usize,
        sendfile_root: Option<&'static str>,
    }

    /// What `[pool]\nentrypoint = "a.php"` resolves to.
    fn base() -> Want {
        Want {
            listen: "127.0.0.1:8000",
            max_body_size: 8 * 1024 * 1024,
            sendfile_root: Some("/w"),
        }
    }

    struct ResolveCase {
        name: &'static str,
        toml: &'static str,
        want: Want,
    }

    #[test]
    fn section_resolves() {
        let cases = [
            ResolveCase {
                name: "defaults",
                toml: "[pool]\nentrypoint = \"a.php\"\n",
                want: base(),
            },
            ResolveCase {
                name: "tcp listen",
                toml: "listen = \"0.0.0.0:9000\"\n[pool]\nentrypoint = \"a.php\"\n",
                want: Want {
                    listen: "0.0.0.0:9000",
                    ..base()
                },
            },
            ResolveCase {
                name: "port-only listen binds every interface",
                toml: "listen = \":9000\"\n[pool]\nentrypoint = \"a.php\"\n",
                want: Want {
                    listen: "0.0.0.0:9000",
                    ..base()
                },
            },
            ResolveCase {
                name: "unix listen",
                toml: "listen = \"unix:/run/r.sock\"\n[pool]\nentrypoint = \"a.php\"\n",
                want: Want {
                    listen: "unix:/run/r.sock",
                    ..base()
                },
            },
            ResolveCase {
                name: "max body size converts from MB",
                toml: "max_body_size_mb = 2\n[pool]\nentrypoint = \"a.php\"\n",
                want: Want {
                    max_body_size: 2 * 1024 * 1024,
                    ..base()
                },
            },
            ResolveCase {
                name: "sendfile root follows the entrypoint",
                toml: "[pool]\nentrypoint = \"public/index.php\"\n",
                want: Want {
                    sendfile_root: Some("/w/public"),
                    ..base()
                },
            },
            ResolveCase {
                name: "sendfile root resolves against the config dir",
                toml: "[pool]\nentrypoint = \"public/index.php\"\n[sendfile]\nroot = \"assets\"\n",
                want: Want {
                    sendfile_root: Some("/w/assets"),
                    ..base()
                },
            },
            ResolveCase {
                name: "classic mode has no sendfile root",
                toml: "[pool]\nentrypoint = \"public/index.php\"\nmode = \"classic\"\n",
                want: Want {
                    sendfile_root: None,
                    ..base()
                },
            },
        ];
        for case in cases {
            let got = settings_of(case.toml).unwrap_or_else(|e| panic!("{}: {e}", case.name));
            assert_eq!(got.listen.to_string(), case.want.listen, "{}", case.name);
            assert_eq!(got.max_body_size, case.want.max_body_size, "{}", case.name);
            assert_eq!(
                got.sendfile_root.as_deref(),
                case.want.sendfile_root.map(Path::new),
                "{}",
                case.name
            );
        }
    }

    struct UploadsCase {
        name: &'static str,
        toml: &'static str,
        want: Option<Limits>,
    }

    /// The documented `[http.uploads]` defaults.
    fn default_limits() -> Limits {
        Limits {
            dir: std::path::absolute(std::env::temp_dir()).expect("absolute temp dir"),
            max_file_size: 2 * 1024 * 1024,
            max_field_size: 256 * 1024,
            max_files: 20,
            max_parts: 1024,
            max_part_headers: 32,
        }
    }

    /// Every setting resolves with unit conversion and a config-relative dir.
    #[test]
    fn uploads_resolve_in_dispatcher_mode_only() {
        let cases = [
            UploadsCase {
                name: "all settings",
                toml: "[pool]\nentrypoint = \"a.php\"\n[uploads]\ndir = \"spool\"\n\
                       max_file_size_mb = 3\nmax_field_size_kb = 7\nmax_files = 4\n\
                       max_parts = 9\nmax_part_headers = 5\n",
                want: Some(Limits {
                    dir: PathBuf::from("/w/spool"),
                    max_file_size: 3 * 1024 * 1024,
                    max_field_size: 7 * 1024,
                    max_files: 4,
                    max_parts: 9,
                    max_part_headers: 5,
                }),
            },
            UploadsCase {
                name: "field limit above four GiB",
                toml: "max_body_size_mb = 4097\n[pool]\nentrypoint = \"a.php\"\n\
                       [uploads]\nmax_field_size_kb = 4194305\n",
                want: Some(Limits {
                    max_field_size: (1usize << 32) + 1024,
                    ..default_limits()
                }),
            },
            UploadsCase {
                name: "an empty table keeps the defaults",
                toml: "[pool]\nentrypoint = \"a.php\"\n[uploads]\n",
                want: Some(default_limits()),
            },
            UploadsCase {
                name: "no table in dispatcher mode",
                toml: "[pool]\nentrypoint = \"a.php\"\n",
                want: Some(default_limits()),
            },
            UploadsCase {
                name: "no table in classic mode",
                toml: "[pool]\nentrypoint = \"a.php\"\nmode = \"classic\"\n",
                want: None,
            },
        ];
        for case in cases {
            let got = settings_of(case.toml).unwrap_or_else(|e| panic!("{}: {e}", case.name));
            assert_eq!(got.uploads, case.want, "{}", case.name);
        }
    }

    /// The root and forbid list of one static middleware.
    #[derive(Debug, PartialEq)]
    struct StaticSettings {
        root: PathBuf,
        forbid: Vec<String>,
    }

    struct StaticCase {
        name: &'static str,
        toml: &'static str,
        /// The one static middleware; None for no middleware.
        want: Option<StaticSettings>,
    }

    /// The root resolves relative to the config dir like every other path key. The default forbid list is `[".php"]`, which guards the PHP sources. The resolver checks only the shape. The middleware matches suffixes case-insensitively.
    #[test]
    fn static_middleware_resolves() {
        let cases = [
            StaticCase {
                name: "relative root and default forbid",
                toml: "middleware = [\"static\"]\n[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"public\"\n",
                want: Some(StaticSettings {
                    root: "/w/public".into(),
                    forbid: vec![".php".into()],
                }),
            },
            StaticCase {
                name: "absolute root",
                toml: "middleware = [\"static\"]\n[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"/srv/pub\"\n",
                want: Some(StaticSettings {
                    root: "/srv/pub".into(),
                    forbid: vec![".php".into()],
                }),
            },
            StaticCase {
                name: "forbid keeps its case",
                toml: "middleware = [\"static\"]\n[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"p\"\nforbid = [\".PHP\", \".Phtml\"]\n",
                want: Some(StaticSettings {
                    root: "/w/p".into(),
                    forbid: vec![".PHP".into(), ".Phtml".into()],
                }),
            },
            StaticCase {
                name: "empty forbid",
                toml: "middleware = [\"static\"]\n[pool]\nentrypoint = \"a.php\"\n[static]\nroot = \"p\"\nforbid = []\n",
                want: Some(StaticSettings {
                    root: "/w/p".into(),
                    forbid: vec![],
                }),
            },
            StaticCase {
                name: "no middleware",
                toml: "[pool]\nentrypoint = \"a.php\"\n",
                want: None,
            },
        ];
        for case in cases {
            let settings = settings_of(case.toml).unwrap_or_else(|e| panic!("{}: {e}", case.name));
            let got = settings
                .middleware
                .into_iter()
                .find_map(|stage| match stage {
                    Middleware::Static(st) => Some(StaticSettings {
                        root: st.root,
                        forbid: st.forbid,
                    }),
                    Middleware::Compress(_) => None,
                });
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn tls_section_validates_with_http_listen() {
        let cases = [
            Case {
                name: "unix listener rejects http.tls",
                toml: "listen = \"unix:/run/http.sock\"\n[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.tls is not supported on unix listeners",
            },
            Case {
                name: "required client_auth requires client_ca",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\nclient_auth = \"required\"\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.tls.client_ca is required when http.tls.client_auth is \"required\"",
            },
            Case {
                name: "client_ca requires non-none client_auth",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\nclient_ca = \"ca.pem\"\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.tls.client_ca is configured but http.tls.client_auth is \"none\"",
            },
        ];
        for case in cases {
            let err = settings_of(case.toml).expect_err(case.name).to_string();
            assert!(err.contains(case.error), "{}: {err}", case.name);
        }

        let got = settings_of(
            "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[pool]\nentrypoint = \"a.php\"\n",
        )
        .expect("valid http.tls");
        let tls = got.tls.expect("tls settings present");
        assert_eq!(tls.cert, PathBuf::from("/w/s.pem"));
        assert_eq!(tls.key, PathBuf::from("/w/s.key"));
    }

    /// The shipped example is the file users copy, so its `[http]` table must resolve and keep its documented values.
    #[test]
    fn shipped_example_resolves() {
        let file: toml::Table = toml::from_str(include_str!("../../../../examples/rapira.toml"))
            .expect("the example parses");
        let section: Section = file["http"].clone().try_into().expect("[http] parses");
        let http = settings(section, Path::new("/srv/app")).expect("[http] resolves");
        assert_eq!(http.listen.to_string(), "127.0.0.1:8000");
        assert_eq!(
            http.pool.entrypoint,
            Path::new("/srv/app/dispatcher-sync.php")
        );
        assert_eq!(http.pool.mode, Mode::Dispatcher);
        assert_eq!(http.sendfile_root.as_deref(), Some(Path::new("/srv/app")));
    }
}
