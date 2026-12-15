use http::Method;
use http::header::{CONTENT_TYPE, HeaderValue};
use rapira_config::Mode;
use tests::wire::submit;
use tests::{StatusBody, drain, drain_resp, fixture, req, server_log};

use crate::harness::{Server, Spawn, scratch_dir, slot_line, wait_serving};

fn post(body: Vec<u8>) -> http::Request<Vec<u8>> {
    let mut r = req("/");
    *r.method_mut() = Method::POST;
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    *r.body_mut() = body;
    r
}

// PHP core ignores ub_write's return value, so the SAPI must end the unit itself. The abort ends only that unit. The worker keeps its boot state, and the aborted status does not leak into the next request.
#[test]
fn client_disconnect_aborts_request() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        path: &'static str,
    }
    let cases = [
        Case {
            name: "echo in the handler",
            path: "/?case=echo",
        },
        Case {
            name: "output buffer flush after the handler returns",
            path: "/?case=flush",
        },
        Case {
            name: "echo in a shutdown function",
            path: "/?case=shutdown",
        },
        Case {
            name: "echo in a destructor",
            path: "/?case=destruct",
        },
    ];
    for c in cases {
        let srv = Spawn::http(Mode::Worker, fixture("general_tests/abort-worker.php"))
            .json_log()
            .spawn();

        let rx = submit(srv.addr, req(c.path))?;
        server_log::wait_app_record(&srv.log_file(), "held");
        drop(rx);

        let StatusBody {
            status: s2,
            body: b2,
        } = drain(submit(srv.addr, req("/?case=probe"))?);

        // The aborted unit and the probe ran in one boot, so served is 2.
        assert_eq!(
            (s2, b2.as_str()),
            (200, "served=2 done=0 aborted=0"),
            "{}",
            c.name
        );
    }
    Ok(())
}

// PHP clears the request body pointer. The Worker must release its reference.
#[test]
fn post_temp_streams_do_not_accumulate() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("general_tests/resources-worker.php")).spawn();

    let send = |srv: &Server| -> anyhow::Result<i64> {
        let b = drain(submit(srv.addr, post(b"x=1".to_vec()))?).body;
        b.strip_prefix("x=1::streams=")
            .and_then(|n| n.trim().parse().ok())
            .ok_or_else(|| {
                anyhow::anyhow!("expected the original input and an empty new stream, got {b:?}")
            })
    };

    let first = send(&srv)?;
    send(&srv)?;
    send(&srv)?;
    let fourth = send(&srv)?;

    assert_eq!(
        first, fourth,
        "stream resources must not accumulate across POST requests"
    );

    let mut teardown_req = post(b"x=1".to_vec());
    *teardown_req.uri_mut() = "/teardown".parse()?;
    for _ in 0..3 {
        let StatusBody { status, .. } = drain(submit(srv.addr, teardown_req.clone())?);
        assert_eq!(status, 500);
    }
    let after_teardown = send(&srv)?;
    assert_eq!(
        first, after_teardown,
        "teardown destructors must not leak or corrupt request body streams"
    );
    Ok(())
}

// The worker path must run the handler of set_exception_handler as zend_execute_scripts does, and a handled exception must not raise a 500 or count as an error.
#[test]
fn uncaught_throwable_reaches_exception_handler() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("general_tests/exception-handler-worker.php"),
    )
    .spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(srv.addr, req("/"))?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(s1, 200);
    assert!(
        b1.contains("handled:boom") && !b1.contains("Uncaught"),
        "set_exception_handler must receive the throwable (got: {b1:?})"
    );
    assert_eq!(s2, 200);
    assert!(
        b2.contains("handled:boom"),
        "the handler persists on the worker (got: {b2:?})"
    );
    slot_line(&srv, "handled=2 errors=0 ");
    Ok(())
}

// With display_errors=0 an uncaught throw emits nothing before the error path, and the worker answers it with one complete 500.
#[test]
fn quiet_uncaught_throw_answers_a_complete_500() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("general_tests/throw-quiet-worker.php"),
    )
    .spawn();

    let resp = drain_resp(submit(srv.addr, req("/"))?);

    assert!(resp.ended && !resp.truncated, "worker must seal a response");
    let head = resp.head.expect("error response must record a head");
    assert_eq!(
        head.status, 500,
        "uncaught throw with display_errors=0 is a 500"
    );
    Ok(())
}

// RSHUTDOWN wraps php_session_flush in its own zend_try; without that guard a bailing save handler skips the rest of the reset and the next request reuses the session id.
#[test]
fn session_reset_survives_bailing_save_handler() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/session-bailout-worker.php")).spawn();
    let b1 = drain(submit(srv.addr, req("/"))?).body;
    let b2 = drain(submit(srv.addr, req("/"))?).body;

    let sid = |b: &str| {
        b.split_whitespace()
            .find_map(|t| t.strip_prefix("sid=").map(str::to_owned))
    };
    assert!(
        sid(&b1).is_some(),
        "req1 must start a session (got: {b1:?})"
    );
    assert_ne!(
        sid(&b1),
        sid(&b2),
        "a bailing save handler must not leave the previous session active (b1={b1:?}, b2={b2:?})"
    );
    Ok(())
}

/// A second worker reads the unlocked session store as soon as the client gets the writer's response.
#[test]
fn the_next_request_reads_the_session_of_the_previous_response() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        mode: Mode,
        register_shutdown: &'static str,
    }
    let cases = [
        Case {
            name: "classic mode: the session RSHUTDOWN writes the session",
            mode: Mode::Classic,
            register_shutdown: "0",
        },
        Case {
            name: "worker mode: a handler set before the loop, register_shutdown off",
            mode: Mode::Worker,
            register_shutdown: "0",
        },
        Case {
            name: "worker mode: a handler set before the loop, register_shutdown on",
            mode: Mode::Worker,
            register_shutdown: "1",
        },
    ];
    for case in cases {
        let srv = Spawn::http(case.mode, fixture("shared/session-unlocked.php"))
            .workers(2)
            .env("REGISTER_SHUTDOWN", case.register_shutdown)
            .json_log()
            .spawn();
        wait_serving(&srv, "http", 2);
        let reader = submit(srv.addr, req("/?wait=1"))?;
        server_log::wait_app_record(&srv.log_file(), "reader waiting");

        let written = drain(submit(srv.addr, req("/?set=new"))?);
        std::fs::write(srv.dir.join("http/read-session"), "")?;
        let read = drain(reader);
        assert_eq!(
            (written.status, written.body.as_str()),
            (200, "new"),
            "{}",
            case.name
        );
        assert_eq!(
            (read.status, read.body.as_str()),
            (200, "new"),
            "{}",
            case.name
        );
    }
    Ok(())
}

#[test]
fn fatal_in_exception_handler_keeps_worker_alive() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("general_tests/fatal-exception-handler-worker.php"),
    )
    .spawn();
    let s1 = drain(submit(srv.addr, req("/"))?).status;
    assert!(s1 == 200, "req1 must return a head, not hang (got {s1})");
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/"))?);
    // The plugin answers a stopped intake with an empty 500, so a 500 counts only with the fatal text that PHP prints.
    assert!(
        s2 == 200 || (s2 == 500 && !b2.is_empty()),
        "worker must survive and serve req2 (got {s2}, body {b2:?})"
    );
    Ok(())
}

#[test]
fn fatal_backtrace_freed_between_requests() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("general_tests/fatal-backtrace-worker.php"),
    )
    .spawn();
    let mem = |b: String| -> i64 {
        b.trim()
            .strip_prefix("mem=")
            .and_then(|s| s.parse().ok())
            .expect("mem= output")
    };
    let b0 = mem(drain(submit(srv.addr, req("/?step=probe"))?).body);
    let boom = drain(submit(srv.addr, req("/?step=boom"))?).body;
    assert!(
        boom.contains("boomed"),
        "error consumed + execution continued (got {boom:?})"
    );
    let leaked = mem(drain(submit(srv.addr, req("/?step=probe"))?).body) - b0;
    assert!(
        leaked < 5 * 1024 * 1024,
        "fatal backtrace must be freed between units; {leaked} bytes still pinned (~20MB pre-fix)"
    );
    Ok(())
}

#[test]
fn shutdown_function_fatal_recycles_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/shutdown-fatal-worker.php")).spawn();
    let b1 = drain(submit(srv.addr, req("/?boom=1"))?).body;
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/"))?);
    assert!(b1.contains("ok counter=1"), "req1 baseline (got: {b1:?})");
    assert_eq!(s2, 200, "worker must survive (got {s2})");
    assert!(
        b2.contains("ok counter=1"),
        "fatal in shutdown fn must recycle, resetting statics (got: {b2:?})"
    );
    let line = slot_line(&srv, "handled=2 ");
    assert!(
        line.contains("recycles=1 "),
        "the shutdown fatal recycles the app: {line}"
    );
    Ok(())
}

#[test]
fn client_disconnect_respects_ignore_user_abort() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("general_tests/abort-ignore-worker.php"),
    )
    .json_log()
    .spawn();
    let rx = submit(srv.addr, req("/"))?;
    server_log::wait_app_record(&srv.log_file(), "held");
    drop(rx);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/?probe=1"))?);
    assert_eq!(s2, 200, "worker must survive the ignored abort");
    assert!(
        b2.contains("reached=1"),
        "work after disconnect must still run (got: {b2:?})"
    );
    assert!(
        b2.contains("aborted=0"),
        "connection status must reset (got: {b2:?})"
    );
    Ok(())
}

#[test]
fn client_disconnect_before_uncaught_error_runs_shutdown_and_survives() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        mode: &'static str,
        want_body: &'static str,
    }
    let cases = [
        Case {
            name: "uncaught throw after client disconnect still runs shutdown functions",
            mode: "throw",
            want_body: "ok shutdown=1",
        },
        Case {
            name: "bailout followed by shutdown throw after client disconnect does not crash",
            mode: "bailout_shutdown_throw",
            want_body: "ok shutdown=0",
        },
    ];
    for case in cases {
        let dir = scratch_dir();
        let gate = dir.join("release");
        let srv = Spawn::http(
            Mode::Worker,
            fixture("general_tests/abort-uncaught-worker.php"),
        )
        .php_ini("display_errors = 1\nignore_user_abort = 0\n")
        .env("RAPIRA_TEST_GATE", gate.to_str().unwrap())
        .json_log()
        .spawn();
        let rx = submit(srv.addr, req(&format!("/?mode={}", case.mode)))?;
        server_log::wait_app_record(&srv.log_file(), "held");
        drop(rx);
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&gate, "go")?;
        let StatusBody { status, body } = drain(submit(srv.addr, req("/?mode=probe"))?);
        assert_eq!(status, 200, "{}: worker must survive", case.name);
        assert_eq!(body.trim(), case.want_body, "{}", case.name);
        drop(srv);
    }
    Ok(())
}

#[test]
fn invalid_session_serializer_stays_disabled_across_worker_requests() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("general_tests/invalid-session-serializer-worker.php"),
    )
    .php_ini("session.save_handler = files\nsession.serialize_handler = nonexistent_serializer\n")
    .spawn();

    struct Case {
        name: &'static str,
        path: &'static str,
    }
    let cases = [
        Case {
            name: "first request reports disabled session",
            path: "/?req=1",
        },
        Case {
            name: "second request after session reset still reports disabled without crashing",
            path: "/?req=2",
        },
    ];
    for case in cases {
        let StatusBody { status, body } = drain(submit(srv.addr, req(case.path))?);
        assert_eq!(status, 200, "{}", case.name);
        assert_eq!(body.trim(), "disabled", "{}", case.name);
    }
    Ok(())
}

#[test]
fn worker_releases_post_body_stream_before_parking_idle() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("general_tests/post-stream-teardown-worker.php"),
    )
    .spawn();

    let mut post = req("/");
    *post.method_mut() = http::Method::POST;
    post.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    *post.body_mut() = b"hello=world".to_vec();
    let StatusBody { status, body } = drain(submit(srv.addr, post)?);
    assert_eq!((status, body.trim()), (200, "len=11"));

    let StatusBody { status, body } = drain(submit(srv.addr, req("/?probe=1"))?);
    assert_eq!(
        (status, body.trim()),
        (200, "leaked=0"),
        "temporary POST body stream must be freed during teardown before idle park"
    );
    Ok(())
}
