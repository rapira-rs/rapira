use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::engine::{Engine, Workers};
use crate::env::PoolEnv;
use crate::future::InFlight;

static CLI_MODE: AtomicBool = AtomicBool::new(false);
static RUNTIME_CTX: OnceLock<RuntimeContext> = OnceLock::new();

pub(crate) fn set_cli_mode(enabled: bool) {
    CLI_MODE.store(enabled, Ordering::Release);
}

/// Returns true when this process started in CLI mode (`rapira php`).
pub(crate) fn is_cli_mode() -> bool {
    CLI_MODE.load(Ordering::Acquire)
}

/// Process-wide Tokio, worker, env, and shutdown state shared across `rapira serve` plugins.
pub struct RuntimeContext {
    workers: Arc<Workers>,
    has_pools: bool,
    io: tokio::runtime::Handle,
    default_env: OnceLock<Arc<PoolEnv>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    in_flight: InFlight,
}

impl RuntimeContext {
    pub fn io(&self) -> &tokio::runtime::Handle {
        &self.io
    }

    pub fn shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.clone()
    }

    /// Waits for all in-flight spawned client futures to finish within `timeout`.
    /// Returns the number of futures still unfinished when `timeout` elapsed.
    pub async fn drain_futures(&self, timeout: Duration) -> usize {
        self.in_flight.wait_idle(timeout).await
    }

    pub(crate) fn in_flight(&self) -> &InFlight {
        &self.in_flight
    }

    pub(crate) fn default_env(&self) -> &Arc<PoolEnv> {
        self.default_env
            .get_or_init(|| Arc::new(PoolEnv::new(&BTreeMap::new())))
    }

    pub(crate) fn workers(&self) -> &Arc<Workers> {
        &self.workers
    }

    /// True when `Engine::start` configured at least one PHP worker pool.
    pub(crate) fn has_pools(&self) -> bool {
        self.has_pools
    }
}

impl Engine {
    /// Installs the process-wide host runtime context shared across `rapira serve` plugins.
    pub fn init_runtime_context(
        &self,
        io: tokio::runtime::Handle,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let _ = RUNTIME_CTX.set(RuntimeContext {
            workers: Arc::clone(&self.workers),
            has_pools: self.has_pools,
            io,
            default_env: OnceLock::new(),
            shutdown,
            in_flight: InFlight::default(),
        });
    }
}

/// Returns the process-wide host runtime context once initialized by `Engine::init_runtime_context`.
pub fn runtime_context() -> Option<&'static RuntimeContext> {
    RUNTIME_CTX.get()
}
