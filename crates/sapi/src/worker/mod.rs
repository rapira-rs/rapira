//! Per-worker runtime owning the Cycle, Pull, quota, OPcache reload state, and in-flight Dispatcher Units.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, c_int};
use std::mem::MaybeUninit;
use std::path::Path;
use std::ptr::{NonNull, null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{error, info, warn};

use crate::callbacks::{fatal_error_recorded, guard};
use crate::context::{
    BoundContext, clean_realpath_cache, ctx, populate_request_context, resolve_script, script,
    unbind_server_context,
};
use crate::diagnostics::{Severity, error_type_to_level};
use crate::engine::Workers;
use crate::pool::{Event, Pool};
use crate::queue::{Pull, Wait, WorkerSlot};
use crate::reload::OpcacheCoordinator;
use crate::start::run_script;
use crate::types::CgiExchange;
use crate::work::{Held, HeldPtr};
use crate::{
    E_CORE, FAILURE, RAPIRA_BAILOUT, RAPIRA_HANDLE_CONTINUE, RAPIRA_HANDLE_RECYCLE,
    RAPIRA_HANDLE_STOP, RAPIRA_OK, RAPIRA_RECYCLE, RAPIRA_THROW, SUCCESS, php_request_startup,
    rapira_ce_closed_exception, rapira_ce_timeout_exception, rapira_clear_had_fatal,
    rapira_clear_last_error, rapira_eg, rapira_extend_timeout, rapira_opcache_reset,
    rapira_opcache_state, rapira_pg, rapira_receive_timed, rapira_receive_untimed,
    rapira_request_activate, rapira_request_shutdown, rapira_request_teardown,
    rapira_restore_unit_ini, rapira_run_handler, rapira_sg, rapira_stash_boot_ini,
    rapira_stash_boot_shutdown_functions, rapira_take_had_fatal, rapira_unit_object, zend,
    zend_fcall_info, zend_fcall_info_cache, zend_is_auto_global_str, zend_long, zval,
};

/// Maximum unsettled dispatcher units held concurrently by one worker thread.
pub(crate) const MAX_CONCURRENT_UNITS: usize = 128;

const CLOSED_MSG: &CStr = c"no more work for this app instance";
const TIMEOUT_MSG: &CStr = c"no work became available within the timeout";
const CAPACITY_MSG: &CStr = c"this worker reached its concurrent unit limit of 128; finalize or release a unit before calling receive()";

/// Flags returned by `rapira_opcache_state()`.
const OPCACHE_ON: c_int = 1;
const OPCACHE_PENDING: c_int = 2;
const OPCACHE_RESTARTING: c_int = 4;

/// Interval at which an idle pull checks for a completed OPcache restart when OPcache booted off.
const OPCACHE_POLL: Duration = Duration::from_secs(1);

/// Wait after the first failed boot of a sequence; doubles per consecutive failure up to `BOOT_RETRY_MAX`.
const BOOT_RETRY_BASE: Duration = Duration::from_millis(500);
/// Longest wait between two failed boots so `/readyz`-gated pools recover without incoming requests.
const BOOT_RETRY_MAX: Duration = Duration::from_secs(5);

/// How the current app instance ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// The intake closed. The worker stops.
    Stop,
    /// The worker starts a new app instance.
    Recycle,
}

/// What an app boot does about OPcache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpcacheBoot {
    Run,
    /// OPcache is on and a restart is pending. This app instance holds the usage lock, so it leaves at its first pull.
    LeaveAtFirstPull,
    /// OPcache is off for this app instance. It leaves when `last_restart_time` is not `seen`.
    Wait {
        seen: zend_long,
    },
}

enum RecvMode {
    Wait(i64),
    Try,
}

thread_local! {
    /// Scoped pointer to the stack-owned `Worker` on this PHP thread, active during worker execution.
    static ACTIVE_WORKER: Cell<*const Worker> = const { Cell::new(null()) };
}

struct ActiveWorkerGuard(*const Worker);

impl ActiveWorkerGuard {
    fn enter(worker: &Worker) -> Self {
        Self(ACTIVE_WORKER.replace(std::ptr::from_ref(worker)))
    }
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        ACTIVE_WORKER.set(self.0);
    }
}

/// Runs `f` against the active `Worker` on this thread, if one is bound.
#[inline]
fn with_active<R>(f: impl FnOnce(&Worker) -> R) -> Option<R> {
    let ptr = ACTIVE_WORKER.get();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ActiveWorkerGuard` keeps `ptr` valid for the entire worker run on this thread,
    // and every `RefCell` borrow drops before crossing into C or dropping a `Held` box.
    Some(f(unsafe { &*ptr }))
}

/// Returns the current cycle number of this PHP worker thread (1 in the first cycle, 0 outside a worker).
pub(crate) fn current_cycle() -> u64 {
    with_active(|w| w.cycle.get()).unwrap_or(0)
}

/// Removes `ptr` from the worker's in-flight registry when `free_obj` reclaims the unit.
pub(crate) fn forget_held(ptr: *const ()) {
    let _ = with_active(|w| w.forget_held(ptr));
}

/// Result of a Dispatcher unit on the PHP worker.
pub enum Outcome {
    Success,
    Failure,
}

impl Outcome {
    /// Count the result and release one unit on the worker that received it.
    pub fn record(self) {
        let _ = with_active(|w| {
            let errored = matches!(self, Self::Failure);
            w.pool.record_worker(w.index, Event::Handled { errored });
            w.on_unit_settled();
        });
    }
}

/// Per-worker state owning Cycle, Pull, quota, OPcache wait/reload, and in-flight Dispatcher Units.
pub(crate) struct Worker {
    slot: WorkerSlot,
    pool: Arc<Pool>,
    index: usize,
    workers: Arc<Workers>,
    opcache: Arc<OpcacheCoordinator>,
    max_requests: u64,
    /// Cycle counter on this worker thread (1 in the first cycle).
    cycle: Cell<u64>,
    /// Served units in the current app instance.
    served: Cell<u64>,
    /// True once the current app instance pulled at least one unit.
    received: Cell<bool>,
    /// Set once the current app instance takes no more units.
    end: Cell<Option<End>>,
    /// True until the first `handle_request()` call tears down the boot request.
    first_call: Cell<bool>,
    /// True while `run_script()` is executing (false during boot failures and `php_request_shutdown`).
    in_script: Cell<bool>,
    /// Set when the app booted with OPcache off; holds the `last_restart_time` to watch.
    opcache_wait: Cell<Option<zend_long>>,
    /// `last_restart_time` at the end of the previous app instance on this worker.
    previous_end: Cell<Option<zend_long>>,
    /// Restart reason saved by `opcache_restart_scheduled` while PHP holds the OPcache lock.
    opcache_scheduled: Cell<Option<c_int>>,
    /// True while this thread runs a host-initiated `opcache_reset()`.
    host_reset: Cell<bool>,
    /// Count of unsettled dispatcher units held by PHP on this worker thread (incremented on pull, decremented on `Event::Handled`).
    unsettled: Cell<usize>,
    /// Active dispatcher units handed to PHP (`<= MAX_CONCURRENT_UNITS` after compaction), kept so bailouts can reclaim them.
    live: RefCell<Vec<*mut dyn Held>>,
    /// Finalized dispatcher units still referenced by PHP until `free_obj` runs (O(1) drop).
    retired: RefCell<HashMap<*const (), *mut dyn Held>>,
}

impl Worker {
    pub(crate) fn new(
        slot: WorkerSlot,
        pool: Arc<Pool>,
        index: usize,
        workers: Arc<Workers>,
        opcache: Arc<OpcacheCoordinator>,
        max_requests: u64,
    ) -> Self {
        Self {
            slot,
            pool,
            index,
            workers,
            opcache,
            max_requests: if max_requests == 0 {
                u64::MAX
            } else {
                max_requests
            },
            cycle: Cell::new(0),
            served: Cell::new(0),
            received: Cell::new(false),
            end: Cell::new(None),
            first_call: Cell::new(true),
            in_script: Cell::new(false),
            opcache_wait: Cell::new(None),
            previous_end: Cell::new(None),
            opcache_scheduled: Cell::new(None),
            host_reset: Cell::new(false),
            unsettled: Cell::new(0),
            live: RefCell::new(Vec::new()),
            retired: RefCell::new(HashMap::new()),
        }
    }

    fn renew_quota(&self) {
        self.served.set(0);
        self.received.set(false);
        self.end.set(None);
    }

    fn tick_quota(&self) {
        let served = self.served.get() + 1;
        self.served.set(served);
        if served == self.max_requests {
            info!(target: "rapira", "app served {served} requests; restarting the app");
            self.mark_end(End::Recycle);
        }
    }

    /// Ends the current app instance. `End::Stop` overrides `End::Recycle`.
    fn mark_end(&self, end: End) {
        if end == End::Stop || self.end.get().is_none() {
            self.end.set(Some(end));
        }
    }

    fn ended(&self) -> bool {
        self.end.get().is_some()
    }

    /// How the app instance ended. An instance that took a unit recycles unless the intake already closed; `None` is a failed boot.
    fn outcome(&self) -> Option<End> {
        let end = self
            .end
            .get()
            .or_else(|| self.received.get().then_some(End::Recycle));
        match end {
            Some(End::Recycle) if self.slot.is_closed() => Some(End::Stop),
            other => other,
        }
    }

    /// Removes `ptr` from the worker's in-flight registry before `free_obj` frees the box.
    fn forget_held(&self, ptr: *const ()) {
        let mut live = self.live.borrow_mut();
        if let Some(pos) = live.iter().position(|u| std::ptr::addr_eq(*u, ptr)) {
            live.swap_remove(pos);
            return;
        }
        drop(live);
        self.retired.borrow_mut().remove(&ptr);
    }

    /// Decrements unsettled count and refreshes worker progress when other units remain unsettled during script execution.
    fn on_unit_settled(&self) {
        let remaining = self.unsettled.get().saturating_sub(1);
        self.unsettled.set(remaining);
        if remaining > 0 && self.in_script.get() {
            // SAFETY: called on an active PHP worker thread during `run_script()`.
            unsafe { rapira_extend_timeout() };
            self.pool.refresh_activity(self.index);
        }
    }

    /// Reclaims every Dispatcher unit that `free_obj` never saw, for example after a shutdown or OOM bailout.
    fn reclaim_all(&self) {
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

    /// Moves finalized units from `live` into `retired` and returns the remaining active count (`<= MAX_CONCURRENT_UNITS`).
    /// # Safety
    /// Must not be called while a plugin holds an active `&mut` to any `Held` unit.
    unsafe fn compact_live(&self) -> usize {
        let mut live = self.live.borrow_mut();
        let mut retired = None;
        let mut i = 0;
        while i < live.len() {
            let ptr = live[i];
            // SAFETY: every pointer in `live` owns a leaked `Held` box until `forget_held` or `reclaim_all`, and no plugin holds `&mut` here.
            if unsafe { (*ptr).is_finalized() } {
                live.swap_remove(i);
                let map = retired.get_or_insert_with(|| self.retired.borrow_mut());
                map.insert(ptr.cast::<()>(), ptr);
            } else {
                i += 1;
            }
        }
        live.len()
    }

    /// Counts unfinalized units currently held by this worker (`<= MAX_CONCURRENT_UNITS`).
    /// # Safety
    /// Must not be called while a plugin holds an active `&mut` to any `Held` unit.
    unsafe fn active_count(&self) -> usize {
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

    fn on_opcache_restart_scheduled(&self, reason: c_int) {
        if !self.host_reset.get() {
            self.opcache_scheduled.set(Some(reason));
        }
    }

    /// Wakes all workers after PHP releases the OPcache lock so a scheduled OPcache restart can run.
    fn reload_for_opcache_restart(&self) {
        let Some(reason) = self.opcache_scheduled.take() else {
            return;
        };
        self.workers.wake();
        // https://github.com/php/php-src/blob/php-8.6.0/ext/opcache/ZendAccelerator.h#L105-L109
        let why = match reason {
            0 => "out of memory",
            1 => "hash table full",
            _ => "opcache_reset()",
        };
        warn!(target: "rapira", "OPcache scheduled a restart ({why}); every app restarts so that the restart can run");
    }

    /// Runs a standalone request calling `opcache_reset()` when a host reload requested one.
    #[must_use = "start the app or run the unit only after the reset request succeeds"]
    fn reset_opcache_before_request(&self) -> bool {
        let Some(sent) = self.opcache.claim_reset() else {
            return true;
        };
        let started = unsafe { php_request_startup() } == SUCCESS;
        if started {
            self.host_reset.set(true);
            unsafe { rapira_opcache_reset() };
            self.host_reset.set(false);
        }
        let shutdown = unsafe { rapira_request_shutdown() };
        self.opcache.finish_reset(sent, started);
        self.reload_for_opcache_restart();
        started && shutdown != RAPIRA_BAILOUT as c_int
    }

    /// Reads OPcache state once at app boot (requires an active PHP request).
    fn note_opcache_at_boot(&self) {
        self.opcache_wait.set(None);
        match opcache_boot(opcache_state(), self.previous_end.get()) {
            OpcacheBoot::Run => {}
            OpcacheBoot::LeaveAtFirstPull => self.mark_end(End::Recycle),
            OpcacheBoot::Wait { seen } => {
                info!(target: "rapira", "the app booted with OPcache off; it restarts when the OPcache restart has run");
                self.opcache_wait.set(Some(seen));
            }
        }
    }

    /// True when the app booted with OPcache off and the pending restart ran (or the state read failed).
    fn opcache_restart_ran(&self) -> bool {
        self.opcache_wait
            .get()
            .is_some_and(|seen| opcache_state().is_none_or(|state| state.last_restart != seen))
    }

    /// Marks the worker idle across the pull and active before returning to PHP.
    #[inline]
    fn pull_with(&self, select: impl FnOnce(&Self) -> Pull) -> Pull {
        self.reload_for_opcache_restart();
        if self.ended() {
            return Pull::Closed;
        }
        self.pool.record_worker(self.index, Event::Idle);
        let got = select(self);
        self.pool.record_worker(self.index, Event::Active);
        got
    }

    /// Repeatedly pulls via `step` until a non-cancelled unit, control event, interrupt, or `deadline` expiry arrives.
    fn pull_loop(
        &self,
        deadline: Option<Instant>,
        nonblocking: bool,
        mut step: impl FnMut(Duration) -> Pull,
    ) -> Pull {
        loop {
            if self.opcache_restart_ran() {
                info!(target: "rapira", "the OPcache restart has run; restarting the app");
                self.mark_end(End::Recycle);
                return Pull::Closed;
            }
            let timeout = if nonblocking {
                Duration::ZERO
            } else {
                let left = deadline.map_or(Duration::MAX, |d| {
                    d.saturating_duration_since(Instant::now())
                });
                if self.opcache_wait.get().is_some() {
                    left.min(OPCACHE_POLL)
                } else {
                    left
                }
            };
            let got = step(timeout);
            match &got {
                Pull::Unit(unit) if unit.cancelled() => {
                    self.pool.record_worker(self.index, Event::Shed);
                    if !nonblocking && deadline.is_some_and(|d| Instant::now() >= d) {
                        return Pull::NoUnit;
                    }
                    continue;
                }
                Pull::Unit(_) => self.received.set(true),
                Pull::Reload => self.mark_end(End::Recycle),
                Pull::Closed => self.mark_end(End::Stop),
                Pull::NoUnit if !nonblocking && deadline.is_none_or(|d| Instant::now() < d) => {
                    continue;
                }
                Pull::NoUnit | Pull::Interrupted => {}
            }
            return got;
        }
    }

    /// Pulls the next ready event, skipping cancelled units and keeping one deadline across OPcache polls.
    #[inline]
    fn next_pull(&self, wait: Wait) -> Pull {
        let deadline = match wait {
            Wait::For(t) => Some(Instant::now() + t),
            _ => None,
        };
        self.pull_loop(deadline, matches!(wait, Wait::Never), |t| self.slot.recv(t))
    }

    /// Non-blocking pull for a worker with active units: yields to idle peers and skips cancelled units.
    #[inline]
    fn next_pull_busy_try(&self) -> Pull {
        self.pull_loop(None, true, |_| self.slot.try_recv_busy())
    }

    /// Pulls for a blocking `receive()` while active units exist: pauses the execution timer across the park so
    /// macOS `SIGALRM` cannot longjmp across Rust frames, and honors watchdog interrupts and wall-clock budget.
    fn pull_busy_interruptible(&self, wait: Wait) -> Pull {
        let fast = self.next_pull_busy_try();
        if !matches!(fast, Pull::NoUnit) {
            return fast;
        }
        let mut saved = MaybeUninit::<crate::rapira_timer>::uninit();
        // SAFETY: called on an active PHP worker thread.
        let pause = unsafe { crate::rapira_timer_pause(saved.as_mut_ptr()) };
        if pause == crate::RAPIRA_TIMER_EXPIRED as c_int {
            return Pull::Interrupted;
        }
        let paused = pause == crate::RAPIRA_TIMER_PAUSED as c_int;
        // SAFETY: `rapira_is_cpu_clock` reads per-thread SAPI TLS on this PHP worker thread.
        let wall_budget = if paused && !unsafe { crate::rapira_is_cpu_clock() } {
            // SAFETY: `rapira_timer_pause` returned `RAPIRA_TIMER_PAUSED`, initializing `saved`.
            let ns = unsafe { crate::rapira_timer_remaining_ns(saved.as_ptr()) };
            Some(Duration::from_nanos(ns))
        } else {
            None
        };
        let park_start = Instant::now();
        let budget_deadline = wall_budget.map(|b| park_start + b);
        let user_deadline = match wait {
            Wait::For(t) => Some(park_start + t),
            _ => None,
        };
        let deadline = match (user_deadline, budget_deadline) {
            (Some(u), Some(b)) => Some(u.min(b)),
            (u, b) => u.or(b),
        };

        let got = self.pull_loop(deadline, false, |t| {
            self.slot.recv_interruptible(t, || {
                // SAFETY: `rapira_timed_out` reads the atomic `EG(timed_out)` flag of this PHP worker thread.
                unsafe { crate::rapira_timed_out() }
            })
        });

        if matches!(got, Pull::Interrupted)
            || (matches!(got, Pull::NoUnit) && budget_deadline.is_some_and(|b| Instant::now() >= b))
        {
            return Pull::Interrupted;
        }
        if paused {
            if let Some(budget) = wall_budget {
                let rem = budget.saturating_sub(park_start.elapsed());
                if rem.is_zero() {
                    if matches!(got, Pull::Unit(_)) {
                        // SAFETY: active PHP worker thread; arm 1 ns so PHP times out cleanly after handover.
                        unsafe { crate::rapira_timer_resume_ns(1) };
                    } else {
                        return Pull::Interrupted;
                    }
                } else {
                    // SAFETY: active PHP worker thread; restores the remaining wall-clock budget.
                    unsafe {
                        crate::rapira_timer_resume_ns(rem.as_nanos().min(u64::MAX as u128) as u64);
                    }
                }
            } else {
                // SAFETY: `rapira_timer_pause` returned `RAPIRA_TIMER_PAUSED`, initializing `saved`.
                unsafe { crate::rapira_timer_resume(saved.as_ptr()) };
            }
        }
        got
    }

    /// Probes non-blockingly first while keeping the execution timer armed; disarms only before parking or stopping.
    #[inline]
    fn pull_timed(&self) -> Pull {
        let mut disarmed = false;
        let got = self.pull_with(|w| {
            let got = w.next_pull(Wait::Never);
            if !matches!(got, Pull::NoUnit) {
                return got;
            }
            unsafe { rapira_receive_untimed() };
            disarmed = true;
            w.next_pull(Wait::Forever)
        });
        if !disarmed && matches!(got, Pull::Closed | Pull::Reload) {
            unsafe { rapira_receive_untimed() };
        }
        got
    }

    /// Classic mode: resolves the entrypoint and executes it once per pulled CGI unit.
    pub(crate) fn run_classic(&self, entrypoint: &Path) {
        let _active = ActiveWorkerGuard::enter(self);
        loop {
            resolve_script(entrypoint);
            clean_realpath_cache();
            loop {
                match self.pull_with(|w| w.next_pull(Wait::Forever)) {
                    Pull::Unit(unit) => {
                        let mut ctx = unit.into_cgi();
                        let errored = if !self.reset_opcache_before_request() {
                            error!(target: "rapira", "OPcache reset request failed; refusing the request");
                            ctx.refuse(500);
                            true
                        } else {
                            run_classic_unit(ctx)
                        };
                        self.pool
                            .record_worker(self.index, Event::Handled { errored });
                    }
                    Pull::Reload => {
                        self.pool.record_worker(self.index, Event::Starting);
                        self.renew_quota();
                        info!(target: "rapira", "reload requested; resolving the entrypoint again");
                        break;
                    }
                    Pull::Closed | Pull::NoUnit | Pull::Interrupted => return,
                }
            }
        }
    }

    /// Runs one resident app cycle (Worker or Dispatcher mode) and returns how it ended (`None` is a failed boot).
    fn run_cycle(&self, entrypoint: &Path) -> Option<End> {
        self.renew_quota();
        resolve_script(entrypoint);
        clean_realpath_cache();
        if !self.reset_opcache_before_request() {
            error!(target: "rapira", "OPcache reset request failed; restarting the app");
            self.reclaim_all();
            return self.outcome();
        }
        self.cycle.set(self.cycle.get() + 1);
        if boot_request_startup() {
            self.note_opcache_at_boot();
            self.in_script.set(true);
            unsafe { run_script(script().filename()) };
            self.in_script.set(false);
            // The boot of the next app instance compares `last_restart_time` with this value.
            self.previous_end
                .set(opcache_state().map(|state| state.last_restart));
        } else {
            error!(target: "rapira", "php_request_startup() failed");
        }

        self.first_call.set(true);
        log_and_clear_last_error();
        let shutdown = unsafe { rapira_request_shutdown() };
        // A script or its shutdown functions can schedule a restart before leaving.
        self.reload_for_opcache_restart();
        if shutdown == RAPIRA_BAILOUT as c_int {
            error!(target: "rapira", "php_request_shutdown() bailed; restarting the app");
        }
        self.reclaim_all();
        self.outcome()
    }

    /// Resident loop (Worker and Dispatcher modes) with recycle, boot-failure backoff, and unit shedding.
    pub(crate) fn run_resident(&self, entrypoint: &Path, max_boot_failures: u32) {
        let _active = ActiveWorkerGuard::enter(self);
        let mut failures: u32 = 0;
        let mut retry_delay = BOOT_RETRY_BASE;
        'cycles: loop {
            let recycled = match self.run_cycle(entrypoint) {
                Some(End::Stop) => break,
                Some(End::Recycle) => true,
                None => false,
            };
            self.pool.record_worker(
                self.index,
                if recycled {
                    Event::Recycled
                } else {
                    Event::Starting
                },
            );
            if recycled {
                failures = 0;
                retry_delay = BOOT_RETRY_BASE;
                continue;
            }
            failures = failures.saturating_add(1);
            if give_up_boot(failures, max_boot_failures, self.pool.served())
                && !self.pool.draining()
            {
                error!(
                    target: "rapira",
                    "{} pool: worker {} failed to boot {failures} times; the pool never served; exiting with code 70",
                    self.pool.name,
                    self.index
                );
                crate::exit::exit(70);
            }
            // Units that arrive during the wait do not change the next boot time.
            let retry_at = Instant::now() + retry_delay;
            retry_delay = (retry_delay * 2).min(BOOT_RETRY_MAX);
            loop {
                match self.slot.pull_to_shed(retry_at) {
                    Pull::Closed => break 'cycles,
                    Pull::Unit(unit) => {
                        unit.shed();
                        self.pool.record_worker(self.index, Event::Shed);
                    }
                    Pull::Reload | Pull::NoUnit | Pull::Interrupted => break,
                }
            }
        }
    }

    /// Worker-mode `handle_request()` core: tears down boot request on first call, pulls one CGI unit, runs handler, and counts quota.
    fn handle_request(&self, fci: *mut zend_fcall_info, fcc: *mut zend_fcall_info_cache) -> u32 {
        // A shutdown function can call handle_request after the script returns.
        if !self.in_script.get() {
            return RAPIRA_HANDLE_STOP;
        }
        if self.first_call.replace(false) {
            if unsafe { rapira_request_teardown() } == RAPIRA_BAILOUT as c_int {
                error!(target: "rapira", "rapira_request_teardown() bailed on first call; recycling");
                self.mark_end(End::Recycle);
                return RAPIRA_HANDLE_RECYCLE;
            }
            // Hide boot shutdown functions from the per-unit pass; they run at cycle end.
            unsafe { rapira_stash_boot_shutdown_functions() };
            // Commit boot INI changes as the per-unit baseline; they restore at cycle end.
            if !unsafe { rapira_stash_boot_ini() } {
                error!(target: "rapira", "rapira_stash_boot_ini() failed to allocate; recycling");
                self.mark_end(End::Recycle);
                return RAPIRA_HANDLE_RECYCLE;
            }
        }
        log_and_clear_last_error();
        let ctx = match self.pull_timed() {
            Pull::Unit(unit) => unit.into_cgi(),
            Pull::Closed | Pull::Reload | Pull::NoUnit | Pull::Interrupted => {
                return RAPIRA_HANDLE_STOP;
            }
        };

        let bound = BoundContext::bind(ctx);
        unsafe {
            rapira_clear_had_fatal();
            bound.with_mut(|c| populate_request_context(c));
        }
        let mut outcome = unsafe { rapira_request_activate() };
        if outcome != RAPIRA_BAILOUT as c_int {
            unsafe {
                bound.with_mut(|c| crate::context::apply_proto_num(c));
                outcome = rapira_run_handler(fci, fcc);
            }
        }
        // SAFETY: `bound` owns the active request's `CgiExchange` on this worker thread.
        let failed_flush = unsafe {
            bound.with_mut(|c| {
                let failed_flush = c.errored();
                c.begin_teardown();
                c.mark_errored(outcome != RAPIRA_OK as c_int);
                failed_flush
            })
        };
        let teardown = unsafe { rapira_request_teardown() };
        // SAFETY: `bound` stays valid until dropped below.
        let exchange_errored = unsafe { bound.with_mut(|c| c.errored()) };
        drop(bound);

        let mut bailed = [outcome, teardown].contains(&(RAPIRA_BAILOUT as c_int));
        let mut errored =
            exchange_errored || bailed || [outcome, teardown].contains(&(RAPIRA_THROW as c_int));

        log_and_clear_last_error();
        let mut ini_recycle = false;
        if !bailed {
            match unsafe { rapira_restore_unit_ini() } as u32 {
                RAPIRA_OK => {}
                RAPIRA_THROW => errored = true,
                RAPIRA_BAILOUT => {
                    bailed = true;
                    errored = true;
                }
                RAPIRA_RECYCLE => ini_recycle = true,
                _ => {
                    bailed = true;
                    errored = true;
                }
            }
        }
        self.pool
            .record_worker(self.index, Event::Handled { errored });
        self.tick_quota();
        if !bailed && !failed_flush && !ini_recycle {
            return RAPIRA_HANDLE_CONTINUE;
        }
        self.mark_end(End::Recycle);
        // A failed flush or unshrinkable memory_limit has no bailout to unwind. Only a bailout needs another longjmp.
        if bailed {
            RAPIRA_HANDLE_RECYCLE
        } else {
            RAPIRA_HANDLE_STOP
        }
    }

    /// Dispatcher-mode `receive()` / `tryReceive()` core: checks control state and capacity, pulls next unit, and writes its PHP object.
    /// # Safety
    /// `rv` is writable, `timed_out` is null or writable, and the PHP engine is active on this thread.
    unsafe fn receive_into(&self, rv: *mut zval, mode: RecvMode, timed_out: *mut bool) -> bool {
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
        let remaining_after_compact = if self.live.borrow().len() >= MAX_CONCURRENT_UNITS {
            // SAFETY: no plugin holds `&mut Held` during `receive_into`.
            Some(unsafe { self.compact_live() })
        } else {
            None
        };
        let has_active = self.unsettled.get() > 0
            && match remaining_after_compact {
                Some(remaining) => remaining > 0,
                None => self.live.borrow().iter().any(|&ptr| {
                    // SAFETY: every pointer in `live` owns a leaked `Held` box until `forget_held` or `reclaim_all`, and no plugin holds `&mut` here.
                    unsafe { !(*ptr).is_finalized() }
                }),
            };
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
            // SAFETY: active PHP worker thread; preserve any pending timeout state.
            if !has_active && !unsafe { crate::rapira_timed_out() } {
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

        let got = if has_active {
            match mode {
                RecvMode::Try | RecvMode::Wait(0) => self.next_pull_busy_try(),
                RecvMode::Wait(_) => self.pull_busy_interruptible(wait),
            }
        } else {
            match self.next_pull(Wait::Never) {
                Pull::Unit(unit) => {
                    // SAFETY: active PHP worker thread; skip arming if a timeout already fired so `Unit::Interrupted` stays intact.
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

struct OpcacheState {
    flags: c_int,
    last_restart: zend_long,
}

fn opcache_state() -> Option<OpcacheState> {
    let mut last_restart = 0;
    // SAFETY: The worker has an active PHP request. The C function writes to a local value.
    let flags = unsafe { rapira_opcache_state(&mut last_restart) };
    (flags >= 0).then_some(OpcacheState {
        flags,
        last_restart,
    })
}

/// Starts the boot request with `argv` of `php entrypoint.php` and builds `$_SERVER`, matching CLI.
/// After this, `argc` is 0 again so later `$_SERVER` builds do not reference a modified `$argv`.
/// https://github.com/php/php-src/blob/php-8.5.11/sapi/cli/php_cli.c#L941
/// https://github.com/php/php-src/blob/php-8.5.11/main/php_variables.c#L881-L887
pub(crate) fn boot_request_startup() -> bool {
    let mut argv = [script().filename().as_ptr().cast_mut()];
    unsafe {
        let sg = rapira_sg();
        (*sg).request_info.argc = 1;
        (*sg).request_info.argv = argv.as_mut_ptr();
        // PHP 8.4 adds argv only with register_argc_argv on, matching embed SAPI.
        // https://github.com/php/php-src/blob/php-8.4.26/sapi/embed/php_embed.c#L26-L32
        #[cfg(php84)]
        let register_argc_argv =
            std::ptr::replace(&raw mut (*rapira_pg()).register_argc_argv, true);
        let started = php_request_startup() == SUCCESS;
        if started {
            zend_is_auto_global_str(c"_SERVER".as_ptr(), c"_SERVER".count_bytes());
        }
        #[cfg(php84)]
        {
            (*rapira_pg()).register_argc_argv = register_argc_argv;
        }
        (*sg).request_info.argc = 0;
        (*sg).request_info.argv = null_mut();
        started
    }
}

/// Logs the last unmasked PHP diagnostic that `php_error_cb` did not log, then clears it.
pub(crate) fn log_and_clear_last_error() {
    unsafe {
        let pg = rapira_pg();
        let msg = (*pg).last_error_message;
        let mask = (*rapira_eg()).error_reporting;
        let php_logged = (*pg).last_error_type & (mask | E_CORE as c_int) != 0
            && (*pg).log_errors
            && (*pg).error_log.is_null();
        if !msg.is_null() && !php_logged {
            let lineno = (*pg).last_error_lineno;
            let Severity { level, label } = error_type_to_level((*pg).last_error_type, mask);
            crate::diagnostics::event_at!(
                "php",
                level,
                "{label}: {} in {}:{}",
                String::from_utf8_lossy(zend::zstr_bytes(msg)),
                String::from_utf8_lossy(zend::zstr_bytes((*pg).last_error_file)),
                lineno
            );
        }
        rapira_clear_last_error();
    }
}

// `run_script` also returns false for exit() and die(), so only a recorded fatal error marks a failure.
fn run_classic_unit(ctx: Box<CgiExchange>) -> bool {
    let bound = BoundContext::bind(ctx);
    unsafe {
        bound.with_mut(|c| populate_request_context(c));
        if php_request_startup() == FAILURE {
            // Refuse before shutdown so `php_header()` in RSHUTDOWN does not commit a 200 head first.
            bound.with_mut(|c| c.refuse(500));
            rapira_request_shutdown();
            return true;
        }
        bound.with_mut(|c| crate::context::apply_proto_num(c));

        rapira_clear_had_fatal();
        let failed = !run_script(script().filename());
        let exec_err = failed && fatal_error_recorded();
        bound.with_mut(|c| {
            c.begin_teardown();
            c.mark_errored(exec_err);
        });
        let shutdown_err =
            rapira_request_shutdown() == RAPIRA_BAILOUT as c_int || rapira_take_had_fatal();
        // RSHUTDOWN seals inside a zend_try; a bailout there leaves the seal to this call.
        bound.with_mut(|c| {
            let errored = c.errored() || shutdown_err;
            c.end(errored);
            errored
        })
    }
}

/// Decides how an app boot reacts to OPcache state and the previous instance's `last_restart_time`.
/// An instance that boots while a restart is pending has OPcache off for its whole life, and the restart runs
/// only when no app holds the usage lock (`ZEND_RINIT_FUNCTION(zend_accelerator)` in `ZendAccelerator.c`).
fn opcache_boot(state: Option<OpcacheState>, previous_end: Option<zend_long>) -> OpcacheBoot {
    let Some(OpcacheState {
        flags,
        last_restart,
    }) = state
    else {
        return OpcacheBoot::Run;
    };
    if flags & OPCACHE_ON != 0 {
        return if flags & OPCACHE_PENDING != 0 {
            OpcacheBoot::LeaveAtFirstPull
        } else {
            OpcacheBoot::Run
        };
    }
    let restart = flags & (OPCACHE_PENDING | OPCACHE_RESTARTING) != 0
        || previous_end.is_some_and(|end| end != last_restart);
    if restart {
        OpcacheBoot::Wait {
            seen: previous_end.unwrap_or(last_restart),
        }
    } else {
        OpcacheBoot::Run
    }
}

fn give_up_boot(failures: u32, limit: u32, served: bool) -> bool {
    limit != 0 && failures >= limit && !served
}

/// `opcache_reset()` holds the shared allocator lock while scheduling a restart.
/// https://github.com/php/php-src/blob/php-8.6.0/ext/opcache/zend_accelerator_module.c#L935-L938
/// OPcache calls this hook before setting `restart_pending`.
/// https://github.com/php/php-src/blob/php-8.6.0/ext/opcache/ZendAccelerator.c#L3797-L3811
pub(crate) unsafe extern "C" fn opcache_restart_scheduled(reason: c_int) {
    let _ = with_active(|w| w.on_opcache_restart_scheduled(reason));
}

/// # Safety
/// Called from the C `handle_request` shell on a resident worker thread inside its active request with valid `fci` and `fcc`.
#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_handle_request(
    fci: *mut zend_fcall_info,
    fcc: *mut zend_fcall_info_cache,
) -> c_int {
    let action = guard(RAPIRA_HANDLE_RECYCLE, || {
        with_active(|w| w.handle_request(fci, fcc)).unwrap_or(RAPIRA_HANDLE_STOP)
    });
    unbind_server_context();
    action as c_int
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

#[cfg(test)]
mod tests;
