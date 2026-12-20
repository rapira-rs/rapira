use std::{ops::Deref, path::Path, time::Duration};

use http::Method;
use http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderValue, SET_COOKIE};
use rapira_config::Mode;
use tests::wire::submit;
use tests::{Resp, StatusBody, drain, drain_resp, fixture, poll, req, server_log};

use crate::harness::{Spawn, patterned};

fn post(
    fixture_name: &str,
    query: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> http::Request<Vec<u8>> {
    let mut r = req(&format!("/{fixture_name}?{query}"));
    *r.method_mut() = Method::POST;
    if let Some(ct) = content_type {
        r.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_str(ct).unwrap());
    }
    *r.body_mut() = body;
    r
}

/// The `app`-target messages of `log` that start with `prefix`, in order.
fn app_messages(log: &Path, prefix: &str) -> Vec<String> {
    server_log::records(log)
        .into_iter()
        .filter(|c| c.target == "app" && c.message.starts_with(prefix))
        .map(|c| c.message)
        .collect()
}

/// A POST form body parses into $_POST, and the query string populates $_GET.
#[test]
fn post_superglobals_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/post-superglobals.php")).spawn();
    let request = post(
        "ported_tests/post-superglobals.php",
        "foo=bar&baz=buz",
        Some("application/x-www-form-urlencoded"),
        b"bam=bam&some=10".to_vec(),
    );
    let StatusBody { status, body } = drain(submit(srv.addr, request)?);

    assert_eq!(status, 200);
    for expected in [
        "'foo' => 'bar'",
        "'baz' => 'buz'",
        "'bam' => 'bam'",
        "'some' => '10'",
    ] {
        assert!(
            body.contains(expected),
            "missing {expected:?} (got: {body:?})"
        );
    }
    Ok(())
}

/// $_GET and $_POST must be rebuilt for each worker request, with no stale values.
#[test]
fn post_superglobals_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/post-superglobals-worker.php"),
    )
    .spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(
        srv.addr,
        post(
            "ported_tests/post-superglobals-worker.php",
            "foo=bar&iG=42",
            Some("application/x-www-form-urlencoded"),
            b"baz=bat&i=7".to_vec(),
        ),
    )?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(
        srv.addr,
        post(
            "ported_tests/post-superglobals-worker.php",
            "foo=bar&iG=43",
            Some("application/x-www-form-urlencoded"),
            b"baz=bat&i=8".to_vec(),
        ),
    )?);

    assert_eq!(s1, 200);
    assert!(
        b1.contains("'iG' => '42'") && b1.contains("'i' => '7'"),
        "req1 (got: {b1:?})"
    );
    assert_eq!(s2, 200);
    assert!(
        b2.contains("'iG' => '43'") && b2.contains("'i' => '8'"),
        "req2 (got: {b2:?})"
    );
    assert!(
        !b2.contains("'42'") && !b2.contains("'7'"),
        "previous request's GET/POST must not leak (got: {b2:?})"
    );
    Ok(())
}

/// $_REQUEST merges GET and POST under the default variables_order and request_order.
#[test]
fn request_merge_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/request-merge.php")).spawn();
    let StatusBody { status, body } = drain(submit(
        srv.addr,
        post(
            "ported_tests/request-merge.php",
            "get_key=get_value_1",
            Some("application/x-www-form-urlencoded"),
            b"post_key=post_value_1".to_vec(),
        ),
    )?);

    assert_eq!(status, 200);
    assert!(
        body.contains("'get_key' => 'get_value_1'")
            && body.contains("'post_key' => 'post_value_1'"),
        "$_REQUEST must merge GET and POST (got: {body:?})"
    );
    Ok(())
}

#[test]
fn request_merge_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/request-merge-worker.php"),
    )
    .spawn();
    for i in 1..=3 {
        let body_bytes = format!("post_key=post_value_{i}").into_bytes();
        let StatusBody { status, body } = drain(submit(
            srv.addr,
            post(
                "ported_tests/request-merge-worker.php",
                &format!("get_key=get_value_{i}"),
                Some("application/x-www-form-urlencoded"),
                body_bytes,
            ),
        )?);
        assert_eq!(status, 200);
        assert!(
            body.contains(&format!("'get_key' => 'get_value_{i}'"))
                && body.contains(&format!("'post_key' => 'post_value_{i}'")),
            "req{i}: $_REQUEST must carry only this request's data (got: {body:?})"
        );
    }
    Ok(())
}

/// A jit autoglobal that is first used in a later request must still be built fresh, not stale.
#[test]
fn jit_request_superglobal_rearm_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/jit-request-worker.php")).spawn();
    for i in 1..=4 {
        let query = if i % 2 == 1 {
            format!("use_request=1&val={i}")
        } else {
            format!("val={i}")
        };
        let StatusBody { status, body } = drain(submit(
            srv.addr,
            req(&format!("/jit-request-worker.php?{query}")),
        )?);
        assert_eq!(status, 200);
        assert!(
            body.contains(&format!("'val' => '{i}'")),
            "req{i}: $_GET must be fresh (got: {body:?})"
        );
        if i % 2 == 1 {
            assert!(
                body.contains("REQUEST_COUNT:2") && body.contains("VAL_CHECK:MATCH"),
                "req{i}: $_REQUEST must rebuild from this request's data (got: {body:?})"
            );
            assert!(
                !body.contains("MISMATCH"),
                "req{i}: stale $_REQUEST (got: {body:?})"
            );
        } else {
            assert!(body.contains("SKIPPED"), "req{i} (got: {body:?})");
        }
    }
    Ok(())
}

/// The Cookie header fills a fresh $_COOKIE on every worker request.
#[test]
fn cookies_refresh_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/cookies-worker.php")).spawn();
    for i in 0..3 {
        let mut request = req("/cookies-worker.php");
        request.headers_mut().append(
            COOKIE,
            HeaderValue::try_from(format!("foo=bar; i={i}")).unwrap(),
        );
        let StatusBody { status, body } = drain(submit(srv.addr, request)?);
        assert_eq!(status, 200);
        assert!(
            body.contains("'foo' => 'bar'") && body.contains(&format!("'i' => '{i}'")),
            "req{i}: $_COOKIE must reflect this request's header (got: {body:?})"
        );
    }
    Ok(())
}

/// PHP's cookie parser rewrites bad name chars to underscores, drops separator-only segments, keeps trailing value spaces, and keeps the first duplicate.
#[test]
fn malformed_cookies_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/cookies.php")).spawn();
    let mut request = req("/cookies.php");
    request.headers_mut().append(
        COOKIE,
        HeaderValue::from_static(
            "foo =bar; ===;;==;  .dot.=val  ; PHPSESSID=1234; dup=first; dup=second",
        ),
    );
    let StatusBody { status, body } = drain(submit(srv.addr, request)?);

    assert_eq!(status, 200);
    for expected in [
        "'foo_' => 'bar'",
        "'_dot_' => 'val  '",
        "'PHPSESSID' => '1234'",
        "'dup' => 'first'",
        "count=4",
    ] {
        assert!(
            body.contains(expected),
            "missing {expected:?} (got: {body:?})"
        );
    }
    assert!(
        !body.contains("second"),
        "first duplicate must win (got: {body:?})"
    );
    Ok(())
}

fn session_roundtrip(mode: Mode, fixture_name: &str) -> anyhow::Result<()> {
    let srv = Spawn::http(mode, fixture(fixture_name)).spawn();

    let r1 = drain_resp(submit(srv.addr, req(&format!("/{fixture_name}")))?);
    assert_eq!(r1.status(), 200);
    assert_eq!(
        r1.body_string(),
        "Count: 0\n",
        "fresh session starts at zero"
    );
    let sid = r1
        .head
        .as_ref()
        .expect("head")
        .headers
        .get_all(SET_COOKIE)
        .iter()
        .find_map(|v| {
            let s = String::from_utf8_lossy(v.as_bytes());
            s.strip_prefix("PHPSESSID=")
                .map(|rest| rest.split(';').next().unwrap_or(rest).trim().to_string())
        })
        .expect("session cookie must be issued");

    let mut request = req(&format!("/{fixture_name}"));
    request.headers_mut().append(
        COOKIE,
        HeaderValue::try_from(format!("PHPSESSID={sid}")).unwrap(),
    );
    let r2 = drain_resp(submit(srv.addr, request)?);

    assert_eq!(r2.status(), 200);
    assert_eq!(
        r2.body_string(),
        "Count: 1\n",
        "returned cookie must resume the same session"
    );
    Ok(())
}

#[test]
fn session_cookie_roundtrip_classic() -> anyhow::Result<()> {
    session_roundtrip(Mode::Classic, "ported_tests/session-count.php")
}

#[test]
fn session_cookie_roundtrip_worker() -> anyhow::Result<()> {
    session_roundtrip(Mode::Worker, "ported_tests/session-count-worker.php")
}

/// A save handler that the app registers during request 1 resets before request 2.
#[test]
fn session_handler_registered_midstream_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/session-handler-worker.php"),
    )
    .spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(
        srv.addr,
        req("/session-handler-worker.php?action=register"),
    )?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/session-handler-worker.php"))?);

    assert_eq!(s1, 200);
    let c1: usize = b1
        .strip_prefix("REGISTERED save_handler=user calls=")
        .unwrap_or_else(|| panic!("unexpected first response: {b1:?}"))
        .parse()?;
    assert!(
        c1 > 0,
        "request 1 must call the custom handler (got: {b1:?})"
    );
    assert_eq!(s2, 200);
    let expected_prefix = format!("SAVE_HANDLER=files CALLS={c1} START=true");
    assert_eq!(
        b2, expected_prefix,
        "second request must revert to files without calling the midstream handler (got: {b2:?})"
    );
    Ok(())
}

/// A save handler registered before the worker loop stays installed for all requests.
#[test]
fn session_preloop_handler_preserved_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/preloop-session-handler-worker.php"),
    )
    .spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(
        srv.addr,
        req("/preloop-session-handler-worker.php?action=check"),
    )?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(
        srv.addr,
        req("/preloop-session-handler-worker.php?action=use_session"),
    )?);
    let StatusBody {
        status: s3,
        body: b3,
    } = drain(submit(
        srv.addr,
        req("/preloop-session-handler-worker.php?action=check"),
    )?);

    assert_eq!((s1, s2, s3), (200, 200, 200));
    assert!(
        b1.contains("HANDLER_PRESERVED") && b1.contains("save_handler=user"),
        "req1 (got: {b1:?})"
    );
    assert!(
        b2.contains("SESSION_OK") && !b2.contains("ERROR:") && !b2.contains("EXCEPTION:"),
        "session must work through the pre-loop handler (got: {b2:?})"
    );
    assert!(
        b3.contains("HANDLER_PRESERVED"),
        "handler must survive a request that used the session (got: {b3:?})"
    );
    Ok(())
}

/// header() edge cases: a colon with no space trims, a line without a colon never becomes a header, http_response_code stays, and the set rebuilds for each worker request.
#[test]
fn response_header_edges_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/headers-worker.php")).spawn();
    for i in [42, 43] {
        let resp = drain_resp(submit(
            srv.addr,
            req(&format!("/headers-worker.php?i={i}")),
        )?);
        assert_eq!(
            resp.status(),
            201,
            "http_response_code(201) must reach the head"
        );
        assert_eq!(resp.header("Foo").as_deref(), Some("bar"));
        assert_eq!(resp.header("Foo2").as_deref(), Some("bar2"));
        assert_eq!(
            resp.header("Foo3").as_deref(),
            Some("bar3"),
            "no-space colon must trim"
        );
        assert_eq!(resp.header("I").as_deref(), Some(format!("{i}").deref()));
        assert!(
            resp.header("Invalid").is_none(),
            "colon-less header line must not become a response header"
        );
        assert_eq!(resp.body_string(), "Hello");
    }
    Ok(())
}

fn assert_headers_list_response(resp: &Resp, i: u16) {
    assert_eq!(resp.status(), 200 + i);
    let body = resp.body_string();
    for expected in ["X-Powered-By: PHP/", "Foo: bar", "Foo2: bar2", "Invalid"] {
        assert!(
            body.contains(expected),
            "missing {expected:?} (got: {body:?})"
        );
    }
    assert!(body.contains(&format!("I: {i}")), "got: {body:?}");
    assert_eq!(resp.header("Foo").as_deref(), Some("bar"));
    let php_version = resp.header("Php-Version").expect("Php-Version header");
    assert_eq!(
        resp.header("X-Powered-By"),
        Some(format!("PHP/{php_version}")),
        "X-Powered-By must name the PHP_VERSION that runs the request"
    );
    assert!(resp.header("Invalid").is_none());
}

#[test]
fn headers_list_and_expose_php_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/response-headers.php")).spawn();
    let resp = drain_resp(submit(srv.addr, req("/response-headers.php?i=1"))?);
    assert_headers_list_response(&resp, 1);
    Ok(())
}

/// Worker requests must also carry the expose_php X-Powered-By header that a full per-request startup adds.
#[test]
fn headers_list_and_expose_php_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/response-headers-worker.php"),
    )
    .spawn();
    for i in [1u16, 2] {
        let resp = drain_resp(submit(
            srv.addr,
            req(&format!("/response-headers-worker.php?i={i}")),
        )?);
        assert_headers_list_response(&resp, i);
    }
    Ok(())
}

/// Unbuffered writes split by an explicit flush() arrive whole and in order.
#[test]
fn flush_output_arrives_complete_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/flush-worker.php")).spawn();
    for i in [42, 43] {
        let rx = submit(srv.addr, req(&format!("/flush-worker.php?i={i}")))?;
        let resp = drain_resp(rx);
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.body_string(),
            format!("Hello {i}"),
            "flushed chunks arrive whole and in order"
        );
        assert!(!resp.truncated, "clean completion is not truncated");
    }
    Ok(())
}

/// A raw status line sets the head status.
#[test]
fn raw_status_line_204_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/only-headers.php")).spawn();
    let resp = drain_resp(submit(srv.addr, req("/only-headers.php"))?);

    assert_eq!(resp.status(), 204);
    assert_eq!(
        resp.header("Content-Type").as_deref(),
        Some("application/json")
    );
    Ok(())
}

/// A 6 MB body with no content type goes intact through php://input, and the next request is not affected.
#[test]
fn large_post_body_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/large-request-worker.php"),
    )
    .spawn();
    for _ in 0..2 {
        let StatusBody { status, body } = drain(submit(
            srv.addr,
            post(
                "ported_tests/large-request-worker.php",
                "",
                None,
                vec![b'f'; 6_048_576],
            ),
        )?);
        assert_eq!(status, 200);
        assert_eq!(body, "Request body size: 6048576");
    }
    Ok(())
}

fn multipart_body_with(boundary: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary);
    body.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"foo.txt\"\r\nContent-Type: text/plain\r\n\r\nbar\r\n--");
    body.extend_from_slice(boundary);
    body.extend_from_slice(b"--\r\n");
    body
}

fn multipart_body() -> Vec<u8> {
    multipart_body_with(b"RAPIRA")
}

fn assert_upload_and_cleanup(status: u16, body: &str) {
    assert_eq!(status, 200);
    let mut parts = body.splitn(4, '|');
    let (name, error, content, tmp) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    assert_eq!(name, "foo.txt", "got: {body:?}");
    assert_eq!(error, "0", "UPLOAD_ERR_OK expected (got: {body:?})");
    assert_eq!(
        content, "bar",
        "tmp file must hold the uploaded bytes (got: {body:?})"
    );
    // In worker mode the client can get the response before sapi_deactivate() deletes the tmp file.
    assert!(
        !tmp.is_empty()
            && poll(Duration::from_secs(5), || {
                (!Path::new(tmp).exists()).then_some(())
            })
            .is_some(),
        "upload tmp file must be deleted after the request (path: {tmp:?})"
    );
}

#[test]
fn multipart_upload_classic() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Classic, fixture("ported_tests/upload.php")).spawn();
    let StatusBody { status, body } = drain(submit(
        srv.addr,
        post(
            "ported_tests/upload.php",
            "",
            Some("multipart/form-data; boundary=RAPIRA"),
            multipart_body(),
        ),
    )?);
    // The stop waits for the worker exit, so the request shutdown has deleted the tmp file.
    srv.stop();
    assert_upload_and_cleanup(status, &body);
    Ok(())
}

#[test]
fn multipart_upload_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/upload-worker.php")).spawn();
    for _ in 0..2 {
        let StatusBody { status, body } = drain(submit(
            srv.addr,
            post(
                "ported_tests/upload-worker.php",
                "",
                Some("multipart/form-data; boundary=RAPIRA"),
                multipart_body(),
            ),
        )?);
        assert_upload_and_cleanup(status, &body);
    }
    Ok(())
}

/// $_FILES has no create callback that rebuilds it, so without a per-request destructor of TRACK_VARS_FILES a request with no upload shows the previous upload again.
#[test]
fn files_superglobal_does_not_leak_between_worker_requests() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/upload-worker.php")).spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(
        srv.addr,
        post(
            "ported_tests/upload-worker.php",
            "",
            Some("multipart/form-data; boundary=RAPIRA"),
            multipart_body(),
        ),
    )?);
    assert_eq!(s1, 200);
    assert!(
        b1.starts_with("foo.txt|"),
        "req1 must see the upload (got {b1:?})"
    );

    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/upload-worker.php"))?);
    assert_eq!(s2, 200);
    assert_eq!(
        b2, "NO FILE",
        "TRACK_VARS_FILES must reset; req2 must not see req1's upload (got {b2:?})"
    );
    Ok(())
}

/// An uncaught throw after output keeps the echo-committed 200, appends the fatal text, and the worker survives.
#[test]
fn uncaught_exception_after_output_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("shared/output-then-throw-worker.php")).spawn();
    for i in [1, 2] {
        let resp = drain_resp(submit(
            srv.addr,
            req(&format!("/output-then-throw-worker.php?i={i}")),
        )?);
        assert_eq!(resp.status(), 200, "headers were committed by the echo");
        assert!(resp.truncated, "uncaught throw after output must truncate");
        assert_eq!(
            resp.content_length, None,
            "truncated response must omit synthesized Content-Length (got: {:?})",
            resp.content_length
        );
        let body = resp.body_string();
        let hello = body.find("hello");
        let uncaught = body.find(&format!("Uncaught Exception: request {i}"));
        assert!(
            hello.is_some() && uncaught.is_some() && hello < uncaught,
            "echo output must precede the fatal text (got: {body:?})"
        );
    }
    Ok(())
}

/// Per-unit teardown must not destruct the objects that the boot created, and must keep object-store handles reusable across units.
#[test]
fn no_destructor_sweep_between_units_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/preloop-destruct-worker.php"),
    )
    .spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(srv.addr, req("/preloop-destruct-worker.php"))?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/preloop-destruct-worker.php"))?);

    assert_eq!((s1, s2), (200, 200));
    assert!(b1.contains("write=ok dtors=0"), "req1 (got {b1:?})");
    assert!(
        b2.contains("write=ok dtors=0"),
        "bootstrap object was destructed between units (got {b2:?})"
    );
    let id = |b: &str| b.split("id=").nth(1).map(str::to_owned);
    assert_eq!(
        id(&b1),
        id(&b2),
        "the per-unit object's handle must be reused, not grow monotonically"
    );
    Ok(())
}

/// A destructor that throws while the unit's shutdown-function table is freed must not leak a pending exception into the resident loop.
#[test]
fn throwing_destructor_after_unit_stays_contained_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/dtor-throw-shutdown-worker.php"),
    )
    .spawn();
    let StatusBody {
        status: s1,
        body: b1,
    } = drain(submit(srv.addr, req("/dtor-throw-shutdown-worker.php"))?);
    let StatusBody {
        status: s2,
        body: b2,
    } = drain(submit(srv.addr, req("/dtor-throw-shutdown-worker.php"))?);

    assert_eq!((s1, b1.as_str()), (200, "served=1"));
    assert_eq!(
        (s2, b2.as_str()),
        (200, "served=2"),
        "the cycle must survive a throwing post-unit destructor"
    );
    Ok(())
}

/// A boot-registered shutdown function runs once, at cycle end.
#[test]
fn boot_shutdown_function_fires_once_at_worker_exit() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/boot-shutdown-worker.php"),
    )
    .json_log()
    .spawn();
    for _ in 0..2 {
        let StatusBody { status, body } =
            drain(submit(srv.addr, req("/boot-shutdown-worker.php"))?);
        assert_eq!(status, 200);
        assert_eq!(
            body, "fired=0",
            "a boot-registered shutdown function must not run at a unit's end"
        );
    }

    assert_eq!(
        app_messages(&srv.log_file(), "boot-shutdown fired="),
        Vec::<String>::new(),
        "the boot function must not run while the worker serves units"
    );

    srv.stop();
    assert_eq!(
        app_messages(&srv.log_file(), "boot-shutdown fired="),
        vec!["boot-shutdown fired=1".to_owned()],
        "the boot-registered shutdown function must fire exactly once, at worker exit"
    );
    Ok(())
}

/// A shutdown function registered during a unit runs at the end of that unit, exactly once. The boot-registered one fires once, at cycle end.
#[test]
fn unit_shutdown_function_fires_at_end_of_its_unit() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/unit-shutdown-worker.php"),
    )
    .json_log()
    .spawn();
    for want in [
        "req=1 unit_fired=0 boot_fired=0",
        "req=2 unit_fired=1 boot_fired=0",
        "req=3 unit_fired=1 boot_fired=0",
    ] {
        let StatusBody { status, body } =
            drain(submit(srv.addr, req("/unit-shutdown-worker.php"))?);
        assert_eq!((status, body.as_str()), (200, want));
    }

    assert_eq!(
        app_messages(&srv.log_file(), "unit-fixture "),
        vec!["unit-fixture unit fired=1".to_owned()],
        "only the unit-registered function runs while the worker serves units"
    );

    srv.stop();
    assert_eq!(
        app_messages(&srv.log_file(), "unit-fixture "),
        vec![
            "unit-fixture unit fired=1".to_owned(),
            "unit-fixture boot fired=1".to_owned(),
        ],
        "at worker exit the boot function fires once and the unit function does not run again"
    );
    Ok(())
}

/// Boot entries run first at cycle end; a post-loop registration runs after them.
#[test]
fn late_shutdown_function_runs_after_boot_entries() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/late-shutdown-worker.php"),
    )
    .json_log()
    .spawn();
    for _ in 0..2 {
        let StatusBody { status, body } =
            drain(submit(srv.addr, req("/late-shutdown-worker.php"))?);
        assert_eq!((status, body.as_str()), (200, "ok"));
    }

    assert_eq!(
        app_messages(&srv.log_file(), "sd "),
        Vec::<String>::new(),
        "no shutdown function runs while the worker serves units"
    );

    srv.stop();
    assert_eq!(
        app_messages(&srv.log_file(), "sd "),
        vec![
            "sd boot-a".to_owned(),
            "sd boot-b".to_owned(),
            "sd late".to_owned(),
        ],
        "cycle end runs the boot entries in registration order, then the post-loop entry"
    );
    Ok(())
}

/// A fatal inside a boot shutdown function leaves the worker's exit path clean.
#[test]
fn fatal_in_boot_shutdown_function_exits_clean() -> anyhow::Result<()> {
    let mut srv = Spawn::http(
        Mode::Worker,
        fixture("ported_tests/shutdown-fatal-boot-worker.php"),
    )
    .json_log()
    .spawn();
    let StatusBody { status, body } =
        drain(submit(srv.addr, req("/shutdown-fatal-boot-worker.php"))?);
    assert_eq!((status, body.as_str()), (200, "ok"));

    srv.stop();
    assert!(
        server_log::records(&srv.log_file())
            .iter()
            .any(|c| c.message.contains("boot shutdown bomb")),
        "the fatal from the boot shutdown function must reach the log"
    );
    Ok(())
}

/// A refcount-1 object in a bare boot-level global must stay in the symbol table across units; its __destruct runs once, at cycle end.
#[test]
fn boot_global_object_survives_requests() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture("ported_tests/boot-global-worker.php"))
        .json_log()
        .spawn();
    for want in [
        "kernel=ok calls=1",
        "kernel=ok calls=2",
        "kernel=ok calls=3",
    ] {
        let StatusBody { status, body } = drain(submit(srv.addr, req("/boot-global-worker.php"))?);
        assert_eq!((status, body.as_str()), (200, want));
    }
    assert_eq!(
        app_messages(&srv.log_file(), "boot-kernel destructed").len(),
        0,
        "no __destruct while the worker serves units"
    );

    srv.stop();
    assert_eq!(
        app_messages(&srv.log_file(), "boot-kernel destructed").len(),
        1,
        "the boot object must destruct exactly once, at worker exit"
    );
    Ok(())
}

/// exit() ends a classic cycle cleanly. Flushed output streams chunked; un-flushed output keeps host-computed Content-Length.
#[test]
fn exit_after_output_is_complete_classic() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        target: &'static str,
        want_cl: Option<u64>,
    }
    let cases = [
        Case {
            name: "exit after flush ends chunked stream cleanly",
            target: "/exit-after-output-classic.php?flush=1",
            want_cl: None,
        },
        Case {
            name: "exit without flush computes content-length",
            target: "/exit-after-output-classic.php?flush=0",
            want_cl: Some("complete page".len() as u64),
        },
    ];
    let srv = Spawn::http(
        Mode::Classic,
        fixture("ported_tests/exit-after-output-classic.php"),
    )
    .spawn();
    for case in cases {
        let resp = drain_resp(submit(srv.addr, req(case.target))?);

        assert_eq!(resp.status(), 200, "{}", case.name);
        assert_eq!(resp.body_string(), "complete page", "{}", case.name);
        assert!(!resp.truncated, "{}: exit() is a clean end", case.name);
        assert_eq!(resp.content_length, case.want_cl, "{}", case.name);
    }
    Ok(())
}

/// An uncaught throw mid-stream in classic mode stays truncated, with no length.
#[test]
fn throw_after_output_truncates_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(
        Mode::Classic,
        fixture("ported_tests/throw-after-output-classic.php"),
    )
    .spawn();
    let resp = drain_resp(submit(srv.addr, req("/throw-after-output-classic.php"))?);

    assert_eq!(resp.status(), 200, "the echo committed the head");
    assert!(resp.truncated, "uncaught throw after output must truncate");
    assert_eq!(resp.content_length, None, "got: {:?}", resp.content_length);
    Ok(())
}

/// Streams opened before the worker loop keep identity and read position. The cleanup between requests must not touch live resources.
#[test]
fn preloop_streams_survive_requests_worker() -> anyhow::Result<()> {
    struct Case {
        previous: &'static str,
        input: &'static str,
        expected: &'static str,
    }

    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/file-stream-worker.php")).spawn();
    let cases = [
        Case {
            previous: "boot",
            input: "",
            expected: "word1:",
        },
        Case {
            previous: "empty request",
            input: "second",
            expected: "word2:",
        },
        Case {
            previous: "nonempty request",
            input: "third",
            expected: "word3:second",
        },
    ];
    for case in cases {
        let request = post("file-stream-worker.php", "", None, case.input.into());
        let StatusBody { status, body } = drain(submit(srv.addr, request)?);
        assert_eq!(
            (status, body.as_str()),
            (200, case.expected),
            "{}",
            case.previous
        );
    }
    Ok(())
}

/// A pre-joined single Cookie line passes through the join unchanged.
#[test]
fn multi_cookie_headers_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/multi-cookie.php")).spawn();
    let mut request = req("/multi-cookie.php");
    request
        .headers_mut()
        .append(COOKIE, HeaderValue::from_static("a=1; b=2"));
    let StatusBody { status, body } = drain(submit(srv.addr, request)?);
    assert_eq!((status, body.as_str()), (200, "1,2,a=1; b=2"));
    Ok(())
}

/// Per-line repeats join for the superglobals: list fields join on their separators (Cookie on `; `, X-Forwarded-For on `, `), a singleton field keeps its first line.
#[test]
fn per_line_repeats_fold_for_superglobals_classic() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/fold-check.php")).spawn();
    let mut request = req("/fold-check.php");
    let forwarded_for = http::HeaderName::from_static("x-forwarded-for");
    for (name, value) in [
        (COOKIE, "a=1"),
        (forwarded_for.clone(), "1.2.3.4"),
        (AUTHORIZATION, "Bearer one"),
        (COOKIE, "b=2"),
        (forwarded_for, "5.6.7.8"),
        (AUTHORIZATION, "Bearer two"),
    ] {
        request
            .headers_mut()
            .append(name, HeaderValue::from_static(value));
    }
    let StatusBody { status, body } = drain(submit(srv.addr, request)?);
    assert_eq!(
        (status, body.as_str()),
        (200, "1,2,a=1; b=2,1.2.3.4, 5.6.7.8,Bearer one")
    );
    Ok(())
}

#[test]
fn latin1_header_value_passes_through() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Classic, fixture("ported_tests/latin1-header.php")).spawn();
    let resp = drain_resp(submit(srv.addr, req("/"))?);
    let v = resp
        .head
        .as_ref()
        .expect("head")
        .headers
        .get("x-filename")
        .unwrap()
        .as_bytes();
    assert_eq!(v, b"caf\xE9.pdf", "0xE9 must not become U+FFFD");
    Ok(())
}

/// Content-Type must reach php-src byte for byte. With a lossily decoded boundary, rfc1867 searches for a boundary that the body never contains, and the upload is missing.
#[test]
fn multipart_upload_non_utf8_boundary_worker() -> anyhow::Result<()> {
    let mut srv = Spawn::http(Mode::Worker, fixture("ported_tests/upload-worker.php")).spawn();
    let boundary: &[u8] = b"RAP\xff\xfeIRA";
    let mut request = post(
        "ported_tests/upload-worker.php",
        "",
        None,
        multipart_body_with(boundary),
    );
    let mut ctype = b"multipart/form-data; boundary=".to_vec();
    ctype.extend_from_slice(boundary);
    request
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_bytes(&ctype).unwrap());
    let StatusBody { status, body } = drain(submit(srv.addr, request)?);
    srv.stop();
    assert_upload_and_cleanup(status, &body);
    Ok(())
}

/// sapi_header_op screens only CR, LF and NUL, so dropping the headers it lets through must not lose the status, the other headers or the body.
#[test]
fn unrepresentable_header_does_not_sink_the_response_worker() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/bad-header-worker.php")).spawn();
    let resp = drain_resp(submit(srv.addr, req("/bad-header-worker.php"))?);

    assert_eq!(resp.status(), 201);
    assert_eq!(resp.body_string(), "body");
    assert_eq!(resp.header("X-Keep").as_deref(), Some("kept"));
    assert!(resp.header("Content Type").is_none());
    assert!(resp.header("X-Ctl").is_none());
    Ok(())
}

/// Bodies reach $_POST and php://input whole in worker mode without a temp directory; post_max_size refuses $_POST only.
#[test]
fn request_bodies_worker() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        method: Method,
        content_type: Option<&'static str>,
        body: Vec<u8>,
        ini: &'static str,
        /// count($_POST).
        post_count: usize,
        /// The last value of $_POST, `-` when it is empty.
        post_last: &'static str,
        refused: bool,
    }
    // The body stays off the disk, so an unwritable temp directory must not discard it.
    const NO_TMP: &str = "sys_temp_dir = /nonexistent\nupload_tmp_dir = /nonexistent";
    // n fields of 240 bytes, then z=end as the last field.
    let form = |n: usize| -> Vec<u8> {
        let mut fields: Vec<String> = (0..n)
            .map(|i| format!("k{i}={}", "v".repeat(240)))
            .collect();
        fields.push("z=end".into());
        fields.join("&").into_bytes()
    };
    let cases = [
        Case {
            name: "a 64 KiB urlencoded body builds $_POST past the 16 KiB post block",
            method: Method::POST,
            content_type: Some("application/x-www-form-urlencoded"),
            body: form(256),
            ini: NO_TMP,
            post_count: 257,
            post_last: "end",
            refused: false,
        },
        Case {
            name: "a 1 MiB octet-stream POST reaches php://input whole",
            method: Method::POST,
            content_type: Some("application/octet-stream"),
            body: patterned(1 << 20),
            ini: NO_TMP,
            post_count: 0,
            post_last: "-",
            refused: false,
        },
        Case {
            name: "a 1 MiB PUT without a content type reaches php://input whole",
            method: Method::PUT,
            content_type: None,
            body: patterned(1 << 20),
            ini: NO_TMP,
            post_count: 0,
            post_last: "-",
            refused: false,
        },
        Case {
            name: "post_max_size refuses $_POST and php://input keeps the body",
            method: Method::POST,
            content_type: Some("application/x-www-form-urlencoded"),
            body: form(256),
            ini: "post_max_size = 16K",
            post_count: 0,
            post_last: "-",
            refused: true,
        },
    ];

    let shared = std::fs::read_to_string(fixture("ini/shared/php.ini"))?;
    for case in cases {
        let srv = Spawn::http(Mode::Worker, fixture("ported_tests/body-worker.php"))
            .php_ini(&format!("{shared}\n{}\n", case.ini))
            .spawn();
        let mut request = req("/");
        *request.method_mut() = case.method.clone();
        if let Some(ct) = case.content_type {
            request
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(ct));
        }
        request.body_mut().clone_from(&case.body);
        let resp = drain_resp(submit(srv.addr, request)?);
        let got = resp.body_string();

        // The test compares bytes, because the lossy text maps each non-UTF-8 byte of a body to the same U+FFFD.
        let mut expected = format!(
            "{}|{}|{}|",
            case.post_count,
            case.post_last,
            case.body.len()
        )
        .into_bytes();
        expected.extend_from_slice(&case.body);
        assert_eq!(resp.status(), 200, "{}", case.name);
        if case.refused {
            let warning = format!(
                "POST Content-Length of {} bytes exceeds the limit of 16384 bytes",
                case.body.len()
            );
            assert!(got.contains(&warning), "{}: got {got:.300}", case.name);
            assert!(
                resp.body.ends_with(&expected),
                "{}: got {got:.300}",
                case.name
            );
        } else {
            assert!(resp.body == expected, "{}: got {got:.300}", case.name);
        }
    }
    Ok(())
}

/// Check the parse result and the input bytes against php -S.
#[test]
fn request_parse_body_worker() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        path: &'static str,
        method: Method,
        content_type: &'static str,
        body: Vec<u8>,
        /// Expected response body for this case.
        expected: &'static str,
    }
    const MULTIPART: &str = "multipart/form-data; boundary=RAPIRA";
    // A 5 MiB file part, then a plain field that rfc1867 reads only after the whole file.
    let mut multipart = b"--RAPIRA\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n".to_vec();
    multipart.resize(multipart.len() + (5 << 20), b'x');
    multipart.extend_from_slice(
        b"\r\n--RAPIRA\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nend\r\n--RAPIRA--\r\n",
    );
    let mut form = b"a=".to_vec();
    form.resize(form.len() + (5 << 20), b'x');
    // The second field starts at byte 8192, after PHP's first read.
    let split_form = format!("a={}&b=2", "x".repeat(8189)).into_bytes();
    let field =
        b"--RAPIRA\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n--RAPIRA--\r\n";
    let cases = [
        Case {
            name: "opening an empty POST installs one reusable SAPI body",
            path: "/empty",
            method: Method::POST,
            content_type: "text/xml",
            body: Vec::new(),
            expected: r#"["","",true,true]"#,
        },
        Case {
            name: "a multipart PUT with a 5 MiB file",
            path: "/",
            method: Method::PUT,
            content_type: MULTIPART,
            body: multipart.clone(),
            expected: "post note 3\nfile file 0 5242880\nafter 0\n",
        },
        Case {
            name: "a multipart PATCH with a 5 MiB file",
            path: "/",
            method: Method::PATCH,
            content_type: MULTIPART,
            body: multipart.clone(),
            expected: "post note 3\nfile file 0 5242880\nafter 0\n",
        },
        Case {
            name: "a multipart POST with a 5 MiB file",
            path: "/",
            method: Method::POST,
            content_type: MULTIPART,
            body: multipart,
            expected: "post note 3\nfile file 0 5242880\nafter 0\n",
        },
        Case {
            name: "a urlencoded PUT with a 5 MiB field",
            path: "/",
            method: Method::PUT,
            content_type: "application/x-www-form-urlencoded",
            body: form,
            expected: "post a 5242880\nafter 5242882\n",
        },
        Case {
            name: "input consumes the form before the parser",
            path: "/read",
            method: Method::PUT,
            content_type: "application/x-www-form-urlencoded",
            body: b"a=1".to_vec(),
            expected: "before 3\nafter 0\n",
        },
        Case {
            name: "input keeps the multipart bytes when it reads first",
            path: "/read",
            method: Method::PUT,
            content_type: MULTIPART,
            body: field.to_vec(),
            expected: "before 69\nafter 69\n",
        },
        Case {
            name: "the form reader replaces the input buffer with the unread field",
            path: "/partial",
            method: Method::PUT,
            content_type: "application/x-www-form-urlencoded",
            body: split_form.clone(),
            expected: "before a\npost b 1\nafter 3 eof=0\nremaining 8191\n",
        },
        Case {
            name: "the multipart reader skips the buffered preamble",
            path: "/partial",
            method: Method::PUT,
            content_type: MULTIPART,
            body: [&[b'x'; 8190][..], b"\r\n", field].concat(),
            expected: "before x\npost a 1\nafter 8192 eof=0\nremaining 8191\n",
        },
        Case {
            name: "seeking changes the input position but not the parser offset",
            path: "/seek",
            method: Method::PUT,
            content_type: "application/x-www-form-urlencoded",
            body: split_form.clone(),
            expected: "before x\npost b 1\nafter 3\nremaining 8189\n",
        },
        Case {
            name: "each size warning lets the handler parse the current input buffer",
            path: "/limit",
            method: Method::PUT,
            content_type: "application/x-www-form-urlencoded",
            body: split_form,
            expected: "before a\nfirst a\nafter 8195\nsecond a,b\n",
        },
        Case {
            name: "a size warning before opening input installs no SAPI body",
            path: "/oversized",
            method: Method::PUT,
            content_type: "application/x-www-form-urlencoded",
            body: b"a=1".to_vec(),
            expected: r#"[[[],[]],true,"a=1"]"#,
        },
        Case {
            name: "a rejected multipart body reports EOF on the read after the last byte",
            path: "/reject",
            method: Method::PUT,
            content_type: MULTIPART,
            body: b"abc".to_vec(),
            expected: r#"[false,"abc",false,"",true]"#,
        },
        Case {
            name: "input can read the tail after the multipart part limit",
            path: "/parts",
            method: Method::PUT,
            content_type: MULTIPART,
            body: [
                &field[..field.len() - b"--RAPIRA--\r\n".len()],
                b"--RAPIRA\r\nContent-Disposition: form-data; name=\"b\"\r\n\r\n",
                &[b'y'; 20480],
                b"\r\n--RAPIRA--\r\n",
            ]
            .concat(),
            expected: "remaining RAPIRA--\r\n\n",
        },
    ];

    let shared = std::fs::read_to_string(fixture("ini/shared/php.ini"))?;
    // enable_post_data_reading = 0 leaves a POST body to request_parse_body(), like a PUT or a PATCH body.
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/parse-body-worker.php"))
        .php_ini(&format!(
            "{shared}\npost_max_size = 8M\nupload_max_filesize = 8M\nenable_post_data_reading = 0\n"
        ))
        .spawn();
    let mut mismatches = Vec::new();
    for case in cases {
        let mut request = req(case.path);
        *request.method_mut() = case.method;
        request
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(case.content_type));
        *request.body_mut() = case.body;
        let resp = drain_resp(submit(srv.addr, request)?);
        let got = (resp.status(), resp.body_string());
        if got != (200, case.expected.to_owned()) {
            mismatches.push(format!("{}: got {got:?}", case.name));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    Ok(())
}

/// With automatic POST reading enabled, an empty POST installs a SAPI body (needed by
/// mbstring.encoding_translation and SoapServer), while an oversized POST leaves it null.
#[test]
fn post_empty_and_oversized_sapi_body_worker() -> anyhow::Result<()> {
    struct Case {
        name: &'static str,
        method: Method,
        content_type: &'static str,
        body: &'static [u8],
        expected: &'static str,
    }
    let cases = [
        Case {
            name: "empty urlencoded POST installs the SAPI body before script start",
            method: Method::POST,
            content_type: "application/x-www-form-urlencoded",
            body: b"",
            expected: r#"["","",false,true]"#,
        },
        Case {
            name: "empty text/xml POST installs the SAPI body before script start",
            method: Method::POST,
            content_type: "text/xml",
            body: b"",
            expected: r#"["","",false,true]"#,
        },
        Case {
            name: "empty text/xml PUT installs the SAPI body on the first input open",
            method: Method::PUT,
            content_type: "text/xml",
            body: b"",
            expected: r#"["","",true,true]"#,
        },
        Case {
            name: "oversized text/xml POST leaves the SAPI body unset until input opens",
            method: Method::POST,
            content_type: "text/xml",
            body: b"0123456789x",
            expected: r#"["0123456789x","0123456789x",true,true]"#,
        },
    ];

    let shared = std::fs::read_to_string(fixture("ini/shared/php.ini"))?;
    let srv = Spawn::http(Mode::Worker, fixture("ported_tests/parse-body-worker.php"))
        .php_ini(&format!(
            "{shared}\ndisplay_errors = 0\npost_max_size = 10\nmbstring.encoding_translation = 1\n"
        ))
        .spawn();
    let mut mismatches = Vec::new();
    for case in cases {
        let mut request = req("/empty");
        *request.method_mut() = case.method;
        request
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(case.content_type));
        *request.body_mut() = case.body.to_vec();
        let resp = drain_resp(submit(srv.addr, request)?);
        let got = (resp.status(), resp.body_string());
        if got != (200, case.expected.to_owned()) {
            mismatches.push(format!("{}: got {got:?}", case.name));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    Ok(())
}
