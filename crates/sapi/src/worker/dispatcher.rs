use std::ffi::CStr;
use std::ptr::NonNull;
use std::time::Duration;

use tracing::info;

use crate::pool::Event;
use crate::queue::{Pull, Wait};
use crate::stream::PausedTimer;
use crate::work::HeldPtr;
use crate::{
    rapira_ce_closed_exception, rapira_ce_timeout_exception, rapira_extend_timeout,
    rapira_receive_timed, rapira_receive_untimed, rapira_unit_object, zend, zval,
};

use super::{End, MAX_CONCURRENT_UNITS, RecvMode, Worker};

pub(super) const CLOSED_MSG: &CStr = c"no more work for this app instance";
const TIMEOUT_MSG: &CStr = c"no work became available within the timeout";
const CAPACITY_MSG: &CStr = c"this worker reached its concurrent unit limit of 128; finalize or release a unit before calling receive()";

impl Worker {
    /// Removes `ptr` from the worker's in-flight registry before `free_obj` frees the box.
    pub(super) fn forget_held(&self, ptr: *const ()) {
        let mut live = self.live.borrow_mut();
        if let Some(pos) = live.iter().position(|u| std::ptr::addr_eq(*u, ptr)) {
            live.swap_remove(pos);
            return;
        }
        drop(live);
        self.retired.borrow_mut().remove(&ptr);
    }

    /// Decrements unsettled count and refreshes worker progress when other units remain unsettled during script execution.
    pub(super) fn on_unit_settled(&self) {
        let remaining = self.unsettled.get().saturating_sub(1);
        self.unsettled.set(remaining);
        if remaining > 0 && self.in_script.get() {
            // SAFETY: called on an active PHP worker thread during `run_script()`.
            unsafe { rapira_extend_timeout() };
            self.pool.refresh_activity(self.index);
        }
    }

    /// Reclaims every Dispatcher unit that `free_obj` never saw, for example after a shutdown or OOM bailout.
    pub(super) fn reclaim_all(&self) {
        let live = std::mem::take(&mut *self.live.borrow_mut());
        let retired = std::mem::take(&mut *self.retired.borrow_mut());
        self.unsettled.set(0);
        for ptr in live.into_iter().chain(retired.into_values()) {
            // SAFETY: `ptr` came from `Box::leak` in `receive_into` and was not reclaimed by `free_obj`.
            let st = unsafe { Box::from_raw(ptr) };
            if !st.settled() {
                self.pool
                    .record_worker(self.index, Event::Handled { errored: true });
            }
        }
    }

    /// Moves settled units from `live` into `retired`.
    /// # Safety
    /// Must not be called while a plugin holds an active `&mut` to any `Held` unit.
    pub(super) unsafe fn compact_live(&self) {
        let mut live = self.live.borrow_mut();
        let mut retired = None;
        let mut i = 0;
        while i < live.len() {
            let ptr = live[i];
            // SAFETY: every pointer in `live` owns a leaked `Held` box until `forget_held` or `reclaim_all`, and no plugin holds `&mut` here.
            if unsafe { (*ptr).settled() } {
                live.swap_remove(i);
                let map = retired.get_or_insert_with(|| self.retired.borrow_mut());
                map.insert(ptr.cast::<()>(), ptr);
            } else {
                i += 1;
            }
        }
    }

    /// Counts unfinalized units currently held by this worker (`<= MAX_CONCURRENT_UNITS`).
    /// # Safety
    /// Must not be called while a plugin holds an active `&mut` to any `Held` unit.
    pub(super) unsafe fn active_count(&self) -> usize {
        if self.unsettled.get() == 0 {
            return 0;
        }
        self.live
            .borrow()
            .iter()
            .filter(|&&ptr| {
                // SAFETY: every pointer in `live` owns a leaked `Held` box until `forget_held` or `reclaim_all`, and no plugin holds `&mut` here.
                unsafe { !(*ptr).is_finalized() }
            })
            .count()
    }

    /// Returns true while this worker holds at least one unfinalized unit.
    /// # Safety
    /// Must not be called while a plugin holds an active `&mut` to any `Held` unit.
    pub(super) unsafe fn has_active(&self) -> bool {
        self.unsettled.get() > 0
            && self.live.borrow().iter().any(|&ptr| {
                // SAFETY: every pointer in `live` owns a leaked `Held` box until `forget_held` or `reclaim_all`, and no plugin holds `&mut` here.
                unsafe { !(*ptr).is_finalized() }
            })
    }

    /// Non-blocking pull for a worker with active units: yields to idle peers and skips cancelled units.
    #[inline]
    fn next_pull_busy_try(&self) -> Pull {
        self.pull_loop(None, true, |_| self.slot.try_recv_busy())
    }

    /// Pulls for a blocking `receive()` while active units exist: pauses the execution timer across the park so
    /// `SIGALRM` cannot longjmp across Rust frames, and honors watchdog interrupts and wall-clock budget.
    fn pull_busy_interruptible(&self, wait: Wait) -> Pull {
        let fast = self.next_pull_busy_try();
        if !matches!(fast, Pull::NoUnit) {
            return fast;
        }
        // SAFETY: called on an active PHP worker thread.
        let Ok(timer) = (unsafe { PausedTimer::pause() }) else {
            return Pull::Interrupted;
        };
        let park_start = timer.park_start();
        let user_deadline = match wait {
            Wait::For(t) => Some(park_start + t),
            _ => None,
        };
        let deadline = timer.deadline(user_deadline);

        let got = self.pull_loop(deadline, false, |t| {
            self.slot.recv_interruptible(t, || {
                // SAFETY: `rapira_timed_out` reads the atomic `EG(timed_out)` flag of this PHP worker thread.
                unsafe { crate::rapira_timed_out() }
            })
        });

        if matches!(got, Pull::Interrupted) || (matches!(got, Pull::NoUnit) && timer.wall_expired())
        {
            timer.expire();
            return Pull::Interrupted;
        }
        if timer.finish().is_err() {
            if let Pull::Unit(unit) = got {
                unit.shed();
                self.pool.record_worker(self.index, Event::Shed);
            }
            return Pull::Interrupted;
        }
        got
    }

    /// Dispatcher-mode `receive()` / `tryReceive()` core: checks control state and capacity, pulls next unit, and writes its PHP object.
    /// # Safety
    /// `rv` is writable, `timed_out` is null or writable, and the PHP engine is active on this thread.
    pub(super) unsafe fn receive_into(
        &self,
        rv: *mut zval,
        mode: RecvMode,
        timed_out: *mut bool,
    ) -> bool {
        if !self.in_script.get() {
            unsafe { zend::throw_exception(rapira_ce_closed_exception, CLOSED_MSG) };
            return false;
        }
        // SAFETY: `rapira_timed_out` reads the atomic `EG(timed_out)` flag on this PHP worker thread.
        if unsafe { crate::rapira_timed_out() } {
            if !timed_out.is_null() {
                // SAFETY: caller guarantees non-null `timed_out` is writable.
                unsafe { *timed_out = true };
            }
            return false;
        }
        self.reload_for_opcache_restart();
        if !self.ended() {
            if self.opcache_restart_ran() {
                info!(target: "rapira", "the OPcache restart has run; restarting the app");
                self.mark_end(End::Recycle);
            } else if let Some(ctrl) = self.slot.poll_control() {
                match ctrl {
                    Pull::Reload => self.mark_end(End::Recycle),
                    Pull::Closed => self.mark_end(End::Stop),
                    _ => {}
                }
            }
        }
        if self.ended() {
            // SAFETY: active PHP worker thread; preserve any pending timeout state and no plugin holds `&mut Held`.
            if !unsafe { self.has_active() } && !unsafe { crate::rapira_timed_out() } {
                self.pool.record_worker(self.index, Event::Idle);
                unsafe { rapira_receive_untimed() };
            }
            unsafe { zend::throw_exception(rapira_ce_closed_exception, CLOSED_MSG) };
            return false;
        }
        if self.unsettled.get() >= MAX_CONCURRENT_UNITS {
            match mode {
                RecvMode::Try => return false,
                RecvMode::Wait(0) => {
                    unsafe { zend::throw_exception(rapira_ce_timeout_exception, TIMEOUT_MSG) };
                    return false;
                }
                RecvMode::Wait(_) => {
                    unsafe { zend::throw_error(CAPACITY_MSG) };
                    return false;
                }
            }
        }
        let wait = match mode {
            RecvMode::Try | RecvMode::Wait(0) => Wait::Never,
            RecvMode::Wait(-1) => Wait::Forever,
            RecvMode::Wait(t) => Wait::For(Duration::from_micros(t as u64)),
        };

        // SAFETY: no plugin holds `&mut Held` during `receive_into`.
        let got = if unsafe { self.has_active() } {
            match mode {
                RecvMode::Try | RecvMode::Wait(0) => self.next_pull_busy_try(),
                RecvMode::Wait(_) => self.pull_busy_interruptible(wait),
            }
        } else {
            match self.next_pull(Wait::Never) {
                Pull::Unit(unit) => {
                    // SAFETY: active PHP worker thread; skip arming if a timeout already fired so `watchdog::Deadline::Interrupted` stays intact.
                    if !unsafe { crate::rapira_timed_out() } {
                        self.pool.record_worker(self.index, Event::Active);
                        unsafe { rapira_receive_timed() };
                    }
                    Pull::Unit(unit)
                }
                // SAFETY: `rapira_timed_out` reads the atomic `EG(timed_out)` flag on this PHP worker thread.
                Pull::NoUnit if unsafe { crate::rapira_timed_out() } => Pull::Interrupted,
                Pull::NoUnit if matches!(wait, Wait::Never) => {
                    // Keep max_execution_time armed while marking the worker idle for readiness and watchdog.
                    self.pool.record_worker(self.index, Event::Idle);
                    Pull::NoUnit
                }
                Pull::NoUnit => {
                    // SAFETY: active PHP worker thread; `rapira_receive_untimed` leaves a pending timeout untouched.
                    unsafe { rapira_receive_untimed() };
                    if unsafe { crate::rapira_timed_out() } {
                        Pull::Interrupted
                    } else {
                        self.pool.record_worker(self.index, Event::Idle);
                        let pull = self.next_pull(wait);
                        match &pull {
                            Pull::Unit(_) | Pull::NoUnit => {
                                self.pool.record_worker(self.index, Event::Active);
                                unsafe { rapira_receive_timed() };
                            }
                            Pull::Closed | Pull::Reload | Pull::Interrupted => {}
                        }
                        pull
                    }
                }
                other => {
                    // SAFETY: active PHP worker thread; preserve any pending timeout.
                    if unsafe { crate::rapira_timed_out() } {
                        Pull::Interrupted
                    } else {
                        self.pool.record_worker(self.index, Event::Idle);
                        unsafe { rapira_receive_untimed() };
                        other
                    }
                }
            }
        };

        unsafe {
            match got {
                Pull::Unit(unit) => {
                    if self.live.borrow().len() >= MAX_CONCURRENT_UNITS {
                        self.compact_live();
                    }
                    self.tick_quota();
                    self.unsettled.set(self.unsettled.get() + 1);
                    let ptr = NonNull::from(Box::leak(unit.into_held()));
                    self.live.borrow_mut().push(ptr.as_ptr());
                    // A Zend OOM bailout in `rapira_unit_object` longjmps past this frame, so this frame holds no Drop values or live RefCell borrows; `reclaim_all` reclaims the box.
                    rapira_unit_object(rv, ptr.as_ref().class())
                        .cast::<HeldPtr>()
                        .write(HeldPtr(Some(ptr)));
                    true
                }
                Pull::Closed | Pull::Reload => {
                    zend::throw_exception(rapira_ce_closed_exception, CLOSED_MSG);
                    false
                }
                Pull::NoUnit if matches!(mode, RecvMode::Try) => false,
                Pull::NoUnit => {
                    zend::throw_exception(rapira_ce_timeout_exception, TIMEOUT_MSG);
                    false
                }
                Pull::Interrupted => {
                    if !timed_out.is_null() {
                        *timed_out = true;
                    }
                    false
                }
            }
        }
    }
}
