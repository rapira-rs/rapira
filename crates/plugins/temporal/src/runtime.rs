use std::sync::{Arc, Mutex};

use rapira_sapi::HostRuntime;
use temporalio_common::protos::temporal::api::worker::v1::environment_info::{
    Runtime, runtime::RuntimeType,
};
use temporalio_sdk_core::{CoreRuntime, RuntimeOptions, TokioRuntimeBuilder};

static DEFAULT_RUNTIME: Mutex<Option<Arc<CoreRuntime>>> = Mutex::new(None);

/// Creates a new unshared `CoreRuntime`.
pub(crate) fn create() -> Result<Arc<CoreRuntime>, String> {
    let ctx = match rapira_sapi::runtime_context() {
        HostRuntime::Serve(ctx) => Some(ctx),
        HostRuntime::Cli => None,
        HostRuntime::Uninitialized => {
            return Err(
                "Temporal Runtime is not available before server IO runtime initialization"
                    .to_owned(),
            );
        }
    };

    let version = format!(
        "rapira/{}; php/{}",
        env!("CARGO_PKG_VERSION"),
        rapira_sapi::linked_php_version(),
    );
    let options = RuntimeOptions::default().with_runtimes(vec![Runtime {
        r#type: RuntimeType::Native as i32,
        version,
    }]);

    let core = if let Some(ctx) = ctx {
        let _entered = ctx.io().enter();
        CoreRuntime::new_assume_tokio(options)
    } else {
        let mut builder = TokioRuntimeBuilder::default();
        builder.inner.thread_name("rapira-temporal-io");
        CoreRuntime::new(options, builder)
    }
    .map_err(|err| format!("initializing Temporal CoreRuntime: {err}"))?;
    Ok(Arc::new(core))
}

/// Returns the shared process-wide default `CoreRuntime`.
pub(crate) fn shared_default() -> Result<Arc<CoreRuntime>, String> {
    let mut slot = DEFAULT_RUNTIME
        .lock()
        .map_err(|_| "default Temporal runtime lock poisoned".to_owned())?;
    if let Some(core) = slot.as_ref() {
        return Ok(Arc::clone(core));
    }
    let core = create()?;
    *slot = Some(Arc::clone(&core));
    Ok(core)
}

/// Returns `true` when the `rapira serve` shutdown signal has been triggered.
pub(crate) fn is_shutdown_requested() -> bool {
    matches!(
        rapira_sapi::runtime_context(),
        HostRuntime::Serve(ctx) if *ctx.shutdown().borrow()
    )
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
        assert!(DEFAULT_RUNTIME.lock().expect("lock").is_none());
    }
}
