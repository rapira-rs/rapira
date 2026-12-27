use std::sync::{Arc, OnceLock};

use temporalio_sdk_core::{CoreRuntime, RuntimeOptions};
use tokio::sync::watch;

static DEFAULT_RUNTIME: OnceLock<Arc<CoreRuntime>> = OnceLock::new();
static SHUTDOWN_RX: OnceLock<watch::Receiver<bool>> = OnceLock::new();

/// Creates a new unshared `CoreRuntime` backed by `rapira serve`'s shared IO runtime.
pub(crate) fn create() -> Result<Arc<CoreRuntime>, String> {
    let ctx = rapira_sapi::runtime_context().ok_or_else(|| {
        "Temporal Runtime is not available before server IO runtime initialization".to_owned()
    })?;

    // Disable automatic environment probes so Runtime creation never performs
    // synchronous OS or filesystem checks on a PHP worker thread.
    let options = RuntimeOptions::builder()
        .disable_environment_info(true)
        .build()
        .map_err(|err| format!("building Temporal RuntimeOptions: {err}"))?;

    let _entered = ctx.io().enter();
    let core = CoreRuntime::new_assume_tokio(options)
        .map_err(|err| format!("initializing Temporal CoreRuntime: {err}"))?;

    // CoreRuntime::Drop clears the current thread's tracing subscriber guard.
    // Require no installed subscriber here so dropping a Runtime on a PHP
    // worker thread cannot clear another handle's subscriber.
    assert!(
        core.telemetry().trace_subscriber().is_none(),
        "Temporal CoreRuntime must not install a thread-local tracing subscriber"
    );

    Ok(Arc::new(core))
}

/// Returns the shared process-wide default `CoreRuntime`.
pub(crate) fn shared_default() -> Result<Arc<CoreRuntime>, String> {
    if let Some(core) = DEFAULT_RUNTIME.get() {
        return Ok(Arc::clone(core));
    }
    let core = create()?;
    let shared = DEFAULT_RUNTIME.get_or_init(|| core);
    Ok(Arc::clone(shared))
}

/// Returns `true` when the `rapira serve` shutdown signal has been triggered.
pub(crate) fn is_shutdown_requested() -> bool {
    if let Some(rx) = SHUTDOWN_RX.get() {
        return *rx.borrow();
    }
    let Some(ctx) = rapira_sapi::runtime_context() else {
        return false;
    };
    let rx = SHUTDOWN_RX.get_or_init(|| ctx.shutdown());
    *rx.borrow()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_mode_rejects_runtime_before_io_context_init() {
        let create_err = match create() {
            Ok(_) => panic!("expected create() to reject uninitialized server IO context"),
            Err(err) => err,
        };
        let default_err = match shared_default() {
            Ok(_) => panic!("expected shared_default() to reject uninitialized server IO context"),
            Err(err) => err,
        };
        assert_eq!(
            create_err,
            "Temporal Runtime is not available before server IO runtime initialization"
        );
        assert_eq!(default_err, create_err);
        assert!(DEFAULT_RUNTIME.get().is_none());
        assert!(!is_shutdown_requested());
        assert!(SHUTDOWN_RX.get().is_none());
    }
}
