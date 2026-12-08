use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::engine::{Engine, Workers};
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
    graceful_shutdown: AtomicBool,
}

impl RuntimeContext {
    pub fn io(&self) -> &tokio::runtime::Handle {
        &self.io
    }

    pub fn shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.clone()
    }

    pub fn graceful_shutdown(&self) -> bool {
        self.graceful_shutdown.load(Ordering::Acquire)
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

impl Engine {
    /// Installs the process-wide host runtime context shared across CLI threads and plugins.
    pub fn init_runtime_context(
        &self,
        io: tokio::runtime::Handle,
        shutdown: tokio::sync::watch::Receiver<bool>,
        graceful_shutdown: bool,
    ) {
        let _ = RUNTIME_CTX.set(RuntimeContext {
            workers: Arc::clone(&self.workers),
            io,
            default_env: Arc::new(PoolEnv::new(&std::collections::BTreeMap::new())),
            shutdown,
            graceful_shutdown: AtomicBool::new(graceful_shutdown),
        });
    }
}

/// Returns the process-wide host runtime context once initialized by `Engine::init_runtime_context`.
pub fn runtime_context() -> Option<&'static RuntimeContext> {
    RUNTIME_CTX.get()
}
