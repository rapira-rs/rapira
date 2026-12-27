use tracing::Level;

use crate::{callbacks::guard, zend, zend_object, zend_string};

/// # Safety
/// `level` is NULL or a live LogLevel enum case.
unsafe fn level_from_case(level: *mut zend_object) -> Level {
    if level.is_null() {
        return Level::INFO;
    }
    // SAFETY: caller guarantees `level` is a live LogLevel enum case when non-null.
    match unsafe { zend::enum_case_name(level) } {
        Some(b"Error") => Level::ERROR,
        Some(b"Warning") => Level::WARN,
        Some(b"Info") => Level::INFO,
        Some(b"Debug") => Level::DEBUG,
        Some(b"Trace") => Level::TRACE,
        _ => Level::ERROR,
    }
}

#[inline]
fn app_log_enabled(level: Level) -> bool {
    match level {
        Level::ERROR => tracing::enabled!(target: "app", Level::ERROR),
        Level::WARN => tracing::enabled!(target: "app", Level::WARN),
        Level::INFO => tracing::enabled!(target: "app", Level::INFO),
        Level::DEBUG => tracing::enabled!(target: "app", Level::DEBUG),
        Level::TRACE => tracing::enabled!(target: "app", Level::TRACE),
    }
}

/// # Safety
/// `level` is NULL or a live LogLevel case.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_log_enabled(level: *mut zend_object) -> bool {
    guard(false, || {
        // SAFETY: caller guarantees `level` is NULL or a live LogLevel case.
        app_log_enabled(unsafe { level_from_case(level) })
    })
}

/// # Safety
/// The caller owns the message and the optional JSON string for the call.
/// `level` is NULL or a live LogLevel case.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_log_call(
    message: *mut zend_string,
    level: *mut zend_object,
    context: *mut zend_string,
) {
    guard((), || {
        // SAFETY: caller owns `message`, optional `context`, and optional LogLevel `level` for the call.
        unsafe {
            let lvl = level_from_case(level);
            if !app_log_enabled(lvl) {
                return;
            }
            let message = String::from_utf8_lossy(zend::zstr_bytes(message));
            if context.is_null() {
                crate::diagnostics::event_at!("app", lvl, "{}", message);
            } else {
                crate::diagnostics::event_at!(
                    "app", lvl, message = %message,
                    context = %String::from_utf8_lossy(zend::zstr_bytes(context))
                );
            }
        }
    })
}
