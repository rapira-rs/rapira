use anyhow::{Context, bail};
use rapira_config::{LogSettings, ServerSection, ServerSettings, resolve_log, resolve_server};
use serde::Deserialize;
use std::path::Path;

/// Bundled KV drivers registered with `[kv]`.
const KV_DRIVERS: &[&dyn rapira_kv_driver::KvDriverFactory] = &[
    &rapira_kv_memory::MemoryDriverFactory,
    &rapira_kv_redis::RedisDriverFactory,
];

/// The shape of `rapira.toml`: one table per plugin and the shared tables.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileConfig {
    pub(crate) http: Option<rapira_http::config::Section>,
    pub(crate) grpc: Option<rapira_grpc::config::Section>,
    pub(crate) kv: Option<rapira_kv::config::Section>,
    pub(crate) observability: Option<rapira_observability::config::Section>,
    pub(crate) otel: Option<rapira_otel::config::Section>,
    #[serde(default)]
    pub(crate) server: ServerSection,
    #[serde(default)]
    pub(crate) log: LogSettings,
}

impl FileConfig {
    pub(crate) fn has_plugin(&self) -> bool {
        self.http.is_some() || self.grpc.is_some()
    }
}

#[derive(Debug)]
pub struct Settings {
    pub http: Option<rapira_http::config::Settings>,
    pub grpc: Option<rapira_grpc::config::Settings>,
    pub kv: Option<rapira_kv::config::Settings>,
    pub observability: Option<rapira_observability::config::Settings>,
    pub otel: Option<rapira_otel::config::Settings>,
    pub server: ServerSettings,
    pub log: LogSettings,
}

pub(crate) fn load_file_config(path: &Path) -> anyhow::Result<FileConfig> {
    let text = rapira_bundle::read_to_string(path)
        .with_context(|| format!("reading config file {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing config file {}", path.display()))
}

pub fn resolve(path: &Path) -> anyhow::Result<Settings> {
    let file = load_file_config(path)?;
    // The parent of a bare file name is empty. `absolute` keeps symlinks, so a config under a switched `current` link resolves against that link.
    let path = std::path::absolute(path)
        .with_context(|| format!("resolving config file {}", path.display()))?;
    let dir = path.parent().unwrap_or(Path::new("/"));
    settings(file, dir)
}

pub(crate) fn settings(file: FileConfig, dir: &Path) -> anyhow::Result<Settings> {
    if !file.has_plugin() {
        bail!("no plugin configured: add an [http] or a [grpc] table");
    }
    let http = file
        .http
        .map(|section| rapira_http::config::resolve(section, dir))
        .transpose()?;
    let grpc = file
        .grpc
        .map(|section| rapira_grpc::config::resolve(section, dir))
        .transpose()?;
    let kv = file
        .kv
        .map(|section| rapira_kv::config::resolve(section, dir, KV_DRIVERS))
        .transpose()?;
    let observability = file
        .observability
        .map(|section| rapira_observability::config::resolve(section, dir))
        .transpose()?;
    let otel = rapira_otel::config::resolve(file.otel)?;
    let server = resolve_server(file.server, dir)?;
    let log = resolve_log(file.log)?;

    Ok(Settings {
        http,
        grpc,
        kv,
        observability,
        otel,
        server,
        log,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Case {
        name: &'static str,
        toml: &'static str,
        /// None for a file that parses.
        error: Option<&'static str>,
    }

    /// The pool belongs to its plugin. A top-level table names no plugin, so it must fail at parse time.
    #[test]
    fn file_tables_parse() {
        let cases = [
            Case {
                name: "top-level pool table",
                toml: "[pool]\nentrypoint = \"a.php\"\n",
                error: Some("unknown field `pool`"),
            },
            Case {
                name: "unknown table",
                toml: "[nope]\nx = 1\n",
                error: Some("unknown field `nope`"),
            },
            Case {
                name: "pool under http",
                toml: "[http.pool]\nentrypoint = \"a.php\"\n",
                error: None,
            },
            Case {
                name: "both plugin tables",
                toml: "[http.pool]\nentrypoint = \"a.php\"\n\
                       [grpc]\ndescriptor_set = \"a.binpb\"\n[grpc.pool]\nentrypoint = \"g.php\"\n",
                error: None,
            },
            Case {
                name: "observability table",
                toml: "[http.pool]\nentrypoint = \"a.php\"\n[observability]\nlisten = \"127.0.0.1:9180\"\n[observability.metrics]\n",
                error: None,
            },
            Case {
                name: "probes table",
                toml: "[http.pool]\nentrypoint = \"a.php\"\n[observability]\nlisten = \"127.0.0.1:9180\"\n[observability.probes]\n",
                error: None,
            },
            Case {
                name: "observability keep-alive key",
                toml: "[observability]\nlisten = \":9180\"\nkeepalive_timeout_secs = 5\n[observability.metrics]\n",
                error: None,
            },
            Case {
                name: "observability table without listen",
                toml: "[observability]\n",
                error: Some("missing field `listen`"),
            },
            Case {
                name: "unknown key in the observability table",
                toml: "[observability]\nlisten = \":9180\"\npath = \"/m\"\n[observability.metrics]\n",
                error: Some("unknown field `path`"),
            },
            Case {
                name: "unknown key in the metrics sub-table",
                toml: "[observability]\nlisten = \":9180\"\n[observability.metrics]\npath = \"/m\"\n",
                error: Some("unknown field `path`"),
            },
            Case {
                name: "unknown key in the probes sub-table",
                toml: "[observability]\nlisten = \":9180\"\n[observability.probes]\npath = \"/p\"\n",
                error: Some("unknown field `path`"),
            },
            Case {
                name: "empty otel table",
                toml: "[http.pool]\nentrypoint = \"a.php\"\n[otel]\n",
                error: None,
            },
            Case {
                name: "unknown key in the otel table",
                toml: "[http.pool]\nentrypoint = \"a.php\"\n[otel]\nbogus = 1\n",
                error: Some("unknown field `bogus`"),
            },
            Case {
                name: "shipped example",
                toml: include_str!("../examples/rapira.toml"),
                error: None,
            },
        ];
        for case in cases {
            let got = toml::from_str::<FileConfig>(case.toml);
            match (got, case.error) {
                (Ok(_), None) => {}
                (Err(err), Some(want)) => {
                    let err = err.to_string();
                    assert!(err.contains(want), "{}: {err}", case.name);
                }
                (got, _) => panic!("{}: unexpected {got:?}", case.name),
            }
        }
    }

    #[test]
    fn a_file_without_a_plugin_table_is_refused() {
        struct Case {
            name: &'static str,
            toml: &'static str,
        }
        let cases = [
            Case {
                name: "log table only",
                toml: "[log]\nlevel = \"info\"\n",
            },
            Case {
                name: "observability table only",
                toml: "[observability]\nlisten = \"127.0.0.1:9180\"\n[observability.metrics]\n",
            },
            Case {
                name: "otel table only",
                toml: "[otel]\n",
            },
            Case {
                name: "kv table only",
                toml: "[kv.cache]\ndriver = \"memory\"\n",
            },
        ];
        for case in cases {
            let file: FileConfig = toml::from_str(case.toml).unwrap();
            let err = settings(file, Path::new("/w")).unwrap_err().to_string();
            assert_eq!(
                err, "no plugin configured: add an [http] or a [grpc] table",
                "{}",
                case.name
            );
        }
    }
}
