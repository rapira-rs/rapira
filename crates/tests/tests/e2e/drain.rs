use crate::harness::*;
use rapira_config::Mode;
use std::time::Duration;

const READ: Duration = Duration::from_secs(10);
const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: e2e\r\n\r\n";

/// Send the request bytes and check the status, Connection header and body.
fn exchange(conn: &mut Conn, bytes: &[u8], connection: Option<&str>) -> std::io::Result<()> {
    conn.send(bytes)?;
    let head = conn.read_head(READ)?;
    assert_eq!(head.status, 200);
    assert_eq!(field(&head, "connection"), connection);
    let length = field(&head, "content-length")
        .and_then(|v| v.parse().ok())
        .expect("the response declares its length");
    assert_eq!(conn.read_n(length, READ)?, b"ok");
    Ok(())
}

fn field<'a>(head: &'a Head, name: &str) -> Option<&'a str> {
    head.fields
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn hold_post(srv: &Server) -> Conn {
    let mut held = Conn::open(srv.addr, READ).expect("connect for the held POST");
    held.send(b"POST / HTTP/1.1\r\nHost: e2e\r\nExpect: 100-continue\r\nContent-Length: 1\r\n\r\n")
        .expect("send the POST headers");
    assert_eq!(held.read_head(READ).expect("interim response").status, 100);
    held
}

#[test]
fn an_incomplete_http_body_cannot_prevent_shutdown() {
    let mut srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("lifecycle/boot-log-worker.php"),
    )
    .toml("[server]\nstop_timeout_secs = 1")
    .spawn();
    wait_serving(&srv, "http", 1);
    let mut held = hold_post(&srv);
    signal(srv.pid(), libc::SIGQUIT);
    assert_exit_code(srv.wait_exit(READ), EXIT_OK, &srv);
    let log = std::fs::read_to_string(srv.log_file()).unwrap();
    assert!(log.contains("http drain timed out"), "{log}");
    assert!(!log.contains("stop deadline reached"), "{log}");
    assert!(held.read_head(READ).is_err());
}

/// During a stop, idle HTTP/1.1 connections close immediately while an in-flight request finishes with `connection: close`.
#[test]
fn a_stopping_server_closes_idle_and_finishes_inflight_http_connections() {
    let mut srv = Spawn::http(
        Mode::Dispatcher,
        fixture_path("lifecycle/boot-log-worker.php"),
    )
    .spawn();
    wait_serving(&srv, "http", 1);
    let mut used: Vec<Conn> = (0..4)
        .map(|_| {
            let mut conn = Conn::open(srv.addr, READ).expect("connect");
            exchange(&mut conn, REQUEST, None).expect("the first exchange");
            conn
        })
        .collect();
    let mut fresh = Conn::open(srv.addr, READ).expect("connect before the stop");
    // The 100 response confirms the listener accepted the earlier connections and keeps one request in flight during drain.
    let mut held = hold_post(&srv);
    signal(srv.pid(), libc::SIGQUIT);
    assert!(
        wait_log_contains(&srv, "draining 6 open connections", READ),
        "no drain record\n{}",
        diagnostics(&srv)
    );
    // Standard `hyper::graceful_shutdown()` closes idle HTTP/1.1 connections immediately.
    for (i, conn) in used.iter_mut().enumerate() {
        assert_eq!(
            conn.read_remaining(READ).unwrap_or_else(|e| panic!(
                "idle keep-alive connection {i}: {e}\n{}",
                diagnostics(&srv)
            )),
            b"",
            "idle keep-alive connection {i} must close without data\n{}",
            diagnostics(&srv)
        );
    }
    assert_eq!(
        fresh
            .read_remaining(READ)
            .unwrap_or_else(|e| panic!("fresh idle connection: {e}\n{}", diagnostics(&srv))),
        b"",
        "fresh idle connection must close without data\n{}",
        diagnostics(&srv)
    );
    exchange(&mut held, b"x", Some("close")).expect("complete the held POST");
    assert_exit_code(srv.wait_exit(READ), EXIT_OK, &srv);
}

/// Sends one Connect unary call to EchoService/Echo on `conn`.
async fn connect_call(conn: &mut tests::grpc::Conn) -> tests::grpc::Response {
    let exchange = conn.send(
        http::Method::POST,
        tests::grpc::ECHO_PATH,
        &[
            ("content-type", "application/proto"),
            ("connect-protocol-version", "1"),
        ],
        tests::grpc::HI,
    );
    tokio::time::timeout(READ, exchange)
        .await
        .expect("no response within 10 s")
        .expect("the call")
}

/// During a stop, idle gRPC HTTP/1.1 connections close immediately while an in-flight HTTP/1.1 call finishes with `connection: close`.
#[tokio::test]
async fn a_stopping_server_closes_idle_and_finishes_inflight_grpc_http1_connections() {
    let srv = Spawn::grpc(tests::fixture("grpc/unary-worker.php"))
        .json_log()
        .spawn();
    wait_serving(&srv, "grpc", 1);

    let mut idle_fresh = tests::grpc::Conn::open(&listen(&srv), tests::grpc::Wire::Http1)
        .await
        .expect("connect idle before the stop");
    let mut idle_used = tests::grpc::Conn::open(&listen(&srv), tests::grpc::Wire::Http1)
        .await
        .expect("connect keep-alive");
    let first = connect_call(&mut idle_used).await;
    assert_eq!(first.status, 200, "\n{}", diagnostics(&srv));

    let marker = srv.dir.join("marker");
    let hold = format!("hold:{}", marker.display()).into_bytes();
    let mut inflight = tests::grpc::Conn::open(&listen(&srv), tests::grpc::Wire::Http1)
        .await
        .expect("connect inflight");
    let inflight_call = tokio::spawn(async move {
        inflight
            .send(
                http::Method::POST,
                tests::grpc::ECHO_PATH,
                &[
                    ("content-type", "application/proto"),
                    ("connect-protocol-version", "1"),
                ],
                &hold,
            )
            .await
    });
    let log = srv.log_file();
    tokio::task::spawn_blocking(move || tests::server_log::wait_app_record(&log, "held"))
        .await
        .expect("the in-flight call reached PHP");

    signal(srv.pid(), libc::SIGQUIT);
    assert!(
        wait_log_contains(&srv, "draining open connections", READ),
        "no drain record\n{}",
        diagnostics(&srv)
    );

    // Standard `hyper::graceful_shutdown()` closes idle HTTP/1.1 connections immediately.
    for (name, conn) in [
        ("fresh idle", &mut idle_fresh),
        ("keep-alive idle", &mut idle_used),
    ] {
        tokio::time::timeout(READ, conn.closed())
            .await
            .unwrap_or_else(|_| panic!("{name} connection did not close during drain"));
    }

    // Release the in-flight HTTP/1.1 call; it finishes cleanly with `connection: close`.
    std::fs::write(&marker, b"go").expect("release held call");
    let response = tokio::time::timeout(READ, inflight_call)
        .await
        .expect("in-flight call within 10 s")
        .expect("join")
        .expect("in-flight call succeeds");
    assert_eq!(response.status, 200, "\n{}", diagnostics(&srv));
    assert_eq!(
        response
            .headers
            .get(http::header::CONNECTION)
            .and_then(|v| v.to_str().ok()),
        Some("close")
    );

    tokio::time::timeout(READ, exited(srv))
        .await
        .expect("the server exits after the in-flight response");
}

#[tokio::test]
async fn drain_reports_not_serving_for_configured_health_names() {
    use http_body_util::BodyExt as _;

    const WATCH: &str = "/grpc.health.v1.Health/Watch";
    const CHECK: &str = "/grpc.health.v1.Health/Check";
    const GRPC: tests::grpc::Fields = &[("content-type", "application/grpc"), ("te", "trailers")];
    struct Case {
        name: &'static str,
        message: &'static [u8],
    }
    let cases = [
        Case {
            name: "whole server",
            message: b"",
        },
        Case {
            name: "configured service",
            message: b"\x0a\x1arapira.test.v1.EchoService",
        },
    ];
    let srv = Spawn::grpc(fixture_path("grpc/echo-worker.php"))
        .json_log()
        .spawn();

    let mut check_conn = tests::grpc::Conn::open(&listen(&srv), tests::grpc::Wire::Http1)
        .await
        .unwrap();
    let unknown = check_conn
        .send(
            http::Method::POST,
            CHECK,
            &[("content-type", "application/proto")],
            b"\x0a\x01x",
        )
        .await
        .unwrap();
    assert_eq!(unknown.status, 404);
    let error: serde_json::Value = serde_json::from_slice(&unknown.body).unwrap();
    assert_eq!(error["code"], "not_found");

    let mut watches = Vec::new();
    for case in cases {
        let mut conn = tests::grpc::Conn::open(&listen(&srv), tests::grpc::Wire::H2)
            .await
            .unwrap();
        let resp = conn
            .request(
                http::Method::POST,
                WATCH,
                GRPC,
                &tests::grpc::envelope(case.message),
            )
            .await
            .unwrap();
        let mut body = resp.into_body();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(
            &first[..],
            b"\x00\x00\x00\x00\x02\x08\x01",
            "{}: SERVING",
            case.name
        );
        watches.push((case, conn, body));
    }

    signal(srv.pid(), libc::SIGQUIT);
    assert!(wait_log_contains(&srv, "draining open connections", READ));

    for (case, _conn, body) in watches {
        let rest = body.collect().await.unwrap();
        let trailers = rest.trailers().cloned().unwrap_or_default();
        assert_eq!(
            trailers.get("grpc-status").map(|v| v.as_bytes()),
            Some(&b"0"[..]),
            "{}: {trailers:?}",
            case.name
        );
        assert_eq!(
            &rest.to_bytes()[..],
            b"\x00\x00\x00\x00\x02\x08\x02",
            "{}: NOT_SERVING",
            case.name
        );
    }
    assert_eq!(plugin_error(&exited(srv).await), None);
}
