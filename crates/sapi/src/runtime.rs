use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::engine::Workers;
use crate::env::PoolEnv;

static CLI_MODE: AtomicBool = AtomicBool::new(false);
static RUNTIME_CTX: OnceLock<RuntimeContext> = OnceLock::new();

pub(crate) fn set_cli_mode(enabled: bool) {
    CLI_MODE.store(enabled, Ordering::Release);
}

/// Returns true when this process started in CLI mode (`rapira php`).
pub fn is_cli_mode() -> bool {
    CLI_MODE.load(Ordering::Acquire)
}

/// Process-wide Tokio, worker, env, and shutdown state shared across plugins and CLI threads.
pub struct RuntimeContext {
    workers: Arc<Workers>,
    io: tokio::runtime::Handle,
    default_env: Arc<PoolEnv>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    graceful_shutdown: Arc<AtomicBool>,
}

impl RuntimeContext {
    pub fn io(&self) -> &tokio::runtime::Handle {
        &self.io
    }

    pub fn shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.clone()
    }

    pub fn enable_graceful_shutdown(&self) {
        self.graceful_shutdown.store(true, Ordering::Release);
    }

    pub(crate) fn default_env(&self) -> &Arc<PoolEnv> {
        &self.default_env
    }

    pub(crate) fn workers(&self) -> &Arc<Workers> {
        &self.workers
    }
}

pub(crate) fn install_runtime_context(
    workers: Arc<Workers>,
    io: tokio::runtime::Handle,
    default_env: Arc<PoolEnv>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    graceful_shutdown: Arc<AtomicBool>,
) {
    let _ = RUNTIME_CTX.set(RuntimeContext {
        workers,
        io,
        default_env,
        shutdown,
        graceful_shutdown,
    });
}

/// Returns the process-wide host runtime context once initialized by `Engine::init_runtime_context`.
pub fn runtime_context() -> Option<&'static RuntimeContext> {
    RUNTIME_CTX.get()
}
