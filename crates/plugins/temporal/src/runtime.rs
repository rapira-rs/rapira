use std::sync::{Arc, Mutex};

use temporalio_common::protos::temporal::api::worker::v1::environment_info::{
    Runtime, runtime::RuntimeType,
};
use temporalio_sdk_core::{CoreRuntime, RuntimeOptions};

static CLI_TOKIO: Mutex<Option<tokio::runtime::Runtime>> = Mutex::new(None);
static DEFAULT_RUNTIME: Mutex<Option<Arc<CoreRuntime>>> = Mutex::new(None);

pub(crate) fn tokio_handle() -> Result<tokio::runtime::Handle, String> {
    if let Some(ctx) = rapira_sapi::runtime_context() {
        return Ok(ctx.io().clone());
    }
    let mut slot = CLI_TOKIO
        .lock()
        .map_err(|_| "CLI Tokio runtime lock poisoned".to_owned())?;
    if let Some(rt) = slot.as_ref() {
        return Ok(rt.handle().clone());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("rapira-temporal-io")
        .build()
        .map_err(|err| format!("starting Temporal IO runtime: {err}"))?;
    let handle = rt.handle().clone();
    *slot = Some(rt);
    Ok(handle)
}

fn format_runtime_version(rapira_version: &str, php_version: &str) -> String {
    format!("rapira/{rapira_version}; php/{php_version}")
}

fn build_core_runtime() -> Result<Arc<CoreRuntime>, String> {
    let handle = tokio_handle()?;
    let _entered = handle.enter();

    let version = format_runtime_version(
        env!("CARGO_PKG_VERSION"),
        &rapira_sapi::linked_php_version(),
    );
    let options = RuntimeOptions::default().with_runtimes(vec![Runtime {
        r#type: RuntimeType::Native as i32,
        version,
    }]);

    let core = CoreRuntime::new_assume_tokio(options)
        .map_err(|err| format!("initializing Temporal CoreRuntime: {err}"))?;
    Ok(Arc::new(core))
}

/// Owned handle to a Temporal `CoreRuntime` held by PHP `Runtime` objects.
pub(crate) struct RuntimeHandle {
    _core: Arc<CoreRuntime>,
}

impl RuntimeHandle {
    /// Returns the shared process-wide default `RuntimeHandle`.
    pub(crate) fn shared_default() -> Result<Self, String> {
        let mut slot = DEFAULT_RUNTIME
            .lock()
            .map_err(|_| "default Temporal runtime lock poisoned".to_owned())?;
        if let Some(core) = slot.as_ref() {
            return Ok(Self {
                _core: Arc::clone(core),
            });
        }
        let core = build_core_runtime()?;
        *slot = Some(Arc::clone(&core));
        Ok(Self { _core: core })
    }

    /// Creates a new unshared `RuntimeHandle`.
    pub(crate) fn create() -> Result<Self, String> {
        let core = build_core_runtime()?;
        Ok(Self { _core: core })
    }

    /// Returns `true` when the `rapira serve` shutdown signal has been triggered.
    pub(crate) fn is_shutdown_requested(&self) -> bool {
        rapira_sapi::runtime_context().is_some_and(|ctx| *ctx.shutdown().borrow())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_runtime_version_formats_host_and_php_versions() {
        struct Case {
            name: &'static str,
            rapira: &'static str,
            php: &'static str,
            want: &'static str,
        }
        let cases = [
            Case {
                name: "release version",
                rapira: "0.11.0",
                php: "8.6.0",
                want: "rapira/0.11.0; php/8.6.0",
            },
            Case {
                name: "dev version",
                rapira: "0.12.0-dev",
                php: "8.4.26",
                want: "rapira/0.12.0-dev; php/8.4.26",
            },
        ];
        for case in cases {
            assert_eq!(
                format_runtime_version(case.rapira, case.php),
                case.want,
                "{}",
                case.name
            );
        }
    }
}
