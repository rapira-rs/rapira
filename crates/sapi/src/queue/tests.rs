use super::*;
use crate::work::{BudgetLease, Held};

struct Probe(Option<BudgetLease>);

impl Held for Probe {
    fn settled(&self) -> bool {
        false
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn discard(&mut self) {}
    fn lost(&mut self) {}
    fn shed(self: Box<Self>) {}
    fn class(&self) -> *mut crate::zend_class_entry {
        std::ptr::null_mut()
    }
    fn attach_budget(&mut self, lease: BudgetLease) {
        self.0 = Some(lease);
    }
}

fn probe() -> Unit {
    Unit::Dispatcher(Box::new(Probe(None)))
}

#[tokio::test(flavor = "current_thread")]
async fn queued_bodies_share_the_pool_budget() {
    struct Case {
        name: &'static str,
        queued_bytes: usize,
        next_bytes: usize,
        result: Result<(), Refused>,
    }
    let cases = [
        Case {
            name: "the next body fits the remaining byte",
            queued_bytes: BODY_BUDGET - 1,
            next_bytes: 1,
            result: Ok(()),
        },
        Case {
            name: "a large first body holds the whole budget",
            queued_bytes: BODY_BUDGET + 1,
            next_bytes: 1,
            result: Err(Refused::OverBudget),
        },
    ];
    for case in cases {
        let (_, intake) = PoolQueue::new();
        intake.submit(probe(), case.queued_bytes).await.unwrap();
        let result = intake.submit(probe(), case.next_bytes).await;
        assert_eq!(result, case.result, "{}", case.name);
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_full_intake_holds_body_bytes_only_for_accepted_units() {
    enum During {
        Nothing,
        ClientLeaves,
        RoomFrees,
    }
    struct Case {
        name: &'static str,
        during: During,
        result: Option<Result<(), Refused>>,
        refused: u64,
        failed_on_full_queue: u64,
    }
    const ACTION_DELAY: Duration = Duration::from_secs(1);
    let cases = [
        Case {
            name: "shed after the wait",
            during: During::Nothing,
            result: Some(Err(Refused::Saturated)),
            refused: 1,
            failed_on_full_queue: 1,
        },
        Case {
            name: "the client leaves during the wait",
            during: During::ClientLeaves,
            result: None,
            refused: 0,
            failed_on_full_queue: 1,
        },
        Case {
            name: "room frees during the wait",
            during: During::RoomFrees,
            result: Some(Ok(())),
            refused: 0,
            failed_on_full_queue: 0,
        },
    ];
    for case in cases {
        let (queue, intake) = PoolQueue::new();
        let slot = queue.worker_slot();
        for _ in 0..INTAKE_SLOTS {
            intake.submit(probe(), 0).await.unwrap();
        }
        let submit = intake.submit(probe(), BODY_BUDGET);
        let result = match case.during {
            During::Nothing => Some(submit.await),
            During::ClientLeaves => tokio::time::timeout(ACTION_DELAY, submit).await.ok(),
            During::RoomFrees => {
                let (result, ()) = tokio::join!(submit, async {
                    tokio::time::sleep(ACTION_DELAY).await;
                    assert!(matches!(slot.recv(Duration::ZERO), Pull::Unit(_)));
                });
                Some(result)
            }
        };
        assert_eq!(result, case.result, "{}", case.name);
        let stats = queue.stats();
        assert_eq!(stats.pending, INTAKE_SLOTS as u64, "{}: pending", case.name);
        assert_eq!(stats.refused, case.refused, "{}: refused", case.name);
        assert_eq!(
            stats.failed_on_full_queue, case.failed_on_full_queue,
            "{}: failed_on_full_queue",
            case.name
        );
        if matches!(case.during, During::RoomFrees) {
            assert_eq!(intake.submit(probe(), 1).await, Err(Refused::OverBudget));
        } else {
            assert!(matches!(slot.recv(Duration::ZERO), Pull::Unit(_)));
            assert_eq!(
                intake.submit(probe(), BODY_BUDGET).await,
                Ok(()),
                "{}",
                case.name
            );
        }
    }
}

#[test]
fn failing_budget_reservation_does_not_block_fitting_request() {
    struct Case {
        name: &'static str,
        avail: u32,
        too_big: u32,
        fits: u32,
    }
    let cases = [
        Case {
            name: "2-byte over-budget attempt never blocks 1-byte reservation",
            avail: 1,
            too_big: 2,
            fits: 1,
        },
        Case {
            name: "1 MiB over-budget attempt never blocks 4 KiB reservation",
            avail: 4096,
            too_big: 1 << 20,
            fits: 4096,
        },
    ];
    for case in cases {
        let limits = Arc::new(Limits::new());
        assert!(limits.try_acquire_budget((BODY_BUDGET as u32) - case.avail));
        let stop = Arc::new(AtomicBool::new(false));
        let l_bg = Arc::clone(&limits);
        let s_bg = Arc::clone(&stop);
        let too_big = case.too_big;
        let contender = thread::spawn(move || {
            while !s_bg.load(Ordering::Relaxed) {
                assert!(!l_bg.try_acquire_budget(too_big));
            }
        });
        let mut false_refusals = 0usize;
        for _ in 0..100_000 {
            if limits.try_acquire_budget(case.fits) {
                limits.release_budget(case.fits);
            } else {
                false_refusals += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        contender.join().unwrap();
        assert_eq!(false_refusals, 0, "{}", case.name);
    }
}

async fn woken(worker: tokio::task::JoinHandle<Pull>) -> Pull {
    // Fail before the worker can take the unit on its final poll at timeout.
    tokio::time::timeout(Duration::from_secs(1), worker)
        .await
        .expect("worker did not wake")
        .unwrap()
}

// The worker can register again. Pause only before its first poll after registration.
fn pause_once(ready: tokio::sync::oneshot::Sender<()>, pause: impl Fn()) -> impl Fn() {
    let ready = Cell::new(Some(ready));
    move || {
        if let Some(ready) = ready.take() {
            ready.send(()).unwrap();
            pause();
        }
    }
}

async fn pause_idle(
    slot: WorkerSlot,
    pause: impl Fn() + Send + 'static,
) -> tokio::task::JoinHandle<Pull> {
    let (ready, paused) = tokio::sync::oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || {
        let me = thread::current().id();
        let pause = pause_once(ready, pause);
        let deadline = Instant::now() + Duration::from_secs(5);
        slot.wait_loop(WaitKind::Idle, Some(deadline), &|| {
            let registered = {
                let waiters = slot.queue.waiters.0.lock().unwrap();
                waiters.idle.iter().any(|w| w.id() == me)
            };
            if registered {
                pause();
            }
            false
        })
    });
    paused.await.unwrap();
    worker
}

#[tokio::test]
async fn a_worker_that_gets_reload_hands_the_unit_to_a_parked_peer() {
    let (queue, intake) = PoolQueue::new();
    let old = queue.worker_slot();
    let current = queue.worker_slot();
    // Both workers are idle. Only the second worker has seen the reload.
    assert!(old.take(WaitKind::Idle).is_none());
    queue.reload();
    assert!(matches!(current.recv(Duration::ZERO), Pull::Reload));
    let peer = pause_idle(current, || thread::park_timeout(Duration::from_secs(5))).await;

    // Submit after the old worker registers last, before it checks for reload.
    let (release, resume) = bounded(1);
    let worker = pause_idle(old, move || {
        resume.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await;
    intake.submit(probe(), 0).await.unwrap();
    release.send(()).unwrap();
    let (reload, received) = tokio::join!(woken(worker), woken(peer));
    assert!(matches!(reload, Pull::Reload));
    assert!(matches!(received, Pull::Unit(_)));
}

#[tokio::test]
async fn a_failed_worker_sheds_only_when_the_last_ready_worker_leaves() {
    #[derive(Debug, Clone, Copy)]
    enum Trigger {
        ReadinessLost,
        Reload,
        Close,
    }
    for trigger in [Trigger::ReadinessLost, Trigger::Reload, Trigger::Close] {
        let (queue, intake) = PoolQueue::new();
        queue.sync_ready(|| true);
        intake.submit(probe(), 0).await.unwrap();
        let slot = queue.worker_slot();
        let shedder =
            thread::spawn(move || slot.pull_to_shed(Instant::now() + Duration::from_secs(2)));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !queue.has_waiters() {
            assert!(Instant::now() < deadline, "worker did not wait");
            tokio::task::yield_now().await;
        }
        match trigger {
            Trigger::ReadinessLost => queue.sync_ready(|| false),
            Trigger::Reload => queue.reload(),
            Trigger::Close => drop(intake),
        }
        assert!(
            matches!(
                (trigger, shedder.join().unwrap()),
                (Trigger::ReadinessLost, Pull::Unit(_))
                    | (Trigger::Reload, Pull::Reload)
                    | (Trigger::Close, Pull::Closed)
            ),
            "{trigger:?}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn boot_retry_keeps_the_next_unit_when_the_wait_expires() {
    struct Case {
        name: &'static str,
        already_waiting: bool,
    }
    let cases = [
        Case {
            name: "pull_to_shed checks deadline before taking queued unit",
            already_waiting: false,
        },
        Case {
            name: "wait_loop shed checks deadline before taking queued unit",
            already_waiting: true,
        },
    ];
    for case in cases {
        let (reply, log) = crate::types::tests::responder(false);
        let exchange = crate::CgiExchange::new(crate::types::tests::empty_request(), reply);
        let (queue, intake) = PoolQueue::new();
        let slot = queue.worker_slot();
        intake
            .submit(Unit::Cgi(Box::new(exchange)), 0)
            .await
            .unwrap();

        let deadline = Instant::now();
        let result = if case.already_waiting {
            slot.wait_loop(WaitKind::Shed, Some(deadline), &|| false)
        } else {
            slot.pull_to_shed(deadline)
        };
        if let Pull::Unit(unit) = result {
            unit.shed();
        }
        if let Pull::Unit(unit) = slot.recv(Duration::ZERO) {
            unit.into_cgi().end(false);
        }
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["respond 200 truncated=false body="],
            "{}",
            case.name
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn dispatcher_budget_lease_holds_budget_until_unit_drops() {
    let (queue, intake) = PoolQueue::new();
    let slot = queue.worker_slot();

    intake.submit(probe(), BODY_BUDGET).await.unwrap();
    let pulled = slot.recv(Duration::ZERO);
    assert!(matches!(pulled, Pull::Unit(_)));

    // Budget stays reserved while the pulled dispatcher unit still holds its lease.
    assert_eq!(intake.submit(probe(), 1).await, Err(Refused::OverBudget));

    drop(pulled);
    assert_eq!(intake.submit(probe(), BODY_BUDGET).await, Ok(()));
}

#[tokio::test]
async fn closing_the_intake_drains_queued_work_unless_the_pool_forces_a_stop() {
    let (queue, intake) = PoolQueue::new();
    let slot = queue.worker_slot();
    intake.submit(probe(), 0).await.unwrap();
    drop(intake);
    assert!(matches!(slot.recv(Duration::ZERO), Pull::Unit(_)));
    assert!(matches!(slot.recv(Duration::ZERO), Pull::Closed));

    let (queue, intake) = PoolQueue::new();
    let slot = queue.worker_slot();
    intake.submit(probe(), 0).await.unwrap();
    queue.close();
    assert!(matches!(slot.recv(Duration::ZERO), Pull::Closed));
}

#[tokio::test]
async fn a_busy_worker_leaves_one_unit_for_a_waking_peer() {
    let (queue, intake) = PoolQueue::new();
    let busy = queue.worker_slot();
    let (release, resume) = bounded(1);
    // The first submit wakes the peer. Hold it until the busy worker tries both pulls.
    let peer = pause_idle(queue.worker_slot(), move || {
        resume.recv_timeout(Duration::from_secs(2)).unwrap()
    })
    .await;
    intake.submit(probe(), 0).await.unwrap();
    assert!(matches!(busy.try_recv_busy(), Pull::NoUnit));
    intake.submit(probe(), 0).await.unwrap();
    assert!(matches!(busy.try_recv_busy(), Pull::Unit(_)));
    release.send(()).unwrap();
    assert!(matches!(woken(peer).await, Pull::Unit(_)));
}

#[tokio::test]
async fn an_interrupt_wakes_a_busy_worker() {
    let (queue, _intake) = PoolQueue::new();
    let busy = queue.worker_slot();
    let flag = Arc::new(AtomicBool::new(false));
    let interrupt = Arc::clone(&flag);
    let (started, thread) = tokio::sync::oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || {
        let started = Cell::new(Some(started));
        busy.recv_interruptible(Duration::from_secs(5), || {
            // The first registered poll must see false so the worker parks.
            let interrupted = interrupt.load(Ordering::Acquire);
            if queue.has_waiters()
                && let Some(started) = started.take()
            {
                started.send(thread::current()).unwrap();
            }
            interrupted
        })
    });
    let thread = thread.await.unwrap();
    flag.store(true, Ordering::Release);
    thread.unpark();
    assert!(matches!(woken(worker).await, Pull::Interrupted));
}

#[tokio::test]
async fn a_busy_worker_wakes_after_its_peer_times_out() {
    let (queue, intake) = PoolQueue::new();
    let slot = queue.worker_slot();
    let peer = queue.worker_slot();
    let (ready, paused) = tokio::sync::oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || {
        let timeout = Duration::from_secs(5);
        let pause = pause_once(ready, || thread::park_timeout(timeout));
        slot.recv_interruptible(timeout, || {
            // The peer starts after this worker registers.
            if queue.has_waiters() {
                pause();
            }
            false
        })
    });
    paused.await.unwrap();
    // The last busy worker to register gets the next wake unless it leaves.
    struct PeerWait {
        pull: Pull,
        waited: bool,
        elapsed: Duration,
    }
    let peer_wait = Duration::from_millis(20);
    let peer_out = tokio::task::spawn_blocking(move || {
        let me = thread::current().id();
        let registered = Cell::new(false);
        let started = Instant::now();
        let pull = peer.recv_interruptible(peer_wait, || {
            if !registered.get() {
                let waiters = peer.queue.waiters.0.lock().unwrap();
                registered.set(waiters.busy.iter().any(|w| w.id() == me));
            }
            false
        });
        PeerWait {
            pull,
            waited: registered.get(),
            elapsed: started.elapsed(),
        }
    })
    .await
    .unwrap();
    assert!(matches!(peer_out.pull, Pull::NoUnit));
    assert!(
        peer_out.waited,
        "peer must register as a busy waiter before timing out"
    );
    assert!(
        peer_out.elapsed >= peer_wait,
        "peer returned early: {:?}",
        peer_out.elapsed
    );
    intake.submit(probe(), 0).await.unwrap();
    assert!(matches!(woken(worker).await, Pull::Unit(_)));
}

#[tokio::test(flavor = "current_thread")]
async fn dekker_wakeup_wakes_slow_submitters_when_full_queue_drains() {
    const EXTRA: usize = 4;
    let (queue, intake) = PoolQueue::new();
    let intake = Arc::new(intake);
    let slot = queue.worker_slot();
    for _ in 0..INTAKE_SLOTS {
        intake.submit(probe(), 0).await.unwrap();
    }

    let mut waiters = Vec::with_capacity(EXTRA);
    for _ in 0..EXTRA {
        let intake = Arc::clone(&intake);
        waiters.push(tokio::spawn(async move { intake.submit(probe(), 0).await }));
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while queue.pending() < (INTAKE_SLOTS + EXTRA) as u64 {
        assert!(Instant::now() < deadline, "slow submitters did not park");
        tokio::task::yield_now().await;
    }
    assert_eq!(queue.pending(), (INTAKE_SLOTS + EXTRA) as u64);

    // Pop exactly EXTRA entries so every notification is required to wake all parked submitters.
    for _ in 0..EXTRA {
        assert!(matches!(slot.recv(Duration::ZERO), Pull::Unit(_)));
    }

    for waiter in waiters {
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("slow submitter did not wake")
            .unwrap()
            .unwrap();
    }
    assert_eq!(queue.pending(), INTAKE_SLOTS as u64);

    for _ in 0..INTAKE_SLOTS {
        assert!(matches!(slot.recv(Duration::ZERO), Pull::Unit(_)));
    }
    assert_eq!(queue.pending(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_full_queue_submitters_and_drainer_never_miss_a_wakeup() {
    const PRODUCERS: usize = 4;
    const ROUNDS: usize = 32;

    let (queue, intake) = PoolQueue::new();
    let intake = Arc::new(intake);
    let slot = queue.worker_slot();
    for _ in 0..INTAKE_SLOTS {
        intake.submit(probe(), 0).await.unwrap();
    }

    let (pop_tx, pop_rx) = bounded::<usize>(1);
    let (done_tx, done_rx) = bounded::<()>(1);
    let drainer = thread::spawn(move || {
        while let Ok(count) = pop_rx.recv() {
            for _ in 0..count {
                assert!(matches!(slot.recv(Duration::ZERO), Pull::Unit(_)));
            }
            done_tx.send(()).unwrap();
        }
        slot
    });

    for _ in 0..ROUNDS {
        // Spawn producers and trigger exact-count pops concurrently around the full threshold.
        let mut producers = Vec::with_capacity(PRODUCERS);
        for _ in 0..PRODUCERS {
            let intake = Arc::clone(&intake);
            producers.push(tokio::spawn(async move {
                intake.submit(probe(), 0).await.unwrap();
            }));
        }
        pop_tx.send(PRODUCERS).unwrap();
        for producer in producers {
            tokio::time::timeout(Duration::from_secs(5), producer)
                .await
                .expect("concurrent submitter missed a wakeup")
                .unwrap();
        }
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(queue.pending(), INTAKE_SLOTS as u64);
    }

    drop(pop_tx);
    let slot = drainer.join().unwrap();
    for _ in 0..INTAKE_SLOTS {
        assert!(matches!(slot.recv(Duration::ZERO), Pull::Unit(_)));
    }
    assert_eq!(queue.pending(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn budget_lease_grows_in_quanta_shrinks_and_transfers_without_gap() {
    let (queue, intake) = PoolQueue::new();
    let mut lease = None;

    // 1. Quantum acquisition grants pref_add when budget has room.
    assert!(intake.try_grow_budget(&mut lease, 100, 65_536));
    assert_eq!(lease.as_ref().unwrap().len(), 65_536);
    assert!(!lease.as_ref().unwrap().is_empty());

    // 2. Tight budget grants only min_add without draining remaining bytes.
    intake
        .submit(probe(), BODY_BUDGET - 65_536 - 1000)
        .await
        .unwrap();
    assert!(intake.try_grow_budget(&mut lease, 500, 65_536));
    assert_eq!(lease.as_ref().unwrap().len(), 65_536 + 500);

    // 3. Over-budget attempt leaves existing lease intact.
    assert!(!intake.try_grow_budget(&mut lease, 501, 65_536));
    assert_eq!(lease.as_ref().unwrap().len(), 65_536 + 500);

    // 4. release() returns bytes immediately.
    lease.as_mut().unwrap().release(65_536);
    assert_eq!(lease.as_ref().unwrap().len(), 500);
    assert_eq!(
        queue.limits.budget_avail.0.load(Ordering::Relaxed) as usize,
        500 + 65_536
    );

    // Exhaust the remaining pool bytes so 0 bytes are free.
    intake.submit(probe(), 500 + 65_536).await.unwrap();
    assert_eq!(queue.limits.budget_avail.0.load(Ordering::Relaxed), 0);

    // 5. submit_with_lease succeeds with 0 free bytes and releases excess immediately.
    intake
        .submit_with_lease(probe(), 200, lease.take())
        .await
        .unwrap();
    assert_eq!(
        queue.limits.budget_avail.0.load(Ordering::Relaxed) as usize,
        300
    );
}
