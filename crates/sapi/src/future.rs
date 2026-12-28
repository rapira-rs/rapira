//! Generic host-backed `Rapira\Future` state machine shared by all client plugins.

use std::ffi::c_int;
use std::future::{Future, pending};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};

use crate::callbacks::guard;
use crate::runtime::RuntimeContext;
use crate::stream::PausedTimer;
use crate::{
    RAPIRA_FUTURE_AWAIT_INTERRUPTED, RAPIRA_FUTURE_AWAIT_REJECTED, RAPIRA_FUTURE_AWAIT_RESOLVED,
    RAPIRA_FUTURE_AWAIT_TIMEOUT, zend_class_entry, zval,
};

/// A Rust result that can be materialized into a PHP `zval` on `Future::await()`.
///
/// Implementations borrow `self` without taking ownership so host-owned storage can reclaim
/// buffers cleanly if a Zend allocation triggers a PHP OOM `zend_bailout()`.
pub trait FutureOutput: Send + Sync + 'static {
    /// Writes the PHP return value into `rv` (which starts as `IS_UNDEF`).
    /// # Safety
    /// The PHP engine is active on this thread and `rv` points to an uninitialized `zval` slot.
    unsafe fn write_zval(&self, rv: *mut zval);
}

impl FutureOutput for () {
    unsafe fn write_zval(&self, rv: *mut zval) {
        // SAFETY: `rv` is a valid writable zval slot; `IS_NULL` needs no engine allocation.
        unsafe {
            (*rv).u1.type_info = crate::IS_NULL;
        }
    }
}

impl FutureOutput for bool {
    unsafe fn write_zval(&self, rv: *mut zval) {
        // SAFETY: `rv` is a valid writable zval slot; boolean tags need no engine allocation.
        unsafe {
            (*rv).u1.type_info = if *self {
                crate::IS_TRUE
            } else {
                crate::IS_FALSE
            };
        }
    }
}

/// Failure outcome of a client plugin future.
#[derive(Debug)]
pub struct FutureError {
    /// Tracing target for unawaited failure logs (for example `"kv"`).
    pub target: &'static str,
    /// MINIT-registered PHP exception class entry thrown by `Future::await()`.
    pub ce: *mut zend_class_entry,
    /// Human-readable error message (sanitized of NUL bytes before passing to Zend).
    pub message: String,
}

// SAFETY: `ce` points to a MINIT-registered Zend class entry that stays immutable for the process lifetime.
unsafe impl Send for FutureError {}
// SAFETY: same immutable MINIT lifetime guarantee as `Send`.
unsafe impl Sync for FutureError {}

impl FutureError {
    fn sanitize(mut self) -> Self {
        if self.message.contains('\0') {
            self.message = self.message.replace('\0', "\u{FFFD}");
        }
        self
    }
}

/// Tracks in-flight background futures spawned on the shared IO runtime so shutdown can drain them.
#[derive(Default)]
pub(crate) struct InFlight {
    count: AtomicUsize,
    zero: Notify,
}

pub(crate) struct InFlightGuard<'a>(&'a InFlight);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.zero.notify_waiters();
        }
    }
}

impl InFlight {
    pub(crate) fn enter(&self) -> InFlightGuard<'_> {
        self.count.fetch_add(1, Ordering::Relaxed);
        InFlightGuard(self)
    }

    /// Waits until all in-flight tasks finish or `timeout` elapses. Returns the unfinished count.
    pub(crate) async fn wait_idle(&self, timeout: Duration) -> usize {
        let notified = self.zero.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let current = self.count.load(Ordering::Acquire);
        if current == 0 || timeout.is_zero() {
            return current;
        }
        let _ = tokio::time::timeout(timeout, notified).await;
        self.count.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParkOutcome {
    Ready,
    Timeout,
    Interrupted,
}

/// Shared settlement cell owned by both the spawned Tokio task and the PHP `Future` object.
/// Whichever drops last runs `Drop`: if an error was never awaited, it logs to the host log.
pub(crate) struct FutureSlot<T> {
    done: AtomicBool,
    consumed: AtomicBool,
    outcome: OnceLock<Result<T, FutureError>>,
    notify: Notify,
}

impl<T> FutureSlot<T> {
    fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
            consumed: AtomicBool::new(false),
            outcome: OnceLock::new(),
            notify: Notify::new(),
        }
    }

    fn complete(&self, outcome: Result<T, FutureError>) {
        let outcome = outcome.map_err(FutureError::sanitize);
        let _ = self.outcome.set(outcome);
        self.done.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    fn is_complete(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

impl<T> Drop for FutureSlot<T> {
    fn drop(&mut self) {
        if !*self.consumed.get_mut()
            && let Some(Err(err)) = self.outcome.get()
        {
            tracing::error!(
                target: "rapira",
                plugin = err.target,
                "unawaited future failed: {}",
                err.message
            );
        }
    }
}

struct PanicGuard<T> {
    slot: Arc<FutureSlot<T>>,
}

impl<T> Drop for PanicGuard<T> {
    fn drop(&mut self) {
        if !self.slot.is_complete() {
            self.slot.complete(Err(FutureError {
                target: "rapira",
                ce: std::ptr::null_mut(),
                message: "background future aborted".to_owned(),
            }));
        }
    }
}

trait ErasedFuture: Send + Sync + 'static {
    fn is_complete(&self) -> bool;
    fn wait(&self, timeout_us: i64) -> ParkOutcome;
    /// Borrows the settled outcome without taking ownership or holding a lock across Zend calls.
    /// # Safety
    /// The PHP engine is active on this thread, `memo` is writable (`IS_UNDEF`), and `ex_ce` is valid.
    unsafe fn write_into_zval(&self, memo: *mut zval, ex_ce: *mut *mut zend_class_entry) -> c_int;
}

impl<T: FutureOutput> ErasedFuture for FutureSlot<T> {
    fn is_complete(&self) -> bool {
        FutureSlot::is_complete(self)
    }

    fn wait(&self, timeout_us: i64) -> ParkOutcome {
        wait_interruptible(&self.done, &self.notify, timeout_us)
    }

    unsafe fn write_into_zval(&self, memo: *mut zval, ex_ce: *mut *mut zend_class_entry) -> c_int {
        let Some(outcome) = self.outcome.get() else {
            return -1;
        };
        // Mark awaited before Zend allocation so an OOM bailout does not emit a spurious unawaited log.
        self.consumed.store(true, Ordering::Relaxed);
        match outcome {
            Ok(val) => {
                // SAFETY: caller guarantees active PHP thread and writable `memo`.
                unsafe { val.write_zval(memo) };
                RAPIRA_FUTURE_AWAIT_RESOLVED as c_int
            }
            Err(err) => {
                // SAFETY: `err.message` was sanitized in `complete()`; caller guarantees valid pointers.
                unsafe {
                    crate::rapira_zval_stringl(
                        memo,
                        crate::zend::ptr_or_empty(err.message.as_bytes()),
                        err.message.len(),
                    );
                    *ex_ce = err.ce;
                }
                RAPIRA_FUTURE_AWAIT_REJECTED as c_int
            }
        }
    }
}

/// Fat-pointer slot stored inside `rapira_future_obj.handle` (rapira_future.c).
/// `zend_object_alloc` zeroes the prefix, so a fresh object holds `None`.
#[repr(transparent)]
pub struct FuturePtr(Option<NonNull<dyn ErasedFuture>>);

const _: () = assert!(
    size_of::<FuturePtr>() == 2 * size_of::<*const ()>()
        && align_of::<FuturePtr>() == align_of::<*const ()>()
);
const _: () = assert!(
    unsafe { MaybeUninit::<FuturePtr>::zeroed().assume_init() }
        .0
        .is_none()
);

/// Initializes `rv` as an already-resolved `Rapira\Internal\Future` from a borrowed output.
/// # Safety
/// The PHP engine is active on this thread, `rv` is writable, and the caller keeps `val` in
/// host-owned storage if `T` owns heap allocations so a Zend OOM bailout cannot leak it.
pub unsafe fn return_resolved<T: FutureOutput>(val: &T, rv: *mut zval) {
    // SAFETY: `rapira_future_init_resolved` returns the object's uninitialized `memo` slot.
    unsafe {
        let memo = crate::rapira_future_init_resolved(rv);
        val.write_zval(memo);
    }
}

/// Allocates a pending `Rapira\Internal\Future` in `rv` and returns its handle slot.
/// Call this before pulling owned futures or errors onto the stack so an OOM bailout leaks nothing.
/// # Safety
/// The PHP engine is active on this thread and `rv` points to the return value slot.
pub unsafe fn alloc_pending(rv: *mut zval) -> *mut FuturePtr {
    unsafe { crate::rapira_future_init_pending(rv).cast::<FuturePtr>() }
}

/// Attaches an already-failed `FutureError` to a pre-allocated pending handle slot.
/// Keeps the error in a settled `FutureSlot` so an unawaited failure still logs on drop.
/// # Safety
/// `handle` was returned by `alloc_pending` and holds `None`.
pub unsafe fn attach_rejected(handle: *mut FuturePtr, err: FutureError) {
    let slot = Arc::new(FutureSlot::<()>::new());
    slot.complete(Err(err));
    let erased: Arc<dyn ErasedFuture> = slot;
    // SAFETY: `handle` points into a freshly initialized `rapira_future_obj` prefix.
    unsafe {
        (*handle).0 = NonNull::new(Arc::into_raw(erased).cast_mut());
    }
}

/// Spawns `fut` onto the shared Tokio IO runtime and attaches its slot to a pre-allocated handle.
/// A `PanicGuard` completes the slot with an error if the spawned task panics or aborts.
/// # Safety
/// `handle` was returned by `alloc_pending` and holds `None`.
pub unsafe fn attach_spawned<T, F>(handle: *mut FuturePtr, ctx: &'static RuntimeContext, fut: F)
where
    T: FutureOutput,
    F: Future<Output = Result<T, FutureError>> + Send + 'static,
{
    let slot = Arc::new(FutureSlot::<T>::new());
    let guard = PanicGuard {
        slot: Arc::clone(&slot),
    };
    let erased: Arc<dyn ErasedFuture> = slot;
    let in_flight = ctx.in_flight().enter();
    ctx.io().spawn(async move {
        let _in_flight = in_flight;
        let outcome = fut.await;
        guard.slot.complete(outcome);
    });
    // SAFETY: `handle` points into a freshly initialized `rapira_future_obj` prefix.
    unsafe {
        (*handle).0 = NonNull::new(Arc::into_raw(erased).cast_mut());
    }
}

async fn wait_parked(
    done: &AtomicBool,
    notify: &Notify,
    until: Option<tokio::time::Instant>,
    mut interrupt: Option<watch::Receiver<bool>>,
) -> ParkOutcome {
    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if done.load(Ordering::Acquire) {
        return ParkOutcome::Ready;
    }
    let wake = async {
        match &mut interrupt {
            Some(rx) => {
                let _ = rx.wait_for(|&fired| fired).await;
            }
            None => pending().await,
        }
    };
    let deadline = async {
        match until {
            Some(t) => tokio::time::sleep_until(t).await,
            None => pending().await,
        }
    };
    tokio::select! {
        biased;
        () = wake => ParkOutcome::Interrupted,
        () = &mut notified => ParkOutcome::Ready,
        () = deadline => {
            if done.load(Ordering::Acquire) {
                ParkOutcome::Ready
            } else {
                ParkOutcome::Timeout
            }
        }
    }
}

/// Parks the PHP worker thread while waiting for a pending `FutureSlot`, pausing PHP's execution
/// timer, clamping to remaining wall-clock budget, and honoring watchdog interrupts.
fn wait_interruptible(done: &AtomicBool, notify: &Notify, timeout_us: i64) -> ParkOutcome {
    if done.load(Ordering::Acquire) {
        return ParkOutcome::Ready;
    }
    if timeout_us == 0 {
        return ParkOutcome::Timeout;
    }
    // SAFETY: called on an active PHP worker thread.
    let Ok(timer) = (unsafe { PausedTimer::pause() }) else {
        return ParkOutcome::Interrupted;
    };

    let park_start = timer.park_start();
    let user_deadline =
        (timeout_us > 0).then(|| park_start + Duration::from_micros(timeout_us as u64));
    let deadline = timer.deadline(user_deadline);

    let Some(handle) = Handle::try_current()
        .ok()
        .or_else(|| crate::runtime_context().map(|ctx| ctx.io().clone()))
    else {
        let _ = timer.finish();
        return if done.load(Ordering::Acquire) {
            ParkOutcome::Ready
        } else {
            ParkOutcome::Interrupted
        };
    };

    let got = handle.block_on(wait_parked(
        done,
        notify,
        deadline.map(Into::into),
        crate::watchdog::wake(),
    ));

    if got == ParkOutcome::Interrupted || (got == ParkOutcome::Timeout && timer.wall_expired()) {
        timer.expire();
        return ParkOutcome::Interrupted;
    }

    if timer.finish().is_err() {
        return ParkOutcome::Interrupted;
    }

    got
}

/// # Safety
/// `handle` points to the handle slot of a live `Rapira\Internal\Future` object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_future_is_complete(handle: *const FuturePtr) -> bool {
    guard(false, || unsafe {
        let Some(ptr) = (*handle).0 else {
            return false;
        };
        ptr.as_ref().is_complete()
    })
}

/// # Safety
/// `handle`, `memo`, and `ex_ce` are valid pointers from a live `Rapira\Internal\Future::await()` call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_future_await(
    handle: *mut FuturePtr,
    timeout_us: i64,
    memo: *mut zval,
    ex_ce: *mut *mut zend_class_entry,
) -> c_int {
    guard(-1, || unsafe {
        let Some(ptr) = (*handle).0 else {
            return -1;
        };
        match ptr.as_ref().wait(timeout_us) {
            ParkOutcome::Interrupted => RAPIRA_FUTURE_AWAIT_INTERRUPTED as c_int,
            ParkOutcome::Timeout => RAPIRA_FUTURE_AWAIT_TIMEOUT as c_int,
            ParkOutcome::Ready => {
                // Keep (*handle).0 populated while write_into_zval allocates in PHP so a PHP OOM
                // zend_bailout() still reclaims the Arc through rapira_future_free.
                let status = ptr.as_ref().write_into_zval(memo, ex_ce);
                if let Some(ptr) = (*handle).0.take() {
                    drop(Arc::from_raw(ptr.as_ptr()));
                }
                status
            }
        }
    })
}

/// # Safety
/// `handle` points to the handle slot of a `Rapira\Internal\Future` object being freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_future_drop(handle: *mut FuturePtr) {
    guard((), || unsafe {
        let Some(ptr) = (*handle).0.take() else {
            return;
        };
        drop(Arc::from_raw(ptr.as_ptr()));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn future_slot_transitions_and_sanitizes_nul_errors() {
        let slot = FutureSlot::<u32>::new();
        assert!(!slot.is_complete());
        assert!(slot.outcome.get().is_none());

        slot.complete(Ok(42));
        assert!(slot.is_complete());
        assert_eq!(slot.outcome.get().unwrap().as_ref().unwrap(), &42);

        let err_slot = FutureSlot::<()>::new();
        err_slot.complete(Err(FutureError {
            target: "kv",
            ce: std::ptr::null_mut(),
            message: "a\0b\0c".to_owned(),
        }));
        err_slot.consumed.store(true, Ordering::Relaxed);
        let err = err_slot.outcome.get().unwrap().as_ref().unwrap_err();
        assert_eq!(err.message, "a\u{FFFD}b\u{FFFD}c");
    }

    #[test]
    fn panic_guard_completes_abandoned_slot_with_error() {
        let slot = Arc::new(FutureSlot::<()>::new());
        {
            let _guard = PanicGuard {
                slot: Arc::clone(&slot),
            };
        }
        assert!(slot.is_complete());
        slot.consumed.store(true, Ordering::Relaxed);
        let err = slot.outcome.get().unwrap().as_ref().unwrap_err();
        assert_eq!(err.message, "background future aborted");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_parked_respects_watchdog_completion_and_deadline_precedence() {
        struct Case {
            name: &'static str,
            already_done: bool,
            interrupted: bool,
            complete_after_ms: Option<u64>,
            deadline_ms: Option<u64>,
            want: ParkOutcome,
        }
        let cases = [
            Case {
                name: "already completed returns ready immediately",
                already_done: true,
                interrupted: true,
                complete_after_ms: None,
                deadline_ms: Some(10),
                want: ParkOutcome::Ready,
            },
            Case {
                name: "watchdog interrupt beats pending future and deadline",
                already_done: false,
                interrupted: true,
                complete_after_ms: None,
                deadline_ms: Some(100),
                want: ParkOutcome::Interrupted,
            },
            Case {
                name: "completion before deadline returns ready",
                already_done: false,
                interrupted: false,
                complete_after_ms: Some(5),
                deadline_ms: Some(50),
                want: ParkOutcome::Ready,
            },
            Case {
                name: "deadline before completion returns timeout",
                already_done: false,
                interrupted: false,
                complete_after_ms: Some(100),
                deadline_ms: Some(10),
                want: ParkOutcome::Timeout,
            },
        ];

        for case in cases {
            let slot = Arc::new(FutureSlot::<u32>::new());
            if case.already_done {
                slot.complete(Ok(1));
            }
            if let Some(ms) = case.complete_after_ms {
                let s = Arc::clone(&slot);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    s.complete(Ok(7));
                });
            }
            let wake = watch::Sender::new(case.interrupted);
            let until = case
                .deadline_ms
                .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
            let got = wait_parked(&slot.done, &slot.notify, until, Some(wake.subscribe())).await;
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn in_flight_wait_idle_waits_for_guards_and_reports_remaining() {
        static TRACKER: InFlight = InFlight {
            count: AtomicUsize::new(0),
            zero: Notify::const_new(),
        };
        assert_eq!(TRACKER.wait_idle(Duration::from_millis(1)).await, 0);

        let guard = TRACKER.enter();
        assert_eq!(TRACKER.wait_idle(Duration::ZERO).await, 1);
        assert_eq!(TRACKER.wait_idle(Duration::from_millis(5)).await, 1);

        let done = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(guard);
        });
        assert_eq!(TRACKER.wait_idle(Duration::from_secs(1)).await, 0);
        done.await.unwrap();
    }
}
