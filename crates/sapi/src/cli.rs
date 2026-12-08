use std::ffi::{CStr, CString, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::thread::Builder;

use anyhow::{Context, ensure};

use crate::callbacks::cli_flush;
use crate::engine::{Engine, EngineStartConfig, IniConfig};
use crate::env::PoolEnv;
use crate::{
    RAPIRA_MODE_CLASSIC, SUCCESS, php_request_startup, rapira_cli_execute_script, rapira_eg,
    rapira_request_shutdown, rapira_sg, rapira_thread_end, rapira_thread_start,
};

#[cfg(php84)]
const CLI_HARDCODED_INI: &str = "\
html_errors=0\n\
implicit_flush=1\n\
output_buffering=0\n\
max_execution_time=0\n\
max_input_time=-1\n\
register_argc_argv=1\n";

#[cfg(not(php84))]
const CLI_HARDCODED_INI: &str = "\
html_errors=0\n\
implicit_flush=1\n\
output_buffering=0\n\
max_execution_time=0\n\
max_input_time=-1\n";

/// CLI INI options passed from `rapira php`.
#[derive(Debug, Clone, Default)]
pub struct CliIniConfig {
    pub path: Option<PathBuf>,
    pub ignore_ini: bool,
    pub entries: Vec<String>,
}

/// Formats PHP CLI hardcoded INI defaults and user `-d` directives following `php_ini_builder_define`.
fn build_cli_ini_entries(entries: &[String]) -> anyhow::Result<String> {
    let mut out = String::from(CLI_HARDCODED_INI);
    for raw in entries {
        ensure!(
            !raw.contains(['\0', '\n', '\r']),
            "INI entry contains forbidden NUL or newline characters: {raw:?}"
        );
        if let Some((key, val)) = raw.split_once('=') {
            let key = key.trim();
            ensure!(!key.is_empty(), "empty INI directive key in {raw:?}");
            out.push_str(key);
            out.push('=');
            // Match php_ini_builder_define (main/php_ini_builder.c): quote values whose first byte
            // is interpreted as a comment, operator, or trimmable space in ZEND_INI_SCANNER_NORMAL.
            let quote = val
                .as_bytes()
                .first()
                .is_some_and(|&b| !b.is_ascii_alphanumeric() && b != b'"' && b != b'\'');
            if quote {
                out.push('"');
                out.push_str(val);
                out.push('"');
            } else {
                out.push_str(val);
            }
            out.push('\n');
        } else {
            let key = raw.trim();
            ensure!(!key.is_empty(), "empty INI directive in {raw:?}");
            out.push_str(key);
            out.push_str("=1\n");
        }
    }
    Ok(out)
}

fn cstring_arg(raw: &str, label: &str) -> anyhow::Result<CString> {
    CString::new(raw.as_bytes()).with_context(|| format!("{label} contains a NUL byte"))
}

fn cstring_path(path: &Path, label: &str) -> anyhow::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("{label} path contains a NUL byte"))
}

impl Engine {
    /// Starts TSRM and PHP in CLI mode (`PHP_SAPI === "cli"`).
    pub fn start_cli(
        register: &'static [unsafe extern "C" fn()],
        expected_threads: usize,
        ini: CliIniConfig,
    ) -> anyhow::Result<Self> {
        let expected_threads =
            c_int::try_from(expected_threads).context("too many PHP threads for TSRM")?;
        let entries = build_cli_ini_entries(&ini.entries)?;
        Self::start_inner(EngineStartConfig {
            cli: true,
            register,
            expected_threads,
            opcache_workers: 1,
            disable_timeouts: false,
            timed: true,
            ini: IniConfig::Cli {
                path: ini.path,
                ignore_ini: ini.ignore_ini,
                entries,
            },
        })
    }

    /// Runs `script` once on a dedicated `rapira-main` ZTS thread and returns PHP's exit status byte.
    pub fn run_cli_script(
        &self,
        script: &Path,
        args: &[String],
        io: &tokio::runtime::Handle,
    ) -> anyhow::Result<u8> {
        let script_cstr = cstring_path(script, "script")?;
        let translated = std::fs::canonicalize(script)
            .ok()
            .and_then(|p| cstring_path(&p, "resolved script").ok())
            .unwrap_or_else(|| script_cstr.clone());

        let mut argv_storage = Vec::with_capacity(args.len() + 1);
        argv_storage.push(script_cstr.clone());
        for (i, arg) in args.iter().enumerate() {
            argv_storage.push(cstring_arg(arg, &format!("argument #{i}"))?);
        }

        let ctx = crate::runtime_context();
        let workers = ctx.map_or(&self.workers, |ctx| ctx.workers());
        let default_env = ctx
            .map(|ctx| std::sync::Arc::clone(ctx.default_env()))
            .unwrap_or_else(|| std::sync::Arc::new(PoolEnv::new(&Default::default())));
        let io = io.clone();
        let script_buf = script.to_path_buf();
        let (tx, rx) = mpsc::sync_channel::<i32>(1);

        workers.spawn(
            Builder::new()
                .name("rapira-main".into())
                .stack_size(8 << 20),
            move || {
                let _entered = io.enter();
                let status = run_cli_thread(
                    &script_buf,
                    &script_cstr,
                    &translated,
                    &argv_storage,
                    default_env,
                );
                let _ = tx.send(status);
            },
        )?;

        let status = rx.recv().unwrap_or(1);
        Ok((status & 0xff) as u8)
    }
}

fn run_cli_thread(
    script: &Path,
    script_cstr: &CStr,
    translated: &CStr,
    argv_storage: &[CString],
    default_env: std::sync::Arc<PoolEnv>,
) -> i32 {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: enters TSRM for this CLI thread with CLASSIC mode and no PHP CPU clock.
        unsafe {
            rapira_thread_start(
                RAPIRA_MODE_CLASSIC as c_int,
                null(),
                c"cli".as_ptr(),
                3,
                false,
            )
        };
        let sig_guard =
            crate::watchdog::unblock_all_signals().expect("unblock the CLI PHP thread signals");
        crate::env::enter_pool(default_env);
        crate::context::set_cli_script(script);

        let mut argv_ptrs: Vec<*mut std::os::raw::c_char> =
            argv_storage.iter().map(|s| s.as_ptr().cast_mut()).collect();
        let argc = c_int::try_from(argv_ptrs.len()).unwrap_or(c_int::MAX);

        let status = unsafe {
            let sg = rapira_sg();
            (*sg).request_info.argc = argc;
            (*sg).request_info.argv = argv_ptrs.as_mut_ptr();
            (*sg).request_info.path_translated = translated.as_ptr().cast_mut();

            let started = php_request_startup() == SUCCESS;
            let opened = if started {
                rapira_cli_execute_script(script_cstr.as_ptr())
            } else {
                false
            };
            cli_flush(null_mut());
            let _ = rapira_request_shutdown();
            let exit_status = (*rapira_eg()).exit_status;
            let code = if (!started || !opened) && exit_status == 0 {
                1
            } else {
                exit_status
            };
            (*sg).request_info.argc = 0;
            (*sg).request_info.argv = null_mut();
            (*sg).request_info.path_translated = null_mut();
            code
        };

        drop(sig_guard);
        // SAFETY: matched to `rapira_thread_start` after `rapira_request_shutdown` completed.
        unsafe { rapira_thread_end() };
        status
    }));

    match result {
        Ok(status) => status,
        Err(_) => {
            tracing::error!(target: "rapira", "panic inside CLI PHP worker thread");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_ini_entries_apply_hardcoded_defaults_and_validate_d_flags() {
        struct Case {
            name: &'static str,
            entries: &'static [&'static str],
            want_suffix: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "empty entries emit hardcoded baseline",
                entries: &[],
                want_suffix: Some(""),
            },
            Case {
                name: "key=val, quoted special values, and bare flag entries append cleanly",
                entries: &[
                    "memory_limit=256M",
                    "opcache.jit",
                    "foo = bar",
                    "error_prepend_string=;bar",
                    "error_append_string=!0",
                    "arg_separator.output=&",
                    "allow_url_include=\"1\"",
                ],
                want_suffix: Some(
                    "memory_limit=256M\n\
                     opcache.jit=1\n\
                     foo=\" bar\"\n\
                     error_prepend_string=\";bar\"\n\
                     error_append_string=\"!0\"\n\
                     arg_separator.output=\"&\"\n\
                     allow_url_include=\"1\"\n",
                ),
            },
            Case {
                name: "empty value after equals stays empty",
                entries: &["auto_prepend_file="],
                want_suffix: Some("auto_prepend_file=\n"),
            },
            Case {
                name: "empty key rejects entry",
                entries: &["=value"],
                want_suffix: None,
            },
            Case {
                name: "blank bare directive rejects entry",
                entries: &["   "],
                want_suffix: None,
            },
            Case {
                name: "newline injection in value rejects entry",
                entries: &["memory_limit=128M\nextension=evil.so"],
                want_suffix: None,
            },
            Case {
                name: "carriage return rejects entry",
                entries: &["a=b\rc=d"],
                want_suffix: None,
            },
            Case {
                name: "NUL byte rejects entry",
                entries: &["a=b\0"],
                want_suffix: None,
            },
        ];

        for case in cases {
            let owned: Vec<String> = case.entries.iter().map(|s| (*s).to_string()).collect();
            let got = build_cli_ini_entries(&owned);
            match case.want_suffix {
                Some(suffix) => {
                    let text = got.expect(case.name);
                    assert_eq!(
                        text,
                        format!("{CLI_HARDCODED_INI}{suffix}"),
                        "case: {}",
                        case.name
                    );
                    #[cfg(php84)]
                    assert!(
                        text.contains("register_argc_argv=1\n"),
                        "case: {}",
                        case.name
                    );
                    #[cfg(not(php84))]
                    assert!(!text.contains("register_argc_argv="), "case: {}", case.name);
                }
                None => assert!(got.is_err(), "expected error for case: {}", case.name),
            }
        }
    }
}
