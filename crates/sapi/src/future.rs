//! Generic host-backed `Rapira\Future` state machine shared by all client plugins.

use std::ffi::c_int;
use std::future::{Future, pending};
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};

use crate::callbacks::guard;
use crate::runtime::RuntimeContext;
use crate::{
    RAPIRA_FUTURE_AWAIT_INTERRUPTED, RAPIRA_FUTURE_AWAIT_REJECTED, RAPIRA_FUTURE_AWAIT_RESOLVED,
    RAPIRA_FUTURE_AWAIT_TIMEOUT, RAPIRA_TIMER_EXPIRED, RAPIRA_TIMER_PAUSED, rapira_is_cpu_clock,
    rapira_timed_out, rapira_timer, rapira_timer_pause, rapira_timer_remaining_ns,
    rapira_timer_resume, rapira_timer_resume_ns, zend_class_entry, zval,
};

/// A Rust result that can be materialized into a PHP `zval` on `Future::await()`.
pub trait FutureOutput: Send + 'static {
    /// Writes the PHP return value into `rv` (which starts as `IS_UNDEF`).
    /// # Safety
    /// The PHP engine is active on this thread and `rv` points to an uninitialized `zval` slot.
    unsafe fn write_zval(self, rv: *mut zval);
}

impl FutureOutput for () {
    unsafe fn write_zval(self, rv: *mut zval) {
        // SAFETY: `rv` is a valid writable zval slot; `IS_NULL` needs no engine allocation.
        unsafe {
            (*rv).u1.type_info = crate::IS_NULL;
        }
    }
}

impl FutureOutput for bool {
    unsafe fn write_zval(self, rv: *mut zval) {
        // SAFETY: `rv` is a valid writable zval slot; boolean tags need no engine allocation.
        unsafe {
            (*rv).u1.type_info = if self {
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
    /// Human-readable error message.
    pub message: String,
}

// SAFETY: `ce` points to a MINIT-registered Zend class entry that stays immutable for the process lifetime.
unsafe impl Send for FutureError {}
// SAFETY: same immutable MINIT lifetime guarantee as `Send`.
unsafe impl Sync for FutureError {}

/// Tracks in-flight background futures spawned on the shared IO runtime so shutdown can drain them.
#[derive(Default)]
pub struct InFlight {
    count: AtomicUsize,
    zero: Notify,
}

pub(crate) struct InFlightGuard {
    in_flight: Arc<InFlight>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.in_flight.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.in_flight.zero.notify_waiters();
        }
    }
}

impl InFlight {
    pub(crate) fn enter(self: &Arc<Self>) -> InFlightGuard {
        self.count.fetch_add(1, Ordering::Relaxed);
        InFlightGuard {
            in_flight: Arc::clone(self),
        }
    }

    /// Waits until all in-flight tasks finish or `timeout` elapses. Returns true when idle.
    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let notified = self.zero.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.count.load(Ordering::Acquire) == 0 {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        tokio::time::timeout(timeout, notified).await.is_ok()
            || self.count.load(Ordering::Acquire) == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParkOutcome {
    Ready,
    Timeout,
    Interrupted,
}

/// Shared settlement cell owned by both the spawned Tokio task and the PHP `Future` object.
/// Whichever drops last runs `Drop`: if an error was never consumed by `await()`, it logs to the host log.
pub struct FutureSlot<T> {
    done: AtomicBool,
    state: Mutex<Option<Result<T, FutureError>>>,
    notify: Notify,
}

impl<T> Default for FutureSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> FutureSlot<T> {
    pub fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
            state: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    pub fn complete(&self, outcome: Result<T, FutureError>) {
        *self.state.lock().unwrap() = Some(outcome);
        self.done.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_complete(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub fn take(&self) -> Option<Result<T, FutureError>> {
        self.state.lock().unwrap().take()
    }
}

impl<T> Drop for FutureSlot<T> {
    fn drop(&mut self) {
        if let Some(Err(err)) = self.state.get_mut().unwrap().take() {
            tracing::error!(
                target: "rapira",
                plugin = err.target,
                "unawaited future failed: {}",
                err.message
            );
        }
    }
}

trait ErasedFuture: Send + Sync + 'static {
    fn is_complete(&self) -> bool;
    fn wait(&self, timeout_us: i64) -> ParkOutcome;
    /// Consumes the settled outcome and writes either the PHP value into `memo` or the sanitized
    /// error message string into `memo` with `*ex_ce` set.
    /// # Safety
    /// The PHP engine is active on this thread, `memo` is writable (`IS_UNDEF`), and `ex_ce` is valid.
    unsafe fn take_into_zval(&self, memo: *mut zval, ex_ce: *mut *mut zend_class_entry) -> c_int;
}

impl<T: FutureOutput> ErasedFuture for FutureSlot<T> {
    fn is_complete(&self) -> bool {
        FutureSlot::is_complete(self)
    }

    fn wait(&self, timeout_us: i64) -> ParkOutcome {
        wait_interruptible(&self.done, &self.notify, timeout_us)
    }

    unsafe fn take_into_zval(&self, memo: *mut zval, ex_ce: *mut *mut zend_class_entry) -> c_int {
        let Some(outcome) = self.take() else {
            return -1;
        };
        match outcome {
            Ok(val) => {
                // SAFETY: caller guarantees active PHP thread and writable `memo`.
                unsafe { val.write_zval(memo) };
                RAPIRA_FUTURE_AWAIT_RESOLVED as c_int
            }
            Err(err) => {
                let sanitized = sanitize_c_message(&err.message);
                // SAFETY: caller guarantees active PHP thread, valid `memo` and `ex_ce`.
                unsafe {
                    crate::rapira_zval_stringl(
                        memo,
                        crate::zend::ptr_or_empty(sanitized.as_bytes()),
                        sanitized.len(),
                    );
                    *ex_ce = err.ce;
                }
                RAPIRA_FUTURE_AWAIT_REJECTED as c_int
            }
        }
    }
}

fn sanitize_c_message(msg: &str) -> std::borrow::Cow<'_, str> {
    if msg.contains('\0') {
        std::borrow::Cow::Owned(msg.replace('\0', "\u{FFFD}"))
    } else {
        std::borrow::Cow::Borrowed(msg)
    }
}

/// Fat-pointer slot stored inside `rapira_future_obj.handle` (rapira_sapi.h).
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

/// Initializes `rv` as an already-resolved `Rapira\Internal\Future` with zero Tokio or Arc allocation.
/// # Safety
/// The PHP engine is active on this thread and `rv` points to the return value slot.
pub unsafe fn return_resolved<T: FutureOutput>(val: T, rv: *mut zval) {
    // SAFETY: `rapira_future_init_resolved` returns the object's uninitialized `memo` slot.
    unsafe {
        let memo = crate::rapira_future_init_resolved(rv);
        val.write_zval(memo);
    }
}

/// Initializes `rv` as an already-failed `Rapira\Internal\Future`.
/// Keeps the error in a settled `FutureSlot` so an unawaited failure still logs on drop.
/// # Safety
/// The PHP engine is active on this thread and `rv` points to the return value slot.
pub unsafe fn return_rejected(err: FutureError, rv: *mut zval) {
    // SAFETY: allocate the PHP object before writing the raw Arc pointer into its handle slot.
    unsafe {
        let handle = crate::rapira_future_init_pending(rv).cast::<FuturePtr>();
        let slot = Arc::new(FutureSlot::<()>::new());
        slot.complete(Err(err));
        let erased: Arc<dyn ErasedFuture> = slot;
        (*handle).0 = NonNull::new(Arc::into_raw(erased).cast_mut());
    }
}

/// Spawns `fut` onto the shared Tokio IO runtime and writes a pending `Rapira\Internal\Future` into `rv`.
/// # Safety
/// The PHP engine is active on this thread and `rv` points to the return value slot.
pub unsafe fn spawn<T, F>(ctx: &RuntimeContext, fut: F, rv: *mut zval)
where
    T: FutureOutput,
    F: Future<Output = Result<T, FutureError>> + Send + 'static,
{
    // SAFETY: allocate the PHP object before spawning the background task or writing the Arc pointer.
    let handle = unsafe { crate::rapira_future_init_pending(rv).cast::<FuturePtr>() };
    let slot = Arc::new(FutureSlot::<T>::new());
    let task_slot = Arc::clone(&slot);
    let erased: Arc<dyn ErasedFuture> = slot;
    let in_flight = ctx.in_flight().enter();
    ctx.io().spawn(async move {
        let _in_flight = in_flight;
        let outcome = fut.await;
        task_slot.complete(outcome);
    });
    // SAFETY: `handle` points into the freshly initialized `rapira_future_obj` prefix.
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
    // SAFETY: reads the atomic `EG(timed_out)` flag on this active PHP thread.
    if unsafe { rapira_timed_out() } {
        return ParkOutcome::Interrupted;
    }

    let mut saved = MaybeUninit::<rapira_timer>::uninit();
    // SAFETY: called on an active PHP worker thread.
    let pause = unsafe { rapira_timer_pause(saved.as_mut_ptr()) };
    if pause == RAPIRA_TIMER_EXPIRED as c_int {
        return ParkOutcome::Interrupted;
    }
    let paused = pause == RAPIRA_TIMER_PAUSED as c_int;
    // SAFETY: reads per-thread SAPI TLS on this active PHP thread.
    let wall_budget = if paused && !unsafe { rapira_is_cpu_clock() } {
        // SAFETY: `rapira_timer_pause` returned `RAPIRA_TIMER_PAUSED`, initializing `saved`.
        let ns = unsafe { rapira_timer_remaining_ns(saved.as_ptr()) };
        Some(Duration::from_nanos(ns))
    } else {
        None
    };

    // SAFETY: re-check after pausing timer to close the pause window race.
    if unsafe { rapira_timed_out() } {
        if paused {
            // SAFETY: `saved` was initialized by `rapira_timer_pause`.
            unsafe { rapira_timer_resume(saved.as_ptr()) };
        }
        return ParkOutcome::Interrupted;
    }

    let park_start = Instant::now();
    let budget_deadline = wall_budget.map(|b| park_start + b);
    let user_deadline =
        (timeout_us > 0).then(|| park_start + Duration::from_micros(timeout_us as u64));
    let deadline = match (user_deadline, budget_deadline) {
        (Some(u), Some(b)) => Some(u.min(b)),
        (u, b) => u.or(b),
    };

    let Some(handle) = Handle::try_current()
        .ok()
        .or_else(|| crate::runtime_context().map(|ctx| ctx.io().clone()))
    else {
        if paused {
            // SAFETY: `saved` was initialized by `rapira_timer_pause`.
            unsafe { rapira_timer_resume(saved.as_ptr()) };
        }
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

    if got == ParkOutcome::Interrupted
        || (got == ParkOutcome::Timeout && budget_deadline.is_some_and(|b| Instant::now() >= b))
    {
        return ParkOutcome::Interrupted;
    }

    if paused {
        if let Some(budget) = wall_budget {
            let rem = budget.saturating_sub(park_start.elapsed());
            if rem.is_zero() {
                if got == ParkOutcome::Ready {
                    // SAFETY: active PHP thread; arm 1 ns so PHP times out cleanly after handover.
                    unsafe { rapira_timer_resume_ns(1) };
                } else {
                    return ParkOutcome::Interrupted;
                }
            } else {
                // SAFETY: active PHP thread; restores the remaining wall-clock budget.
                unsafe {
                    rapira_timer_resume_ns(rem.as_nanos().min(u64::MAX as u128) as u64);
                }
            }
        } else {
            // SAFETY: `saved` was initialized by `rapira_timer_pause`.
            unsafe { rapira_timer_resume(saved.as_ptr()) };
        }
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
                let ptr = (*handle).0.take().expect("handle stayed populated");
                let arc = Arc::from_raw(ptr.as_ptr());
                arc.take_into_zval(memo, ex_ce)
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
    fn future_slot_transitions_and_consumes_once() {
        let slot = FutureSlot::<u32>::new();
        assert!(!slot.is_complete());
        assert!(slot.take().is_none());

        slot.complete(Ok(42));
        assert!(slot.is_complete());
        assert_eq!(slot.take().unwrap().unwrap(), 42);
        assert!(slot.take().is_none());
    }

    #[test]
    fn sanitize_c_message_replaces_nul_bytes_only() {
        assert_eq!(sanitize_c_message("plain error"), "plain error");
        assert_eq!(sanitize_c_message("a\0b\0c"), "a\u{FFFD}b\u{FFFD}c");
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
    async fn in_flight_wait_idle_waits_for_guards_and_honors_timeout() {
        let tracker = Arc::new(InFlight::default());
        assert!(tracker.wait_idle(Duration::from_millis(1)).await);

        let guard = tracker.enter();
        assert!(!tracker.wait_idle(Duration::ZERO).await);
        assert!(!tracker.wait_idle(Duration::from_millis(5)).await);

        let done = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(guard);
        });
        assert!(tracker.wait_idle(Duration::from_secs(1)).await);
        done.await.unwrap();
    }
}
