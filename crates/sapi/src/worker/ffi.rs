use std::ffi::c_int;
use std::ptr::null_mut;

use crate::callbacks::{fatal_error_recorded, guard};
use crate::context::ctx;
use crate::{
    RAPIRA_HANDLE_RECYCLE, RAPIRA_HANDLE_STOP, rapira_ce_closed_exception, rapira_take_had_fatal,
    zend, zend_fcall_info, zend_fcall_info_cache, zval,
};

use super::dispatcher::CLOSED_MSG;
use super::{RecvMode, with_active};

/// # Safety
/// Called from the C `handle_request` shell on a resident worker thread inside its active request with valid `fci` and `fcc`.
#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_handle_request(
    fci: *mut zend_fcall_info,
    fcc: *mut zend_fcall_info_cache,
) -> c_int {
    guard(RAPIRA_HANDLE_RECYCLE, || {
        with_active(|w| w.handle_request(fci, fcc)).unwrap_or(RAPIRA_HANDLE_STOP)
    }) as c_int
}

/// # Safety
/// Called from C (`rapira_finish_request`) on a worker thread inside an active request whose `CgiExchange` is bound in `SG(server_context)`.
#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_finish_response(flush_failed: bool) {
    guard((), || unsafe {
        if let Some(c) = ctx() {
            // Shutdown functions, destructors, and the teardown flush can also report a fatal error.
            c.finish_response(flush_failed || fatal_error_recorded() || rapira_take_had_fatal());
        }
    });
}

/// # Safety
/// `timeout_us >= -1`. `rv` is the return value of the receive shell, `timed_out` is writable, and the engine is active on this thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_receive(
    timeout_us: i64,
    rv: *mut zval,
    timed_out: *mut bool,
) -> bool {
    unsafe { *timed_out = false };
    guard(false, || {
        with_active(|w| unsafe { w.receive_into(rv, RecvMode::Wait(timeout_us), timed_out) })
            .unwrap_or_else(|| {
                unsafe { zend::throw_exception(rapira_ce_closed_exception, CLOSED_MSG) };
                false
            })
    })
}

/// # Safety
/// As `rapira_rs_receive`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_try_receive(rv: *mut zval) -> bool {
    guard(false, || {
        with_active(|w| unsafe { w.receive_into(rv, RecvMode::Try, null_mut()) }).unwrap_or_else(
            || {
                unsafe { zend::throw_exception(rapira_ce_closed_exception, CLOSED_MSG) };
                false
            },
        )
    })
}

/// Writes the two counts of a `DispatcherInfo` object: intake depth and unfinalized units held by this worker.
/// # Safety
/// `pending` and `active` are writable, the engine is active on this thread, and no plugin holds `&mut Held`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_dispatcher_counts(pending: *mut i64, active: *mut i64) {
    guard((), || unsafe {
        if with_active(|w| {
            *pending = w.pool.pending() as i64;
            *active = w.active_count() as i64;
        })
        .is_none()
        {
            *pending = 0;
            *active = 0;
        }
    })
}
