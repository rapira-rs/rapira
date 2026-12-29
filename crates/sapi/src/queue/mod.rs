//! Pool work queue owning admission limits, bounded storage, LIFO idle parking, reload signaling, and boot-retry shedding.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError, bounded};
use tokio::sync::Notify;

use crate::work::Unit;

#[cfg(test)]
mod tests;

pub(crate) const INTAKE_WAIT: Duration = Duration::from_secs(30);

/// Number of slots in one pool queue.
pub(crate) const INTAKE_SLOTS: usize = 1024;

/// Body bytes that one pool holds for pending units.
const BODY_BUDGET: usize = 64 << 20;

/// An idle worker returns unused mimalloc pages after this wait.
const IDLE_PURGE_AFTER: Duration = Duration::from_secs(2);

#[repr(align(64))]
#[derive(Default)]
struct CachePadded<T>(T);

/// How long a pull waits for a unit.
#[derive(Clone, Copy)]
pub(crate) enum Wait {
    Forever,
    For(Duration),
    Never,
}

/// Result of pulling from a pool queue.
pub(crate) enum Pull {
    Unit(Unit),
    /// A reload ends this app instance or re-resolves the classic entrypoint.
    Reload,
    /// The app instance takes no more units because its quota ended or the intake closed.
    Closed,
    /// No unit arrived within the wait.
    NoUnit,
    /// A timeout or watchdog interrupt ended a wait while units remain unsettled.
    Interrupted,
}

/// Keeps reserved `BODY_BUDGET` bytes accounted until unread Rust request bytes drop or copy into PHP.
pub struct BudgetLease {
    queue: Arc<PoolQueue>,
    bytes: u32,
}

impl BudgetLease {
    /// Returns the number of reserved `BODY_BUDGET` bytes held by this lease.
    pub fn len(&self) -> usize {
        self.bytes as usize
    }

    /// Returns `true` when this lease reserves zero bytes.
    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    /// Returns up to `bytes` of this reservation immediately to the pool budget.
    pub fn release(&mut self, bytes: usize) {
        let release = bytes.min(self.bytes as usize) as u32;
        if release > 0 {
            self.bytes -= release;
            self.queue.limits.release_budget(release);
        }
    }

    fn into_bytes(mut self) -> u32 {
        let bytes = self.bytes;
        self.bytes = 0;
        bytes
    }
}

impl Drop for BudgetLease {
    fn drop(&mut self) {
        self.queue.limits.release_budget(self.bytes);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Saturated,
    OverBudget,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Saturated => write!(f, "worker pool saturated for {INTAKE_WAIT:?}"),
            Self::OverBudget => write!(
                f,
                "request bodies that wait for the worker use all {} MiB",
                BODY_BUDGET >> 20
            ),
        }
    }
}

impl std::error::Error for Refused {}

/// Snapshot of queue admission counters for `Pool::snapshot`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct QueueStats {
    pub pending: u64,
    pub failed_on_full_queue: u64,
    pub refused: u64,
}

struct Entry {
    unit: Unit,
    budget_bytes: u32,
}

/// Lock-free body-byte budget and slow-path slot waiter notification.
#[repr(C)]
struct Limits {
    budget_avail: CachePadded<AtomicIsize>,
    slot_waiters: CachePadded<AtomicUsize>,
    slot_notify: CachePadded<Notify>,
}

impl Limits {
    fn new() -> Self {
        Self {
            budget_avail: CachePadded(AtomicIsize::new(BODY_BUDGET as isize)),
            slot_waiters: CachePadded(AtomicUsize::new(0)),
            slot_notify: CachePadded(Notify::new()),
        }
    }

    fn try_acquire_budget_range(&self, min_want: u32, pref_want: u32) -> Option<u32> {
        if min_want == 0 {
            return Some(0);
        }
        let pref_want = pref_want.max(min_want) as isize;
        let min_want = min_want as isize;
        let mut granted = 0u32;
        self.budget_avail
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |avail| {
                if avail < min_want {
                    return None;
                }
                let take = if avail >= pref_want {
                    pref_want
                } else {
                    min_want
                };
                granted = take as u32;
                Some(avail - take)
            })
            .ok()
            .map(|_| granted)
    }

    fn try_acquire_budget(&self, want: u32) -> bool {
        self.try_acquire_budget_range(want, want).is_some()
    }

    fn release_budget(&self, bytes: u32) {
        if bytes > 0 {
            self.budget_avail
                .0
                .fetch_add(bytes as isize, Ordering::Relaxed);
        }
    }
}

/// Restores reserved body bytes if `submit` times out or is cancelled while waiting for a slot.
struct BudgetGuard<'a> {
    limits: &'a Limits,
    bytes: u32,
}

impl<'a> BudgetGuard<'a> {
    fn arm(limits: &'a Limits, bytes: u32) -> Self {
        Self { limits, bytes }
    }

    fn disarm(mut self) {
        self.bytes = 0;
    }
}

impl Drop for BudgetGuard<'_> {
    fn drop(&mut self) {
        self.limits.release_budget(self.bytes);
    }
}

/// Counts a failed slow-path wait if the submitter times out or is cancelled before acquiring a slot.
struct FullQueueGuard<'a>(Option<&'a AtomicU64>);

impl<'a> FullQueueGuard<'a> {
    fn arm(counter: &'a AtomicU64) -> Self {
        Self(Some(counter))
    }

    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for FullQueueGuard<'_> {
    fn drop(&mut self) {
        if let Some(counter) = self.0 {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitKind {
    Idle,
    Busy,
    Shed,
}

#[derive(Default)]
struct Waiters {
    /// LIFO stack of parked idle workers (warmest worker at the end).
    idle: Vec<Thread>,
    /// Idle workers woken by submit or handoff that have not yet left their wait.
    waking: usize,
    /// LIFO stack of parked busy workers that still hold unsettled units.
    busy: Vec<Thread>,
    /// Busy workers woken by submit or handoff that have not yet left their wait.
    busy_waking: usize,
    /// Failed-boot workers waiting in `pull_to_shed`.
    shedders: Vec<Thread>,
}

/// Hot producer overload counters placed on their own cache line.
#[repr(align(64))]
#[derive(Default)]
struct OverloadCounters {
    failed_on_full_queue: AtomicU64,
    refused: AtomicU64,
}

/// Read-mostly worker control flags isolated from producer overload counters.
#[repr(align(64))]
struct WorkerControl {
    reload_gen: AtomicU64,
    /// Set after the plugin drops its sender.
    intake_closed: AtomicBool,
    /// Set by `close()` when `Engine` drops to stop workers immediately.
    force_closed: AtomicBool,
    /// True while at least one worker in the pool can serve. Written only under `waiters`.
    pool_ready: AtomicBool,
}

impl Default for WorkerControl {
    fn default() -> Self {
        Self {
            reload_gen: AtomicU64::new(0),
            intake_closed: AtomicBool::new(false),
            force_closed: AtomicBool::new(false),
            pool_ready: AtomicBool::new(false),
        }
    }
}

/// Shared queue core for one worker pool.
#[repr(C)]
pub struct PoolQueue {
    rx: Receiver<Entry>,
    control: WorkerControl,
    overload: OverloadCounters,
    limits: Limits,
    /// Check for idle, busy and shedding workers without locking `waiters` on each submit.
    waiter_count: CachePadded<AtomicUsize>,
    /// Idle or waking worker threads (`idle.len() + waking`, excluding failed-boot shedders).
    idle_or_waking: CachePadded<AtomicUsize>,
    waiters: CachePadded<Mutex<Waiters>>,
}

impl PoolQueue {
    pub fn new() -> (Arc<Self>, Intake) {
        let (tx, rx) = bounded(INTAKE_SLOTS);
        let queue = Arc::new(Self {
            rx,
            control: WorkerControl::default(),
            overload: OverloadCounters::default(),
            limits: Limits::new(),
            waiter_count: CachePadded(AtomicUsize::new(0)),
            idle_or_waking: CachePadded(AtomicUsize::new(0)),
            waiters: CachePadded(Mutex::new(Waiters::default())),
        });
        let intake = Intake {
            tx,
            close: CloseOnDrop {
                queue: Arc::clone(&queue),
            },
        };
        (queue, intake)
    }

    /// Creates one worker-side pull slot bound to this queue at the current reload generation.
    pub(crate) fn worker_slot(self: &Arc<Self>) -> WorkerSlot {
        WorkerSlot {
            queue: Arc::clone(self),
            seen_reload: Cell::new(self.control.reload_gen.load(Ordering::Acquire)),
        }
    }

    fn dequeue(self: &Arc<Self>) -> Option<Pull> {
        let mut entry = match self.rx.try_recv() {
            Ok(entry) => entry,
            Err(TryRecvError::Disconnected) => return Some(Pull::Closed),
            Err(TryRecvError::Empty) => return None,
        };
        // Pairs with slot_waiters.fetch_add(1, SeqCst) + fence(SeqCst) before try_send in Intake::send_slow.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.limits.slot_waiters.0.load(Ordering::Relaxed) > 0 {
            self.limits.slot_notify.0.notify_one();
        }
        if entry.budget_bytes > 0 {
            match &mut entry.unit {
                Unit::Cgi(_) => self.limits.release_budget(entry.budget_bytes),
                Unit::Dispatcher(held) => held.attach_budget(BudgetLease {
                    queue: Arc::clone(self),
                    bytes: entry.budget_bytes,
                }),
            }
        }
        Some(Pull::Unit(entry.unit))
    }

    pub(crate) fn pending(&self) -> u64 {
        self.rx.len() as u64 + self.limits.slot_waiters.0.load(Ordering::Relaxed) as u64
    }

    pub(crate) fn stats(&self) -> QueueStats {
        QueueStats {
            pending: self.pending(),
            failed_on_full_queue: self.overload.failed_on_full_queue.load(Ordering::Relaxed),
            refused: self.overload.refused.load(Ordering::Relaxed),
        }
    }

    /// Signals every worker on this queue to reload and wakes all parked threads.
    #[cold]
    pub(crate) fn reload(&self) {
        self.control.reload_gen.fetch_add(1, Ordering::SeqCst);
        self.wake_all();
    }

    /// Forces every worker on this queue to stop immediately and wakes all parked threads.
    #[cold]
    pub(crate) fn close(&self) {
        self.control.force_closed.store(true, Ordering::SeqCst);
        self.wake_all();
    }

    /// Updates cached pool readiness under `waiters` and wakes failed-boot shedders when readiness becomes false.
    #[cold]
    pub(crate) fn sync_ready(&self, is_ready: impl FnOnce() -> bool) {
        let to_wake = {
            let waiters = self.waiters.0.lock().unwrap();
            let ready = is_ready();
            self.control.pool_ready.store(ready, Ordering::Release);
            if !ready && !waiters.shedders.is_empty() {
                waiters.shedders.clone()
            } else {
                Vec::new()
            }
        };
        for worker in to_wake {
            worker.unpark();
        }
    }

    #[inline]
    fn has_waiters(&self) -> bool {
        self.waiter_count.0.load(Ordering::Relaxed) > 0
    }

    fn update_waiter_count(&self, waiters: &Waiters) {
        self.waiter_count.0.store(
            waiters.idle.len() + waiters.busy.len() + waiters.shedders.len(),
            Ordering::Relaxed,
        );
        self.idle_or_waking
            .0
            .store(waiters.idle.len() + waiters.waking, Ordering::Release);
    }

    fn enter(&self, kind: WaitKind, worker: &Thread) {
        let mut waiters = self.waiters.0.lock().unwrap();
        match kind {
            WaitKind::Idle => waiters.idle.push(worker.clone()),
            WaitKind::Busy => waiters.busy.push(worker.clone()),
            WaitKind::Shed => waiters.shedders.push(worker.clone()),
        }
        self.update_waiter_count(&waiters);
        drop(waiters);
        // Pairs with the SeqCst fence in Intake::submit so a submit never misses a waiter while the waiter misses the unit.
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    fn leave(&self, kind: WaitKind, worker: &Thread) {
        let mut waiters = self.waiters.0.lock().unwrap();
        let list = match kind {
            WaitKind::Idle => &mut waiters.idle,
            WaitKind::Busy => &mut waiters.busy,
            WaitKind::Shed => &mut waiters.shedders,
        };
        match list.iter().rposition(|w| w.id() == worker.id()) {
            Some(at) => {
                list.remove(at);
                self.update_waiter_count(&waiters);
            }
            None if kind == WaitKind::Idle => {
                waiters.waking = waiters.waking.saturating_sub(1);
                self.update_waiter_count(&waiters);
            }
            None if kind == WaitKind::Busy => {
                waiters.busy_waking = waiters.busy_waking.saturating_sub(1);
                self.update_waiter_count(&waiters);
            }
            None => {}
        }
    }

    /// Wakes the warmest idle worker unless enough wakes are in flight; falls back to busy waiters when excess units arrive, or shedders when no worker can serve.
    fn wake_for_unit(&self, queued: usize) {
        let target = {
            let mut waiters = self.waiters.0.lock().unwrap();
            if waiters.waking < queued
                && let Some(worker) = waiters.idle.pop()
            {
                waiters.waking += 1;
                self.update_waiter_count(&waiters);
                Some(worker)
            } else if waiters.waking + waiters.busy_waking < queued
                && let Some(worker) = waiters.busy.pop()
            {
                waiters.busy_waking += 1;
                self.update_waiter_count(&waiters);
                Some(worker)
            } else if !self.control.pool_ready.load(Ordering::Acquire) {
                waiters.shedders.last().cloned()
            } else {
                None
            }
        };
        if let Some(worker) = target {
            worker.unpark();
        }
    }

    #[cold]
    fn wake_all(&self) {
        let to_wake = {
            let waiters = self.waiters.0.lock().unwrap();
            let mut list = Vec::with_capacity(
                waiters.idle.len() + waiters.busy.len() + waiters.shedders.len(),
            );
            list.extend(waiters.idle.iter().cloned());
            list.extend(waiters.busy.iter().cloned());
            list.extend(waiters.shedders.iter().cloned());
            list
        };
        for worker in to_wake {
            worker.unpark();
        }
    }
}

struct CloseOnDrop {
    queue: Arc<PoolQueue>,
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.queue
            .control
            .intake_closed
            .store(true, Ordering::SeqCst);
        self.queue.wake_all();
    }
}

/// The plugin shares one intake across all its tasks.
pub struct Intake {
    tx: Sender<Entry>,
    /// Drop `tx` first so workers see the disconnect when they wake.
    close: CloseOnDrop,
}

impl Intake {
    /// Reserves between `min_add` and `pref_add` additional body bytes in `lease`, reusing the existing `Arc<PoolQueue>` handle when present.
    pub fn try_grow_budget(
        &self,
        lease: &mut Option<BudgetLease>,
        min_add: usize,
        pref_add: usize,
    ) -> bool {
        if min_add == 0 {
            return true;
        }
        let cur = lease.as_ref().map_or(0, BudgetLease::len);
        let min_target = cur.saturating_add(min_add).min(BODY_BUDGET);
        let min_delta = (min_target - cur) as u32;
        if min_delta == 0 {
            return true;
        }
        let pref_target = cur.saturating_add(pref_add.max(min_add)).min(BODY_BUDGET);
        let pref_delta = (pref_target - cur) as u32;
        let Some(granted) = self
            .close
            .queue
            .limits
            .try_acquire_budget_range(min_delta, pref_delta)
        else {
            return false;
        };
        match lease {
            Some(existing) => existing.bytes += granted,
            None => {
                *lease = Some(BudgetLease {
                    queue: Arc::clone(&self.close.queue),
                    bytes: granted,
                });
            }
        }
        true
    }

    /// Reserves body bytes and submits `unit` into the bounded channel. A body larger than `BODY_BUDGET` reserves the full budget.
    pub async fn submit(&self, unit: Unit, bytes: usize) -> Result<(), Refused> {
        self.submit_with_lease(unit, bytes, None).await
    }

    /// Reuses an existing `lease` (releasing excess bytes or acquiring the difference) and submits `unit` into the bounded channel.
    pub async fn submit_with_lease(
        &self,
        unit: Unit,
        bytes: usize,
        lease: Option<BudgetLease>,
    ) -> Result<(), Refused> {
        let queue = &self.close.queue;
        let budget_bytes = bytes.min(BODY_BUDGET) as u32;
        let reserved = match lease {
            Some(mut lease) => {
                assert!(
                    Arc::ptr_eq(&lease.queue, queue),
                    "BudgetLease belongs to a different PoolQueue"
                );
                match lease.bytes.cmp(&budget_bytes) {
                    std::cmp::Ordering::Greater => {
                        lease.release((lease.bytes - budget_bytes) as usize);
                    }
                    std::cmp::Ordering::Less => {
                        let need = budget_bytes - lease.bytes;
                        if !queue.limits.try_acquire_budget(need) {
                            drop(lease);
                            queue.overload.refused.fetch_add(1, Ordering::Relaxed);
                            return Err(Refused::OverBudget);
                        }
                        lease.bytes += need;
                    }
                    std::cmp::Ordering::Equal => {}
                }
                lease.into_bytes()
            }
            None => {
                if !queue.limits.try_acquire_budget(budget_bytes) {
                    queue.overload.refused.fetch_add(1, Ordering::Relaxed);
                    return Err(Refused::OverBudget);
                }
                budget_bytes
            }
        };
        let budget = BudgetGuard::arm(&queue.limits, reserved);
        let entry = Entry {
            unit,
            budget_bytes: reserved,
        };
        match self.tx.try_send(entry) {
            Ok(()) => budget.disarm(),
            Err(TrySendError::Full(entry)) => {
                let full = FullQueueGuard::arm(&queue.overload.failed_on_full_queue);
                if tokio::time::timeout(INTAKE_WAIT, self.send_slow(queue, entry))
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        target: "rapira",
                        "intake full for {INTAKE_WAIT:?} ({} pending); shedding the request",
                        queue.pending()
                    );
                    queue.overload.refused.fetch_add(1, Ordering::Relaxed);
                    return Err(Refused::Saturated);
                }
                budget.disarm();
                full.disarm();
            }
            Err(TrySendError::Disconnected(_)) => {
                unreachable!("the intake keeps the receiver alive")
            }
        }
        // Pairs with the SeqCst fence in enter so saturated pools skip the mutex without risking a missed wake.
        std::sync::atomic::fence(Ordering::SeqCst);
        if queue.has_waiters() {
            queue.wake_for_unit(self.tx.len());
        }
        Ok(())
    }

    #[cold]
    async fn send_slow(&self, queue: &PoolQueue, mut entry: Entry) {
        struct WaiterGuard<'a>(&'a Limits);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.slot_waiters.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        queue.limits.slot_waiters.0.fetch_add(1, Ordering::SeqCst);
        let _waiter = WaiterGuard(&queue.limits);
        loop {
            let notified = queue.limits.slot_notify.0.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Pairs with rx.try_recv() + fence(SeqCst) in PoolQueue::dequeue so a full try_send never sleeps past a concurrent dequeue.
            std::sync::atomic::fence(Ordering::SeqCst);
            match self.tx.try_send(entry) {
                Ok(()) => return,
                Err(TrySendError::Full(returned)) => entry = returned,
                Err(TrySendError::Disconnected(_)) => {
                    unreachable!("the intake keeps the receiver alive")
                }
            }
            notified.await;
        }
    }
}

/// Worker-side pull end bound to one `PoolQueue`.
pub(crate) struct WorkerSlot {
    queue: Arc<PoolQueue>,
    seen_reload: Cell<u64>,
}

impl WorkerSlot {
    /// Checks closed and reload control state without removing a unit from the channel.
    #[inline]
    pub(crate) fn poll_control(&self) -> Option<Pull> {
        let control = self.control(false);
        if matches!(control, Some(Pull::Reload)) {
            self.handoff_remaining();
        }
        control
    }

    #[inline]
    fn control(&self, shed: bool) -> Option<Pull> {
        let closed = self.queue.control.intake_closed.load(Ordering::Acquire);
        if self.queue.control.force_closed.load(Ordering::Acquire) || (shed && closed) {
            return Some(Pull::Closed);
        }
        let reload = self.queue.control.reload_gen.load(Ordering::Acquire);
        if reload > self.seen_reload.get() {
            self.seen_reload.set(reload);
            return Some(Pull::Reload);
        }
        if closed && self.queue.rx.is_empty() {
            return Some(Pull::Closed);
        }
        None
    }

    /// True when no more units can ever arrive from this queue.
    #[inline]
    pub(crate) fn is_closed(&self) -> bool {
        self.queue.control.force_closed.load(Ordering::Acquire)
            || (self.queue.control.intake_closed.load(Ordering::Acquire)
                && self.queue.rx.is_empty())
    }

    /// During drain, another worker can take the last unit without a wake, so take directly.
    #[inline]
    fn yield_to_idle_peers(&self) -> bool {
        let peers = self.queue.idle_or_waking.0.load(Ordering::Acquire);
        if peers > 0 {
            let queued = self.queue.rx.len();
            if queued > 0
                && queued <= peers
                && !self.queue.control.intake_closed.load(Ordering::Acquire)
            {
                if self.queue.has_waiters() {
                    self.queue.wake_for_unit(queued);
                }
                return true;
            }
        }
        false
    }

    /// Non-blocking pull for a worker that already holds unsettled units: yields to idle or waking peers so bursts spread across ZTS threads first.
    #[inline]
    pub(crate) fn try_recv_busy(&self) -> Pull {
        self.recv_interruptible(Duration::ZERO, || false)
    }

    /// A failed worker sheds units only while no worker is ready. A busy worker gives idle workers priority.
    #[inline]
    fn take(&self, kind: WaitKind) -> Option<Pull> {
        let shed = kind == WaitKind::Shed;
        if let Some(control) = self.control(shed) {
            return Some(control);
        }
        if shed && self.queue.control.pool_ready.load(Ordering::Acquire) {
            return None;
        }
        if kind == WaitKind::Busy && self.yield_to_idle_peers() {
            return None;
        }
        self.queue.dequeue()
    }

    /// Hands off remaining queued units to another parked worker (including when this worker took `Reload`).
    #[inline]
    fn handoff_remaining(&self) {
        if self.queue.has_waiters() {
            let rem = self.queue.rx.len();
            if rem > 0 {
                self.queue.wake_for_unit(rem);
            }
        }
    }

    /// Pulls the next event, waiting up to `timeout` and collecting unused mimalloc pages after `IDLE_PURGE_AFTER`.
    #[inline]
    pub(crate) fn recv(&self, timeout: Duration) -> Pull {
        if let Some(pull) = self.take(WaitKind::Idle) {
            self.handoff_remaining();
            return pull;
        }
        if timeout.is_zero() {
            return Pull::NoUnit;
        }
        idle_wait(timeout, |t| {
            self.wait_loop(WaitKind::Idle, Instant::now().checked_add(t), &|| false)
        })
    }

    /// Pulls the next event while the worker holds unsettled units, returning `Pull::Interrupted` when `interrupted` becomes true.
    pub(crate) fn recv_interruptible(
        &self,
        timeout: Duration,
        interrupted: impl Fn() -> bool,
    ) -> Pull {
        if interrupted() {
            return Pull::Interrupted;
        }
        if let Some(pull) = self.take(WaitKind::Busy) {
            self.handoff_remaining();
            return pull;
        }
        if timeout.is_zero() {
            return Pull::NoUnit;
        }
        self.wait_loop(
            WaitKind::Busy,
            Instant::now().checked_add(timeout),
            &interrupted,
        )
    }

    /// Waits during a failed-boot backoff window, pulling queued units to shed only while no peer worker is ready.
    #[cold]
    pub(crate) fn pull_to_shed(&self, deadline: Instant) -> Pull {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Pull::NoUnit;
        }
        if let Some(pull) = self.take(WaitKind::Shed) {
            return pull;
        }
        idle_wait(rem, |t| {
            self.wait_loop(
                WaitKind::Shed,
                Some(deadline.min(Instant::now() + t)),
                &|| false,
            )
        })
    }

    #[cold]
    fn wait_loop(
        &self,
        kind: WaitKind,
        deadline: Option<Instant>,
        interrupted: &impl Fn() -> bool,
    ) -> Pull {
        let shed = kind == WaitKind::Shed;
        let poll = || {
            // A retry can become due while the worker waits or before it joins the waiter list.
            if shed && deadline.is_some_and(|until| Instant::now() >= until) {
                Some(Pull::NoUnit)
            } else if !shed && interrupted() {
                Some(Pull::Interrupted)
            } else {
                self.take(kind)
            }
        };
        let me = thread::current();
        loop {
            if !shed && interrupted() {
                self.handoff_remaining();
                return Pull::Interrupted;
            }
            self.queue.enter(kind, &me);
            // A unit, reload, readiness change, or interrupt can arrive between the last check and entering the waiter list.
            let mut got = poll();
            let mut expired = false;
            if got.is_none() {
                match deadline {
                    None => thread::park(),
                    Some(until) => {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            expired = true;
                        } else {
                            thread::park_timeout(left);
                            expired = Instant::now() >= until;
                        }
                    }
                }
            }
            self.queue.leave(kind, &me);
            if got.is_none() {
                got = poll();
            }
            match got {
                Some(pull) => {
                    if !shed {
                        self.handoff_remaining();
                    }
                    return pull;
                }
                None if expired => return Pull::NoUnit,
                None => {}
            }
        }
    }
}

fn idle_wait(timeout: Duration, select: impl Fn(Duration) -> Pull) -> Pull {
    let first = timeout.min(IDLE_PURGE_AFTER);
    let got = select(first);
    if matches!(got, Pull::NoUnit) && first == IDLE_PURGE_AFTER {
        // SAFETY: mimalloc can collect on the thread that owns the idle heap.
        unsafe { libmimalloc_sys::mi_collect(true) };
        if timeout > first {
            return select(timeout - first);
        }
    }
    got
}
