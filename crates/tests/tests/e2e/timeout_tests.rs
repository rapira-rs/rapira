#![cfg(not(target_os = "macos"))]

use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rapira_config::Mode;
use tests::wire::submit;
use tests::{StatusBody, drain, drain_resp_deadline, fixture, poll, req, server_log};

use crate::harness::{Spawn, http_get, scratch_dir, slot_line, wait_serving};

fn timeout_ini() -> String {
    std::fs::read_to_string(fixture("ini/timeout_tests/timeout.php.ini"))
        .expect("read timeout.php.ini")
}

/// Checks that receive() disarms the execution timer while it is parked. A worker parked past the 1 s budget still serves, with no timeout fatal and no 503 shed.
#[test]
fn parked_receive_outlives_the_execution_budget() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/echo-loop-worker.php"))
        .php_ini(&timeout_ini())
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/warmup"))?);
    assert_eq!((status, body.as_str()), (200, "method=GET body="));

    std::thread::sleep(Duration::from_secs(2));
    let StatusBody { status, body } = drain(submit(srv.addr, req("/first"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "method=GET body="),
        "a worker parked past the budget must still serve"
    );
    Ok(())
}

/// Checks the budget around a write that parks on a full frame channel.
/// Under `execution_clock = "cpu"` (or `ITIMER_PROF`), the park does not use the CPU budget and preserves the unused remainder.
/// Under `execution_clock = "wall"`, the park counts against the wall-clock budget and times out when the park exceeds it.
#[test]
fn parked_write_keeps_the_unused_budget() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        pool: &'static str,
        work_clock: &'static str,
        target: &'static str,
        park: Duration,
        killed: bool,
    }
    let mut cases = vec![
        Case {
            name: "cpu clock: 0.9 s of work before and after a park longer than the budget completes",
            pool: if cfg!(php_execution_timers) {
                "execution_clock = \"cpu\""
            } else {
                ""
            },
            work_clock: "cpu",
            target: "/?before=900&after=900",
            park: Duration::from_millis(3500),
            killed: false,
        },
        Case {
            name: "cpu clock: 2 s of work before and after the park time out, because the park does not reset the budget",
            pool: if cfg!(php_execution_timers) {
                "execution_clock = \"cpu\""
            } else {
                ""
            },
            work_clock: "cpu",
            target: "/?before=2000&after=2000",
            park: Duration::from_millis(3500),
            killed: true,
        },
    ];
    if cfg!(php_execution_timers) {
        cases.push(Case {
            name: "wall clock: a park longer than the budget times out",
            pool: "execution_clock = \"wall\"",
            work_clock: "wall",
            target: "/?before=500&after=0",
            park: Duration::from_millis(3500),
            killed: true,
        });
        cases.push(Case {
            name: "wall clock: work and park within the budget complete",
            pool: "execution_clock = \"wall\"",
            work_clock: "wall",
            target: "/?before=400&after=400",
            park: Duration::from_millis(400),
            killed: false,
        });
    }

    let ini = format!("{}\nmax_execution_time = 3\n", timeout_ini());
    for c in cases {
        let srv = Spawn::http(
            Mode::Dispatcher,
            fixture("timeout_tests/park-dispatcher.php"),
        )
        .http_pool(c.pool)
        .php_ini(&ini)
        .json_log()
        .spawn();

        let mut client = std::net::TcpStream::connect(srv.addr)?;
        client.set_read_timeout(Some(Duration::from_secs(20)))?;
        write!(
            client,
            "GET {}&clock={} HTTP/1.1\r\nHost: e2e\r\nConnection: close\r\n\r\n",
            c.target, c.work_clock
        )?;
        // The first byte arrives when the work before the write ends.
        let mut resp = vec![0];
        std::io::Read::read_exact(&mut client, &mut resp)?;
        std::thread::sleep(c.park);
        // A killed unit ends the stream early, and the read can end with a reset. The bytes read before it stay in resp.
        let _ = std::io::Read::read_to_end(&mut client, &mut resp);

        let completed = resp.ends_with(b"4\r\ndone\r\n0\r\n\r\n");
        let fatal = server_log::records(&srv.log_file())
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"));
        assert_eq!(
            (completed, fatal),
            (!c.killed, c.killed),
            "{}: (response completed, timeout fatal logged)",
            c.name
        );
    }
    Ok(())
}

/// Checks that the budget, re-armed when the unit is handed out, still fires. A spinning unit is killed before its response head, the plugin answers it with 502, and the recycled worker keeps serving.
#[test]
fn rearmed_budget_kills_a_spinning_unit() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("dispatcher/verbs-worker.php"))
        .php_ini(&timeout_ini())
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!((status, body.as_str()), (200, "state=false"));

    let mut rx = submit(srv.addr, req("/?probe=spin"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let resp = drain_resp_deadline(&mut rx, deadline)
        .expect("spinning unit was never killed - the per-unit budget did not re-arm");
    assert!(
        resp.status() == 502 && resp.ended,
        "a killed unit is answered 502 (got status {})",
        resp.status()
    );

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "state=false"),
        "the worker must recover after the timeout"
    );
    Ok(())
}

/// Checks that the per-unit re-arm with reset_signals=0 still delivers the timer signal. The timer ends a spin on a later unit in the same cycle.
#[test]
fn max_execution_time_fires_on_rearmed_units() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("timeout_tests/timeout-worker.php"))
        .php_ini(&timeout_ini())
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/timeout-worker.php"))?);
    assert_eq!((status, body.as_str()), (200, "ok"));

    let mut rx = submit(srv.addr, req("/timeout-worker.php?mode=spin"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let resp = drain_resp_deadline(&mut rx, deadline)
        .expect("spinning unit was never killed - max_execution_time did not fire");
    assert!(resp.ended, "worker died without sealing a response");
    let body = resp.body_string();
    assert!(
        body.contains("Maximum execution time"),
        "the timeout fatal must reach the body (got: {body:?})"
    );
    assert_eq!(resp.status(), 200);

    let StatusBody { status, body } = drain(submit(srv.addr, req("/timeout-worker.php"))?);
    assert_eq!(
        (status, body.as_str()),
        (200, "ok"),
        "the worker must recover after a timeout"
    );
    Ok(())
}

/// A socket wait times out under static-file load because the execution timer counts wall-clock time. After the fatal error the worker recycles the app and returns to the idle state.
#[test]
fn socket_wait_under_static_load_keeps_the_worker() -> anyhow::Result<()> {
    let backend = TcpListener::bind("127.0.0.1:0")?;
    let port = backend.local_addr()?.port();
    let root = scratch_dir();
    std::fs::write(root.join("s.txt"), "static")?;
    let srv = Spawn::http(
        Mode::Worker,
        fixture("timeout_tests/socket-wait-worker.php"),
    )
    .php_ini(&timeout_ini())
    .http_extra(&format!(
        "middleware = [\"static\"]\n[http.static]\nroot = \"{}\"\n",
        root.display()
    ))
    .spawn();
    wait_serving(&srv, "http", 1);

    // The backend answers after the 1 s budget expires.
    let answer = std::thread::spawn(move || -> std::io::Result<()> {
        let (mut conn, _) = backend.accept()?;
        std::thread::sleep(Duration::from_secs(5));
        conn.write_all(b"done\n")
    });
    let stop = Arc::new(AtomicBool::new(false));
    let load: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            let addr = srv.addr;
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = http_get(addr, "/s.txt", Duration::from_secs(2));
                }
            })
        })
        .collect();

    let mut rx = submit(srv.addr, req(&format!("/?port={port}")))?;
    let resp = drain_resp_deadline(&mut rx, Instant::now() + Duration::from_secs(15));
    stop.store(true, Ordering::Relaxed);
    for t in load {
        t.join().expect("load thread");
    }

    let resp = resp.expect("the waiting unit never ended");
    assert!(
        resp.status() == 200 && resp.ended,
        "the waiting unit must get a full response (got status {})",
        resp.status()
    );
    let body = resp.body_string();
    assert!(
        body.contains("Maximum execution time"),
        "the static load must use up the budget during the wait (got: {body:?})"
    );
    // accept() returns only after the unit connects, so a run where the unit never connects fails at the checks above and does not hang here.
    answer.join().expect("backend thread")?;
    slot_line(&srv, "state=idle handled=1 errors=1 recycles=1 ");
    Ok(())
}

/// Checks the budget of a unit that is already queued when receive() is called: the spin is killed with the timeout fatal, a unit that fits the budget completes after a unit that used most of its own, and a 0 budget stays untimed after set_time_limit().
#[test]
fn queued_unit_gets_a_fresh_budget() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        fixture: &'static str,
        first: &'static str,
        queued: &'static str,
        killed: bool,
    }
    let cases = [
        Case {
            name: "queued spin is killed",
            fixture: "timeout_tests/timeout-dispatcher.php",
            first: "/?burn=300",
            queued: "/?spin",
            killed: true,
        },
        Case {
            name: "queued unit gets a full budget",
            fixture: "timeout_tests/timeout-dispatcher.php",
            first: "/?burn=600",
            queued: "/?burn=600",
            killed: false,
        },
        Case {
            name: "queued unit runs untimed after set_time_limit() on a 0 budget",
            fixture: "timeout_tests/timeout-dispatcher-unlimited.php",
            first: "/?limit=1&burn=500",
            queued: "/?burn=1000",
            killed: false,
        },
    ];

    let ini = timeout_ini();
    for c in cases {
        let srv = Spawn::http(Mode::Dispatcher, fixture(c.fixture))
            .php_ini(&ini)
            .json_log()
            .spawn();

        let first = submit(srv.addr, req(c.first))?;
        // Wait for the first unit to start before submitting the second.
        slot_line(&srv, "state=active ");
        let mut queued = submit(srv.addr, req(c.queued))?;
        assert_eq!(
            drain(first),
            StatusBody {
                status: 200,
                body: "pending=1".to_owned()
            },
            "{}: the second unit must be queued before the next receive()",
            c.name
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let resp = drain_resp_deadline(&mut queued, deadline)
            .unwrap_or_else(|| panic!("{}: the queued unit never ended", c.name));
        let fatal = server_log::records(&srv.log_file())
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"));
        if c.killed {
            assert!(
                resp.status() == 502 && resp.ended,
                "{}: a killed unit is answered 502 (got status {})",
                c.name,
                resp.status()
            );
            assert!(fatal, "{}: the timeout fatal must be logged", c.name);
        } else {
            assert_eq!(
                (resp.status(), resp.body_string().as_str()),
                (200, "pending=0"),
                "{}",
                c.name
            );
            assert!(!fatal, "{}: no timeout fatal expected", c.name);
        }

        let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
        assert_eq!(
            (status, body.as_str()),
            (200, "pending=0"),
            "{}: the worker must keep serving",
            c.name
        );
    }
    Ok(())
}

/// Checks the clock that max_execution_time uses in a pool. The budget is 1 s. A sleep uses wall-clock time and no CPU time. A spin uses both.
#[test]
#[cfg_attr(
    not(php_execution_timers),
    ignore = "needs PHP with per-thread execution timers"
)]
fn execution_clock_selects_the_time_that_uses_the_budget() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        mode: Mode,
        fixture: &'static str,
        pool: &'static str,
        target: &'static str,
        done: &'static str,
        killed: bool,
    }
    let cases = [
        Case {
            name: "the default clock counts a sleep",
            mode: Mode::Dispatcher,
            fixture: "timeout_tests/timeout-dispatcher.php",
            pool: "",
            target: "/?sleep=2000",
            done: "pending=0",
            killed: true,
        },
        Case {
            name: "the wall clock counts a sleep",
            mode: Mode::Dispatcher,
            fixture: "timeout_tests/timeout-dispatcher.php",
            pool: "execution_clock = \"wall\"",
            target: "/?sleep=2000",
            done: "pending=0",
            killed: true,
        },
        Case {
            name: "the cpu clock does not count a sleep",
            mode: Mode::Dispatcher,
            fixture: "timeout_tests/timeout-dispatcher.php",
            pool: "execution_clock = \"cpu\"",
            target: "/?sleep=2000",
            done: "pending=0",
            killed: false,
        },
        Case {
            name: "the cpu clock counts a spin",
            mode: Mode::Dispatcher,
            fixture: "timeout_tests/timeout-dispatcher.php",
            pool: "execution_clock = \"cpu\"",
            target: "/?spin",
            done: "pending=0",
            killed: true,
        },
        Case {
            name: "the cpu clock in classic mode does not count a sleep",
            mode: Mode::Classic,
            fixture: "timeout_tests/clock-classic.php",
            pool: "execution_clock = \"cpu\"",
            target: "/?sleep=2000",
            done: "done",
            killed: false,
        },
        Case {
            name: "the cpu clock in classic mode counts a spin",
            mode: Mode::Classic,
            fixture: "timeout_tests/clock-classic.php",
            pool: "execution_clock = \"cpu\"",
            target: "/?spin",
            done: "done",
            killed: true,
        },
    ];

    let ini = timeout_ini();
    for c in cases {
        let srv = Spawn::http(c.mode, fixture(c.fixture))
            .http_pool(c.pool)
            .php_ini(&ini)
            .json_log()
            .spawn();

        let mut rx = submit(srv.addr, req(c.target))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let resp = drain_resp_deadline(&mut rx, deadline)
            .unwrap_or_else(|| panic!("{}: the unit never ended", c.name));
        let completed = resp.status() == 200 && resp.body_string() == c.done;
        let fatal = server_log::records(&srv.log_file())
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"));
        assert_eq!(
            (completed, fatal),
            (!c.killed, c.killed),
            "{}: (unit completed, timeout fatal logged)",
            c.name
        );
    }
    Ok(())
}

/// Checks that a cpu pool gives a classic request its full budget when the request waits before its script starts. With session.auto_start, the RINIT of the session extension opens the session, and the second request waits there for the session lock of the first request. The budget is 1 s, and the wait is longer.
#[test]
#[cfg_attr(
    not(php_execution_timers),
    ignore = "needs per-thread execution timers"
)]
fn a_wait_before_the_script_does_not_use_the_cpu_budget() -> anyhow::Result<()> {
    let sessions = scratch_dir();
    // PHP 8.6 and later refuse a session ID from a cookie that has no session, unless strict mode is off. https://github.com/php/php-src/blob/php-8.6.0/ext/session/session.c#L1000
    let ini = format!(
        "{}\nsession.auto_start = 1\nsession.use_strict_mode = 0\nsession.save_path = \"{}\"\n",
        timeout_ini(),
        sessions.display()
    );
    let srv = Spawn::http(Mode::Classic, fixture("timeout_tests/clock-classic.php"))
        .workers(2)
        .http_pool("execution_clock = \"cpu\"")
        .php_ini(&ini)
        .json_log()
        .spawn();
    wait_serving(&srv, "http", 2);

    let with_session = |target: &str| {
        let mut request = req(target);
        request.headers_mut().insert(
            http::header::COOKIE,
            http::HeaderValue::from_static("PHPSESSID=clock"),
        );
        request
    };
    // The first request keeps the session lock while it sleeps for 2 s.
    let holder = submit(srv.addr, with_session("/?sleep=2000"))?;
    let session_file = sessions.join("sess_clock");
    assert!(
        poll(Duration::from_secs(5), || {
            session_file.exists().then_some(())
        })
        .is_some(),
        "the first request never opened its session"
    );

    let waiter = drain(submit(srv.addr, with_session("/"))?);
    let fatal = server_log::records(&srv.log_file())
        .iter()
        .any(|e| e.target == "php" && e.message.contains("Maximum execution time"));
    assert_eq!(
        (waiter.status, waiter.body.as_str(), fatal),
        (200, "done", false),
        "(status, body, timeout fatal logged) of the request that waited for the session lock"
    );
    assert_eq!(
        drain(holder),
        StatusBody {
            status: 200,
            body: "done".to_owned()
        },
        "the request that kept the session lock"
    );
    Ok(())
}

/// Checks that tryReceive() returning null and receive(timeout) throwing TimeoutException keep the per-unit execution timer armed instead of leaving EG(timeout_seconds) at 0.
#[test]
fn try_receive_and_timeout_keep_the_execution_budget() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        target: &'static str,
    }
    let cases = [
        Case {
            name: "tryReceive returning null keeps max_execution_time armed",
            target: "/?mode=try",
        },
        Case {
            name: "receive timing out with TimeoutException re-arms max_execution_time",
            target: "/?mode=timeout",
        },
    ];
    let ini = timeout_ini();
    for c in cases {
        let srv = Spawn::http(
            Mode::Dispatcher,
            fixture("timeout_tests/nounit-timeout-dispatcher.php"),
        )
        .php_ini(&ini)
        .json_log()
        .spawn();

        let first = drain(submit(srv.addr, req(c.target))?);
        assert_eq!(
            (first.status, first.body.as_str()),
            (200, "ok"),
            "{}",
            c.name
        );
        server_log::wait_app_record(&srv.log_file(), "spinning");

        let second = drain(submit(srv.addr, req("/?mode=probe"))?);
        assert_eq!(
            (second.status, second.body.as_str()),
            (200, "ok"),
            "{}: worker must recover after timeout",
            c.name
        );
        let records = server_log::records(&srv.log_file());
        let fatal = records
            .iter()
            .any(|e| e.target == "php" && e.message.contains("Maximum execution time"));
        let spun = records
            .iter()
            .any(|e| e.target == "app" && e.message == "spun");
        assert!(
            fatal && !spun,
            "{}: expected execution timeout fatal without completing spin (fatal={fatal}, spun={spun})",
            c.name
        );
    }
    Ok(())
}
