use std::ffi::c_int;
use std::time::Duration;

use tracing::{info, warn};

use crate::{
    RAPIRA_BAILOUT, SUCCESS, php_request_startup, rapira_opcache_reset, rapira_opcache_state,
    rapira_request_shutdown, zend_long,
};

use super::{End, Worker, with_active};

/// Flags returned by `rapira_opcache_state()`.
pub(super) const OPCACHE_ON: c_int = 1;
pub(super) const OPCACHE_PENDING: c_int = 2;
pub(super) const OPCACHE_RESTARTING: c_int = 4;

/// Interval at which an idle pull checks for a completed OPcache restart when OPcache booted off.
pub(super) const OPCACHE_POLL: Duration = Duration::from_secs(1);

/// What an app boot does about OPcache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpcacheBoot {
    Run,
    /// OPcache is on and a restart is pending. This app instance holds the usage lock, so it leaves at its first pull.
    LeaveAtFirstPull,
    /// OPcache is off for this app instance. It leaves when `last_restart_time` is not `seen`.
    Wait {
        seen: zend_long,
    },
}

pub(super) struct OpcacheState {
    pub(super) flags: c_int,
    pub(super) last_restart: zend_long,
}

pub(super) fn opcache_state() -> Option<OpcacheState> {
    let mut last_restart = 0;
    // SAFETY: The worker has an active PHP request. The C function writes to a local value.
    let flags = unsafe { rapira_opcache_state(&mut last_restart) };
    (flags >= 0).then_some(OpcacheState {
        flags,
        last_restart,
    })
}

/// Decides how an app boot reacts to OPcache state and the previous instance's `last_restart_time`.
/// An instance that boots while a restart is pending has OPcache off for its whole life, and the restart runs
/// only when no app holds the usage lock (`ZEND_RINIT_FUNCTION(zend_accelerator)` in `ZendAccelerator.c`).
pub(super) fn opcache_boot(
    state: Option<OpcacheState>,
    previous_end: Option<zend_long>,
) -> OpcacheBoot {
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

impl Worker {
    pub(super) fn on_opcache_restart_scheduled(&self, reason: c_int) {
        if !self.host_reset.get() {
            self.opcache_scheduled.set(Some(reason));
        }
    }

    /// Wakes all workers after PHP releases the OPcache lock so a scheduled OPcache restart can run.
    pub(super) fn reload_for_opcache_restart(&self) {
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
    pub(super) fn reset_opcache_before_request(&self) -> bool {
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
    pub(super) fn note_opcache_at_boot(&self) {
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
    pub(super) fn opcache_restart_ran(&self) -> bool {
        self.opcache_wait
            .get()
            .is_some_and(|seen| opcache_state().is_none_or(|state| state.last_restart != seen))
    }
}

/// `opcache_reset()` holds the shared allocator lock while scheduling a restart.
/// https://github.com/php/php-src/blob/php-8.6.0/ext/opcache/zend_accelerator_module.c#L935-L938
/// OPcache calls this hook before setting `restart_pending`.
/// https://github.com/php/php-src/blob/php-8.6.0/ext/opcache/ZendAccelerator.c#L3797-L3811
pub(crate) unsafe extern "C" fn opcache_restart_scheduled(reason: c_int) {
    let _ = with_active(|w| w.on_opcache_restart_scheduled(reason));
}
