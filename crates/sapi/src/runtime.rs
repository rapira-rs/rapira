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
pub(crate) fn is_cli_mode() -> bool {
    CLI_MODE.load(Ordering::Acquire)
}

/// Process-wide Tokio, worker, env, and shutdown state shared across `rapira serve` plugins.
pub struct RuntimeContext {
    workers: Arc<Workers>,
    io: tokio::runtime::Handle,
    default_env: Arc<PoolEnv>,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

impl RuntimeContext {
    pub fn io(&self) -> &tokio::runtime::Handle {
        &self.io
    }

    pub fn shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.clone()
    }

    pub(crate) fn default_env(&self) -> &Arc<PoolEnv> {
        &self.default_env
    }

    pub(crate) fn workers(&self) -> &Arc<Workers> {
        &self.workers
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
            io,
            default_env: Arc::new(PoolEnv::new(&std::collections::BTreeMap::new())),
            shutdown,
        });
    }
}

/// Current host runtime state for this process.
#[derive(Clone, Copy)]
pub enum HostRuntime {
    /// `rapira serve` after `Engine::init_runtime_context` has published the shared IO runtime.
    Serve(&'static RuntimeContext),
    /// `rapira php` classic CLI mode without a server IO runtime.
    Cli,
    /// Startup before `Engine::init_runtime_context` runs (for example server `opcache.preload`).
    Uninitialized,
}

/// Returns the current host runtime state for this process.
pub fn runtime_context() -> HostRuntime {
    if let Some(ctx) = RUNTIME_CTX.get() {
        return HostRuntime::Serve(ctx);
    }
    if is_cli_mode() {
        HostRuntime::Cli
    } else {
        HostRuntime::Uninitialized
    }
}
