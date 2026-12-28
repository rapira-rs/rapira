//! Per-worker runtime owning the Cycle, Pull, quota, OPcache reload state, and in-flight Dispatcher Units.

mod dispatcher;
mod ffi;
mod opcache;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_int;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{error, info};

use crate::callbacks::fatal_error_recorded;
use crate::context::{
    BoundContext, clean_realpath_cache, populate_request_context, resolve_script, script,
};
use crate::diagnostics::{Severity, error_type_to_level};
use crate::engine::Workers;
use crate::pool::{Event, Pool};
use crate::queue::{Pull, Wait, WorkerSlot};
use crate::reload::OpcacheCoordinator;
use crate::start::run_script;
use crate::types::CgiExchange;
use crate::work::Held;
use crate::{
    E_CORE, FAILURE, RAPIRA_BAILOUT, RAPIRA_HANDLE_CONTINUE, RAPIRA_HANDLE_RECYCLE,
    RAPIRA_HANDLE_STOP, RAPIRA_OK, RAPIRA_THROW, SUCCESS, php_request_startup,
    rapira_clear_had_fatal, rapira_clear_last_error, rapira_eg, rapira_pg, rapira_receive_untimed,
    rapira_request_activate, rapira_request_shutdown, rapira_request_teardown, rapira_run_handler,
    rapira_sg, rapira_stash_boot_shutdown_functions, rapira_take_had_fatal, zend, zend_fcall_info,
    zend_fcall_info_cache, zend_is_auto_global_str, zend_long,
};

pub(crate) use opcache::opcache_restart_scheduled;
use opcache::{OPCACHE_POLL, opcache_state};

/// Maximum unsettled dispatcher units held concurrently by one worker thread.
pub(crate) const MAX_CONCURRENT_UNITS: usize = 128;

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
    /// Settled dispatcher units still referenced by PHP until `free_obj` runs (O(1) drop).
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

    /// Probes without marking idle when work is already queued; marks idle before blocking,
    /// marks active only when returning a unit, and never emits `Event::Active` on `Pull::Closed` or `Pull::Reload`.
    #[inline]
    fn pull_with(&self, before_wait: impl FnOnce()) -> Pull {
        self.reload_for_opcache_restart();
        if self.ended() {
            return Pull::Closed;
        }
        let got = match self.next_pull(Wait::Never) {
            Pull::NoUnit => {
                before_wait();
                self.pool.record_worker(self.index, Event::Idle);
                self.next_pull(Wait::Forever)
            }
            other => {
                if matches!(other, Pull::Closed | Pull::Reload) && self.pool.is_active(self.index) {
                    self.pool.record_worker(self.index, Event::Idle);
                }
                other
            }
        };
        if matches!(got, Pull::Unit(_)) {
            self.pool.record_worker(self.index, Event::Active);
        }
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

    /// Probes non-blockingly first while keeping the execution timer armed; disarms only before parking or stopping.
    #[inline]
    fn pull_timed(&self) -> Pull {
        let mut disarmed = false;
        let got = self.pull_with(|| {
            // SAFETY: called on an active PHP worker thread before parking.
            unsafe { rapira_receive_untimed() };
            disarmed = true;
        });
        if !disarmed && matches!(got, Pull::Closed | Pull::Reload) {
            // SAFETY: called on an active PHP worker thread before leaving the worker loop.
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
                match self.pull_with(|| {}) {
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

        let bailed = [outcome, teardown].contains(&(RAPIRA_BAILOUT as c_int));
        let errored =
            exchange_errored || bailed || [outcome, teardown].contains(&(RAPIRA_THROW as c_int));

        log_and_clear_last_error();
        self.pool
            .record_worker(self.index, Event::Handled { errored });
        self.tick_quota();
        if !bailed && !failed_flush {
            return RAPIRA_HANDLE_CONTINUE;
        }
        self.mark_end(End::Recycle);
        // A failed flush has already unwound the handler. Only a bailout needs another longjmp.
        if bailed {
            RAPIRA_HANDLE_RECYCLE
        } else {
            RAPIRA_HANDLE_STOP
        }
    }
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

fn give_up_boot(failures: u32, limit: u32, served: bool) -> bool {
    limit != 0 && failures >= limit && !served
}

#[cfg(test)]
mod tests;
