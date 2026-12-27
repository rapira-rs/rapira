use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::io;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::sync::watch;
use tracing::{error, warn};

use crate::pool::{Pool, now_millis};

const TICK: Duration = Duration::from_secs(1);
const GRACE: Duration = Duration::from_secs(5);

const TAG_SHIFT: u32 = 62;
const TAG_MASK: u64 = 0b11 << TAG_SHIFT;
const PAYLOAD_MASK: u64 = !TAG_MASK;

const IDLE: u64 = 0;
const ACTIVE_TAG: u64 = 0b01 << TAG_SHIFT;
const INTERRUPTED_TAG: u64 = 0b10 << TAG_SHIFT;
const BLOCKED: u64 = 0b11 << TAG_SHIFT;

#[repr(C)]
struct InterruptFlags {
    timed_out: *mut c_void,
    vm_interrupt: *mut c_void,
}

struct Interrupt {
    flags: InterruptFlags,
    #[cfg(target_os = "linux")]
    thread: libc::pthread_t,
}

// SAFETY: C accesses only the two atomic flags. The WORKERS lock keeps their PHP thread alive during a tick.
unsafe impl Send for Interrupt {}
// SAFETY: fire and clear serialize on Worker::fire_lock, and C stores atomically.
unsafe impl Sync for Interrupt {}

unsafe extern "C" {
    fn rapira_timer_signal() -> c_int;
    fn rapira_watchdog_capture() -> InterruptFlags;
    fn rapira_watchdog_fire(slot: &InterruptFlags);
    fn rapira_watchdog_clear(slot: &InterruptFlags);
}

fn signal_result(code: c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

/// Only PHP workers may receive the execution timer signal.
pub fn block_timer_signal() -> io::Result<()> {
    // SAFETY: reads the compile-time timer signal number and blocks it on the calling thread.
    let sig = unsafe { rapira_timer_signal() };
    if sig == 0 {
        return Ok(());
    }
    // SAFETY: sigemptyset and sigaddset initialize the mask for pthread_sigmask.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        signal_result(libc::pthread_sigmask(
            libc::SIG_BLOCK,
            &set,
            std::ptr::null_mut(),
        ))
    }
}

#[cfg(target_os = "linux")]
extern "C" fn wake_signal_handler(_signo: c_int) {}

/// Call on the main thread after PHP module startup and before any pool starts.
#[cfg(target_os = "linux")]
pub(crate) fn reserve_wake_signal() -> io::Result<()> {
    // Use the high end of the application signal range. Zend's timer uses SIGRTMIN.
    // https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_max_execution_timer.c#L58-L63
    let sig = libc::SIGRTMAX();
    // SAFETY: queries and installs an async-signal-safe SIGRTMAX handler on the main thread before workers spawn.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(sig, std::ptr::null(), &mut current) == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut previous: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        let handler = wake_signal_handler as *const () as libc::sighandler_t;
        if current.sa_sigaction == handler {
            return signal_result(libc::pthread_sigmask(
                libc::SIG_BLOCK,
                &set,
                std::ptr::null_mut(),
            ));
        }
        if current.sa_sigaction != libc::SIG_DFL {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        // A caller can block a signal for sigwait() without installing a handler.
        // https://pubs.opengroup.org/onlinepubs/9799919799/functions/sigwait.html
        signal_result(libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous))?;
        if libc::sigismember(&previous, sig) != 0 {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        // A blocking system call must be able to return EINTR (sa_flags = 0).
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(sig, &action, std::ptr::null_mut()) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// macOS stays VM-interrupt-only; no POSIX wake signal is installed.
#[cfg(not(target_os = "linux"))]
pub(crate) fn reserve_wake_signal() -> io::Result<()> {
    Ok(())
}

/// # Safety
/// The target PHP worker thread must stay alive until this function returns.
unsafe fn fire_interrupt(slot: &Interrupt) {
    // SAFETY: caller guarantees the target PHP thread is alive.
    unsafe { rapira_watchdog_fire(&slot.flags) };
    #[cfg(target_os = "linux")]
    // SAFETY: caller guarantees the target pthread ID is still live under WORKERS.
    unsafe {
        libc::pthread_kill(slot.thread, libc::SIGRTMAX());
    }
}

/// # Safety
/// Must run on the live PHP thread that owns `slot`.
unsafe fn clear_interrupt(slot: &Interrupt) {
    // SAFETY: caller guarantees this thread owns `slot`.
    unsafe { rapira_watchdog_clear(&slot.flags) };
    #[cfg(target_os = "linux")]
    // SAFETY: drains all pending SIGRTMAX wake signals queued on the calling thread.
    unsafe {
        let sig = libc::SIGRTMAX();
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut saved: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut saved);
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        while libc::sigtimedwait(&set, std::ptr::null_mut(), &zero) >= 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
        {}
        libc::pthread_sigmask(libc::SIG_SETMASK, &saved, std::ptr::null_mut());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Escalation {
    None,
    Interrupt,
    Blocked { all_blocked: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deadline {
    Idle,
    Active(u64),
    Interrupted(u64),
    Blocked,
}

#[inline]
const fn encode_active(since_ms: u64) -> u64 {
    ACTIVE_TAG | (since_ms & PAYLOAD_MASK)
}

#[inline]
const fn encode_interrupted(at_ms: u64) -> u64 {
    INTERRUPTED_TAG | (at_ms & PAYLOAD_MASK)
}

#[inline]
const fn decode(word: u64) -> Deadline {
    match word & TAG_MASK {
        IDLE => Deadline::Idle,
        ACTIVE_TAG => Deadline::Active(word & PAYLOAD_MASK),
        INTERRUPTED_TAG => Deadline::Interrupted(word & PAYLOAD_MASK),
        _ => Deadline::Blocked,
    }
}

#[inline]
const fn is_interrupted(word: u64) -> bool {
    matches!(word & TAG_MASK, INTERRUPTED_TAG | BLOCKED)
}

/// Atomic single-word deadline state per PHP worker.
struct AtomicDeadline(AtomicU64);

impl AtomicDeadline {
    const fn new() -> Self {
        Self(AtomicU64::new(IDLE))
    }

    #[inline]
    fn load(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// Lock-free transition to `Idle` or `Active(since_ms)`. Returns `false` when the worker is
    /// `Interrupted` or `Blocked` and the caller must run the slow recovery path under `fire_lock`.
    #[inline]
    fn try_set_uninterrupted(&self, next: u64) -> bool {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            if is_interrupted(cur) {
                return false;
            }
            if cur == next {
                return true;
            }
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Extends an active deadline on multi-unit progress without clearing pending interrupts.
    #[inline]
    fn refresh(&self, last_activity_ms: u64) {
        let next = encode_active(last_activity_ms);
        let mut cur = self.0.load(Ordering::Acquire);
        while (cur & TAG_MASK) == ACTIVE_TAG {
            if cur == next {
                return;
            }
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Replaces any state under `fire_lock`, returning true when an active interrupt must be cleared.
    fn replace_locked(&self, next: u64, blocked: &AtomicUsize) -> bool {
        let prev = self.0.swap(next, Ordering::AcqRel);
        if prev == BLOCKED {
            blocked.fetch_sub(1, Ordering::Relaxed);
        }
        is_interrupted(prev)
    }

    /// Fast lock-free check whether `check_deadline_locked` can escalate at `now_ms`.
    #[inline]
    fn needs_escalation(&self, now_ms: u64, timeout: Duration) -> bool {
        match decode(self.load()) {
            Deadline::Active(since) => {
                Duration::from_millis(now_ms.saturating_sub(since)) >= timeout
            }
            Deadline::Interrupted(at) => Duration::from_millis(now_ms.saturating_sub(at)) >= GRACE,
            Deadline::Idle | Deadline::Blocked => false,
        }
    }

    /// Evaluates deadline escalation under `fire_lock` without side effects on signals or process exit.
    fn check_deadline_locked(
        &self,
        now_ms: u64,
        timeout: Duration,
        blocked: &AtomicUsize,
        total_workers: usize,
    ) -> Escalation {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            match decode(cur) {
                Deadline::Active(since)
                    if Duration::from_millis(now_ms.saturating_sub(since)) >= timeout =>
                {
                    match self.0.compare_exchange_weak(
                        cur,
                        encode_interrupted(now_ms),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return Escalation::Interrupt,
                        Err(actual) => cur = actual,
                    }
                }
                Deadline::Interrupted(at)
                    if Duration::from_millis(now_ms.saturating_sub(at)) >= GRACE =>
                {
                    match self.0.compare_exchange_weak(
                        cur,
                        BLOCKED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            let all_blocked =
                                blocked.fetch_add(1, Ordering::Relaxed) + 1 == total_workers;
                            return Escalation::Blocked { all_blocked };
                        }
                        Err(actual) => cur = actual,
                    }
                }
                _ => return Escalation::None,
            }
        }
    }
}

struct Worker {
    pool: Arc<Pool>,
    index: usize,
    timeout: Duration,
    interrupt: Interrupt,
    thread: thread::Thread,
    wake: watch::Sender<bool>,
    deadline: AtomicDeadline,
    /// Serializes slow-path interrupt firing against worker interrupt recovery so a stale fire never hits the next unit.
    fire_lock: Mutex<()>,
}

type Slot = Arc<Worker>;
static WORKERS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
thread_local! {
    static LOCAL: RefCell<Option<Slot>> = const { RefCell::new(None) };
}

/// Restores the calling thread's inherited signal mask when dropped before `rapira_thread_end`.
#[must_use]
pub(crate) struct SignalMaskGuard {
    inherited: libc::sigset_t,
    thread: PhantomData<Rc<()>>,
}

impl Drop for SignalMaskGuard {
    fn drop(&mut self) {
        // SAFETY: pthread_sigmask restores the mask saved by unblock_all_signals.
        signal_result(unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.inherited, std::ptr::null_mut())
        })
        .expect("block the PHP thread signals before shutdown");
    }
}

/// Unblocks host and timer signals on a PHP thread so SIGRTMAX and SIGRTMIN deliver cleanly.
pub(crate) fn unblock_all_signals() -> io::Result<SignalMaskGuard> {
    // A child process inherits the signal mask of the thread that starts it, so a PHP thread blocks no signal. https://man7.org/linux/man-pages/man7/signal.7.html
    // SAFETY: sigemptyset initializes the empty mask, and pthread_sigmask writes the old mask.
    let inherited = unsafe {
        let mut none = std::mem::zeroed();
        let mut inherited = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        signal_result(libc::pthread_sigmask(
            libc::SIG_SETMASK,
            &none,
            &mut inherited,
        ))?;
        inherited
    };
    Ok(SignalMaskGuard {
        inherited,
        thread: PhantomData,
    })
}

/// The guard must stay on the PHP thread that owns the flags. It keeps the signal mask that the thread inherited.
#[must_use]
pub(crate) struct Guard {
    _mask: SignalMaskGuard,
}

/// # Safety
/// Call once after this worker's `rapira_thread_start`. Drop the guard before `rapira_thread_end`.
pub(crate) unsafe fn enter(pool: Arc<Pool>, index: usize, timeout: Duration) -> Guard {
    let mask = unblock_all_signals().expect("unblock the PHP thread signals");
    if !timeout.is_zero() {
        let slot = Arc::new(Worker {
            pool,
            index,
            timeout,
            // SAFETY: called on this PHP thread after `rapira_thread_start`, before `Guard` drops.
            interrupt: Interrupt {
                flags: unsafe { rapira_watchdog_capture() },
                #[cfg(target_os = "linux")]
                thread: unsafe { libc::pthread_self() },
            },
            thread: thread::current(),
            wake: watch::Sender::new(false),
            deadline: AtomicDeadline::new(),
            fire_lock: Mutex::new(()),
        });
        WORKERS.lock().unwrap().push(slot.clone());
        LOCAL.set(Some(slot));
    }
    Guard { _mask: mask }
}

impl Drop for Guard {
    fn drop(&mut self) {
        clear();
        if let Some(slot) = LOCAL.take() {
            // A tick keeps this lock until its last access to the flags and the pthread ID.
            WORKERS.lock().unwrap().retain(|s| !Arc::ptr_eq(s, &slot));
        }
    }
}

pub(crate) fn arm(last_activity_ms: u64) {
    set_deadline(encode_active(last_activity_ms));
}

/// Extends an active watchdog deadline on multi-unit progress without clearing pending interrupts.
pub(crate) fn refresh(last_activity_ms: u64) {
    LOCAL.with_borrow(|slot| {
        if let Some(slot) = slot {
            slot.deadline.refresh(last_activity_ms);
        }
    });
}

pub(crate) fn clear() {
    set_deadline(IDLE);
}

pub(crate) fn wake() -> Option<watch::Receiver<bool>> {
    LOCAL.with_borrow(|slot| Some(slot.as_ref()?.wake.subscribe()))
}

fn set_deadline(next: u64) {
    LOCAL.with_borrow(|slot| {
        if let Some(slot) = slot
            && !slot.deadline.try_set_uninterrupted(next)
        {
            slot.recover_from_interrupt(next);
        }
    });
}

impl Worker {
    #[cold]
    fn recover_from_interrupt(&self, next: u64) {
        let _guard = self.fire_lock.lock().unwrap();
        if self.deadline.replace_locked(next, &self.pool.blocked) {
            // The previous fire has returned. Withdraw its timeout before the next unit or boot.
            // SAFETY: `self.interrupt` belongs to this live PHP thread and is serialized by `fire_lock`.
            unsafe { clear_interrupt(&self.interrupt) };
            self.wake.send_replace(false);
        }
    }

    fn tick(&self) {
        let now_ms = now_millis();
        if !self.deadline.needs_escalation(now_ms, self.timeout) {
            return;
        }
        let _guard = self.fire_lock.lock().unwrap();
        let (pool, index, timeout) = (self.pool.name, self.index, self.timeout);
        match self.deadline.check_deadline_locked(
            now_ms,
            timeout,
            &self.pool.blocked,
            self.pool.workers.len(),
        ) {
            Escalation::None => {}
            Escalation::Interrupt => {
                // SAFETY: caller holds `WORKERS` and `fire_lock`, so the target worker thread has not exited `Guard::drop`.
                unsafe { fire_interrupt(&self.interrupt) };
                self.wake.send_replace(true);
                self.thread.unpark();
                warn!(target: "rapira", "{pool}.pool.request_terminate_timeout_secs exceeded on worker {index} ({timeout:?}); interrupting the request");
            }
            Escalation::Blocked { all_blocked } => {
                error!(target: "rapira", "{pool} worker {index} is blocked {GRACE:?} after its interrupt; the unit will end when its native call returns");
                if all_blocked {
                    error!(target: "rapira", "every worker of pool {pool} is blocked; exiting with code 124");
                    crate::exit::exit(124);
                }
            }
        }
    }
}

pub(crate) struct Watchdog {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

/// Start after worker startup when at least one pool has a request timeout.
pub(crate) fn start() -> io::Result<Watchdog> {
    let (stop, rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("rapira-watchdog".into())
        .spawn(move || {
            while rx.recv_timeout(TICK) == Err(RecvTimeoutError::Timeout) {
                for slot in &*WORKERS.lock().unwrap() {
                    if rx.try_recv().is_ok() {
                        return;
                    }
                    slot.tick();
                }
            }
        })?;
    Ok(Watchdog {
        stop,
        thread: Some(thread),
    })
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!(target: "rapira", "watchdog thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_deadline_escalation_and_recovery() {
        enum Start {
            Idle,
            Active(u64),
            InterruptedAgo(Duration),
            Blocked,
        }
        struct Case {
            name: &'static str,
            start: Start,
            now_ms: u64,
            timeout: Duration,
            initial_blocked: usize,
            total_workers: usize,
            want_escalation: Escalation,
            want_blocked_after_tick: usize,
            want_fast_clear: bool,
            want_clear_on_idle: bool,
            want_blocked_after_idle: usize,
        }
        let cases = [
            Case {
                name: "idle worker never escalates",
                start: Start::Idle,
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 0,
                want_fast_clear: true,
                want_clear_on_idle: false,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "active worker below timeout stays active",
                start: Start::Active(1_000),
                now_ms: 2_999,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 0,
                want_fast_clear: true,
                want_clear_on_idle: false,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "active worker at timeout interrupts and requires slow clear on recovery",
                start: Start::Active(1_000),
                now_ms: 3_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::Interrupt,
                want_blocked_after_tick: 0,
                want_fast_clear: false,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "interrupted worker before grace period stays interrupted",
                start: Start::InterruptedAgo(GRACE - Duration::from_millis(1)),
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 0,
                want_fast_clear: false,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "interrupted worker past grace marks blocked without all_blocked when peers remain",
                start: Start::InterruptedAgo(GRACE),
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::Blocked { all_blocked: false },
                want_blocked_after_tick: 1,
                want_fast_clear: false,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "last interrupted worker past grace triggers all_blocked",
                start: Start::InterruptedAgo(GRACE),
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 1,
                total_workers: 2,
                want_escalation: Escalation::Blocked { all_blocked: true },
                want_blocked_after_tick: 2,
                want_fast_clear: false,
                want_clear_on_idle: true,
                want_blocked_after_idle: 1,
            },
            Case {
                name: "already blocked worker does not increment blocked count again",
                start: Start::Blocked,
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 1,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 1,
                want_fast_clear: false,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
        ];

        for case in cases {
            let blocked = AtomicUsize::new(case.initial_blocked);
            let deadline = AtomicDeadline::new();
            let init = match case.start {
                Start::Idle => IDLE,
                Start::Active(since) => encode_active(since),
                Start::InterruptedAgo(elapsed) => {
                    encode_interrupted(case.now_ms - elapsed.as_millis() as u64)
                }
                Start::Blocked => BLOCKED,
            };
            deadline.0.store(init, Ordering::Relaxed);

            assert_eq!(
                deadline.needs_escalation(case.now_ms, case.timeout),
                case.want_escalation != Escalation::None,
                "{}: needs_escalation",
                case.name
            );
            let got = deadline.check_deadline_locked(
                case.now_ms,
                case.timeout,
                &blocked,
                case.total_workers,
            );
            assert_eq!(got, case.want_escalation, "{}", case.name);
            assert_eq!(
                blocked.load(Ordering::Relaxed),
                case.want_blocked_after_tick,
                "{}",
                case.name
            );
            let fast = deadline.try_set_uninterrupted(IDLE);
            assert_eq!(fast, case.want_fast_clear, "{}: fast_clear", case.name);
            let cleared = if fast {
                false
            } else {
                deadline.replace_locked(IDLE, &blocked)
            };
            assert_eq!(cleared, case.want_clear_on_idle, "{}", case.name);
            assert_eq!(
                blocked.load(Ordering::Relaxed),
                case.want_blocked_after_idle,
                "{}",
                case.name
            );
            assert_eq!(decode(deadline.load()), Deadline::Idle, "{}", case.name);
        }
    }

    #[test]
    fn refresh_extends_only_active_units_and_keeps_interrupts() {
        let blocked = AtomicUsize::new(0);

        let active = AtomicDeadline::new();
        assert!(active.try_set_uninterrupted(encode_active(1_000)));
        active.refresh(2_500);
        assert_eq!(
            active.check_deadline_locked(4_000, Duration::from_secs(2), &blocked, 1),
            Escalation::None,
            "refreshed active unit should not time out before new deadline"
        );
        assert_eq!(
            active.check_deadline_locked(4_500, Duration::from_secs(2), &blocked, 1),
            Escalation::Interrupt,
            "refreshed active unit should time out at new deadline"
        );

        let interrupted = AtomicDeadline::new();
        interrupted
            .0
            .store(encode_interrupted(1_000), Ordering::Relaxed);
        interrupted.refresh(9_999);
        assert!(is_interrupted(interrupted.load()));
        assert_eq!(
            interrupted.check_deadline_locked(
                1_000 + GRACE.as_millis() as u64,
                Duration::from_secs(2),
                &blocked,
                2
            ),
            Escalation::Blocked { all_blocked: false },
            "refresh must not clear an interrupted unit"
        );

        let stuck = AtomicDeadline::new();
        stuck.0.store(BLOCKED, Ordering::Relaxed);
        stuck.refresh(9_999);
        assert!(is_interrupted(stuck.load()));

        let idle = AtomicDeadline::new();
        idle.refresh(9_999);
        assert_eq!(
            idle.check_deadline_locked(99_999, Duration::from_secs(1), &blocked, 1),
            Escalation::None
        );
    }
}
