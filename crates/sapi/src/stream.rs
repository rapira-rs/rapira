//! Response writes from a PHP thread to the IO runtime, and shared PHP execution-timer parking.

use std::ffi::c_int;
use std::future::pending;
use std::mem::MaybeUninit;
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

/// Remaining wall-clock execution budget captured when a PHP worker pauses its timer before parking.
#[derive(Debug, Clone, Copy)]
struct WallClockBudget {
    remaining: Duration,
    park_start: Instant,
}

impl WallClockBudget {
    fn new(remaining_ns: u64, park_start: Instant) -> Self {
        Self {
            remaining: Duration::from_nanos(remaining_ns),
            park_start,
        }
    }

    fn deadline(&self) -> Instant {
        self.park_start + self.remaining
    }

    fn clamp_deadline(&self, user: Option<Instant>) -> Instant {
        let budget = self.deadline();
        match user {
            Some(u) => u.min(budget),
            None => budget,
        }
    }

    fn remaining_ns_at(&self, now: Instant) -> Option<u64> {
        let elapsed = now.saturating_duration_since(self.park_start);
        let rem = self.remaining.saturating_sub(elapsed);
        if rem.is_zero() {
            None
        } else {
            Some(rem.as_nanos().min(u64::MAX as u128) as u64)
        }
    }
}

enum PausedState {
    Unarmed,
    Cpu(crate::rapira_timer),
    Wall(WallClockBudget),
}

/// Signals that the PHP execution timer or watchdog expired before or during a park.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimerExpired;

/// RAII guard for a paused PHP execution timer across a blocking Rust park.
///
/// Resumption is deferred through C (`rapira_timer_finish_*`) so a timer signal never
/// `siglongjmp`s across live Rust frames. Dropping without calling `finish()` restores
/// or expires the deferred state safely during panic unwinding.
pub(crate) struct PausedTimer {
    state: Option<PausedState>,
}

impl PausedTimer {
    /// Pauses the active PHP execution timer on this thread before parking.
    /// Returns `Err(TimerExpired)` when the timer or watchdog already expired.
    /// # Safety
    /// Must run on an active PHP worker thread.
    pub(crate) unsafe fn pause() -> Result<Self, TimerExpired> {
        // SAFETY: reads the atomic `EG(timed_out)` flag on this active PHP worker thread.
        if unsafe { crate::rapira_timed_out() } {
            // SAFETY: active PHP thread; records deferred expiry for C handoff.
            unsafe { crate::rapira_mark_timed_out() };
            return Err(TimerExpired);
        }
        let mut saved = MaybeUninit::<crate::rapira_timer>::uninit();
        // SAFETY: the caller runs on an active PHP thread; `RAPIRA_TIMER_PAUSED` initializes `saved`.
        let pause = unsafe { crate::rapira_timer_pause(saved.as_mut_ptr()) };
        const PAUSED: c_int = crate::RAPIRA_TIMER_PAUSED as c_int;
        const EXPIRED: c_int = crate::RAPIRA_TIMER_EXPIRED as c_int;
        match pause {
            PAUSED => {}
            EXPIRED => return Err(TimerExpired),
            _ => {
                return Ok(Self {
                    state: Some(PausedState::Unarmed),
                });
            }
        }
        // SAFETY: `rapira_timer_pause` returned `RAPIRA_TIMER_PAUSED`, so `saved` is initialized.
        let saved = unsafe { saved.assume_init() };
        // Re-check after pausing to close the window between the initial check and timer stop.
        if unsafe { crate::rapira_timed_out() } {
            // SAFETY: active PHP thread; records deferred expiry instead of re-arming a timed-out thread.
            unsafe { crate::rapira_mark_timed_out() };
            return Err(TimerExpired);
        }
        // SAFETY: reads per-thread SAPI TLS on this active PHP worker thread.
        let state = if unsafe { crate::rapira_is_cpu_clock() } {
            PausedState::Cpu(saved)
        } else {
            // SAFETY: `saved` holds the paused timer value for this PHP thread.
            let remaining_ns = unsafe { crate::rapira_timer_remaining_ns(&saved) };
            PausedState::Wall(WallClockBudget::new(remaining_ns, Instant::now()))
        };
        Ok(Self { state: Some(state) })
    }

    /// Returns the park start timestamp (anchored at pause time under wall clock).
    pub(crate) fn park_start(&self) -> Instant {
        match self.state {
            Some(PausedState::Wall(budget)) => budget.park_start,
            _ => Instant::now(),
        }
    }

    /// Clamps an optional caller deadline to the remaining wall-clock execution budget.
    /// Leaves the caller deadline untouched when unarmed or running on a CPU clock.
    pub(crate) fn deadline(&self, user: Option<Instant>) -> Option<Instant> {
        match self.state {
            Some(PausedState::Wall(budget)) => Some(budget.clamp_deadline(user)),
            _ => user,
        }
    }

    /// Returns `true` when the wall-clock execution budget has already elapsed.
    pub(crate) fn wall_expired(&self) -> bool {
        match self.state {
            Some(PausedState::Wall(budget)) => Instant::now() >= budget.deadline(),
            _ => false,
        }
    }

    /// Marks the paused timer expired so C triggers `zend_timeout()` after Rust returns.
    pub(crate) fn expire(mut self) {
        self.state = None;
        // SAFETY: active PHP thread; sets `EG(timed_out)`, `EG(vm_interrupt)`, and deferred expiry.
        unsafe { crate::rapira_mark_timed_out() };
    }

    /// Schedules timer resumption for C handoff, or marks timeout if wall budget reached zero.
    pub(crate) fn finish(mut self) -> Result<(), TimerExpired> {
        let Some(state) = self.state.take() else {
            return Ok(());
        };
        // SAFETY: `PausedTimer::pause` verified an active PHP worker thread.
        unsafe { finish_paused_state(state) }
    }
}

unsafe fn finish_paused_state(state: PausedState) -> Result<(), TimerExpired> {
    // SAFETY: reads the atomic `EG(timed_out)` flag on this active PHP thread.
    if unsafe { crate::rapira_timed_out() } {
        // SAFETY: active PHP thread; keeps deferred expiry consistent for C handoff.
        unsafe { crate::rapira_mark_timed_out() };
        return Err(TimerExpired);
    }
    match state {
        PausedState::Unarmed => Ok(()),
        PausedState::Cpu(saved) => {
            // SAFETY: `saved` came from `rapira_timer_pause` on this PHP thread.
            unsafe { crate::rapira_timer_finish_saved(&saved) };
            Ok(())
        }
        PausedState::Wall(budget) => match budget.remaining_ns_at(Instant::now()) {
            Some(rem_ns) => {
                // SAFETY: active PHP thread; defers kernel re-arm until Rust returns to C.
                unsafe { crate::rapira_timer_finish_ns(rem_ns) };
                Ok(())
            }
            None => {
                // SAFETY: active PHP thread; marks timeout without arming a 1 ns signal in Rust.
                unsafe { crate::rapira_mark_timed_out() };
                Err(TimerExpired)
            }
        },
    }
}

impl Drop for PausedTimer {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            // SAFETY: `PausedTimer::pause` verified an active PHP worker thread.
            let _ = unsafe { finish_paused_state(state) };
        }
    }
}

async fn send_parked<T>(
    tx: &mpsc::Sender<T>,
    item: T,
    until: Option<Instant>,
    mut interrupt: Option<watch::Receiver<bool>>,
) -> bool {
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
            Some(t) => tokio::time::sleep_until(t.into()).await,
            None => pending().await,
        }
    };
    tokio::select! {
        biased;
        () = wake => false,
        result = tx.send(item) => result.is_ok(),
        () = deadline => false,
    }
}

/// Sends a response frame. A full channel parks the worker until space is available, the receiver closes, the watchdog fires, the stream deadline expires, or the wall-clock execution budget expires.
/// # Safety
/// The calling thread runs an active PHP request.
pub unsafe fn send<T>(tx: &mpsc::Sender<T>, item: T, until: Option<Instant>) -> bool {
    let item = match tx.try_send(item) {
        Ok(()) => return true,
        Err(mpsc::error::TrySendError::Closed(_)) => return false,
        Err(mpsc::error::TrySendError::Full(item)) => item,
    };
    // SAFETY: the caller runs on an active PHP request thread.
    let Ok(timer) = (unsafe { PausedTimer::pause() }) else {
        return false;
    };
    let deadline = timer.deadline(until);
    let sent = Handle::current().block_on(send_parked(tx, item, deadline, crate::watchdog::wake()));
    if !sent && timer.wall_expired() {
        timer.expire();
        return false;
    }
    if timer.finish().is_err() {
        return false;
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_clock_budget_clamps_deadlines_and_tracks_remaining_time() {
        let start = Instant::now();
        let budget = WallClockBudget::new(1_000_000_000, start);

        assert_eq!(budget.clamp_deadline(None), start + Duration::from_secs(1));
        assert_eq!(
            budget.clamp_deadline(Some(start + Duration::from_millis(250))),
            start + Duration::from_millis(250),
            "shorter user deadline wins over budget"
        );
        assert_eq!(
            budget.clamp_deadline(Some(start + Duration::from_secs(5))),
            start + Duration::from_secs(1),
            "wall-clock budget clamps longer user deadline"
        );

        assert_eq!(
            budget.remaining_ns_at(start + Duration::from_millis(400)),
            Some(600_000_000)
        );
        assert_eq!(
            budget.remaining_ns_at(start + Duration::from_secs(1)),
            None,
            "exact expiry returns None instead of arming 1 ns"
        );
        assert_eq!(
            budget.remaining_ns_at(start + Duration::from_secs(2)),
            None,
            "overshoot returns None"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_parked_write_checks_the_interrupt_then_space_then_time() {
        struct Case {
            name: &'static str,
            full: bool,
            interrupted: bool,
            closed: bool,
            accepted: bool,
        }
        let cases = [
            Case {
                name: "interrupt before space",
                full: false,
                interrupted: true,
                closed: false,
                accepted: false,
            },
            Case {
                name: "space before expiry",
                full: false,
                interrupted: false,
                closed: false,
                accepted: true,
            },
            Case {
                name: "expiry on a full channel",
                full: true,
                interrupted: false,
                closed: false,
                accepted: false,
            },
            Case {
                name: "receiver closed",
                full: false,
                interrupted: false,
                closed: true,
                accepted: false,
            },
        ];
        for case in cases {
            let (tx, mut rx) = mpsc::channel(1);
            if case.full {
                tx.try_send(1).unwrap();
            }
            if case.closed {
                rx.close();
            }
            let wake = watch::Sender::new(case.interrupted);
            let until = tokio::time::Instant::now().into_std();
            assert_eq!(
                send_parked(&tx, 2, Some(until), Some(wake.subscribe())).await,
                case.accepted,
                "{}",
                case.name
            );
            let expected = if case.full {
                Some(1)
            } else {
                case.accepted.then_some(2)
            };
            assert_eq!(rx.try_recv().ok(), expected, "{}", case.name);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_interrupt_releases_a_parked_response_write_until_the_next_unit() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(1).await.unwrap();
        let wake = watch::Sender::new(false);
        let write = || send_parked(&tx, 2, None, Some(wake.subscribe()));
        let mut parked = std::pin::pin!(write());
        assert!(
            tokio::time::timeout(Duration::from_millis(1), &mut parked)
                .await
                .is_err()
        );
        wake.send_replace(true);
        assert!(
            !tokio::time::timeout(Duration::from_secs(1), parked)
                .await
                .expect("the interrupt wakes the writer")
        );
        assert_eq!(rx.recv().await, Some(1));
        assert!(!write().await, "a later park of the same unit");
        wake.send_replace(false);
        assert!(write().await, "the next unit can write");
        assert_eq!(rx.recv().await, Some(2));
    }
}
