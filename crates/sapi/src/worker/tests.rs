use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use crate::queue::{BudgetLease, Intake, PoolQueue};
use crate::types::tests::{empty_request, responder};
use crate::work::Unit;

#[derive(Default)]
struct StubState {
    settled: AtomicBool,
    cancelled: AtomicBool,
    discarded: AtomicUsize,
    dropped: AtomicUsize,
}

struct StubHeld {
    state: Arc<StubState>,
    budget: Option<BudgetLease>,
}

impl StubHeld {
    fn new(state: Arc<StubState>) -> Self {
        Self {
            state,
            budget: None,
        }
    }
}

impl Held for StubHeld {
    fn settled(&self) -> bool {
        self.state.settled.load(Ordering::Relaxed)
    }
    fn cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Relaxed)
    }
    fn discard(&mut self) {
        self.state.discarded.fetch_add(1, Ordering::Relaxed);
        self.state.settled.store(true, Ordering::Relaxed);
    }
    fn lost(&mut self) {}
    fn shed(self: Box<Self>) {}
    fn class(&self) -> *mut crate::zend_class_entry {
        null_mut()
    }
    fn attach_budget(&mut self, lease: BudgetLease) {
        self.budget = Some(lease);
    }
}

impl Drop for StubHeld {
    fn drop(&mut self) {
        self.state.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

struct TestWorker {
    worker: Worker,
    pool: Arc<Pool>,
    intake: Intake,
}

fn test_worker(max_requests: u64) -> TestWorker {
    let (queue, intake) = PoolQueue::new();
    let pool = Arc::new(Pool::new("test", 1, Arc::clone(&queue)));
    let worker = Worker::new(
        queue.worker_slot(),
        Arc::clone(&pool),
        0,
        Arc::<Workers>::default(),
        Arc::<OpcacheCoordinator>::default(),
        max_requests,
    );
    TestWorker {
        worker,
        pool,
        intake,
    }
}

struct AttachedHeld {
    ptr: *mut dyn Held,
    state: Arc<StubState>,
}

fn attach_held(worker: &Worker, settled: bool, cancelled: bool) -> AttachedHeld {
    let state = Arc::new(StubState {
        settled: AtomicBool::new(settled),
        cancelled: AtomicBool::new(cancelled),
        ..StubState::default()
    });
    let ptr = Box::into_raw(Box::new(StubHeld::new(Arc::clone(&state))) as Box<dyn Held>);
    worker.live.borrow_mut().push(ptr);
    if !settled {
        worker.unsettled.set(worker.unsettled.get() + 1);
    }
    AttachedHeld { ptr, state }
}

#[test]
fn a_failed_boot_exits_only_before_the_pool_serves() {
    struct Case {
        name: &'static str,
        failures: u32,
        limit: u32,
        served: bool,
        exit: bool,
    }
    let cases = [
        Case {
            name: "the next boot can still succeed",
            failures: 2,
            limit: 3,
            served: false,
            exit: false,
        },
        Case {
            name: "the pool never served and this worker reached the limit",
            failures: 3,
            limit: 3,
            served: false,
            exit: true,
        },
        Case {
            name: "another worker served before this worker reached the limit",
            failures: 3,
            limit: 3,
            served: true,
            exit: false,
        },
        Case {
            name: "a pool that served continues to retry",
            failures: 4,
            limit: 3,
            served: true,
            exit: false,
        },
        Case {
            name: "zero disables the limit even if the pool never served",
            failures: 5,
            limit: 0,
            served: false,
            exit: false,
        },
    ];
    for case in cases {
        assert_eq!(
            give_up_boot(case.failures, case.limit, case.served),
            case.exit,
            "{}",
            case.name
        );
    }
}

fn text(boot: &OpcacheBoot) -> String {
    match boot {
        OpcacheBoot::Run => "run".to_owned(),
        OpcacheBoot::LeaveAtFirstPull => "leave at the first pull".to_owned(),
        OpcacheBoot::Wait { seen } => format!("wait until last_restart_time is not {seen}"),
    }
}

#[test]
fn opcache_boot_follows_the_opcache_state() {
    struct Case {
        name: &'static str,
        state: c_int,
        last_restart: zend_long,
        previous_end: Option<zend_long>,
        want: OpcacheBoot,
    }
    let cases = [
        Case {
            name: "no OPcache",
            state: -1,
            last_restart: 0,
            previous_end: None,
            want: OpcacheBoot::Run,
        },
        Case {
            name: "OPcache on",
            state: 1,
            last_restart: 7,
            previous_end: Some(7),
            want: OpcacheBoot::Run,
        },
        Case {
            name: "on, and a restart is pending",
            state: 1 | 2,
            last_restart: 7,
            previous_end: Some(7),
            want: OpcacheBoot::LeaveAtFirstPull,
        },
        Case {
            name: "off, and a restart is pending",
            state: 2,
            last_restart: 7,
            previous_end: Some(7),
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, a restart is pending, first app instance of a process",
            state: 2,
            last_restart: 7,
            previous_end: None,
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, and a restart runs now",
            state: 4,
            last_restart: 7,
            previous_end: Some(7),
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, and a restart ran after the previous app instance",
            state: 0,
            last_restart: 8,
            previous_end: Some(7),
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, and no restart ran after the previous app instance",
            state: 0,
            last_restart: 7,
            previous_end: Some(7),
            want: OpcacheBoot::Run,
        },
        Case {
            name: "off with no sign of a restart, first app instance of a process",
            state: 0,
            last_restart: 7,
            previous_end: None,
            want: OpcacheBoot::Run,
        },
    ];
    for case in cases {
        let got = opcache_boot(case.state, case.last_restart, case.previous_end);
        assert_eq!(text(&got), text(&case.want), "{}", case.name);
    }
}

#[test]
fn multi_unit_registry_compacts_retires_and_reclaims_all() {
    let fixture = test_worker(4);
    let worker = &fixture.worker;
    let open = attach_held(worker, false, false);
    let settled = attach_held(worker, true, false);
    let cancelled = attach_held(worker, false, true);

    assert_eq!(worker.unsettled.get(), 2, "open + cancelled are unsettled");
    // SAFETY: no plugin holds `&mut` to any test `Held` unit.
    assert_eq!(
        unsafe { worker.active_count() },
        1,
        "only non-finalized open unit counts as active"
    );

    // SAFETY: no plugin holds `&mut` to any test `Held` unit.
    assert_eq!(unsafe { worker.compact_live() }, 1);
    assert_eq!(worker.live.borrow().len(), 1);
    assert_eq!(worker.retired.borrow().len(), 2);
    assert_eq!(
        worker.unsettled.get(),
        2,
        "compaction keeps unsettled count for cancelled units"
    );

    worker.forget_held(settled.ptr.cast::<()>());
    // SAFETY: `settled.ptr` was removed from `retired` above and allocated via `Box::into_raw`.
    drop(unsafe { Box::from_raw(settled.ptr) });
    assert_eq!(worker.retired.borrow().len(), 1);
    assert_eq!(settled.state.dropped.load(Ordering::Relaxed), 1);
    // SAFETY: no plugin holds `&mut` to any test `Held` unit.
    assert_eq!(unsafe { worker.active_count() }, 1);

    worker.reclaim_all();
    assert_eq!(worker.live.borrow().len(), 0);
    assert_eq!(worker.retired.borrow().len(), 0);
    assert_eq!(worker.unsettled.get(), 0);
    assert_eq!(open.state.dropped.load(Ordering::Relaxed), 1);
    assert_eq!(cancelled.state.dropped.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.pool.snapshot().workers[0].errors, 2);
}

#[test]
fn on_unit_settled_decrements_unsettled_out_of_script() {
    let fixture = test_worker(0);
    let worker = &fixture.worker;
    worker.unsettled.set(2);
    worker.in_script.set(false);
    worker.on_unit_settled();
    assert_eq!(worker.unsettled.get(), 1);
    worker.on_unit_settled();
    assert_eq!(worker.unsettled.get(), 0);
}

#[test]
fn outcome_converts_recycle_to_stop_when_intake_closed_during_drain() {
    let fixture = test_worker(1);
    let worker = &fixture.worker;
    worker.received.set(true);
    worker.tick_quota();
    assert_eq!(worker.outcome(), Some(End::Recycle));

    drop(fixture.intake);
    assert_eq!(worker.outcome(), Some(End::Stop));
}

#[test]
fn opcache_restart_hook_ignores_the_host_reset() {
    struct Case {
        name: &'static str,
        host_reset: bool,
        want_scheduled: Option<c_int>,
    }
    let cases = [
        Case {
            name: "host opcache_reset suppresses restart hook",
            host_reset: true,
            want_scheduled: None,
        },
        Case {
            name: "script restart hook records reason",
            host_reset: false,
            want_scheduled: Some(0),
        },
    ];
    for case in cases {
        let fixture = test_worker(2);
        let worker = &fixture.worker;
        worker.host_reset.set(case.host_reset);
        worker.on_opcache_restart_scheduled(0);
        assert_eq!(
            worker.opcache_scheduled.get(),
            case.want_scheduled,
            "{}",
            case.name
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn timed_pull_stops_when_cancelled_unit_consumes_deadline() {
    struct Case {
        name: &'static str,
        wait: Wait,
        queue_cancelled_first: bool,
        want_unit: bool,
        want_live_left_in_queue: bool,
    }
    let cases = [
        Case {
            name: "expired Wait::For stops after skipping cancelled unit instead of zero-polling live unit",
            wait: Wait::For(Duration::ZERO),
            queue_cancelled_first: true,
            want_unit: false,
            want_live_left_in_queue: true,
        },
        Case {
            name: "unexpired Wait::For skips cancelled unit and returns live unit",
            wait: Wait::For(Duration::from_secs(1)),
            queue_cancelled_first: true,
            want_unit: true,
            want_live_left_in_queue: false,
        },
        Case {
            name: "Wait::Never drains cancelled unit and returns live unit",
            wait: Wait::Never,
            queue_cancelled_first: true,
            want_unit: true,
            want_live_left_in_queue: false,
        },
        Case {
            name: "Wait::Forever skips cancelled unit and returns live unit",
            wait: Wait::Forever,
            queue_cancelled_first: true,
            want_unit: true,
            want_live_left_in_queue: false,
        },
        Case {
            name: "Wait::For(0) returns an immediately queued live unit",
            wait: Wait::For(Duration::ZERO),
            queue_cancelled_first: false,
            want_unit: true,
            want_live_left_in_queue: false,
        },
    ];

    for case in cases {
        let fixture = test_worker(0);
        let worker = &fixture.worker;
        let intake = &fixture.intake;
        let unit = |cancelled| {
            let (reply, _) = responder(cancelled);
            Unit::Cgi(Box::new(CgiExchange::new(empty_request(), reply)))
        };
        if case.queue_cancelled_first {
            intake.submit(unit(true), 0).await.unwrap();
        }
        intake.submit(unit(false), 0).await.unwrap();

        let got = worker.next_pull(case.wait);
        assert_eq!(
            matches!(got, Pull::Unit(_)),
            case.want_unit,
            "{}",
            case.name
        );
        let remaining = worker.next_pull(Wait::Never);
        assert_eq!(
            matches!(remaining, Pull::Unit(_)),
            case.want_live_left_in_queue,
            "{}",
            case.name
        );
    }
}
