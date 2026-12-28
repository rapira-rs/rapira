use std::time::{Duration, Instant};

use http::Method;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use rapira_config::Mode;
use serde_json::Value;
use tests::wire::submit;
use tests::{StatusBody, drain, drain_resp, drain_resp_deadline, fixture, poll, req, server_log};

use crate::harness::{Spawn, fixture_path, http_get, pool_line, slot_line};

/// Superglobals are rebuilt for each unit in the resident loop. Query state must not leak.
#[test]
fn worker_serves_with_per_unit_superglobals() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/hello-worker.php")).spawn();

    let resp = drain_resp(submit(srv.addr, req("/?q=zap"))?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.body_string(), "hello:GET:zap");
    assert_eq!(
        resp.header("content-type").as_deref(),
        Some("text/plain;charset=UTF-8"),
        "header() must reach the head"
    );

    let resp = drain_resp(submit(srv.addr, req("/"))?);
    assert_eq!(
        resp.body_string(),
        "hello:GET:-",
        "query state must not leak"
    );
    Ok(())
}

/// A child process inherits the signal mask of the PHP thread that starts it. The default signal of proc_terminate() must end a sleep child, so proc_close() returns the signal number, as it does in the PHP CLI.
#[test]
fn proc_terminate_ends_a_child_of_a_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/terminate-child-worker.php")).spawn();

    let ended_by_sigterm = StatusBody {
        status: 200,
        body: libc::SIGTERM.to_string(),
    };
    assert_eq!(drain(submit(srv.addr, req("/"))?), ended_by_sigterm);
    Ok(())
}

/// Closing the intake makes handle_request() return false, and the post-loop code runs exactly once.
#[test]
fn drain_returns_false_and_the_script_completes() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture("worker/drain-worker.php"))
        .json_log()
        .spawn();
    for want in ["n=1", "n=2"] {
        let resp = drain_resp(submit(srv.addr, req("/"))?);
        assert_eq!(resp.body_string(), want, "resident state must accumulate");
    }
    srv.stop();

    let exited = server_log::app_contexts(&srv.log_file(), "loop-exited served=2").len();
    assert_eq!(exited, 1, "the post-loop code must run exactly once");
    Ok(())
}

/// In classic mode the gate throws `NotInWorkerModeError`, and ZPP rejects a non-callable before it.
#[test]
fn handle_request_outside_worker_mode_throws() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("worker/gate-classic.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);

    assert_eq!(status, 200, "every throw must be caught (body: {body:?})");
    for line in [
        "class: Rapira\\Exception\\NotInWorkerModeError",
        "rapira: yes",
        "message: Requests are only handed out in Mode::Worker\n",
        "type-error",
        "done",
    ] {
        assert!(body.contains(line), "missing {line:?} in {body:?}");
    }
    Ok(())
}

/// In dispatcher mode the gate refuses before it touches the shared intake, so no unit is taken.
#[test]
fn handle_request_in_dispatcher_mode_throws() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Dispatcher,
        fixture("worker/gate-dispatcher-worker.php"),
    )
    .json_log()
    .spawn();
    let resp = drain_resp(submit(srv.addr, req("/"))?);
    assert_eq!(
        resp.body_string(),
        "ok",
        "the unit must survive the refusal"
    );
    srv.stop();

    let log = srv.log_file();
    let gated =
        server_log::app_contexts(&log, "gate Rapira\\Exception\\NotInWorkerModeError").len();
    assert_eq!(gated, 1);
    let finish_gated = server_log::app_contexts(&log, "finish-gate").len();
    assert_eq!(
        finish_gated, 1,
        "rapira_finish_request() must refuse dispatcher mode"
    );
    Ok(())
}

/// exit() inside a handler sends that response and leaves the resident loop and its state alive.
#[test]
fn exit_in_a_handler_survives_the_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/exit-worker.php")).spawn();

    let resp = drain_resp(submit(srv.addr, req("/?die=1"))?);
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.body_string(), "n=1", "exit must still ship the body");
    let resp = drain_resp(submit(srv.addr, req("/"))?);
    assert_eq!(resp.body_string(), "n=2", "the loop and its state survive");
    Ok(())
}

/// A loop that stops itself is classified as Recycle. The app boots again for the next unit, and that unit is still served.
#[test]
fn self_stopping_loop_recycles_and_serves_again() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture("worker/one-turn-worker.php"))
        .json_log()
        .spawn();
    for _ in 0..2 {
        let resp = drain_resp(submit(srv.addr, req("/"))?);
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.body_string(), "once");
    }
    slot_line(&srv, "state=idle handled=2 errors=0 recycles=2 ");
    srv.stop();

    let turns = server_log::app_contexts(&srv.log_file(), "one-turn-done").len();
    assert_eq!(turns, 3, "each bootstrap must run the script to completion");
    let pulls = server_log::app_results(&srv.log_file(), "shutdown-pull");
    assert_eq!(
        pulls, ["false"; 3],
        "shutdown must leave work for the next app"
    );
    Ok(())
}

/// When the entrypoint never calls handle_request(), the host sheds the request with 503. The request does not hang or get 200.
#[test]
fn never_looping_script_sheds_503() -> anyhow::Result<()> {
    // No failure limit: with the default limit, the server stops 7.5 s after the first failed boot.
    let srv = Spawn::http(
        Mode::Worker,
        fixture_path("lifecycle/never-loop-worker.php"),
    )
    .http_pool("max_boot_failures = 0")
    .spawn();
    let mut rx = submit(srv.addr, req("/"))?;
    let resp = drain_resp_deadline(&mut rx, Instant::now() + Duration::from_secs(10))
        .expect("the shed 503 never arrived");
    assert_eq!(resp.status(), 503, "a never-serving bootstrap must shed");
    Ok(())
}

/// The $_ENV of the boot survives late compilation. php_auto_globals_create_env destroys the array before it checks variables_order.
#[test]
fn bootstrap_env_survives_late_compilation() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/env-worker.php")).spawn();
    for unit in 0..2 {
        let resp = drain_resp(submit(srv.addr, req("/"))?);
        assert_eq!(resp.body_string(), "set-at-boot", "unit {unit}");
    }
    Ok(())
}

/// A `Location:` header in the reply to a POST gives 303. sapi_activate resets proto_num, so a missing re-apply changes the status to 302.
#[test]
fn post_location_redirects_303_in_worker_mode() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/location-worker.php")).spawn();
    let mut rq = req("/");
    *rq.method_mut() = Method::POST;
    let resp = drain_resp(submit(srv.addr, rq)?);
    assert_eq!(resp.status(), 303);
    assert_eq!(resp.header("location").as_deref(), Some("/elsewhere"));

    let resp = drain_resp(submit(srv.addr, req("/"))?);
    assert_eq!(resp.status(), 302);
    Ok(())
}

/// Classic mode hits the same populate-before-activate defect and must also answer 303.
#[test]
fn post_location_redirects_303_in_classic_mode() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("worker/location-classic.php")).spawn();
    let mut rq = req("/");
    *rq.method_mut() = Method::POST;
    let resp = drain_resp(submit(srv.addr, rq)?);
    assert_eq!(resp.status(), 303);
    Ok(())
}

/// The unit of a client that leaves while queued is discarded before handout. The handler must not run and recycle the worker.
#[test]
fn queued_client_gone_is_discarded_before_handout() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/held-worker.php"))
        .json_log()
        .spawn();
    let release = srv.log_file().with_file_name("release");
    let path = format!("/?release={}", release.display());

    let rx_a = submit(srv.addr, req(&path))?;
    server_log::wait_app_record(&srv.log_file(), "held");
    let rx_b = submit(srv.addr, req(&path))?;
    pool_line(&srv, "http", "pending=1 ");
    drop(rx_b);
    std::thread::sleep(Duration::from_secs(1));
    std::fs::write(&release, "")?;
    let resp_a = drain_resp(rx_a);
    assert_eq!(resp_a.body_string(), "done");

    let resp = drain_resp(submit(srv.addr, req("/?probe=count"))?);
    assert_eq!(resp.body_string(), "runs=1");
    // A unit discarded at handout counts as handled with an error, so this line shows that B reached the intake.
    slot_line(&srv, "handled=3 errors=1 ");
    Ok(())
}

/// Classic mode also discards a queued unit whose client left. The entrypoint runs for A only, and B counts like a shed unit.
#[test]
fn classic_queued_client_gone_is_discarded_before_the_script_runs() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("worker/held-classic.php"))
        .json_log()
        .spawn();
    let release = srv.log_file().with_file_name("release");
    let path = format!("/?release={}", release.display());

    let rx_a = submit(srv.addr, req(&path))?;
    server_log::wait_app_record(&srv.log_file(), "held");
    let rx_b = submit(srv.addr, req(&path))?;
    pool_line(&srv, "http", "pending=1 ");
    drop(rx_b);
    std::thread::sleep(Duration::from_secs(1));
    std::fs::write(&release, "")?;
    assert_eq!(drain_resp(rx_a).body_string(), "done");

    // A unit discarded at handout counts as handled with an error.
    slot_line(&srv, "handled=2 errors=1 ");
    let runs = server_log::app_contexts(&srv.log_file(), "held").len();
    assert_eq!(runs, 1, "the script ran for B");
    Ok(())
}

/// The bodies that wait for PHP share a 64 MiB budget per pool. A body that does not fit gets 503 at once.
#[test]
fn waiting_bodies_share_a_byte_budget() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/held-worker.php"))
        .json_log()
        .http_extra("max_body_size_mb = 40")
        .observability("[observability.metrics]")
        .spawn();
    let observability = srv.observability_addr();
    let release = srv.log_file().with_file_name("release");
    let path = format!("/?release={}", release.display());
    let post = |size: usize| {
        let mut rq = req(&path);
        *rq.method_mut() = Method::POST;
        *rq.body_mut() = vec![b'x'; size];
        rq
    };

    let rx_a = submit(srv.addr, req(&path))?;
    server_log::wait_app_record(&srv.log_file(), "held");
    let rx_b = submit(srv.addr, post(40 << 20))?;
    // B holds its bytes in the budget before it counts as queued. A holds the worker until the release file exists.
    poll(Duration::from_secs(10), || {
        let body = http_get(observability, "/metrics", Duration::from_secs(10))
            .ok()?
            .body;
        let samples = tests::metrics::samples(&String::from_utf8_lossy(&body));
        (samples.get(r#"rapira_requests_queued{pool="http"}"#) == Some(&1)).then_some(())
    })
    .expect("B never waited in the queue");
    let mut rx_c = submit(srv.addr, post(30 << 20))?;
    let resp_c = drain_resp_deadline(&mut rx_c, Instant::now() + Duration::from_secs(10))
        .expect("a body over the budget must be refused before the intake wait ends");
    assert_eq!(resp_c.status(), 503);
    pool_line(&srv, "http", "failed_on_full_queue=0 refused=1");

    std::fs::write(&release, "")?;
    assert_eq!(drain_resp(rx_a).body_string(), "done");
    assert_eq!(drain_resp(rx_b).body_string(), "done");
    // PHP took B, so its bytes are back in the budget.
    let resp = drain_resp(submit(srv.addr, post(30 << 20))?);
    assert_eq!(resp.body_string(), "done");
    Ok(())
}

/// A handle_request() call from inside its own handler is refused. There is no deadlock, and the outer unit completes.
#[test]
fn nested_handle_request_is_refused() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("worker/nested-worker.php")).spawn();
    let mut rx = submit(srv.addr, req("/"))?;
    let resp = drain_resp_deadline(&mut rx, Instant::now() + Duration::from_secs(10))
        .expect("the outer response never arrived");
    assert_eq!(resp.status(), 200);
    assert!(
        resp.body_string()
            .contains("nested: handle_request() may not be called from inside its handler"),
        "got {:?}",
        resp.body_string()
    );
    Ok(())
}

/// $_SERVER keys in registration order: the CGI names of register_server_variables, then HTTP_*, then the keys php_register_server_variables adds.
/// The HTTP_* keys follow the field lines on the wire: the client writes Host first, then the case headers, then Content-Type from `content_type`.
#[test]
fn server_keys_keep_order_and_mangling() -> anyhow::Result<()> {
    const CGI: &[&str] = &[
        "PHP_SELF",
        "DOCUMENT_URI",
        "DOCUMENT_ROOT",
        "REQUEST_SCHEME",
        "REMOTE_HOST",
        "REMOTE_PORT",
        "REMOTE_IDENT",
        "REQUEST_METHOD",
        "REQUEST_URI",
        "QUERY_STRING",
        "SCRIPT_FILENAME",
        "SCRIPT_NAME",
        "SERVER_PROTOCOL",
        "SERVER_SOFTWARE",
        "SERVER_NAME",
        "SERVER_PORT",
        "REMOTE_ADDR",
        "GATEWAY_INTERFACE",
        "HTTPS",
        "AUTH_TYPE",
    ];
    const TIME: &[&str] = &["REQUEST_TIME_FLOAT", "REQUEST_TIME"];

    struct Case {
        name: &'static str,
        content_type: Option<&'static str>,
        headers: &'static [(&'static str, &'static str)],
        // The keys between AUTH_TYPE and REQUEST_TIME_FLOAT.
        keys: &'static [&'static str],
        values: &'static [(&'static str, &'static str)],
    }
    let cases = [
        Case {
            name: "the Host line alone gives the CGI keys and HTTP_HOST",
            content_type: None,
            headers: &[],
            keys: &["CONTENT_LENGTH", "HTTP_HOST"],
            values: &[
                ("CONTENT_LENGTH", "0"),
                ("AUTH_TYPE", ""),
                ("DOCUMENT_URI", "/order"),
                ("REQUEST_URI", "/order?one=a%00b?two"),
                ("QUERY_STRING", "one=a%00b?two"),
            ],
        },
        Case {
            name: "repeated field lines join into one value",
            content_type: None,
            headers: &[
                ("cookie", "a=1"),
                ("x-rep", "1"),
                ("cookie", "b=2"),
                ("x-rep", "2"),
            ],
            keys: &["CONTENT_LENGTH", "HTTP_HOST", "HTTP_COOKIE", "HTTP_X_REP"],
            values: &[("HTTP_COOKIE", "a=1; b=2"), ("HTTP_X_REP", "1, 2")],
        },
        Case {
            name: "filtered fields keep the other fields in wire order",
            content_type: None,
            headers: &[
                ("x_1", "skip"),
                ("x_2", "skip"),
                ("x-a", "one"),
                ("x-b", "two"),
                ("x_3", "skip"),
            ],
            keys: &["CONTENT_LENGTH", "HTTP_HOST", "HTTP_X_A", "HTTP_X_B"],
            values: &[("HTTP_X_A", "one"), ("HTTP_X_B", "two")],
        },
        Case {
            name: "every optional key in its place",
            content_type: Some("text/plain"),
            headers: &[
                ("authorization", "Basic dmFsZXJ5OnBhc3N3b3Jk"),
                ("x-a", "1"),
            ],
            keys: &[
                "REMOTE_USER",
                "CONTENT_TYPE",
                "CONTENT_LENGTH",
                "HTTP_HOST",
                "HTTP_AUTHORIZATION",
                "HTTP_X_A",
                "HTTP_CONTENT_TYPE",
                "PHP_AUTH_USER",
                "PHP_AUTH_PW",
            ],
            values: &[
                ("AUTH_TYPE", "Basic"),
                ("REMOTE_USER", "valery"),
                ("CONTENT_TYPE", "text/plain"),
                ("PHP_AUTH_USER", "valery"),
                ("PHP_AUTH_PW", "password"),
            ],
        },
    ];

    let srv = Spawn::http(Mode::Worker, fixture("worker/server-pairs-worker.php")).spawn();
    for case in &cases {
        let mut rq = req("/order?one=a%00b?two");
        for &(field, value) in case.headers {
            rq.headers_mut().append(
                HeaderName::from_static(field),
                HeaderValue::from_static(value),
            );
        }
        if let Some(ct) = case.content_type {
            rq.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_str(ct).unwrap());
        }
        let resp = drain_resp(submit(srv.addr, rq)?);
        let pairs: Vec<(String, Value)> = serde_json::from_str(&resp.body_string())?;
        // With register_argc_argv = 1 (the PHP 8.4 default; 8.5 defaults to 0) the engine appends argv and argc after REQUEST_TIME.
        // https://www.php.net/manual/en/ini.core.php#ini.register-argc-argv
        let pairs: Vec<(String, Value)> = pairs
            .into_iter()
            .filter(|(k, _)| k != "argv" && k != "argc")
            .collect();

        let got: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        let want: Vec<&str> = [CGI, case.keys, TIME].concat();
        assert_eq!(got, want, "{}", case.name);

        for (key, value) in &pairs {
            match key.as_str() {
                "REQUEST_TIME_FLOAT" => assert!(value.is_f64(), "{}: {key}", case.name),
                "REQUEST_TIME" => assert!(value.is_i64(), "{}: {key}", case.name),
                _ => assert!(value.is_string(), "{}: {key}", case.name),
            }
        }
        for &(key, want) in case.values {
            let got = pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v);
            assert_eq!(got, Some(&Value::from(want)), "{}: {key}", case.name);
        }
    }
    Ok(())
}

/// A re-entrant `rapira_finish_request()` inside an output handler must return `false` and preserve the outer flush failure.
#[test]
fn reentrant_finish_request_returns_false_and_preserves_outer_flush_failure() -> anyhow::Result<()>
{
    let mut srv = Spawn::http(Mode::Worker, fixture("worker/reentrant-finish-worker.php"))
        .json_log()
        .spawn();
    let resp = drain_resp(submit(srv.addr, req("/"))?);
    assert_eq!(
        resp.status(),
        500,
        "outer output handler throw must produce 500, got body={:?}",
        resp.body_string()
    );
    srv.stop();

    let log = srv.log_file();
    let inner = server_log::app_contexts(&log, "inner-finish");
    assert_eq!(
        inner.len(),
        1,
        "expected one inner-finish record: {inner:?}"
    );
    assert!(
        inner[0].contains(r#""returned":false"#),
        "re-entrant rapira_finish_request() must return false, got {:?}",
        inner[0]
    );
    assert!(
        server_log::records(&log)
            .iter()
            .any(|e| e.message.contains("outer-flush-fail")),
        "outer output handler exception must be logged"
    );
    Ok(())
}

/// A teardown exception after a POST with `Content-Type` must not double-free `content_type_dup` or kill the worker.
#[test]
fn teardown_exception_after_post_content_type_does_not_crash() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("worker/teardown-throw-post-worker.php"),
    )
    .spawn();

    for i in 1..=3 {
        let mut rq = req("/");
        *rq.method_mut() = Method::POST;
        rq.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        *rq.body_mut() = format!("k=v{i}").into_bytes();
        let resp = drain_resp(submit(srv.addr, rq)?);
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.body_string(), format!("ok:{i}:v{i}"));
    }

    let follow_up = drain_resp(submit(srv.addr, req("/"))?);
    assert_eq!(follow_up.status(), 200);
    assert_eq!(follow_up.body_string(), "ok:4:none:drops=3");
    Ok(())
}
