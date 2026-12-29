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

/// Caps `http.http2.header_list_limit_bytes` at 16 MiB to match the `h2` default limit.
const MAX_H2_HEADER_LIST_BYTES: u32 = 16 * 1024 * 1024;
const MAX_H2_CONCURRENT_STREAMS: u32 = 1024;
const DEFAULT_H2_CONCURRENT_STREAMS: u32 = 100;
const DEFAULT_H2_HEADER_LIST_BYTES: u32 = 65_536;
const DEFAULT_H2_KEEPALIVE_INTERVAL_SECS: u64 = 10;
const DEFAULT_H2_KEEPALIVE_TIMEOUT_SECS: u64 = 10;
const MAX_H3_CONCURRENT_STREAMS: u32 = 1024;
const MAX_H3_HEADER_LIST_BYTES: u32 = 16 * 1024 * 1024;
const DEFAULT_H3_CONCURRENT_STREAMS: u32 = 100;
const DEFAULT_H3_HEADER_LIST_BYTES: u32 = 65_536;
const DEFAULT_H3_IDLE_TIMEOUT_SECS: u64 = 60;
const DEFAULT_H3_ALT_SVC_MAX_AGE_SECS: u64 = 86_400;
const MAX_H3_ALT_SVC_MAX_AGE_SECS: u64 = 31_536_000;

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
    pub http2: Option<Http2Section>,
    pub http3: Option<Http3Section>,
    pub uploads: Option<UploadsSection>,
    pub sendfile: Option<SendfileSection>,
    #[serde(default)]
    pub middleware: Vec<String>,
    pub r#static: Option<static_files::Section>,
    pub compress: Option<compress::Section>,
    #[serde(default)]
    pub pool: PoolSection,
}

/// The `[http.http2]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http2Section {
    pub h2c: Option<bool>,
    pub concurrent_streams_limit: Option<NonZero<u32>>,
    pub header_list_limit_bytes: Option<NonZero<u32>>,
    pub keepalive_interval_secs: Option<u64>,
    pub keepalive_timeout_secs: Option<u64>,
}

/// Validated HTTP/2 settings for `[http.http2]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Http2Settings {
    pub h2c: bool,
    pub concurrent_streams_limit: u32,
    pub header_list_limit_bytes: u32,
    pub keepalive_interval: Duration,
    pub keepalive_timeout: Duration,
}

/// The `[http.http3]` table (experimental while `h3` is `0.0.x`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http3Section {
    pub listen: Option<String>,
    pub alt_svc_port: Option<NonZero<u16>>,
    pub alt_svc_max_age_secs: Option<u64>,
    pub concurrent_streams_limit: Option<NonZero<u32>>,
    pub header_list_limit_bytes: Option<NonZero<u32>>,
    pub idle_timeout_secs: Option<u64>,
}

/// Validated HTTP/3 settings for `[http.http3]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Http3Settings {
    /// Optional UDP listen override. None binds the same socket address as the bound TCP listener.
    pub listen: Option<SocketAddr>,
    pub alt_svc_port: Option<NonZero<u16>>,
    pub alt_svc_max_age_secs: u64,
    pub concurrent_streams_limit: u32,
    pub header_list_limit_bytes: u32,
    pub idle_timeout: Duration,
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
    pub http2: Option<Http2Settings>,
    pub http3: Option<Http3Settings>,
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

/// Check the entrypoint, sendfile root, and static root before the server starts.
pub fn resolve(section: Section, dir: &Path) -> Result<Settings> {
    let settings = settings(section, dir)?;
    check_entrypoint("http.pool", &settings.pool.entrypoint)?;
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
    let http2 = section
        .http2
        .map(|h2| resolve_http2(h2, tls.is_some()))
        .transpose()?;
    let http3 = section
        .http3
        .map(|h3| resolve_http3(h3, dir, tls.is_some()))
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
        http2,
        http3,
        uploads,
        sendfile_root,
        middleware,
        pool,
    })
}

fn resolve_http2(section: Http2Section, has_tls: bool) -> Result<Http2Settings> {
    let h2c = section.h2c.unwrap_or(false);
    if !has_tls && !h2c {
        bail!("[http.http2] requires [http.tls] or http.http2.h2c = true");
    }
    if has_tls && h2c {
        bail!("http.http2.h2c cannot be enabled together with [http.tls]");
    }
    let concurrent_streams_limit = section
        .concurrent_streams_limit
        .map_or(DEFAULT_H2_CONCURRENT_STREAMS, NonZero::get);
    ensure!(
        concurrent_streams_limit <= MAX_H2_CONCURRENT_STREAMS,
        "http.http2.concurrent_streams_limit {concurrent_streams_limit} is too large (max {MAX_H2_CONCURRENT_STREAMS})"
    );
    let header_list_limit_bytes = section
        .header_list_limit_bytes
        .map_or(DEFAULT_H2_HEADER_LIST_BYTES, NonZero::get);
    ensure!(
        header_list_limit_bytes <= MAX_H2_HEADER_LIST_BYTES,
        "http.http2.header_list_limit_bytes {header_list_limit_bytes} is too large (max {MAX_H2_HEADER_LIST_BYTES})"
    );
    let keepalive_interval = nonzero_timeout(
        "http.http2",
        "keepalive_interval_secs",
        section
            .keepalive_interval_secs
            .unwrap_or(DEFAULT_H2_KEEPALIVE_INTERVAL_SECS),
    )?;
    let keepalive_timeout = nonzero_timeout(
        "http.http2",
        "keepalive_timeout_secs",
        section
            .keepalive_timeout_secs
            .unwrap_or(DEFAULT_H2_KEEPALIVE_TIMEOUT_SECS),
    )?;
    Ok(Http2Settings {
        h2c,
        concurrent_streams_limit,
        header_list_limit_bytes,
        keepalive_interval,
        keepalive_timeout,
    })
}

fn resolve_http3(section: Http3Section, dir: &Path, has_tls: bool) -> Result<Http3Settings> {
    if !has_tls {
        bail!("[http.http3] requires [http.tls]");
    }
    let listen = match section.listen.as_deref() {
        Some(raw) => match rapira_config::parse_required_listen(dir, "http.http3", raw)? {
            ListenAddr::Tcp(addr) => Some(addr),
            ListenAddr::Unix(_) => bail!("http.http3.listen does not support unix sockets"),
        },
        None => None,
    };
    let alt_svc_max_age_secs = section
        .alt_svc_max_age_secs
        .unwrap_or(DEFAULT_H3_ALT_SVC_MAX_AGE_SECS);
    ensure!(
        alt_svc_max_age_secs <= MAX_H3_ALT_SVC_MAX_AGE_SECS,
        "http.http3.alt_svc_max_age_secs {alt_svc_max_age_secs} is too large (max {MAX_H3_ALT_SVC_MAX_AGE_SECS})"
    );
    let concurrent_streams_limit = section
        .concurrent_streams_limit
        .map_or(DEFAULT_H3_CONCURRENT_STREAMS, NonZero::get);
    ensure!(
        concurrent_streams_limit <= MAX_H3_CONCURRENT_STREAMS,
        "http.http3.concurrent_streams_limit {concurrent_streams_limit} is too large (max {MAX_H3_CONCURRENT_STREAMS})"
    );
    let header_list_limit_bytes = section
        .header_list_limit_bytes
        .map_or(DEFAULT_H3_HEADER_LIST_BYTES, NonZero::get);
    ensure!(
        header_list_limit_bytes <= MAX_H3_HEADER_LIST_BYTES,
        "http.http3.header_list_limit_bytes {header_list_limit_bytes} is too large (max {MAX_H3_HEADER_LIST_BYTES})"
    );
    let idle_timeout = nonzero_timeout(
        "http.http3",
        "idle_timeout_secs",
        section
            .idle_timeout_secs
            .unwrap_or(DEFAULT_H3_IDLE_TIMEOUT_SECS),
    )?;
    Ok(Http3Settings {
        listen,
        alt_svc_port: section.alt_svc_port,
        alt_svc_max_age_secs,
        concurrent_streams_limit,
        header_list_limit_bytes,
        idle_timeout,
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

        let alpn: &[&[u8]] = if settings.http2.is_some() {
            &[b"h2", b"http/1.1"]
        } else {
            &[b"http/1.1"]
        };
        let tls = settings
            .tls
            .as_ref()
            .map(|t| rapira_net::tls::TlsAcceptor::from_settings(t, alpn))
            .transpose()
            .context("plugin http: prepare failed")?;
        // The spool sweep ends before the listener opens.
        let uploads = settings
            .uploads
            .map(Uploads::prepare)
            .transpose()
            .context("plugin http: prepare failed")?;
        let prepared = rapira_net::bind(&settings.listen).context("plugin http: prepare failed")?;
        let (prepared_h3, alt_svc) = match &settings.http3 {
            Some(h3_settings) => {
                let tls_settings = settings
                    .tls
                    .as_ref()
                    .expect("resolve_http3 requires [http.tls]");
                let tcp_addr = match prepared.addr() {
                    ListenAddr::Tcp(addr) => *addr,
                    ListenAddr::Unix(_) => unreachable!("http.tls rejects unix listeners"),
                };
                let udp_target = h3_settings.listen.unwrap_or(tcp_addr);
                let (prepared_h3, alt_svc) = crate::drivers::h3::prepare(
                    tls_settings,
                    h3_settings,
                    udp_target,
                    settings.max_body_size,
                )
                .context("plugin http: prepare failed")?;
                tracing::info!(
                    target: "http",
                    "listening on {} (HTTP/3 UDP)",
                    prepared_h3.addr()
                );
                (Some(prepared_h3), alt_svc)
            }
            None => (None, None),
        };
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
            http2: settings.http2,
            http3: settings.http3,
            alt_svc,
            middleware: MiddlewareChain::new(middleware),
            uploads,
            sendfile_root: settings.sendfile_root,
        };
        tracing::info!(target: "http", "listening on {}", prepared.addr());
        Ok(Self {
            config,
            prepared,
            prepared_h3,
        })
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

    #[test]
    fn http2_section_validates_and_resolves_defaults() {
        let cases = [
            Case {
                name: "http2 requires tls or h2c",
                toml: "[http2]\n[pool]\nentrypoint = \"a.php\"\n",
                error: "[http.http2] requires [http.tls] or http.http2.h2c = true",
            },
            Case {
                name: "http2 rejects h2c together with tls",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http2]\nh2c = true\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http2.h2c cannot be enabled together with [http.tls]",
            },
            Case {
                name: "http2 rejects header_list_limit_bytes above cap",
                toml: "[http2]\nh2c = true\nheader_list_limit_bytes = 16777217\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http2.header_list_limit_bytes 16777217 is too large (max 16777216)",
            },
            Case {
                name: "http2 rejects zero keepalive_interval_secs",
                toml: "[http2]\nh2c = true\nkeepalive_interval_secs = 0\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http2.keepalive_interval_secs must be at least 1",
            },
            Case {
                name: "http2 rejects zero keepalive_timeout_secs",
                toml: "[http2]\nh2c = true\nkeepalive_timeout_secs = 0\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http2.keepalive_timeout_secs must be at least 1",
            },
            Case {
                name: "http2 rejects concurrent_streams_limit above cap",
                toml: "[http2]\nh2c = true\nconcurrent_streams_limit = 1025\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http2.concurrent_streams_limit 1025 is too large (max 1024)",
            },
            Case {
                name: "http2 rejects zero concurrent_streams_limit",
                toml: "[http2]\nh2c = true\nconcurrent_streams_limit = 0\n[pool]\nentrypoint = \"a.php\"\n",
                error: "expected a nonzero u32",
            },
            Case {
                name: "http2 rejects unknown key",
                toml: "[http2]\nh2c = true\nbogus = 1\n[pool]\nentrypoint = \"a.php\"\n",
                error: "unknown field `bogus`",
            },
        ];
        for case in cases {
            let err = settings_of(case.toml).expect_err(case.name).to_string();
            assert!(err.contains(case.error), "{}: {err}", case.name);
        }

        let with_tls = settings_of(
            "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http2]\n[pool]\nentrypoint = \"a.php\"\n",
        )
        .expect("http2 with tls");
        assert_eq!(
            with_tls.http2,
            Some(Http2Settings {
                h2c: false,
                concurrent_streams_limit: 100,
                header_list_limit_bytes: 65_536,
                keepalive_interval: Duration::from_secs(10),
                keepalive_timeout: Duration::from_secs(10),
            })
        );

        let unix_h2c = settings_of(
            "listen = \"unix:/run/http.sock\"\n[http2]\nh2c = true\nconcurrent_streams_limit = 32\nheader_list_limit_bytes = 16777216\nkeepalive_interval_secs = 5\nkeepalive_timeout_secs = 7\n[pool]\nentrypoint = \"a.php\"\n",
        )
        .expect("unix h2c");
        assert_eq!(
            unix_h2c.http2,
            Some(Http2Settings {
                h2c: true,
                concurrent_streams_limit: 32,
                header_list_limit_bytes: 16_777_216,
                keepalive_interval: Duration::from_secs(5),
                keepalive_timeout: Duration::from_secs(7),
            })
        );

        let tls_only = settings_of(
            "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[pool]\nentrypoint = \"a.php\"\n",
        )
        .expect("tls without http2");
        assert!(tls_only.http2.is_none());
        assert!(tls_only.http3.is_none());
    }

    #[test]
    fn http3_section_validates_and_resolves_defaults() {
        let cases = [
            Case {
                name: "http3 requires tls",
                toml: "[http3]\n[pool]\nentrypoint = \"a.php\"\n",
                error: "[http.http3] requires [http.tls]",
            },
            Case {
                name: "http3 rejects unix listen override",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nlisten = \"unix:/tmp/h3.sock\"\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http3.listen does not support unix sockets",
            },
            Case {
                name: "http3 rejects zero alt_svc_port",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nalt_svc_port = 0\n[pool]\nentrypoint = \"a.php\"\n",
                error: "expected a nonzero u16",
            },
            Case {
                name: "http3 rejects alt_svc_max_age_secs above cap",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nalt_svc_max_age_secs = 31536001\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http3.alt_svc_max_age_secs 31536001 is too large (max 31536000)",
            },
            Case {
                name: "http3 rejects concurrent_streams_limit above cap",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nconcurrent_streams_limit = 1025\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http3.concurrent_streams_limit 1025 is too large (max 1024)",
            },
            Case {
                name: "http3 rejects zero concurrent_streams_limit",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nconcurrent_streams_limit = 0\n[pool]\nentrypoint = \"a.php\"\n",
                error: "expected a nonzero u32",
            },
            Case {
                name: "http3 rejects header_list_limit_bytes above cap",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nheader_list_limit_bytes = 16777217\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http3.header_list_limit_bytes 16777217 is too large (max 16777216)",
            },
            Case {
                name: "http3 rejects zero idle_timeout_secs",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nidle_timeout_secs = 0\n[pool]\nentrypoint = \"a.php\"\n",
                error: "http.http3.idle_timeout_secs must be at least 1",
            },
            Case {
                name: "http3 rejects unknown key",
                toml: "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nbogus = 1\n[pool]\nentrypoint = \"a.php\"\n",
                error: "unknown field `bogus`",
            },
        ];
        for case in cases {
            let err = settings_of(case.toml).expect_err(case.name).to_string();
            assert!(err.contains(case.error), "{}: {err}", case.name);
        }

        let defaults = settings_of(
            "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\n[pool]\nentrypoint = \"a.php\"\n",
        )
        .expect("http3 defaults");
        assert_eq!(
            defaults.http3,
            Some(Http3Settings {
                listen: None,
                alt_svc_port: None,
                alt_svc_max_age_secs: 86_400,
                concurrent_streams_limit: 100,
                header_list_limit_bytes: 65_536,
                idle_timeout: Duration::from_secs(60),
            })
        );

        let custom = settings_of(
            "[tls]\ncert = \"s.pem\"\nkey = \"s.key\"\n[http3]\nlisten = \":8443\"\nalt_svc_port = 443\nalt_svc_max_age_secs = 0\nconcurrent_streams_limit = 64\nheader_list_limit_bytes = 32768\nidle_timeout_secs = 15\n[pool]\nentrypoint = \"a.php\"\n",
        )
        .expect("http3 custom");
        assert_eq!(
            custom.http3,
            Some(Http3Settings {
                listen: Some(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8443))),
                alt_svc_port: NonZero::new(443),
                alt_svc_max_age_secs: 0,
                concurrent_streams_limit: 64,
                header_list_limit_bytes: 32_768,
                idle_timeout: Duration::from_secs(15),
            })
        );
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
