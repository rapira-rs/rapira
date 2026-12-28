use anyhow::bail;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::num::NonZero;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{capped_timeout, opt_path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSettings {
    pub entrypoint: PathBuf,
    pub workers: usize,
    pub mode: Mode,
    /// Requests a worker serves before it recycles its app, with jitter. 0 means no limit.
    pub max_requests: u64,
    /// Consecutive boot failures before the server exits if the pool never served. Zero permits unlimited retries.
    pub max_boot_failures: u32,
    /// Wall-clock limit of one request. The clock starts again at each pull that reaches the intake, even when the pull finds no unit. Time in the intake does not count. Zero disables the limit.
    pub request_terminate_timeout: Duration,
    /// The clock that PHP's `max_execution_time` uses. It has an effect only on Linux with a PHP build that has per-thread execution timers.
    pub execution_clock: ExecutionClock,
    /// Environment values that PHP reads in this pool. A pool value overrides the value from server startup.
    pub env: BTreeMap<String, String>,
}

/// The pool mode of a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Classic,
    Worker,
    Dispatcher,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Classic => "classic",
            Self::Worker => "worker",
            Self::Dispatcher => "dispatcher",
        })
    }
}

/// The clock of PHP's `max_execution_time` in a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionClock {
    /// Wall-clock time. PHP uses this clock for its per-thread timers.
    Wall,
    /// The CPU time of the worker thread.
    Cpu,
}

/// The `pool` table of a plugin. A plugin embeds it by name, because serde does not support `#[serde(flatten)]` together with `deny_unknown_fields`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolSection {
    entrypoint: Option<String>,
    workers: Option<NonZero<usize>>,
    mode: Option<Mode>,
    max_requests: Option<u64>,
    max_boot_failures: Option<u32>,
    request_terminate_timeout_secs: Option<u64>,
    execution_clock: Option<ExecutionClock>,
    env: Option<BTreeMap<String, String>>,
}

fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// `table` is the qualified table of the calling plugin, such as `http.pool`. Every message carries it.
pub fn resolve_pool(section: PoolSection, table: &str, dir: &Path) -> anyhow::Result<PoolSettings> {
    let workers = section.workers.map_or_else(default_workers, NonZero::get);

    let mode = section.mode.unwrap_or(Mode::Dispatcher);

    let Some(entrypoint) = opt_path(dir, section.entrypoint.as_deref())? else {
        bail!("{table}.entrypoint is required");
    };

    let env = section.env.unwrap_or_default();
    for (name, value) in &env {
        if name.is_empty() || name.contains(['=', '\0']) {
            bail!("{table}.env name {name:?} is empty or contains '=' or NUL");
        }
        if value.contains('\0') {
            bail!("{table}.env.{name} contains NUL");
        }
    }

    Ok(PoolSettings {
        entrypoint,
        workers,
        mode,
        max_requests: section.max_requests.unwrap_or(0),
        max_boot_failures: section.max_boot_failures.unwrap_or(5),
        request_terminate_timeout: capped_timeout(
            table,
            "request_terminate_timeout_secs",
            section.request_terminate_timeout_secs.unwrap_or(0),
        )?,
        execution_clock: section.execution_clock.unwrap_or(ExecutionClock::Wall),
        env,
    })
}

/// `table` is the pool table that names the entrypoint, for the error text.
pub fn check_entrypoint(table: &str, entrypoint: &Path) -> anyhow::Result<()> {
    if let Some(res) = rapira_bundle::vfs_stat(entrypoint) {
        let meta = res.map_err(|e| {
            anyhow::anyhow!(
                "{table}.entrypoint {} is not readable: {e}",
                entrypoint.display()
            )
        })?;
        anyhow::ensure!(
            !meta.is_dir && !meta.is_symlink,
            "{table}.entrypoint {} is not a regular file",
            entrypoint.display()
        );
        return Ok(());
    }
    // The entrypoint is fixed for the pool's lifetime, so one open at boot covers every request.
    // O_NONBLOCK prevents blocking when the path is a FIFO with no writer.
    // The open proves read permission; the metadata check rejects non-regular files.
    let meta = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(entrypoint)
        .and_then(|f| f.metadata())
        .map_err(|e| {
            anyhow::anyhow!(
                "{table}.entrypoint {} is not readable: {e}",
                entrypoint.display()
            )
        })?;
    anyhow::ensure!(
        meta.is_file(),
        "{table}.entrypoint {} is not a regular file",
        entrypoint.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pool of `toml` under the table name the http plugin passes.
    fn pool(toml: &str) -> anyhow::Result<PoolSettings> {
        let section: PoolSection = toml::from_str(toml)?;
        resolve_pool(section, "http.pool", Path::new("/w"))
    }

    /// Pool settings for `entrypoint = "a.php"` and `workers = 4`.
    fn base() -> PoolSettings {
        PoolSettings {
            entrypoint: PathBuf::from("/w/a.php"),
            workers: 4,
            mode: Mode::Dispatcher,
            max_requests: 0,
            max_boot_failures: 5,
            request_terminate_timeout: Duration::ZERO,
            execution_clock: ExecutionClock::Wall,
            env: BTreeMap::new(),
        }
    }

    /// Every message carries the caller's table, so a second pool reports its own keys.
    #[test]
    fn resolve_pool_prefixes_errors_with_the_table() {
        let err = resolve_pool(PoolSection::default(), "grpc.pool", Path::new("/w"))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "grpc.pool.entrypoint is required");
    }

    struct Case {
        name: &'static str,
        toml: &'static str,
        want: PoolSettings,
    }

    #[test]
    fn pool_keys_resolve() {
        let cases = [
            Case {
                name: "defaults",
                toml: "entrypoint = \"a.php\"\nworkers = 4\n",
                want: base(),
            },
            Case {
                name: "entrypoint resolves against the config dir",
                toml: "entrypoint = \"public/index.php\"\nworkers = 4\n",
                want: PoolSettings {
                    entrypoint: PathBuf::from("/w/public/index.php"),
                    ..base()
                },
            },
            Case {
                name: "max requests",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nmax_requests = 500\n",
                want: PoolSettings {
                    max_requests: 500,
                    ..base()
                },
            },
            Case {
                name: "max boot failures",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nmax_boot_failures = 2\n",
                want: PoolSettings {
                    max_boot_failures: 2,
                    ..base()
                },
            },
            Case {
                name: "env table",
                toml: "entrypoint = \"a.php\"\nworkers = 4\n[env]\nAPP_ENV = \"prod\"\nPOOL_EMPTY = \"\"\n",
                want: PoolSettings {
                    env: BTreeMap::from([
                        ("APP_ENV".to_owned(), "prod".to_owned()),
                        ("POOL_EMPTY".to_owned(), String::new()),
                    ]),
                    ..base()
                },
            },
            Case {
                name: "classic mode",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nmode = \"classic\"\n",
                want: PoolSettings {
                    mode: Mode::Classic,
                    ..base()
                },
            },
            Case {
                name: "worker mode",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nmode = \"worker\"\n",
                want: PoolSettings {
                    mode: Mode::Worker,
                    ..base()
                },
            },
            Case {
                name: "dispatcher mode",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nmode = \"dispatcher\"\n",
                want: base(),
            },
            Case {
                name: "wall execution clock",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nexecution_clock = \"wall\"\n",
                want: base(),
            },
            Case {
                name: "cpu execution clock",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nexecution_clock = \"cpu\"\n",
                want: PoolSettings {
                    execution_clock: ExecutionClock::Cpu,
                    ..base()
                },
            },
            Case {
                name: "request timeout at the cap",
                toml: "entrypoint = \"a.php\"\nworkers = 4\nrequest_terminate_timeout_secs = 86400\n",
                want: PoolSettings {
                    request_terminate_timeout: Duration::from_secs(86_400),
                    ..base()
                },
            },
        ];
        for case in cases {
            let got = pool(case.toml).unwrap_or_else(|e| panic!("{}: {e}", case.name));
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    struct ErrCase {
        name: &'static str,
        toml: &'static str,
        error: &'static str,
    }

    #[test]
    fn pool_errors_name_the_key() {
        let cases = [
            ErrCase {
                name: "empty entrypoint",
                toml: "entrypoint = \"\"\n",
                error: "http.pool.entrypoint is required",
            },
            ErrCase {
                name: "no entrypoint",
                toml: "",
                error: "http.pool.entrypoint is required",
            },
            ErrCase {
                name: "zero workers",
                toml: "entrypoint = \"a.php\"\nworkers = 0\n",
                error: "expected a nonzero usize",
            },
            ErrCase {
                name: "request timeout above the cap",
                toml: "entrypoint = \"a.php\"\nrequest_terminate_timeout_secs = 100000\n",
                error: "http.pool.request_terminate_timeout_secs 100000 is too large (max 86400)",
            },
            ErrCase {
                name: "negative max boot failures",
                toml: "entrypoint = \"a.php\"\nmax_boot_failures = -1\n",
                error: "invalid value: integer `-1`, expected u32",
            },
            ErrCase {
                name: "empty env name",
                toml: "entrypoint = \"a.php\"\n[env]\n\"\" = \"x\"\n",
                error: "http.pool.env name \"\" is empty or contains '=' or NUL",
            },
            ErrCase {
                name: "equals sign in an env name",
                toml: "entrypoint = \"a.php\"\n[env]\n\"A=B\" = \"x\"\n",
                error: "http.pool.env name \"A=B\" is empty or contains '=' or NUL",
            },
            ErrCase {
                name: "NUL in an env name",
                toml: "entrypoint = \"a.php\"\n[env]\n\"A\\u0000\" = \"x\"\n",
                error: "http.pool.env name \"A\\0\" is empty or contains '=' or NUL",
            },
            ErrCase {
                name: "NUL in an env value",
                toml: "entrypoint = \"a.php\"\n[env]\nA = \"x\\u0000\"\n",
                error: "http.pool.env.A contains NUL",
            },
            ErrCase {
                name: "integer env value",
                toml: "entrypoint = \"a.php\"\n[env]\nPORT = 8080\n",
                error: "invalid type: integer `8080`, expected a string",
            },
            ErrCase {
                name: "unknown mode",
                toml: "entrypoint = \"a.php\"\nmode = \"async\"\n",
                error: "unknown variant `async`",
            },
            ErrCase {
                name: "unknown execution clock",
                toml: "entrypoint = \"a.php\"\nexecution_clock = \"monotonic\"\n",
                error: "unknown variant `monotonic`",
            },
            ErrCase {
                name: "unknown key",
                toml: "bogus = 1\n",
                error: "unknown field `bogus`",
            },
        ];
        for case in cases {
            let err = pool(case.toml).expect_err(case.name).to_string();
            assert!(err.contains(case.error), "{}: {err}", case.name);
        }
    }
}
