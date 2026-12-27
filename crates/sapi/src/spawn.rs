use std::ffi::c_int;
use std::os::unix::ffi::OsStrExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

use anyhow::{Context, ensure};

use crate::{
    RAPIRA_BAILOUT, RAPIRA_MODE_CLASSIC, rapira_are_timeouts_disabled, rapira_cg,
    rapira_clear_had_fatal, rapira_disable_execution_timeout, rapira_has_execution_timers,
    rapira_request_shutdown, rapira_sg, rapira_take_had_fatal, rapira_thread_end,
    rapira_thread_start,
};

/// Configuration for a secondary ZTS PHP thread spawned inside `rapira serve`.
#[derive(Debug, Clone)]
pub struct PhpThreadConfig {
    /// OS thread name and internal TSRM thread label.
    pub name: String,
    /// PHP script path (disk or embedded `rapira pack` VFS) run on each cycle.
    pub script: PathBuf,
}

/// Control decision returned by [`spawn_php_thread`] cycle callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleAction {
    /// Continue to the next request cycle.
    Continue,
    /// Leave the cycle loop and end the ZTS PHP thread.
    Stop,
}

fn secondary_thread_timers_ok(has_pools: bool, has_timers: bool, timeouts_disabled: bool) -> bool {
    !has_pools || has_timers || timeouts_disabled
}

/// Spawns a caller-owned secondary ZTS PHP thread tracked until exit by [`crate::Engine::drop`].
///
/// Runs untimed script cycles inside `rapira serve` and supports both disk and embedded
/// `rapira pack` VFS entrypoints.
pub fn spawn_php_thread(
    config: PhpThreadConfig,
    on_cycle_start: impl FnMut() -> CycleAction + Send + 'static,
    on_cycle_end: impl FnMut(bool) -> CycleAction + Send + 'static,
) -> anyhow::Result<JoinHandle<()>> {
    ensure!(!config.name.is_empty(), "thread name must not be empty");
    ensure!(
        !config.name.contains('\0'),
        "thread name must not contain NUL bytes"
    );
    ensure!(
        !config.script.as_os_str().as_bytes().contains(&0),
        "script path must not contain NUL bytes"
    );

    let ctx = crate::runtime_context().context("host runtime context is not initialized")?;
    ensure!(
        secondary_thread_timers_ok(
            ctx.has_pools(),
            unsafe { rapira_has_execution_timers() },
            unsafe { rapira_are_timeouts_disabled() },
        ),
        "secondary PHP threads require per-thread execution timers when a single-worker pool is active"
    );
    let default_env = Arc::clone(ctx.default_env());
    let io = ctx.io().clone();
    let PhpThreadConfig { name, script } = config;
    let thread_name = name.clone();
    // Zend sets the PHP call stack limit from the thread stack size. 8 MiB matches start_pool and run_cli_script.
    let builder = Builder::new().name(name.clone()).stack_size(8 << 20);

    ctx.workers()
        .spawn_handle(builder, move || {
            let _entered = io.enter();
            // SAFETY: MINIT completed before `RuntimeContext` was published, and `name` stays live past `rapira_thread_end`.
            unsafe {
                rapira_thread_start(
                    RAPIRA_MODE_CLASSIC as c_int,
                    null(),
                    name.as_ptr().cast(),
                    name.len(),
                    false,
                );
                // Disable timeouts in this thread's private EG(ini_directives) before the first
                // php_request_startup() so Zend never arms setitimer or a POSIX timer.
                rapira_disable_execution_timeout();
            }
            let sig_guard = crate::watchdog::unblock_all_signals()
                .expect("unblock the secondary PHP thread signals");
            crate::env::enter_pool(default_env);

            let result = catch_unwind(AssertUnwindSafe(|| {
                run_php_cycles(&script, on_cycle_start, on_cycle_end);
            }));
            if result.is_err() {
                tracing::error!(target: "rapira", "panic inside secondary PHP thread {name}");
            }

            drop(sig_guard);
            // SAFETY: matched to `rapira_thread_start` after all requests ended and signals were restored.
            unsafe { rapira_thread_end() };
            drop(name);
        })
        .with_context(|| format!("spawning PHP thread {thread_name}"))
}

fn run_php_cycles(
    script: &Path,
    mut on_cycle_start: impl FnMut() -> CycleAction,
    mut on_cycle_end: impl FnMut(bool) -> CycleAction,
) {
    loop {
        if on_cycle_start() == CycleAction::Stop {
            break;
        }
        crate::context::resolve_script(script);
        crate::context::clean_realpath_cache();
        let paths = crate::context::script();
        let script_path = paths.filename();

        // SAFETY: runs exclusively on the thread that entered TSRM via `rapira_thread_start`.
        let unclean = unsafe {
            let sg = rapira_sg();
            (*sg).request_info.path_translated = script_path.as_ptr().cast_mut();
            rapira_clear_had_fatal();

            let started = crate::worker::boot_request_startup();
            let script_ok = if started {
                (*rapira_cg()).skip_shebang = true;
                crate::start::run_script(script_path)
            } else {
                false
            };
            // Check fatal state before clearing PG(last_error_message).
            let had_fatal_before_shutdown = crate::callbacks::fatal_error_recorded();
            crate::worker::log_and_clear_last_error();
            let shutdown_ok = rapira_request_shutdown() != RAPIRA_BAILOUT as c_int;
            let had_fatal = had_fatal_before_shutdown || rapira_take_had_fatal();

            (*sg).request_info.path_translated = null_mut();
            !started || !script_ok || had_fatal || !shutdown_ok
        };

        if on_cycle_end(unclean) == CycleAction::Stop {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn spawn_php_thread_validates_config_and_requires_runtime_context() {
        struct Case {
            name: &'static str,
            thread_name: &'static str,
            script: &'static [u8],
            want_err: &'static str,
        }
        let cases = [
            Case {
                name: "empty thread name rejects spawn",
                thread_name: "",
                script: b"/tmp/worker.php",
                want_err: "must not be empty",
            },
            Case {
                name: "NUL byte in thread name rejects spawn",
                thread_name: "bad\0name",
                script: b"/tmp/worker.php",
                want_err: "NUL",
            },
            Case {
                name: "NUL byte in script path rejects spawn",
                thread_name: "activity-0",
                script: b"/tmp/\0bad.php",
                want_err: "NUL",
            },
            Case {
                name: "uninitialized runtime context fails cleanly",
                thread_name: "activity-0",
                script: b"/tmp/worker.php",
                want_err: "host runtime context is not initialized",
            },
        ];

        for case in cases {
            let config = PhpThreadConfig {
                name: case.thread_name.to_owned(),
                script: PathBuf::from(OsStr::from_bytes(case.script)),
            };
            let err = spawn_php_thread(config, || CycleAction::Stop, |_| CycleAction::Stop)
                .expect_err(case.name);
            assert!(
                err.to_string().contains(case.want_err),
                "case={}: got={err:#}",
                case.name
            );
        }
    }

    #[test]
    fn secondary_thread_timer_policy_rejects_single_worker_pool_without_per_thread_timers() {
        struct Case {
            name: &'static str,
            has_pools: bool,
            has_timers: bool,
            timeouts_disabled: bool,
            want_ok: bool,
        }
        let cases = [
            Case {
                name: "no worker pools allows secondary threads even without per-thread timers",
                has_pools: false,
                has_timers: false,
                timeouts_disabled: false,
                want_ok: true,
            },
            Case {
                name: "single-worker pool without per-thread timers rejects secondary threads",
                has_pools: true,
                has_timers: false,
                timeouts_disabled: false,
                want_ok: false,
            },
            Case {
                name: "multi-worker pool with startup timeouts disabled allows secondary threads",
                has_pools: true,
                has_timers: false,
                timeouts_disabled: true,
                want_ok: true,
            },
            Case {
                name: "per-thread execution timers allow secondary threads with pools",
                has_pools: true,
                has_timers: true,
                timeouts_disabled: false,
                want_ok: true,
            },
        ];
        for case in cases {
            assert_eq!(
                secondary_thread_timers_ok(case.has_pools, case.has_timers, case.timeouts_disabled),
                case.want_ok,
                "{}",
                case.name
            );
        }
    }
}
