#[cfg(not(target_os = "macos"))]
use crate::harness::slot_line;
use crate::harness::{self, Spawn, fixture_path, http_get};
use rapira_config::Mode;
use std::time::Duration;
#[cfg(not(target_os = "macos"))]
use std::time::Instant;
use tests::wire::submit;
use tests::{StatusBody, drain_resp, req, server_log};
#[cfg(not(target_os = "macos"))]
use tests::{drain, drain_resp_deadline};

const REQ: Duration = Duration::from_secs(10);

#[test]
fn php_ini_in_the_working_directory_is_ignored() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("ini/precision.php"))
        .php_ini("precision = 5\n")
        .no_phprc()
        .spawn();
    let StatusBody { status: code, body } = http_get(srv.addr, "/", REQ).expect("request");
    assert_eq!(code, 200, "{}", harness::diagnostics(&srv));
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("precision=14"),
        "a php.ini in the cwd must not apply (got {body:?})\n{}",
        harness::diagnostics(&srv)
    );
}

/// Control for the test above. It proves that the fixture reads the ini, so a passing cwd test is not vacuous.
#[test]
fn the_same_file_applies_through_phprc() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("ini/precision.php"))
        .php_ini("precision = 5\n")
        .spawn();
    let StatusBody { status: code, body } = http_get(srv.addr, "/", REQ).expect("request");
    assert_eq!(code, 200, "{}", harness::diagnostics(&srv));
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("precision=5"),
        "PHPRC must apply (got {body:?})\n{}",
        harness::diagnostics(&srv)
    );
}

#[test]
fn a_process_timer_can_only_run_with_one_worker() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        workers: usize,
        run: bool,
        disabled: bool,
    }
    let cases = [
        Case {
            name: "one worker uses the configured limits",
            workers: 1,
            run: true,
            disabled: false,
        },
        Case {
            name: "two workers use separate timers",
            workers: 2,
            run: cfg!(php_execution_timers),
            disabled: false,
        },
        Case {
            name: "two workers cannot enable the process timer",
            workers: 2,
            run: cfg!(not(php_execution_timers)),
            disabled: true,
        },
    ];
    for case in cases.into_iter().filter(|case| case.run) {
        let srv = Spawn::http(Mode::Worker, fixture_path("ini/timeouts.php"))
            .workers(case.workers)
            .php_ini("max_execution_time=9\nmax_input_time=8\nopcache.enable=0\n")
            .spawn();
        let response = http_get(srv.addr, "/", REQ)?;
        assert_eq!(response.status, 200, "{}", case.name);
        let expected = if case.disabled {
            serde_json::json!(["0", "-1", false, false, "0"])
        } else {
            serde_json::json!(["9", "8", "9", true, "6"])
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response.body)?,
            expected,
            "{}",
            case.name
        );
        assert_eq!(
            std::fs::read_to_string(srv.log_file())?.contains("no per-thread execution timers"),
            case.disabled,
            "{}: startup warning",
            case.name
        );
    }
    Ok(())
}

#[test]
fn worker_restores_per_request_ini_and_default_mimetype() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture_path("ini/worker-restore.php")).spawn();

    let first = drain_resp(submit(srv.addr, req("/"))?);
    let second = drain_resp(submit(srv.addr, req("/?drop=1"))?);
    let third = drain_resp(submit(srv.addr, req("/"))?);

    assert_eq!(first.status(), 200, "{}", harness::diagnostics(&srv));
    assert_eq!(
        first.header("content-type").as_deref(),
        Some("text/html; charset=UTF-8")
    );
    assert_eq!(
        first.body_string(),
        "default_mimetype='text/html' precision=14"
    );

    assert_eq!(second.status(), 200, "{}", harness::diagnostics(&srv));
    assert!(
        second.header("content-type").is_none(),
        "second request must omit content-type (got {:?})",
        second.header("content-type")
    );
    assert_eq!(second.body_string(), "default_mimetype='' precision=5");

    assert_eq!(third.status(), 200, "{}", harness::diagnostics(&srv));
    assert_eq!(
        third.header("content-type").as_deref(),
        Some("text/html; charset=UTF-8")
    );
    assert_eq!(
        third.body_string(),
        "default_mimetype='text/html' precision=14"
    );
    Ok(())
}

#[test]
fn worker_keeps_boot_ini_baseline_and_restores_on_recycle() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture_path("ini/worker-boot-baseline.php"))
        .php_ini(
            "display_errors = On\nerror_reporting = E_ALL\nprecision = 12\ndefault_mimetype = \"text/plain\"\nmax_execution_time = 0\nmax_input_time = -1\nsession.gc_probability = 0\n",
        )
        // max_requests = 2 is a quota of 3, so request 4 starts cycle 2.
        .http_pool("max_requests = 2")
        .spawn();

    let first = drain_resp(submit(srv.addr, req("/"))?);
    let second = drain_resp(submit(srv.addr, req("/?override=1"))?);
    let third = drain_resp(submit(srv.addr, req("/?restore=1"))?);
    let fourth = drain_resp(submit(srv.addr, req("/"))?);

    assert_eq!(first.status(), 200, "{}", harness::diagnostics(&srv));
    assert_eq!(
        first.header("content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        first.body_string(),
        "default_mimetype='application/json' precision=10 mask=boot"
    );

    assert_eq!(second.status(), 200, "{}", harness::diagnostics(&srv));
    assert!(second.header("content-type").is_none());
    assert_eq!(
        second.body_string(),
        "default_mimetype='' precision=5 mask=zero"
    );

    assert_eq!(third.status(), 200, "{}", harness::diagnostics(&srv));
    assert_eq!(
        third.header("content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        third.body_string(),
        "default_mimetype='application/json' precision=10 mask=boot restored=10"
    );

    assert_eq!(fourth.status(), 200, "{}", harness::diagnostics(&srv));
    assert_eq!(
        fourth.header("content-type").as_deref(),
        Some("text/plain; charset=UTF-8")
    );
    assert_eq!(
        fourth.body_string(),
        "default_mimetype='text/plain' precision=12 mask=all"
    );
    Ok(())
}

#[test]
fn worker_error_reporting_and_log_errors_do_not_leak_or_double_log() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture_path("ini/worker-error-log.php"))
        .json_log()
        .rust_log("info,php=trace")
        .spawn();

    let first = drain_resp(submit(srv.addr, req("/?step=logged"))?);
    let second = drain_resp(submit(srv.addr, req("/?step=after"))?);
    srv.stop();

    assert_eq!(first.status(), 200);
    assert_eq!(first.body_string(), "log_errors=1 mask=all");
    assert_eq!(second.status(), 200);
    assert_eq!(second.body_string(), "log_errors=0 mask=boot");

    let logged = server_log::records(&srv.log_file());
    let logged_dep: Vec<_> = logged
        .iter()
        .filter(|r| r.target == "php" && r.message.contains("LOGGED-DEPRECATION"))
        .collect();
    let after_dep: Vec<_> = logged
        .iter()
        .filter(|r| r.target == "php" && r.message.contains("AFTER-DEPRECATION"))
        .map(|r| r.level)
        .collect();
    assert_eq!(
        logged_dep.len(),
        1,
        "LOGGED-DEPRECATION must log once (captured: {logged:?})"
    );
    assert_eq!(
        after_dep,
        vec![tracing::Level::TRACE],
        "AFTER-DEPRECATION must use boot mask (captured: {logged:?})"
    );
    Ok(())
}

#[test]
fn worker_restores_boot_session_handler_after_ini_override() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture_path("ini/worker-session-boot.php")).spawn();

    let first = drain_resp(submit(srv.addr, req("/?override=1"))?);
    let second = drain_resp(submit(srv.addr, req("/?check=1"))?);

    assert_eq!(first.status(), 200, "{}", harness::diagnostics(&srv));
    assert_eq!(first.body_string(), "save_handler=files");

    assert_eq!(second.status(), 200, "{}", harness::diagnostics(&srv));
    let body = second.body_string();
    let calls: usize = body
        .strip_prefix("save_handler=user calls=")
        .and_then(|s| s.strip_suffix(" SESSION_OK"))
        .unwrap_or_else(|| panic!("unexpected second response: {body:?}"))
        .parse()?;
    assert!(calls > 0, "boot session handler must run (got {body:?})");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn worker_queued_request_keeps_execution_timeout_after_set_time_limit() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture_path("ini/worker-queued-timeout.php"))
        .php_ini(
            "display_errors = On\nerror_reporting = E_ALL\nmax_execution_time = 1\nmax_input_time = -1\nopcache.enable = 0\n",
        )
        .json_log()
        .spawn();

    let first = submit(srv.addr, req("/?hold=1"))?;
    slot_line(&srv, "state=active ");
    let mut queued = submit(srv.addr, req("/?burn=1"))?;
    assert_eq!(
        drain(first),
        StatusBody {
            status: 200,
            body: "limit=5".to_owned(),
        }
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let resp = drain_resp_deadline(&mut queued, deadline)
        .expect("queued request was never stopped by max_execution_time=1");
    let body = resp.body_string();
    assert!(
        body.starts_with("limit=1\n") && !body.contains("finished="),
        "queued request must restore and enforce 1 s timer (got: {body:?})"
    );
    let fatal = server_log::records(&srv.log_file())
        .iter()
        .any(|e| e.target == "php" && e.message.contains("Maximum execution time"));
    assert!(fatal, "expected timeout fatal log");
    Ok(())
}

#[test]
fn worker_restores_memory_limit_and_recycles_when_usage_exceeds_baseline() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture_path("ini/worker-memory-limit.php"))
        .json_log()
        .spawn();

    let r1 = drain_resp(submit(srv.addr, req("/?spike=local"))?);
    let r2 = drain_resp(submit(srv.addr, req("/?check=1"))?);
    let r3 = drain_resp(submit(srv.addr, req("/?spike=retain"))?);
    let r4 = drain_resp(submit(srv.addr, req("/?check=1"))?);
    let r5 = drain_resp(submit(srv.addr, req("/?oom=1"))?);
    srv.stop();

    assert_eq!(
        (r1.status(), r1.body_string().as_str()),
        (200, "cycle=1 limit=64M")
    );
    assert_eq!(
        (r2.status(), r2.body_string().as_str()),
        (200, "cycle=1 limit=16M")
    );
    assert_eq!(
        (r3.status(), r3.body_string().as_str()),
        (200, "cycle=1 limit=64M")
    );
    assert_eq!(
        (r4.status(), r4.body_string().as_str()),
        (200, "cycle=2 limit=16M")
    );
    let oom_logged = server_log::records(&srv.log_file())
        .iter()
        .any(|e| e.target == "php" && e.message.contains("Allowed memory size"));
    assert!(
        oom_logged && !r5.body_string().contains("unexpected="),
        "16M baseline must be enforced after recycle (body: {:?})",
        r5.body_string()
    );
    Ok(())
}
