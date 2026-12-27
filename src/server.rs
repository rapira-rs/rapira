use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use rapira_config::PoolSettings;
use rapira_sapi::Engine;
use rapira_sapi::plugin::Plugin;
use rapira_sapi::pool::Pool;
use rapira_sapi::work::Intake;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use crate::pidfile::PidFile;
use crate::settings::Settings;
use crate::signals::{SERVER_SIGNALS, Signals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Draining,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Wait,
    PrintStatus,
    Reload,
    BeginDrain,
    Finish { failed: bool },
    ForceExit(i32),
}

struct Supervisor {
    phase: Phase,
    signals: VecDeque<libc::c_int>,
    failed: bool,
    plugins_done: bool,
    obs_done: bool,
    workers_done: bool,
    force_exit_on_signal: bool,
}

impl Supervisor {
    fn new(has_observability: bool) -> Self {
        Self {
            phase: Phase::Running,
            signals: VecDeque::new(),
            failed: false,
            plugins_done: false,
            obs_done: !has_observability,
            workers_done: false,
            force_exit_on_signal: false,
        }
    }

    fn next_action(&mut self) -> Action {
        match self.phase {
            Phase::Running => {
                if self.failed {
                    self.signals.clear();
                    self.phase = Phase::Draining;
                    return Action::BeginDrain;
                }
                while let Some(sig) = self.signals.pop_front() {
                    match sig {
                        libc::SIGTERM | libc::SIGINT | libc::SIGQUIT => {
                            self.phase = Phase::Draining;
                            return Action::BeginDrain;
                        }
                        libc::SIGUSR1 => return Action::PrintStatus,
                        libc::SIGUSR2 | libc::SIGHUP => return Action::Reload,
                        _ => {}
                    }
                }
                Action::Wait
            }
            Phase::Draining => {
                while let Some(sig) = self.signals.pop_front() {
                    match sig {
                        libc::SIGTERM | libc::SIGINT => return Action::ForceExit(130),
                        libc::SIGUSR1 if !self.failed => return Action::PrintStatus,
                        _ => {}
                    }
                }
                if self.plugins_done && self.obs_done && self.workers_done {
                    Action::Finish {
                        failed: self.failed,
                    }
                } else {
                    Action::Wait
                }
            }
        }
    }
}

struct Wake {
    state: Mutex<Supervisor>,
    ready: Condvar,
}

impl Wake {
    fn new(has_observability: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(Supervisor::new(has_observability)),
            ready: Condvar::new(),
        })
    }

    fn push_signal(&self, sig: libc::c_int) {
        let mut state = self.state.lock().unwrap();
        if state.force_exit_on_signal && matches!(sig, libc::SIGTERM | libc::SIGINT) {
            drop(state);
            rapira_sapi::exit::exit(130);
        }
        state.signals.push_back(sig);
        self.ready.notify_one();
    }

    fn mark_workers_done(&self) {
        let mut state = self.state.lock().unwrap();
        state.workers_done = true;
        self.ready.notify_one();
    }

    fn mark_plugins_done(&self) {
        let mut state = self.state.lock().unwrap();
        state.plugins_done = true;
        self.ready.notify_one();
    }

    fn mark_obs_done(&self) {
        let mut state = self.state.lock().unwrap();
        state.obs_done = true;
        self.ready.notify_one();
    }

    fn mark_failed(&self) {
        let mut state = self.state.lock().unwrap();
        state.failed = true;
        self.ready.notify_one();
    }

    fn wait_action(&self, deadline: Option<Instant>) -> Action {
        let mut state = self.state.lock().unwrap();
        loop {
            let action = state.next_action();
            if action != Action::Wait {
                return action;
            }
            match deadline {
                None => state = self.ready.wait(state).unwrap(),
                Some(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        let code = i32::from(state.failed);
                        drop(state);
                        error!(target: "rapira", "stop deadline reached; exiting without PHP module shutdown");
                        rapira_sapi::exit::exit(code);
                    }
                    let (guard, _) = self.ready.wait_timeout(state, left).unwrap();
                    state = guard;
                }
            }
        }
    }

    fn arm_post_drain_force_exit(&self) {
        let mut state = self.state.lock().unwrap();
        if state
            .signals
            .iter()
            .any(|&sig| matches!(sig, libc::SIGTERM | libc::SIGINT))
        {
            drop(state);
            rapira_sapi::exit::exit(130);
        }
        state.force_exit_on_signal = true;
    }
}

/// Caps multi-thread `rapira-io` workers so high-core hosts do not spawn excess idle threads beside HTTP shards.
const MAX_IO_THREADS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RuntimePlan {
    thread_name: &'static str,
    worker_threads: usize,
}

fn io_runtime_plan(needs_io: bool, has_otel: bool, cpus: usize) -> RuntimePlan {
    if needs_io {
        RuntimePlan {
            thread_name: "rapira-io",
            worker_threads: cpus.clamp(1, MAX_IO_THREADS),
        }
    } else {
        // HTTP runs connections on its own shard threads. Use 2 threads when OpenTelemetry exports share this runtime.
        RuntimePlan {
            thread_name: "rapira-ctrl",
            worker_threads: if has_otel { 2 } else { 1 },
        }
    }
}

struct PreparedPlugin {
    plugin: Box<dyn Plugin>,
    pool: PoolSettings,
}

struct StartedPlugin {
    plugin: Box<dyn Plugin>,
    intake: Intake,
}

struct SupervisorExit {
    failed: bool,
    deadline: Instant,
}

/// Moves heap-owned pool fields out without cloning `entrypoint` or `env` while preserving `mode`, `workers`, and `execution_clock` for plugin setup.
fn take_pool(pool: &mut PoolSettings) -> PoolSettings {
    std::mem::replace(
        pool,
        PoolSettings {
            entrypoint: PathBuf::new(),
            workers: pool.workers,
            mode: pool.mode,
            max_requests: 0,
            max_boot_failures: 0,
            request_terminate_timeout: Duration::ZERO,
            execution_clock: pool.execution_clock,
            env: BTreeMap::new(),
        },
    )
}

fn prepare_plugins(
    http: Option<rapira_http::config::Settings>,
    grpc: Option<rapira_grpc::config::Settings>,
) -> Result<Vec<PreparedPlugin>> {
    let mut plugins = Vec::new();
    if let Some(mut http) = http {
        let pool = take_pool(&mut http.pool);
        plugins.push(PreparedPlugin {
            plugin: Box::new(rapira_http::Server::from_settings(http)?),
            pool,
        });
    }
    if let Some(mut grpc) = grpc {
        let pool = take_pool(&mut grpc.pool);
        plugins.push(PreparedPlugin {
            plugin: Box::new(rapira_grpc::Server::from_settings(grpc)?),
            pool,
        });
    }
    Ok(plugins)
}

fn start_engine(plugins: &[PreparedPlugin], php_ini: rapira_sapi::PhpIni) -> Result<Engine> {
    // OPcache can call exit() before PHP startup returns. A forked child
    // must leave the server's pidfile and uploads in place.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/opcache/zend_accelerator_debug.c#L91
    static STARTING: AtomicU32 = AtomicU32::new(0);
    extern "C" fn cleanup_startup() {
        if STARTING.load(Ordering::Relaxed) == std::process::id() {
            rapira_sapi::exit::cleanup();
        }
    }
    // SAFETY: The callback has C linkage and uses only process-wide state.
    ensure!(
        unsafe { libc::atexit(cleanup_startup) } == 0,
        "registering startup cleanup"
    );
    STARTING.store(std::process::id(), Ordering::Relaxed);
    let engine = Engine::start(
        crate::PLUGIN_HOOKS,
        plugins.iter().map(|prepared| &prepared.pool),
        php_ini,
    );
    STARTING.store(0, Ordering::Relaxed);
    engine
}

fn build_io_runtime(needs_io: bool, has_otel: bool) -> Result<tokio::runtime::Runtime> {
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    let plan = io_runtime_plan(needs_io, has_otel, cpus);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(plan.worker_threads)
        .thread_name(plan.thread_name)
        .enable_all()
        .build()
        .context("starting the IO runtime")
}

/// Caps automatic soft RLIMIT_NOFILE raises so child close loops do not stall when rlim_max is huge.
const NOFILE_CAP: libc::rlim_t = 524_288;

const _: () = assert!(NOFILE_CAP < libc::RLIM_INFINITY);

fn target_nofile_limit(limit: libc::rlimit) -> Option<libc::rlim_t> {
    let ceiling = limit.rlim_max.min(NOFILE_CAP);
    (limit.rlim_cur < ceiling).then_some(ceiling)
}

/// Raises soft RLIMIT_NOFILE toward the hard limit so client sockets and PHP workers share enough descriptors.
/// https://man7.org/linux/man-pages/man2/getrlimit.2.html
fn raise_nofile_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid writable `libc::rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        let err = std::io::Error::last_os_error();
        warn!(target: "rapira", "failed to read RLIMIT_NOFILE: {err}");
        return;
    }
    let Some(target) = target_nofile_limit(limit) else {
        return;
    };
    let next = libc::rlimit {
        rlim_cur: target,
        rlim_max: limit.rlim_max,
    };
    // SAFETY: `next` is a valid `libc::rlimit` with `rlim_cur <= rlim_max`.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const next) } == 0 {
        debug!(
            target: "rapira",
            "raised RLIMIT_NOFILE from {} to {target}",
            limit.rlim_cur
        );
    } else {
        let err = std::io::Error::last_os_error();
        warn!(
            target: "rapira",
            "failed to raise RLIMIT_NOFILE from {} to {target}: {err}",
            limit.rlim_cur
        );
    }
}

pub(crate) fn serve(settings: Settings, php_ini: rapira_sapi::PhpIni) -> Result<()> {
    // Block server and timer signals before spawning any threads so every child thread inherits the mask.
    let signals = Signals::block(&SERVER_SIGNALS)?;
    rapira_sapi::block_timer_signal()?;
    raise_nofile_limit();
    info!(target: "rapira", "rapira_core v{} starting", env!("CARGO_PKG_VERSION"));

    let pidfile = settings
        .server
        .pidfile
        .as_deref()
        .map(PidFile::claim)
        .transpose()
        .context("claiming pidfile")?;
    let obs = settings
        .observability
        .map(rapira_observability::Server::from_settings)
        .transpose()
        .context("preparing observability")?;
    let has_grpc = settings.grpc.is_some();
    let plugins = prepare_plugins(settings.http, settings.grpc)?;

    let wake = Wake::new(obs.is_some());
    {
        let wake = Arc::clone(&wake);
        signals
            .start(move |sig| wake.push_signal(sig))
            .context("starting signal thread")?;
    }

    let mut engine = start_engine(&plugins, php_ini)?;
    if let Some(pidfile) = &pidfile {
        pidfile.publish().context("writing pidfile")?;
    }

    let needs_io = has_grpc
        || settings
            .kv
            .as_ref()
            .is_some_and(rapira_kv::config::Settings::needs_io_runtime)
        || cfg!(feature = "temporal");
    let rt = build_io_runtime(needs_io, settings.otel.is_some())?;
    let (stop, _) = watch::channel(false);
    let stop_timeout = settings.server.stop_timeout;

    let otel = match settings
        .otel
        .as_ref()
        .map(|cfg| rapira_otel::Otel::start(cfg, rt.handle()))
        .transpose()
        .context("starting OpenTelemetry")
    {
        Ok(otel) => otel,
        Err(err) => {
            drop(engine);
            rt.shutdown_timeout(stop_timeout);
            return Err(err);
        }
    };
    if let Some(otel) = &otel {
        engine.set_otel_sink(otel.sink());
    }
    engine.init_runtime_context(rt.handle().clone(), stop.subscribe());

    let kv = match settings
        .kv
        .map(|cfg| rapira_kv::KvHost::start(cfg, rt.handle(), stop.subscribe()))
        .transpose()
        .context("starting KV plugin")
    {
        Ok(kv) => kv,
        Err(err) => {
            stop.send_replace(true);
            drop(engine);
            shutdown_runtime(rt, None, otel, Instant::now() + stop_timeout);
            return Err(err);
        }
    };

    let grace = settings.server.drain_grace();
    let services = match start_pools(&mut engine, plugins, rt.handle()) {
        Ok(services) => services,
        Err(err) => {
            stop.send_replace(true);
            engine.begin_drain();
            drop(engine);
            shutdown_runtime(rt, kv, otel, Instant::now() + stop_timeout);
            return Err(err);
        }
    };
    {
        let wake = Arc::clone(&wake);
        engine.set_workers_done_notify(Arc::new(move || wake.mark_workers_done()));
    }
    let pools: Arc<[Arc<Pool>]> = engine.pools().into();
    let otel_sink = otel.as_ref().map(|o| o.sink());
    let obs = match obs
        .map(|server| {
            spawn_observability(
                server,
                Arc::clone(&pools),
                otel_sink,
                stop.subscribe(),
                grace,
                Arc::clone(&wake),
            )
        })
        .transpose()
    {
        Ok(obs) => obs,
        Err(err) => {
            stop.send_replace(true);
            engine.begin_drain();
            drop(services);
            drop(engine);
            shutdown_runtime(rt, kv, otel, Instant::now() + stop_timeout);
            return Err(err);
        }
    };
    spawn_plugins(
        services,
        otel.clone(),
        &stop,
        grace,
        rt.handle(),
        Arc::clone(&wake),
    );

    let exit = run_supervisor(&wake, &pools, &mut engine, &stop, stop_timeout);
    wake.arm_post_drain_force_exit();
    if let Some(thread) = obs {
        thread.join().expect("observability caught its panic");
    }
    drop(engine);
    shutdown_runtime(rt, kv, otel, exit.deadline);
    ensure!(!exit.failed, "a server listener stopped");
    Ok(())
}

fn start_pools(
    engine: &mut Engine,
    plugins: Vec<PreparedPlugin>,
    io: &tokio::runtime::Handle,
) -> Result<Vec<StartedPlugin>> {
    let mut services = Vec::with_capacity(plugins.len());
    for PreparedPlugin { plugin, pool } in plugins {
        // SAFETY: both plugins supply static dispatcher records.
        let intake = unsafe { engine.start_pool(pool, &*plugin, io) }?;
        services.push(StartedPlugin { plugin, intake });
    }
    Ok(services)
}

fn spawn_plugins(
    services: Vec<StartedPlugin>,
    otel: Option<Arc<rapira_otel::Otel>>,
    stop: &watch::Sender<bool>,
    grace: Duration,
    rt: &tokio::runtime::Handle,
    wake: Arc<Wake>,
) {
    let mut tasks = JoinSet::new();
    for StartedPlugin { plugin, intake } in services {
        let name = plugin.name();
        let otel = otel.clone();
        let stop = stop.subscribe();
        tasks.spawn_on(
            async move { (name, plugin.serve(intake, otel, stop, grace).await) },
            rt,
        );
    }
    let stopped = stop.subscribe();
    rt.spawn(async move {
        while let Some(result) = tasks.join_next().await {
            let (name, result) = result.unwrap_or_else(|e| ("task", Err(e.into())));
            service_end("plugin ", name, result, &stopped, &wake);
        }
        wake.mark_plugins_done();
    });
}

fn spawn_observability(
    server: rapira_observability::Server,
    pools: Arc<[Arc<Pool>]>,
    otel_sink: Option<Arc<rapira_otel::SpanSink>>,
    stopped: watch::Receiver<bool>,
    grace: Duration,
    wake: Arc<Wake>,
) -> Result<thread::JoinHandle<()>> {
    let build = rapira_observability::Build {
        version: env!("CARGO_PKG_VERSION"),
        php_version: rapira_sapi::linked_php_version(),
    };
    thread::Builder::new()
        .name("rapira-obs".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                server.serve(pools, build, otel_sink, stopped.clone(), grace)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("observability thread panicked")));
            service_end("", "observability", result, &stopped, &wake);
            wake.mark_obs_done();
        })
        .context("starting observability")
}

fn run_supervisor(
    wake: &Wake,
    pools: &[Arc<Pool>],
    engine: &mut Engine,
    stop: &watch::Sender<bool>,
    stop_timeout: Duration,
) -> SupervisorExit {
    let mut deadline = None;
    let failed = loop {
        match wake.wait_action(deadline) {
            Action::Wait => unreachable!(),
            Action::PrintStatus => status(pools),
            Action::Reload => {
                info!(target: "rapira", "reloading all pools");
                engine.reload();
            }
            Action::BeginDrain => {
                deadline = Some(Instant::now() + stop_timeout);
                stop.send_replace(true);
                info!(target: "rapira", "stopping server");
                engine.begin_drain();
            }
            Action::Finish { failed } => break failed,
            Action::ForceExit(code) => rapira_sapi::exit::exit(code),
        }
    };
    SupervisorExit {
        failed,
        deadline: deadline.expect("the server set a deadline when it started the drain"),
    }
}

fn shutdown_runtime(
    rt: tokio::runtime::Runtime,
    kv: Option<&'static rapira_kv::KvHost>,
    otel: Option<Arc<rapira_otel::Otel>>,
    deadline: Instant,
) {
    if let Some(ctx) = rapira_sapi::runtime_context() {
        let unfinished =
            rt.block_on(ctx.drain_futures(deadline.saturating_duration_since(Instant::now())));
        if unfinished > 0 {
            tracing::warn!(
                target: "rapira",
                unfinished,
                "stop deadline reached with unfinished background futures"
            );
        }
    }
    if let Some(kv) = kv {
        rt.block_on(kv.shutdown(deadline.saturating_duration_since(Instant::now())));
    }
    if let Some(otel) = otel {
        otel.shutdown(deadline.saturating_duration_since(Instant::now()));
    }
    // Join the IO threads within the time left after PHP and tracing stop.
    rt.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));
}

/// A listener failure wakes the main loop directly. During an operator stop, a cut drain still exits successfully.
fn service_end(
    prefix: &str,
    name: &str,
    result: Result<()>,
    stop: &watch::Receiver<bool>,
    wake: &Wake,
) {
    if let Err(e) = result {
        error!(target: "rapira", "{prefix}{name}: {e:#}");
    }
    if !*stop.borrow() {
        wake.mark_failed();
    }
}

fn status(pools: &[Arc<Pool>]) {
    for pool in pools {
        let p = pool.snapshot();
        info!(target: "rapira", "pool={} workers={} pending={} failed_on_full_queue={} refused={}", p.name, p.workers.len(), p.pending, p.failed_on_full_queue, p.refused);
        for (i, w) in p.workers.iter().enumerate() {
            info!(target: "rapira", "pool={} worker={i} state={} handled={} errors={} recycles={} last_activity_ms={}", p.name, w.state.label(), w.handled, w.errors, w.recycles, w.last_activity_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_transitions_for_run_drain_and_failure() {
        #[derive(Clone, Copy)]
        enum Event {
            Signal(libc::c_int),
            ServiceFailed,
            ServiceFailedAndSignal(libc::c_int),
            PluginsDone,
            ObsDone,
            WorkersDone,
        }
        struct Case {
            name: &'static str,
            has_obs: bool,
            events: &'static [Event],
            want_actions: &'static [Action],
            want_deadline_code: i32,
        }
        let cases = [
            Case {
                name: "running status and reload signals emit actions in arrival order",
                has_obs: false,
                events: &[
                    Event::Signal(libc::SIGUSR1),
                    Event::Signal(libc::SIGHUP),
                    Event::Signal(libc::SIGUSR2),
                ],
                want_actions: &[Action::PrintStatus, Action::Reload, Action::Reload],
                want_deadline_code: 0,
            },
            Case {
                name: "sigterm drains until plugins obs and workers all finish",
                has_obs: true,
                events: &[
                    Event::Signal(libc::SIGTERM),
                    Event::PluginsDone,
                    Event::WorkersDone,
                    Event::ObsDone,
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Wait,
                    Action::Finish { failed: false },
                ],
                want_deadline_code: 0,
            },
            Case {
                name: "sigint without observability finishes once plugins and workers exit",
                has_obs: false,
                events: &[
                    Event::Signal(libc::SIGINT),
                    Event::PluginsDone,
                    Event::WorkersDone,
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Finish { failed: false },
                ],
                want_deadline_code: 0,
            },
            Case {
                name: "sigquit drains and ignores second sigquit sighup and sigusr2",
                has_obs: false,
                events: &[
                    Event::Signal(libc::SIGQUIT),
                    Event::Signal(libc::SIGQUIT),
                    Event::Signal(libc::SIGHUP),
                    Event::Signal(libc::SIGUSR2),
                    Event::PluginsDone,
                    Event::WorkersDone,
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Wait,
                    Action::Wait,
                    Action::Wait,
                    Action::Finish { failed: false },
                ],
                want_deadline_code: 0,
            },
            Case {
                name: "second sigterm during drain forces exit 130",
                has_obs: false,
                events: &[Event::Signal(libc::SIGTERM), Event::Signal(libc::SIGTERM)],
                want_actions: &[Action::BeginDrain, Action::ForceExit(130)],
                want_deadline_code: 0,
            },
            Case {
                name: "second sigint during drain forces exit 130",
                has_obs: false,
                events: &[Event::Signal(libc::SIGINT), Event::Signal(libc::SIGINT)],
                want_actions: &[Action::BeginDrain, Action::ForceExit(130)],
                want_deadline_code: 0,
            },
            Case {
                name: "sigusr1 prints status during a healthy drain",
                has_obs: false,
                events: &[
                    Event::Signal(libc::SIGTERM),
                    Event::Signal(libc::SIGUSR1),
                    Event::PluginsDone,
                    Event::WorkersDone,
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::PrintStatus,
                    Action::Wait,
                    Action::Finish { failed: false },
                ],
                want_deadline_code: 0,
            },
            Case {
                name: "pre-stop listener failure enters drain suppresses status and exits 1",
                has_obs: true,
                events: &[
                    Event::Signal(libc::SIGUSR1),
                    Event::ServiceFailed,
                    Event::ObsDone,
                    Event::PluginsDone,
                    Event::WorkersDone,
                ],
                want_actions: &[
                    Action::PrintStatus,
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Wait,
                    Action::Finish { failed: true },
                ],
                want_deadline_code: 1,
            },
            Case {
                name: "sigusr1 during a failed drain is suppressed",
                has_obs: false,
                events: &[
                    Event::ServiceFailed,
                    Event::Signal(libc::SIGUSR1),
                    Event::PluginsDone,
                    Event::WorkersDone,
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Wait,
                    Action::Finish { failed: true },
                ],
                want_deadline_code: 1,
            },
            Case {
                name: "concurrent listener failure and first sigterm drains instead of forcing exit 130",
                has_obs: false,
                events: &[
                    Event::ServiceFailedAndSignal(libc::SIGTERM),
                    Event::PluginsDone,
                    Event::WorkersDone,
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Finish { failed: true },
                ],
                want_deadline_code: 1,
            },
        ];

        for case in cases {
            let mut sup = Supervisor::new(case.has_obs);
            let mut got = Vec::new();
            for &event in case.events {
                match event {
                    Event::Signal(sig) => sup.signals.push_back(sig),
                    Event::ServiceFailed => sup.failed = true,
                    Event::ServiceFailedAndSignal(sig) => {
                        sup.failed = true;
                        sup.signals.push_back(sig);
                    }
                    Event::PluginsDone => sup.plugins_done = true,
                    Event::ObsDone => sup.obs_done = true,
                    Event::WorkersDone => sup.workers_done = true,
                }
                got.push(sup.next_action());
            }
            assert_eq!(got, case.want_actions, "{}", case.name);
            assert_eq!(
                i32::from(sup.failed),
                case.want_deadline_code,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn target_nofile_limit_raises_soft_limit_without_exceeding_hard_or_cap() {
        struct Case {
            name: &'static str,
            cur: libc::rlim_t,
            max: libc::rlim_t,
            want: Option<libc::rlim_t>,
        }

        let cases = [
            Case {
                name: "raises soft limit to hard limit when hard is below cap",
                cur: 1_024,
                max: 65_536,
                want: Some(65_536),
            },
            Case {
                name: "clamps raise to cap when hard limit is huge",
                cur: 1_024,
                max: 1_073_741_816,
                want: Some(NOFILE_CAP),
            },
            Case {
                name: "raises to cap when hard limit is unlimited",
                cur: 256,
                max: libc::RLIM_INFINITY,
                want: Some(NOFILE_CAP),
            },
            Case {
                name: "does nothing when soft already equals hard",
                cur: 1_024,
                max: 1_024,
                want: None,
            },
            Case {
                name: "never lowers a soft limit already above cap",
                cur: 1_048_576,
                max: 1_048_576,
                want: None,
            },
            Case {
                name: "never lowers a soft limit between cap and hard",
                cur: 600_000,
                max: 1_048_576,
                want: None,
            },
            Case {
                name: "does nothing when soft limit is unlimited",
                cur: libc::RLIM_INFINITY,
                max: libc::RLIM_INFINITY,
                want: None,
            },
        ];

        for case in cases {
            let limit = libc::rlimit {
                rlim_cur: case.cur,
                rlim_max: case.max,
            };
            assert_eq!(target_nofile_limit(limit), case.want, "{}", case.name);
        }
    }

    #[test]
    fn io_runtime_plan_sizes_ctrl_and_caps_io_threads() {
        struct Case {
            name: &'static str,
            needs_io: bool,
            has_otel: bool,
            cpus: usize,
            want: RuntimePlan,
        }
        let cases = [
            Case {
                name: "http only without otel uses 1 ctrl thread",
                needs_io: false,
                has_otel: false,
                cpus: 16,
                want: RuntimePlan {
                    thread_name: "rapira-ctrl",
                    worker_threads: 1,
                },
            },
            Case {
                name: "http with otel uses 2 ctrl threads",
                needs_io: false,
                has_otel: true,
                cpus: 16,
                want: RuntimePlan {
                    thread_name: "rapira-ctrl",
                    worker_threads: 2,
                },
            },
            Case {
                name: "http with otel on 1 cpu still uses 2 ctrl threads",
                needs_io: false,
                has_otel: true,
                cpus: 1,
                want: RuntimePlan {
                    thread_name: "rapira-ctrl",
                    worker_threads: 2,
                },
            },
            Case {
                name: "io runtime scales up to cpu count below cap",
                needs_io: true,
                has_otel: false,
                cpus: 4,
                want: RuntimePlan {
                    thread_name: "rapira-io",
                    worker_threads: 4,
                },
            },
            Case {
                name: "io runtime caps worker threads at 16",
                needs_io: true,
                has_otel: true,
                cpus: 64,
                want: RuntimePlan {
                    thread_name: "rapira-io",
                    worker_threads: 16,
                },
            },
            Case {
                name: "io runtime uses at least 1 thread",
                needs_io: true,
                has_otel: false,
                cpus: 0,
                want: RuntimePlan {
                    thread_name: "rapira-io",
                    worker_threads: 1,
                },
            },
        ];
        for case in cases {
            assert_eq!(
                io_runtime_plan(case.needs_io, case.has_otel, case.cpus),
                case.want,
                "{}",
                case.name
            );
        }
    }
}
