use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use rapira_config::PoolSettings;
use rapira_sapi::plugin::Plugin;
use rapira_sapi::pool::Pool;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{error, info};

use crate::pidfile::PidFile;
use crate::settings::Settings;
use crate::signals::Signals;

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

type Wake = Arc<(Mutex<Supervisor>, Condvar)>;

pub fn serve(settings: Settings, php_ini: rapira_sapi::PhpIni) -> Result<()> {
    // Block server and timer signals before spawning any threads so every child thread inherits the mask.
    let signals = Signals::block()?;
    rapira_sapi::block_timer_signal()?;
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
    let mut plugins: Vec<(Box<dyn Plugin>, PoolSettings)> = Vec::new();
    if let Some(http) = settings.http {
        let pool = http.pool.clone();
        plugins.push((Box::new(rapira_http::Server::from_settings(http)?), pool));
    }
    if let Some(grpc) = settings.grpc {
        let pool = grpc.pool.clone();
        plugins.push((Box::new(rapira_grpc::Server::from_settings(grpc)?), pool));
    }

    let wake: Wake = Arc::new((Mutex::new(Supervisor::new(obs.is_some())), Condvar::new()));
    {
        let wake = Arc::clone(&wake);
        signals
            .start(move |sig| {
                let mut state = wake.0.lock().unwrap();
                if state.force_exit_on_signal && matches!(sig, libc::SIGTERM | libc::SIGINT) {
                    drop(state);
                    rapira_sapi::exit::exit(130);
                }
                state.signals.push_back(sig);
                wake.1.notify_one();
            })
            .context("starting signal thread")?;
    }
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
    let engine = rapira_sapi::Engine::start(
        crate::PLUGIN_HOOKS,
        plugins.iter().map(|(_, pool)| pool),
        php_ini,
    );
    STARTING.store(0, Ordering::Relaxed);
    let mut engine = engine?;
    if let Some(pidfile) = &pidfile {
        pidfile.publish().context("writing pidfile")?;
    }
    let needs_io = has_grpc
        || settings
            .kv
            .as_ref()
            .is_some_and(rapira_kv::config::Settings::needs_io_runtime);
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    if needs_io {
        runtime.thread_name("rapira-io");
    } else {
        // HTTP runs connections on its own threads. One thread can run the listener and timers.
        runtime.worker_threads(1).thread_name("rapira-ctrl");
    }
    let rt = runtime
        .enable_all()
        .build()
        .context("starting the IO runtime")?;
    let otel = or_exit(
        settings
            .otel
            .as_ref()
            .map(|cfg| rapira_otel::Otel::start(cfg, rt.handle()))
            .transpose()
            .context("starting OpenTelemetry"),
    );
    if let Some(otel) = &otel {
        engine.set_otel_sink(otel.sink());
    }
    let (stop, _) = watch::channel(false);
    engine.init_runtime_context(rt.handle().clone(), stop.subscribe());
    let kv = or_exit(
        settings
            .kv
            .map(|cfg| rapira_kv::KvHost::start(cfg, rt.handle(), stop.subscribe()))
            .transpose()
            .context("starting KV plugin"),
    );
    let grace = settings.server.drain_grace();
    let mut services = Vec::new();
    for (plugin, cfg) in plugins {
        // SAFETY: both plugins supply static dispatcher records.
        let intake = or_exit(unsafe { engine.start_pool(cfg, &*plugin, rt.handle()) });
        services.push((plugin, intake));
    }
    {
        let wake = Arc::clone(&wake);
        engine.set_workers_done_notify(Arc::new(move || {
            let mut state = wake.0.lock().unwrap();
            state.workers_done = true;
            wake.1.notify_one();
        }));
    }
    let pools: Arc<[Arc<Pool>]> = engine.pools().into();
    let mut tasks = JoinSet::new();
    for (plugin, intake) in services {
        let name = plugin.name();
        let otel = otel.clone();
        let stop = stop.subscribe();
        tasks.spawn_on(
            async move { (name, plugin.serve(intake, otel, stop, grace).await) },
            rt.handle(),
        );
    }
    let stopped = stop.subscribe();
    let plugins_wake = Arc::clone(&wake);
    rt.spawn(async move {
        while let Some(result) = tasks.join_next().await {
            let (name, result) = result.unwrap_or_else(|e| ("task", Err(e.into())));
            service_end(&format!("plugin {name}"), result, &stopped, &plugins_wake);
        }
        let mut state = plugins_wake.0.lock().unwrap();
        state.plugins_done = true;
        plugins_wake.1.notify_one();
    });
    let otel_sink = otel.as_ref().map(|o| o.sink());
    let obs = obs.map(|server| {
        let build = rapira_observability::Build {
            version: env!("CARGO_PKG_VERSION"),
            php_version: rapira_sapi::linked_php_version(),
        };
        let stopped = stop.subscribe();
        let obs_wake = Arc::clone(&wake);
        let pools = Arc::clone(&pools);
        or_exit(
            thread::Builder::new()
                .name("rapira-obs".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        server.serve(pools, build, otel_sink, stopped.clone(), grace)
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("observability thread panicked")));
                    service_end("observability", result, &stopped, &obs_wake);
                    let mut state = obs_wake.0.lock().unwrap();
                    state.obs_done = true;
                    obs_wake.1.notify_one();
                })
                .context("starting observability"),
        )
    });

    let mut deadline: Option<Instant> = None;
    let failed = loop {
        let action = {
            let mut state = wake.0.lock().unwrap();
            loop {
                let action = state.next_action();
                if action != Action::Wait {
                    break action;
                }
                match deadline {
                    None => state = wake.1.wait(state).unwrap(),
                    Some(until) => {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            let code = i32::from(state.failed);
                            drop(state);
                            error!(target: "rapira", "stop deadline reached; exiting without PHP module shutdown");
                            rapira_sapi::exit::exit(code);
                        }
                        let (guard, _) = wake.1.wait_timeout(state, left).unwrap();
                        state = guard;
                    }
                }
            }
        };
        match action {
            Action::Wait => unreachable!(),
            Action::PrintStatus => status(&pools),
            Action::Reload => {
                info!(target: "rapira", "reloading all pools");
                engine.reload();
            }
            Action::BeginDrain => {
                deadline = Some(Instant::now() + settings.server.stop_timeout);
                stop.send_replace(true);
                info!(target: "rapira", "stopping server");
                engine.begin_drain();
            }
            Action::Finish { failed } => break failed,
            Action::ForceExit(code) => rapira_sapi::exit::exit(code),
        }
    };
    {
        let mut state = wake.0.lock().unwrap();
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
    if let Some(thread) = obs {
        thread.join().expect("observability caught its panic");
    }
    drop(engine);
    let deadline = deadline.expect("the server set a deadline when it started the drain");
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
    ensure!(!failed, "a server listener stopped");
    Ok(())
}

/// A listener failure wakes the main loop directly. During an operator stop, a cut drain still exits successfully.
fn service_end(name: &str, result: Result<()>, stop: &watch::Receiver<bool>, wake: &Wake) {
    if let Err(e) = result {
        error!(target: "rapira", "{name}: {e:#}");
    }
    if !*stop.borrow() {
        let mut state = wake.0.lock().unwrap();
        state.failed = true;
        wake.1.notify_one();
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

fn or_exit<T>(result: Result<T>) -> T {
    result.unwrap_or_else(|e| {
        error!(target: "rapira", "{e:#}");
        rapira_sapi::exit::exit(1);
    })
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
}
