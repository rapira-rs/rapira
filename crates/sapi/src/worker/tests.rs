use std::sync::mpsc;

use super::opcache::*;
use super::*;
use crate::queue::{BudgetLease, Intake, PoolQueue};
use crate::work::Unit;

struct HeldUnit {
    name: &'static str,
    settled: bool,
    cancelled: bool,
    dropped: mpsc::Sender<&'static str>,
}

impl Held for HeldUnit {
    fn settled(&self) -> bool {
        self.settled
    }
    fn cancelled(&self) -> bool {
        self.cancelled
    }
    fn discard(&mut self) {
        self.settled = true;
    }
    fn lost(&mut self) {}
    fn shed(self: Box<Self>) {}
    fn class(&self) -> *mut crate::zend_class_entry {
        null_mut()
    }
    fn attach_budget(&mut self, _: BudgetLease) {}
}

impl Drop for HeldUnit {
    fn drop(&mut self) {
        self.dropped.send(self.name).unwrap();
    }
}

struct TestWorker {
    worker: Worker,
    intake: Intake,
}

fn test_worker(max_requests: u64) -> TestWorker {
    let (queue, intake) = PoolQueue::new();
    let pool = Arc::new(Pool::new("test", 1, Arc::clone(&queue)));
    let worker = Worker::new(
        queue.worker_slot(),
        pool,
        0,
        Arc::<Workers>::default(),
        Arc::<OpcacheCoordinator>::default(),
        max_requests,
    );
    TestWorker { worker, intake }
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

#[test]
fn opcache_boot_follows_the_opcache_state() {
    struct Case {
        name: &'static str,
        state: Option<OpcacheState>,
        previous_end: Option<zend_long>,
        want: OpcacheBoot,
    }
    let status = |flags, last_restart| {
        Some(OpcacheState {
            flags,
            last_restart,
        })
    };
    let cases = [
        Case {
            name: "no OPcache",
            state: None,
            previous_end: None,
            want: OpcacheBoot::Run,
        },
        Case {
            name: "OPcache on",
            state: status(OPCACHE_ON, 7),
            previous_end: Some(7),
            want: OpcacheBoot::Run,
        },
        Case {
            name: "on, and a restart is pending",
            state: status(OPCACHE_ON | OPCACHE_PENDING, 7),
            previous_end: Some(7),
            want: OpcacheBoot::LeaveAtFirstPull,
        },
        Case {
            name: "off, and a restart is pending",
            state: status(OPCACHE_PENDING, 7),
            previous_end: Some(7),
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, a restart is pending, first app instance of a process",
            state: status(OPCACHE_PENDING, 7),
            previous_end: None,
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, and a restart runs now",
            state: status(OPCACHE_RESTARTING, 7),
            previous_end: Some(7),
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, and a restart ran after the previous app instance",
            state: status(0, 8),
            previous_end: Some(7),
            want: OpcacheBoot::Wait { seen: 7 },
        },
        Case {
            name: "off, and no restart ran after the previous app instance",
            state: status(0, 7),
            previous_end: Some(7),
            want: OpcacheBoot::Run,
        },
        Case {
            name: "off with no sign of a restart, first app instance of a process",
            state: status(0, 7),
            previous_end: None,
            want: OpcacheBoot::Run,
        },
    ];
    for case in cases {
        let got = opcache_boot(case.state, case.previous_end);
        assert_eq!(got, case.want, "{}", case.name);
    }
}

#[test]
fn reclaim_skips_the_released_unit_and_drops_each_remaining_unit_once() {
    let fixture = test_worker(0);
    let worker = &fixture.worker;
    let (dropped, events) = mpsc::channel();
    let hold = |name, settled, cancelled| {
        let unit = Box::new(HeldUnit {
            name,
            settled,
            cancelled,
            dropped: dropped.clone(),
        });
        let ptr = Box::into_raw(unit);
        worker.live.borrow_mut().push(ptr);
        ptr
    };
    let settled = hold("settled", true, false);
    hold("cancelled", false, true);
    for _ in 2..MAX_CONCURRENT_UNITS {
        hold("open", false, false);
    }
    worker.unsettled.set(MAX_CONCURRENT_UNITS - 1);
    // SAFETY: No plugin borrows these units.
    assert_eq!(unsafe { worker.active_count() }, MAX_CONCURRENT_UNITS - 2);
    assert!(unsafe { worker.has_active() });
    unsafe { worker.compact_live() };
    assert_eq!(worker.live.borrow().len(), MAX_CONCURRENT_UNITS - 1);
    worker.forget_held(settled.cast());
    // SAFETY: `hold` used `Box::into_raw`. The worker no longer owns this unit.
    drop(unsafe { Box::from_raw(settled) });
    assert_eq!(events.try_recv().unwrap(), "settled");
    worker.reclaim_all();
    let mut remaining: Vec<_> = events.try_iter().collect();
    remaining.sort_unstable();
    assert_eq!(remaining[0], "cancelled");
    assert_eq!(remaining[1..], ["open"; MAX_CONCURRENT_UNITS - 2]);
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
async fn an_expired_pull_stops_after_one_cancelled_unit() {
    let (dropped, events) = mpsc::channel();
    let TestWorker { worker, intake } = test_worker(0);
    let unit = |name, cancelled| {
        Unit::Dispatcher(Box::new(HeldUnit {
            name,
            settled: false,
            cancelled,
            dropped: dropped.clone(),
        }))
    };
    intake.submit(unit("first", true), 0).await.unwrap();
    intake.submit(unit("second", true), 0).await.unwrap();
    intake.submit(unit("live", false), 0).await.unwrap();

    // A timed wait can expire before its first poll. A nonblocking pull has no deadline.
    let got = worker.pull_loop(Some(Instant::now()), false, |t| worker.slot.recv(t));
    assert!(matches!(got, Pull::NoUnit));
    assert_eq!(events.try_iter().collect::<Vec<_>>(), ["first"]);
    let got = worker.next_pull(Wait::Never);
    assert!(matches!(got, Pull::Unit(ref unit) if !unit.cancelled()));
    assert_eq!(events.try_recv().unwrap(), "second");
}

#[tokio::test(flavor = "current_thread")]
async fn pull_with_transitions_only_when_state_changes() {
    use crate::pool::State;

    // 1. Active worker with a queued unit stays Active without calling before_wait or dipping to Idle.
    let (dropped, _events) = mpsc::channel();
    let TestWorker { worker, intake } = test_worker(0);
    worker.pool.record_worker(worker.index, Event::Active);
    worker.pool.begin_drain();
    intake
        .submit(
            Unit::Dispatcher(Box::new(HeldUnit {
                name: "queued",
                settled: false,
                cancelled: false,
                dropped,
            })),
            0,
        )
        .await
        .unwrap();
    let mut waited = false;
    let got = worker.pull_with(|| waited = true);
    assert!(matches!(got, Pull::Unit(_)));
    assert!(
        !waited,
        "fast-path pull must not run before_wait when a unit is queued"
    );
    assert_eq!(worker.pool.state(worker.index), State::Active);

    // 2. Idle worker receiving Pull::Closed during drain stays Draining.
    let TestWorker { worker, intake } = test_worker(0);
    worker.pool.record_worker(worker.index, Event::Idle);
    worker.pool.begin_drain();
    assert_eq!(worker.pool.state(worker.index), State::Draining);
    drop(intake);
    let got = worker.pull_with(|| {});
    assert!(matches!(got, Pull::Closed));
    assert_eq!(
        worker.pool.state(worker.index),
        State::Draining,
        "Pull::Closed during drain must leave the worker in Draining state"
    );

    // 3. Active worker receiving Pull::Closed on fast probe transitions to Draining.
    let TestWorker { worker, intake } = test_worker(0);
    worker.pool.record_worker(worker.index, Event::Active);
    worker.pool.begin_drain();
    drop(intake);
    let got = worker.pull_with(|| {});
    assert!(matches!(got, Pull::Closed));
    assert_eq!(
        worker.pool.state(worker.index),
        State::Draining,
        "Pull::Closed after an active unit must transition to Draining"
    );

    // 4. Starting worker receiving Pull::Closed never marks the pool served.
    let TestWorker { worker, intake } = test_worker(0);
    drop(intake);
    let got = worker.pull_with(|| {});
    assert!(matches!(got, Pull::Closed));
    assert!(!worker.pool.served());
    assert_eq!(worker.pool.state(worker.index), State::Starting);
}

#[test]
fn active_count_and_has_active_exclude_settled_and_cancelled_units() {
    struct UnitState {
        settled: bool,
        cancelled: bool,
    }
    struct Case {
        name: &'static str,
        units: &'static [UnitState],
        want_active: usize,
        want_has_active: bool,
    }
    let cases = [
        Case {
            name: "empty worker has no active units",
            units: &[],
            want_active: 0,
            want_has_active: false,
        },
        Case {
            name: "settled unit is not active",
            units: &[UnitState {
                settled: true,
                cancelled: false,
            }],
            want_active: 0,
            want_has_active: false,
        },
        Case {
            name: "cancelled unsettled unit is not active",
            units: &[UnitState {
                settled: false,
                cancelled: true,
            }],
            want_active: 0,
            want_has_active: false,
        },
        Case {
            name: "settled and cancelled units together are not active",
            units: &[
                UnitState {
                    settled: true,
                    cancelled: false,
                },
                UnitState {
                    settled: false,
                    cancelled: true,
                },
            ],
            want_active: 0,
            want_has_active: false,
        },
        Case {
            name: "open unit counts as active alongside settled and cancelled units",
            units: &[
                UnitState {
                    settled: true,
                    cancelled: false,
                },
                UnitState {
                    settled: false,
                    cancelled: true,
                },
                UnitState {
                    settled: false,
                    cancelled: false,
                },
            ],
            want_active: 1,
            want_has_active: true,
        },
    ];
    for case in cases {
        let fixture = test_worker(0);
        let worker = &fixture.worker;
        let (dropped, _events) = mpsc::channel();
        let mut unsettled = 0usize;
        for u in case.units {
            if !u.settled {
                unsettled += 1;
            }
            let ptr = Box::into_raw(Box::new(HeldUnit {
                name: "unit",
                settled: u.settled,
                cancelled: u.cancelled,
                dropped: dropped.clone(),
            }));
            worker.live.borrow_mut().push(ptr);
        }
        worker.unsettled.set(unsettled);
        // SAFETY: No plugin borrows these units.
        assert_eq!(
            unsafe { worker.active_count() },
            case.want_active,
            "{}",
            case.name
        );
        assert_eq!(
            unsafe { worker.has_active() },
            case.want_has_active,
            "{}",
            case.name
        );
        worker.reclaim_all();
    }
}
