use std::ffi::{CStr, CString, c_int};
use std::marker::PhantomData;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{Builder, JoinHandle};

use anyhow::{Context, ensure};
use rapira_config::PoolSettings;

use crate::queue::PoolQueue;
use crate::*;

/// Selects how [`Engine::start`] loads PHP INI settings.
#[derive(Debug, Clone)]
pub enum PhpIni {
    /// Uses PHP default INI discovery (`PHPRC` and the compiled-in path).
    Default,
    /// Ignores host `php.ini` and scan directories when `PHPRC` is unset.
    Isolated,
    /// Loads inline `php.ini` text from an embedded bundle.
    Inline(String),
    /// Loads the `php.ini` file at this path for `--extract-dir` bundles.
    File(PathBuf),
}

static INI_ENTRIES: OnceLock<CString> = OnceLock::new();
static INI_PATH_OVERRIDE: OnceLock<CString> = OnceLock::new();

fn set_ini_path_override(module: &mut sapi_module_struct, path: &Path) -> anyhow::Result<()> {
    let c_path =
        CString::new(path.as_os_str().as_bytes()).context("php.ini path contains NUL byte")?;
    let stored = INI_PATH_OVERRIDE.get_or_init(|| c_path);
    module.php_ini_path_override = stored.as_ptr().cast_mut();
    Ok(())
}

unsafe extern "C" {
    fn rapira_process_init(expected_threads: c_int, disable_timeouts: bool) -> bool;
    fn rapira_process_shutdown();
}

/// The version string of the linked libphp.
pub fn linked_php_version() -> String {
    // SAFETY: php_version returns a static C string before and after startup.
    unsafe { CStr::from_ptr(php_version()) }
        .to_string_lossy()
        .into_owned()
}

/// The layouts that bindgen read must match the PHP minor of the linked library.
fn check_linked_php() -> anyhow::Result<()> {
    // SAFETY: php_version_id returns a constant and needs no interpreter.
    let linked = unsafe { php_version_id() };
    ensure!(
        linked / 100 == PHP_VERSION_ID / 100,
        "linked libphp is PHP {} (PHP_VERSION_ID {linked}), but this rapira was built against PHP_VERSION_ID {PHP_VERSION_ID}. \
         Use a libphp from the same PHP minor as the build.",
        linked_php_version()
    );
    Ok(())
}

#[derive(Default)]
struct WorkersInner {
    threads: Vec<JoinHandle<()>>,
    queues: Vec<Arc<PoolQueue>>,
    active: usize,
    closing: bool,
    on_all_done: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
pub(crate) struct Workers {
    inner: Mutex<WorkersInner>,
    all_done: Condvar,
}

pub(crate) struct ClosedWorkers {
    pub(crate) queues: Vec<Arc<PoolQueue>>,
    pub(crate) threads: Vec<JoinHandle<()>>,
}

struct ActiveGuard(Arc<Workers>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let notify = {
            let mut inner = self.0.inner.lock().unwrap();
            inner.active -= 1;
            if inner.active == 0 {
                self.0.all_done.notify_all();
                inner.on_all_done.clone()
            } else {
                None
            }
        };
        if let Some(notify) = notify {
            notify();
        }
    }
}

impl Workers {
    pub(crate) fn register_queue(&self, queue: Arc<PoolQueue>) {
        self.inner.lock().unwrap().queues.push(queue);
    }

    fn spawn_locked(
        self: &Arc<Self>,
        inner: &mut WorkersInner,
        builder: Builder,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>> {
        if inner.closing {
            return Err(std::io::Error::other("PHP engine is shutting down"));
        }
        inner.active += 1;
        let workers = Arc::clone(self);
        match builder.spawn(move || {
            let _active = ActiveGuard(workers);
            run();
        }) {
            Ok(thread) => Ok(thread),
            Err(e) => {
                inner.active -= 1;
                if inner.active == 0 {
                    self.all_done.notify_all();
                }
                Err(e)
            }
        }
    }

    pub(crate) fn spawn(
        self: &Arc<Self>,
        builder: Builder,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let thread = self.spawn_locked(&mut inner, builder, run)?;
        inner.threads.push(thread);
        Ok(())
    }

    pub(crate) fn spawn_handle(
        self: &Arc<Self>,
        builder: Builder,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>> {
        let mut inner = self.inner.lock().unwrap();
        self.spawn_locked(&mut inner, builder, run)
    }

    pub(crate) fn has_queues(&self) -> bool {
        !self.inner.lock().unwrap().queues.is_empty()
    }

    pub(crate) fn begin_drain(&self) {
        self.inner.lock().unwrap().closing = true;
    }

    pub(crate) fn begin_close(&self) -> ClosedWorkers {
        let mut inner = self.inner.lock().unwrap();
        inner.closing = true;
        ClosedWorkers {
            queues: std::mem::take(&mut inner.queues),
            threads: std::mem::take(&mut inner.threads),
        }
    }

    pub(crate) fn wait_all_done(&self) {
        let mut inner = self.inner.lock().unwrap();
        while inner.active > 0 {
            inner = self.all_done.wait(inner).unwrap();
        }
    }

    pub(crate) fn wake(&self) {
        let queues = self.inner.lock().unwrap().queues.clone();
        for queue in queues {
            queue.reload();
        }
    }
}

pub(crate) enum IniConfig {
    Server(PhpIni),
    Cli(crate::cli::CliIniConfig),
}

/// Plugin MINIT/RSHUTDOWN/forget hooks passed to `Engine::start`.
pub type PluginHooks = crate::rapira_plugin_hooks;

impl PluginHooks {
    pub const fn classes(register_classes: unsafe extern "C" fn()) -> Self {
        Self {
            register_classes: Some(register_classes),
            rshutdown: None,
            forget: None,
        }
    }
}

pub(crate) struct EngineStartConfig {
    pub(crate) plugins: &'static [PluginHooks],
    pub(crate) expected_threads: c_int,
    pub(crate) opcache_workers: usize,
    pub(crate) disable_timeouts: bool,
    pub(crate) timed: bool,
    pub(crate) ini: IniConfig,
}

/// The main thread owns PHP startup, the list of worker threads and PHP shutdown.
pub struct Engine {
    pub(crate) workers: Arc<Workers>,
    pub(crate) pools: Vec<Arc<pool::Pool>>,
    pub(crate) opcache: Arc<crate::reload::OpcacheCoordinator>,
    /// Runs from the start of the first pool with a request time limit until the drain starts.
    pub(crate) watchdog: Option<crate::watchdog::Watchdog>,
    _main_thread: PhantomData<Rc<()>>,
}

impl Engine {
    /// Starts TSRM and PHP for the workers of `pools`. MINIT calls each plugin's `register_classes` hook in order.
    pub fn start<'a>(
        plugins: &'static [PluginHooks],
        pools: impl IntoIterator<Item = &'a PoolSettings>,
        php_ini: PhpIni,
    ) -> anyhow::Result<Self> {
        let mut workers = 0usize;
        let mut timed = false;
        for pool in pools {
            workers = workers
                .checked_add(pool.workers)
                .context("too many PHP workers")?;
            timed |= !pool.request_terminate_timeout.is_zero();
        }
        let expected_threads = c_int::try_from(workers.saturating_add(1))
            .context("too many PHP worker threads for TSRM")?;
        // SAFETY: reads compile-time PHP build capability flag without touching PHP state.
        let disable_timeouts = workers > 1 && !unsafe { rapira_has_execution_timers() };
        if disable_timeouts {
            tracing::warn!(target: "rapira", "PHP has no per-thread execution timers; using max_execution_time=0 and max_input_time=-1 for {workers} workers");
        }
        Self::start_inner(EngineStartConfig {
            plugins,
            expected_threads,
            opcache_workers: workers,
            disable_timeouts,
            timed,
            ini: IniConfig::Server(php_ini),
        })
    }

    pub(crate) fn start_inner(cfg: EngineStartConfig) -> anyhow::Result<Self> {
        static STARTED: AtomicBool = AtomicBool::new(false);
        check_linked_php()?;
        #[cfg(php84)]
        ensure!(
            rapira_bundle::vfs().is_none(),
            "in-memory VFS requires PHP 8.5 or later; use --extract-dir or RAPIRA_EXTRACT_DIR"
        );
        ensure!(
            !STARTED.swap(true, Ordering::Relaxed),
            "the PHP engine can start only once per process"
        );

        let cli = matches!(cfg.ini, IniConfig::Cli(_));
        crate::runtime::set_cli_mode(cli);
        // SAFETY: runs on main thread before SAPI startup and before any PHP thread exists.
        unsafe { crate::rapira_set_cli_mode(cli) };

        let mut module = module::build_sapi_module(cli);
        #[cfg(not(php84))]
        if !cli && rapira_bundle::vfs().is_some() {
            module.get_stat = Some(rapira_vfs_get_stat);
        }

        let mut ini_entries_buf = String::new();
        match cfg.ini {
            IniConfig::Server(php_ini) => {
                let has_phprc = std::env::var_os("PHPRC").is_some_and(|v| !v.is_empty());
                match php_ini {
                    PhpIni::Default => {}
                    PhpIni::Isolated => {
                        if !has_phprc {
                            module.php_ini_ignore = 1;
                        }
                    }
                    PhpIni::Inline(text) => {
                        if !has_phprc {
                            module.php_ini_ignore = 1;
                            ini_entries_buf.push_str(&text);
                            if !ini_entries_buf.ends_with('\n') {
                                ini_entries_buf.push('\n');
                            }
                        }
                    }
                    PhpIni::File(path) => {
                        if !has_phprc {
                            module.php_ini_ignore = 1;
                            set_ini_path_override(&mut module, &path)?;
                        }
                    }
                }
            }
            IniConfig::Cli(cli) => {
                if cli.ignore_ini {
                    module.php_ini_ignore = 1;
                }
                if let Some(path) = cli.path {
                    set_ini_path_override(&mut module, &path)?;
                }
                ini_entries_buf = crate::cli::build_cli_ini_entries(&cli.entries)?;
            }
        }
        let ini_entries_ptr = if ini_entries_buf.is_empty() {
            std::ptr::null()
        } else {
            let c_entries =
                CString::new(ini_entries_buf).context("PHP INI directives contain NUL byte")?;
            INI_ENTRIES.get_or_init(|| c_entries).as_ptr()
        };

        // SAFETY: only this thread starts PHP. The plugin hooks stay valid for the life of the process.
        let started = unsafe {
            rapira_plugins = if cfg.plugins.is_empty() {
                std::ptr::null()
            } else {
                cfg.plugins.as_ptr()
            };
            rapira_plugin_count = cfg.plugins.len();
            ensure!(
                rapira_process_init(cfg.expected_threads, cfg.disable_timeouts),
                "PHP thread startup failed"
            );
            sapi_startup(&mut module);
            if !ini_entries_ptr.is_null() {
                // sapi_startup() clears ini_entries. https://github.com/php/php-src/blob/php-8.6.0/main/SAPI.c#L66-L69
                // PHP parses these entries last. https://github.com/php/php-src/blob/php-8.6.0/main/php_ini.c#L716-L727
                module.ini_entries = ini_entries_ptr;
            }
            php_module_startup(&mut module, &raw mut rapira_module_entry) == SUCCESS
        };
        let engine = Self {
            workers: Arc::default(),
            pools: Vec::new(),
            opcache: Arc::default(),
            watchdog: None,
            _main_thread: PhantomData,
        };
        ensure!(started, "php_module_startup failed");
        // OPcache preloading starts a PHP request. https://github.com/php/php-src/blob/php-8.6.0/ext/opcache/ZendAccelerator.c#L5152-L5173
        // Request startup sets the timeout with reset_signals enabled. https://github.com/php/php-src/blob/php-8.6.0/main/main.c#L1886-L1890
        // This can unblock the timer signal on the main thread. https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_execute_API.c#L1656-L1672
        crate::watchdog::block_timer_signal()?;
        crate::reload::check_opcache(cfg.opcache_workers)?;
        // SAFETY: MINIT is complete and no worker can read the hooks yet.
        unsafe {
            rapira_install_request_hooks();
            zend_accel_schedule_restart_hook = Some(crate::worker::opcache_restart_scheduled);
        }
        if !cli {
            crate::env::install();
        }
        crate::context::intern_server_strings();
        if cfg.timed {
            // The reservation blocks the wake signal on this thread, and each later thread inherits the mask.
            crate::watchdog::reserve_wake_signal()
                .context("the request watchdog requires a free SIGRTMAX")?;
        }
        Ok(engine)
    }

    /// Registers a callback invoked once all spawned PHP worker threads finish (or immediately if none are active).
    pub fn set_workers_done_notify(&self, notify: Arc<dyn Fn() + Send + Sync>) {
        let already_done = {
            let mut inner = self.workers.inner.lock().unwrap();
            inner.on_all_done = Some(Arc::clone(&notify));
            inner.active == 0
        };
        if already_done {
            notify();
        }
    }

    pub fn reload(&self) {
        self.opcache.request_reset();
        self.workers.wake();
    }

    /// Connects PHP `Rapira\OpenTelemetry\export_span()` to the host span sink before workers start.
    pub fn set_otel_sink(&self, sink: Arc<rapira_otel::SpanSink>) {
        crate::otel::set_sink(sink);
    }

    /// The record of each pool, in start order.
    pub fn pools(&self) -> &[Arc<pool::Pool>] {
        &self.pools
    }

    /// Starts the drain and stops the watchdog. A worker with a unit in progress stays active until its next pull.
    pub fn begin_drain(&mut self) {
        self.workers.begin_drain();
        for pool in &self.pools {
            pool.begin_drain();
        }
        self.watchdog = None;
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let closed = self.workers.begin_close();
        for queue in closed.queues {
            queue.close();
        }
        for worker in closed.threads {
            worker.join().expect("the worker catches its panics");
        }
        self.workers.wait_all_done();
        // SAFETY: this is the thread that started TSRM. Every PHP worker has joined.
        unsafe { rapira_process_shutdown() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn workers_wait_all_done_blocks_until_detached_thread_exits() {
        let workers = Arc::new(Workers::default());
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let handle = workers
            .spawn_handle(Builder::new(), move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        started_rx.recv().unwrap();

        let closed = workers.begin_close();
        assert!(closed.queues.is_empty());
        assert!(closed.threads.is_empty());

        let (done_tx, done_rx) = mpsc::channel();
        let waiter_workers = Arc::clone(&workers);
        let waiter = std::thread::spawn(move || {
            waiter_workers.wait_all_done();
            done_tx.send(()).unwrap();
        });

        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "wait_all_done returned while detached worker was still active"
        );

        release_tx.send(()).unwrap();
        done_rx.recv().unwrap();
        waiter.join().unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn workers_spawn_handle_notifies_on_all_done_and_rejects_after_close() {
        let workers = Arc::new(Workers::default());
        let (release_tx, release_rx) = mpsc::channel();
        let handle = workers
            .spawn_handle(Builder::new(), move || {
                release_rx.recv().unwrap();
            })
            .unwrap();

        let notified = Arc::new(AtomicBool::new(false));
        let notified_flag = Arc::clone(&notified);
        {
            let mut inner = workers.inner.lock().unwrap();
            inner.on_all_done = Some(Arc::new(move || {
                notified_flag.store(true, Ordering::Release);
            }));
            assert_eq!(inner.active, 1);
        }

        let _ = workers.begin_close();
        let err = workers
            .spawn_handle(Builder::new(), || {})
            .expect_err("spawn_handle must fail after begin_close");
        assert!(err.to_string().contains("shutting down"));

        release_tx.send(()).unwrap();
        workers.wait_all_done();
        handle.join().unwrap();
        assert!(notified.load(Ordering::Acquire));
    }

    #[test]
    fn workers_wait_all_done_unblocks_after_detached_thread_panic() {
        let workers = Arc::new(Workers::default());
        let (started_tx, started_rx) = mpsc::channel();
        let handle = workers
            .spawn_handle(Builder::new(), move || {
                started_tx.send(()).unwrap();
                panic!("boom");
            })
            .unwrap();
        started_rx.recv().unwrap();

        let _ = workers.begin_close();
        workers.wait_all_done();
        assert!(handle.join().is_err());
    }

    #[test]
    fn workers_begin_drain_rejects_new_spawns_and_tracks_queues() {
        let workers = Arc::new(Workers::default());
        assert!(!workers.has_queues());

        let (queue, _intake) = PoolQueue::new();
        workers.register_queue(queue);
        assert!(workers.has_queues());

        workers.begin_drain();
        let err = workers
            .spawn_handle(Builder::new(), || {})
            .expect_err("spawn_handle must fail after begin_drain");
        assert!(err.to_string().contains("shutting down"));

        let closed = workers.begin_close();
        assert_eq!(closed.queues.len(), 1);
        assert!(!workers.has_queues());
    }
}
