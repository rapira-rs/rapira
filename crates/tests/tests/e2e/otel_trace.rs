//! End-to-end tests for host HTTP and gRPC OpenTelemetry server spans and `traceparent` replacement.

use std::time::Duration;

use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoValue;
use opentelemetry_proto::tonic::trace::v1::{span, status};
use rapira_config::Mode;
use serde_json::Value;
use tests::grpc::{Conn, ECHO_PATH, HI, WATCH_PATH, Wire, envelope, envelopes};
use tests::{fixture, req};

use crate::harness::{Spawn, diagnostics, rapira_version, scratch_dir, send_req};
use crate::otel_collector::{
    CollectorProto, MockCollector, attrs_map, find_span, find_spans, wait_spans,
};

const CLIENT_TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CLIENT_PARENT_ID: &str = "00f067aa0ba902b7";
const CLIENT_TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const CLIENT_TRACESTATE: &str = "congo=t61rcWkgMzE";
const CLIENT_BAGGAGE: &str = "tenant=acme";

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"))
        .collect()
}

fn trace_request(path: &str) -> http::Request<Vec<u8>> {
    http::Request::builder()
        .uri(path)
        .header(http::header::HOST, "localhost")
        .header("traceparent", CLIENT_TRACEPARENT)
        .header("tracestate", CLIENT_TRACESTATE)
        .header("baggage", CLIENT_BAGGAGE)
        .header(http::header::USER_AGENT, "rapira-trace-test/1.0")
        .body(Vec::new())
        .unwrap()
}

fn assert_replaced_traceparent(tp: &str, want_flags: &str) -> String {
    let parts: Vec<&str> = tp.split('-').collect();
    assert_eq!(parts.len(), 4, "unexpected traceparent {tp:?}");
    assert_eq!(parts[0], "00", "{tp:?}");
    assert_eq!(parts[1], CLIENT_TRACE_ID, "{tp:?}");
    assert_eq!(parts[2].len(), 16, "{tp:?}");
    assert_ne!(parts[2], CLIENT_PARENT_ID, "host must replace span ID");
    assert_eq!(parts[3], want_flags, "{tp:?}");
    parts[2].to_owned()
}

fn decode_echo_text(bytes: &[u8]) -> String {
    assert!(!bytes.is_empty() && bytes[0] == 0x0a, "bad EchoResponse");
    let mut len = 0usize;
    let mut shift = 0u32;
    let mut idx = 1usize;
    loop {
        let b = bytes[idx];
        idx += 1;
        len |= usize::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    String::from_utf8(bytes[idx..idx + len].to_vec()).expect("UTF-8 echo text")
}

fn encode_echo_req(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    assert!(bytes.len() < 128);
    let mut msg = Vec::with_capacity(2 + bytes.len());
    msg.push(0x0a);
    msg.push(bytes.len() as u8);
    msg.extend_from_slice(bytes);
    envelope(&msg)
}

#[test]
fn otel_http_trace_continuity_across_modes() {
    struct Case {
        name: &'static str,
        mode: Mode,
        fixture_path: &'static str,
        child_span_name: &'static str,
    }
    let cases = [
        Case {
            name: "dispatcher mode",
            mode: Mode::Dispatcher,
            fixture_path: "otel/dispatcher.php",
            child_span_name: "dispatcher.trace",
        },
        Case {
            name: "worker mode",
            mode: Mode::Worker,
            fixture_path: "otel/worker.php",
            child_span_name: "worker.trace",
        },
        Case {
            name: "classic mode",
            mode: Mode::Classic,
            fixture_path: "otel/classic.php",
            child_span_name: "classic.trace",
        },
    ];

    let version = rapira_version();
    for case in cases {
        let collector = MockCollector::start(CollectorProto::Http);
        let srv = Spawn::http(case.mode, fixture(case.fixture_path))
            .env("OTEL_BSP_SCHEDULE_DELAY", "100")
            .toml(&format!(
                "[otel]\nendpoint = \"http://{}\"\nservice_name = \"http-trace-svc\"\n",
                collector.addr
            ))
            .spawn();

        let resp = send_req(srv.addr, trace_request("/trace?a=1"));
        assert_eq!(resp.status(), 200, "{}: {}", case.name, diagnostics(&srv));
        let seen: Value = serde_json::from_str(&resp.body_string()).expect("JSON trace reply");
        let tp_arr = seen["traceparent"].as_array().unwrap();
        assert_eq!(tp_arr.len(), 1, "{}: {seen:#?}", case.name);
        let host_sid = assert_replaced_traceparent(tp_arr[0].as_str().unwrap(), "01");
        assert_eq!(
            seen["tracestate"],
            serde_json::json!([CLIENT_TRACESTATE]),
            "{}",
            case.name
        );
        assert_eq!(
            seen["baggage"],
            serde_json::json!([CLIENT_BAGGAGE]),
            "{}",
            case.name
        );

        let exports = wait_spans(&srv, &collector, 2);
        let (_, ss, host) = find_span(&exports, "GET");
        let scope = ss.scope.as_ref().unwrap();
        assert_eq!(scope.name, "rapira", "{}", case.name);
        assert_eq!(scope.version, version, "{}", case.name);
        assert_eq!(
            ss.schema_url, "https://opentelemetry.io/schemas/1.42.0",
            "{}",
            case.name
        );
        assert_eq!(host.kind, span::SpanKind::Server as i32, "{}", case.name);
        assert_eq!(host.trace_id, hex_bytes(CLIENT_TRACE_ID), "{}", case.name);
        assert_eq!(host.span_id, hex_bytes(&host_sid), "{}", case.name);
        assert_eq!(
            host.parent_span_id,
            hex_bytes(CLIENT_PARENT_ID),
            "{}",
            case.name
        );
        assert_eq!(host.flags, 0x301, "{}", case.name);
        assert_eq!(
            host.status.as_ref().unwrap().code,
            status::StatusCode::Unset as i32,
            "{}",
            case.name
        );

        let attrs = attrs_map(&host.attributes);
        assert_eq!(
            attrs.get("http.request.method"),
            Some(&ProtoValue::StringValue("GET".to_owned()))
        );
        assert_eq!(
            attrs.get("url.scheme"),
            Some(&ProtoValue::StringValue("http".to_owned()))
        );
        assert_eq!(
            attrs.get("url.path"),
            Some(&ProtoValue::StringValue("/trace".to_owned()))
        );
        assert_eq!(
            attrs.get("url.query"),
            Some(&ProtoValue::StringValue("a=1".to_owned()))
        );
        assert_eq!(
            attrs.get("network.protocol.version"),
            Some(&ProtoValue::StringValue("1.1".to_owned()))
        );
        assert_eq!(
            attrs.get("http.response.status_code"),
            Some(&ProtoValue::IntValue(200))
        );
        assert_eq!(
            attrs.get("server.address"),
            Some(&ProtoValue::StringValue("localhost".to_owned()))
        );
        assert_eq!(
            attrs.get("server.port"),
            Some(&ProtoValue::IntValue(i64::from(srv.addr.port())))
        );
        assert_eq!(
            attrs.get("client.address"),
            Some(&ProtoValue::StringValue("127.0.0.1".to_owned()))
        );
        assert!(matches!(
            attrs.get("client.port"),
            Some(ProtoValue::IntValue(p)) if *p > 0
        ));
        assert_eq!(
            attrs.get("user_agent.original"),
            Some(&ProtoValue::StringValue("rapira-trace-test/1.0".to_owned()))
        );

        let (_, _, child) = find_span(&exports, case.child_span_name);
        assert_eq!(child.trace_id, host.trace_id, "{}", case.name);
        assert_eq!(child.parent_span_id, host.span_id, "{}", case.name);
    }
}

#[test]
fn otel_http_static_5xx_stream_and_sampling_modes() {
    // 1. Static hit, 500 error, and streamed response
    let static_dir = scratch_dir();
    std::fs::write(static_dir.join("app.css"), "body{}").expect("write static asset");
    let collector = MockCollector::start(CollectorProto::Http);
    let srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .http_extra(&format!(
            "middleware = [\"static\"]\n[http.static]\nroot = \"{}\"",
            static_dir.display()
        ))
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nservice_name = \"http-paths-svc\"\n",
            collector.addr
        ))
        .spawn();

    let static_resp = send_req(srv.addr, req("/app.css"));
    assert_eq!(static_resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(static_resp.body_string(), "body{}");

    let err_resp = send_req(srv.addr, req("/error500"));
    assert_eq!(err_resp.status(), 500, "{}", diagnostics(&srv));
    assert_eq!(err_resp.body_string(), "err500");

    let stream_resp = send_req(srv.addr, req("/stream"));
    assert_eq!(stream_resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(stream_resp.body_string(), "part1-part2");

    let exports = wait_spans(&srv, &collector, 3);
    let gets = find_spans(&exports, "GET");
    assert_eq!(gets.len(), 3, "expected 3 GET spans: {}", gets.len());

    let static_span = gets
        .iter()
        .find(|(_, _, sp)| {
            attrs_map(&sp.attributes).get("url.path")
                == Some(&ProtoValue::StringValue("/app.css".to_owned()))
        })
        .expect("static GET span")
        .2;
    assert_eq!(
        attrs_map(&static_span.attributes).get("http.response.status_code"),
        Some(&ProtoValue::IntValue(200))
    );
    assert_eq!(
        static_span.status.as_ref().unwrap().code,
        status::StatusCode::Unset as i32
    );

    let err_span = gets
        .iter()
        .find(|(_, _, sp)| {
            attrs_map(&sp.attributes).get("url.path")
                == Some(&ProtoValue::StringValue("/error500".to_owned()))
        })
        .expect("500 GET span")
        .2;
    let err_attrs = attrs_map(&err_span.attributes);
    assert_eq!(
        err_attrs.get("http.response.status_code"),
        Some(&ProtoValue::IntValue(500))
    );
    assert_eq!(
        err_attrs.get("error.type"),
        Some(&ProtoValue::StringValue("500".to_owned()))
    );
    assert_eq!(
        err_span.status.as_ref().unwrap().code,
        status::StatusCode::Error as i32
    );

    let stream_span = gets
        .iter()
        .find(|(_, _, sp)| {
            attrs_map(&sp.attributes).get("url.path")
                == Some(&ProtoValue::StringValue("/stream".to_owned()))
        })
        .expect("stream GET span")
        .2;
    assert_eq!(
        attrs_map(&stream_span.attributes).get("http.response.status_code"),
        Some(&ProtoValue::IntValue(200))
    );
    assert_eq!(
        stream_span.status.as_ref().unwrap().code,
        status::StatusCode::Unset as i32
    );
    assert!(stream_span.end_time_unix_nano >= stream_span.start_time_unix_nano);
    drop(srv);
    drop(static_dir);

    // 2. always_off replaces traceparent with unsampled -00 and exports zero spans
    let off_collector = MockCollector::start(CollectorProto::Http);
    let mut off_srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .env("OTEL_TRACES_SAMPLER", "always_off")
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nservice_name = \"off-svc\"\n",
            off_collector.addr
        ))
        .spawn();
    let off_resp = send_req(off_srv.addr, trace_request("/trace"));
    assert_eq!(off_resp.status(), 200, "{}", diagnostics(&off_srv));
    let off_seen: Value = serde_json::from_str(&off_resp.body_string()).unwrap();
    assert_replaced_traceparent(off_seen["traceparent"][0].as_str().unwrap(), "00");
    assert_eq!(
        off_seen["tracestate"],
        serde_json::json!([CLIENT_TRACESTATE])
    );
    assert_eq!(off_seen["baggage"], serde_json::json!([CLIENT_BAGGAGE]));
    off_srv.stop();
    assert_eq!(off_collector.span_count(), 0);

    // 3. Disabled OTel passes client trace headers unchanged
    let disabled_srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php")).spawn();
    let disabled_resp = send_req(disabled_srv.addr, trace_request("/trace"));
    assert_eq!(
        disabled_resp.status(),
        200,
        "{}",
        diagnostics(&disabled_srv)
    );
    let disabled_seen: Value = serde_json::from_str(&disabled_resp.body_string()).unwrap();
    assert_eq!(
        disabled_seen["traceparent"],
        serde_json::json!([CLIENT_TRACEPARENT])
    );
    assert_eq!(
        disabled_seen["tracestate"],
        serde_json::json!([CLIENT_TRACESTATE])
    );
    assert_eq!(
        disabled_seen["baggage"],
        serde_json::json!([CLIENT_BAGGAGE])
    );
}

#[test]
fn otel_grpc_trace_continuity_streaming_errors_and_health() {
    let collector = MockCollector::start(CollectorProto::Http);
    let mut srv = Spawn::grpc(fixture("otel/grpc.php"))
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nservice_name = \"grpc-trace-svc\"\n",
            collector.addr
        ))
        .spawn();
    let addr = srv.grpc.clone().expect("grpc listener");

    // Let the client close its connections while the test waits for the server to stop.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let md = [
        ("traceparent", CLIENT_TRACEPARENT),
        ("tracestate", CLIENT_TRACESTATE),
        ("baggage", CLIENT_BAGGAGE),
    ];

    let (unary_seen, stream_seen, connect_seen, peer_port) = rt.block_on(async {
        let mut conn = Conn::open(&addr, Wire::H2).await.expect("connect h2");
        let peer_port = conn.peer.map(|p| i64::from(p.port()));

        let unary_resp = tokio::time::timeout(
            Duration::from_secs(10),
            conn.grpc(ECHO_PATH, &md, &encode_echo_req("ok")),
        )
        .await
        .expect("unary timeout")
        .expect("unary echo");
        assert_eq!(unary_resp.grpc_status(), Some("0"), "{unary_resp:?}");
        let unary_envs = envelopes(&unary_resp.body);
        assert_eq!(unary_envs.len(), 1);
        let unary_seen: Value =
            serde_json::from_str(&decode_echo_text(&unary_envs[0].message)).unwrap();

        let stream_md = [
            ("traceparent", CLIENT_TRACEPARENT),
            ("tracestate", CLIENT_TRACESTATE),
            ("baggage", CLIENT_BAGGAGE),
            ("grpc-timeout", "10S"),
        ];
        let stream_resp = tokio::time::timeout(
            Duration::from_secs(10),
            conn.grpc(WATCH_PATH, &stream_md, &encode_echo_req("stream")),
        )
        .await
        .expect("stream timeout")
        .expect("server stream watch");
        assert_eq!(stream_resp.grpc_status(), Some("0"), "{stream_resp:?}");
        let stream_envs = envelopes(&stream_resp.body);
        assert_eq!(stream_envs.len(), 2);
        let stream_seen: Value =
            serde_json::from_str(&decode_echo_text(&stream_envs[0].message)).unwrap();
        assert_eq!(decode_echo_text(&stream_envs[1].message), "second");

        let int_resp = tokio::time::timeout(
            Duration::from_secs(10),
            conn.grpc(ECHO_PATH, &md, &encode_echo_req("fail-internal")),
        )
        .await
        .expect("internal timeout")
        .expect("internal fail");
        assert_eq!(int_resp.grpc_status(), Some("13"));

        let nf_resp = tokio::time::timeout(
            Duration::from_secs(10),
            conn.grpc(ECHO_PATH, &md, &encode_echo_req("fail-not-found")),
        )
        .await
        .expect("not_found timeout")
        .expect("not_found fail");
        assert_eq!(nf_resp.grpc_status(), Some("5"));

        let health_resp = tokio::time::timeout(
            Duration::from_secs(10),
            conn.grpc("/grpc.health.v1.Health/Check", &md, &envelope(b"")),
        )
        .await
        .expect("health timeout")
        .expect("health check");
        assert_eq!(health_resp.grpc_status(), Some("0"));

        let mut h1 = Conn::open(&addr, Wire::Http1).await.expect("connect http1");
        let connect_headers = [
            ("content-type", "application/json"),
            ("connect-protocol-version", "1"),
            ("traceparent", CLIENT_TRACEPARENT),
            ("tracestate", CLIENT_TRACESTATE),
            ("baggage", CLIENT_BAGGAGE),
        ];
        let connect_ok = tokio::time::timeout(
            Duration::from_secs(10),
            h1.send(
                http::Method::POST,
                ECHO_PATH,
                &connect_headers,
                br#"{"text":"ok"}"#,
            ),
        )
        .await
        .expect("connect ok timeout")
        .expect("connect ok");
        assert_eq!(connect_ok.status, 200);
        let connect_outer: Value = serde_json::from_slice(&connect_ok.body).unwrap();
        let connect_seen: Value =
            serde_json::from_str(connect_outer["text"].as_str().unwrap()).unwrap();

        let connect_err = tokio::time::timeout(
            Duration::from_secs(10),
            h1.send(
                http::Method::POST,
                ECHO_PATH,
                &connect_headers,
                br#"{"text":"fail-internal"}"#,
            ),
        )
        .await
        .expect("connect err timeout")
        .expect("connect err");
        assert_eq!(connect_err.status, 500);
        let connect_err_json: Value = serde_json::from_slice(&connect_err.body).unwrap();
        assert_eq!(connect_err_json["code"], "internal");

        (unary_seen, stream_seen, connect_seen, peer_port)
    });

    let unary_host_sid =
        assert_replaced_traceparent(unary_seen["traceparent"][0].as_str().unwrap(), "01");
    assert_eq!(
        unary_seen["tracestate"],
        serde_json::json!([CLIENT_TRACESTATE])
    );
    assert_eq!(unary_seen["baggage"], serde_json::json!([CLIENT_BAGGAGE]));
    let stream_host_sid =
        assert_replaced_traceparent(stream_seen["traceparent"][0].as_str().unwrap(), "01");
    let connect_host_sid =
        assert_replaced_traceparent(connect_seen["traceparent"][0].as_str().unwrap(), "01");
    assert_eq!(
        connect_seen["tracestate"],
        serde_json::json!([CLIENT_TRACESTATE])
    );
    assert_eq!(connect_seen["baggage"], serde_json::json!([CLIENT_BAGGAGE]));

    let exports = wait_spans(&srv, &collector, 12);
    let echo_spans = find_spans(&exports, "rapira.test.v1.EchoService/Echo");
    assert_eq!(echo_spans.len(), 5, "expected 5 unary Echo host spans");

    let ok_echo = echo_spans
        .iter()
        .find(|(_, _, sp)| {
            attrs_map(&sp.attributes).get("rpc.response.status_code")
                == Some(&ProtoValue::StringValue("OK".to_owned()))
        })
        .expect("OK Echo span")
        .2;
    assert_eq!(ok_echo.kind, span::SpanKind::Server as i32);
    assert_eq!(ok_echo.trace_id, hex_bytes(CLIENT_TRACE_ID));
    assert_eq!(ok_echo.span_id, hex_bytes(&unary_host_sid));
    assert_eq!(ok_echo.parent_span_id, hex_bytes(CLIENT_PARENT_ID));
    assert_eq!(ok_echo.flags, 0x301);
    assert_eq!(
        ok_echo.status.as_ref().unwrap().code,
        status::StatusCode::Unset as i32
    );
    let ok_attrs = attrs_map(&ok_echo.attributes);
    assert_eq!(
        ok_attrs.get("rpc.system.name"),
        Some(&ProtoValue::StringValue("grpc".to_owned()))
    );
    assert_eq!(
        ok_attrs.get("rpc.method"),
        Some(&ProtoValue::StringValue(
            "rapira.test.v1.EchoService/Echo".to_owned()
        ))
    );
    assert_eq!(
        ok_attrs.get("server.address"),
        Some(&ProtoValue::StringValue("127.0.0.1".to_owned()))
    );
    assert_eq!(
        ok_attrs.get("server.port"),
        Some(&ProtoValue::IntValue(i64::from(srv.addr.port())))
    );
    assert_eq!(
        ok_attrs.get("client.address"),
        Some(&ProtoValue::StringValue("127.0.0.1".to_owned()))
    );
    if let Some(p) = peer_port {
        assert_eq!(ok_attrs.get("client.port"), Some(&ProtoValue::IntValue(p)));
    }

    let php_unaries = find_spans(&exports, "php.grpc.unary");
    assert!(
        php_unaries
            .iter()
            .any(|(_, _, sp)| sp.parent_span_id == ok_echo.span_id)
    );

    let connect_ok_span = echo_spans
        .iter()
        .find(|(_, _, sp)| sp.span_id == hex_bytes(&connect_host_sid))
        .expect("Connect ok Echo span")
        .2;
    assert_eq!(
        attrs_map(&connect_ok_span.attributes).get("rpc.system.name"),
        Some(&ProtoValue::StringValue("connectrpc".to_owned()))
    );
    assert_eq!(
        attrs_map(&connect_ok_span.attributes).get("rpc.method"),
        Some(&ProtoValue::StringValue(
            "rapira.test.v1.EchoService/Echo".to_owned()
        ))
    );
    assert_eq!(
        attrs_map(&connect_ok_span.attributes).get("rpc.response.status_code"),
        Some(&ProtoValue::StringValue("ok".to_owned()))
    );
    assert_eq!(
        connect_ok_span.status.as_ref().unwrap().code,
        status::StatusCode::Unset as i32
    );
    assert!(
        php_unaries
            .iter()
            .any(|(_, _, sp)| sp.parent_span_id == connect_ok_span.span_id)
    );

    let connect_int_span = echo_spans
        .iter()
        .find(|(_, _, sp)| {
            attrs_map(&sp.attributes).get("rpc.response.status_code")
                == Some(&ProtoValue::StringValue("internal".to_owned()))
        })
        .expect("Connect internal Echo span")
        .2;
    assert_eq!(
        attrs_map(&connect_int_span.attributes).get("rpc.system.name"),
        Some(&ProtoValue::StringValue("connectrpc".to_owned()))
    );
    assert_eq!(
        attrs_map(&connect_int_span.attributes).get("error.type"),
        Some(&ProtoValue::StringValue("internal".to_owned()))
    );
    let connect_int_status = connect_int_span.status.as_ref().unwrap();
    assert_eq!(connect_int_status.code, status::StatusCode::Error as i32);
    assert_eq!(connect_int_status.message, "boom");

    let int_echo = echo_spans
        .iter()
        .find(|(_, _, sp)| {
            attrs_map(&sp.attributes).get("rpc.response.status_code")
                == Some(&ProtoValue::StringValue("INTERNAL".to_owned()))
        })
        .expect("INTERNAL Echo span")
        .2;
    assert_eq!(
        attrs_map(&int_echo.attributes).get("error.type"),
        Some(&ProtoValue::StringValue("INTERNAL".to_owned()))
    );
    let int_status = int_echo.status.as_ref().unwrap();
    assert_eq!(int_status.code, status::StatusCode::Error as i32);
    assert_eq!(int_status.message, "boom");

    let nf_echo = echo_spans
        .iter()
        .find(|(_, _, sp)| {
            attrs_map(&sp.attributes).get("rpc.response.status_code")
                == Some(&ProtoValue::StringValue("NOT_FOUND".to_owned()))
        })
        .expect("NOT_FOUND Echo span")
        .2;
    assert!(!attrs_map(&nf_echo.attributes).contains_key("error.type"));
    assert_eq!(
        nf_echo.status.as_ref().unwrap().code,
        status::StatusCode::Unset as i32
    );

    let (_, _, watch_host) = find_span(&exports, "rapira.test.v1.EchoService/Watch");
    assert_eq!(watch_host.span_id, hex_bytes(&stream_host_sid));
    assert_eq!(
        attrs_map(&watch_host.attributes).get("rpc.response.status_code"),
        Some(&ProtoValue::StringValue("OK".to_owned()))
    );
    assert_eq!(
        watch_host.status.as_ref().unwrap().code,
        status::StatusCode::Unset as i32
    );
    let (_, _, watch_child) = find_span(&exports, "php.grpc.stream");
    assert_eq!(watch_child.parent_span_id, watch_host.span_id);

    // Health check adds zero spans, leaving the total count at 12.
    srv.stop();
    assert_eq!(collector.span_count(), 12);

    // always_off replaces traceparent with -00 and exports zero gRPC spans.
    let always_off_collector = MockCollector::start(CollectorProto::Http);
    let mut always_off_srv = Spawn::grpc(fixture("otel/grpc.php"))
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .env("OTEL_TRACES_SAMPLER", "always_off")
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\n",
            always_off_collector.addr
        ))
        .spawn();
    let always_off_addr = always_off_srv.grpc.clone().expect("grpc listener");
    let always_off_seen = rt.block_on(async {
        let mut conn = Conn::open(&always_off_addr, Wire::H2)
            .await
            .expect("connect always_off h2");
        let resp = tokio::time::timeout(
            Duration::from_secs(10),
            conn.grpc(ECHO_PATH, &md, &encode_echo_req("ok")),
        )
        .await
        .expect("always_off unary timeout")
        .expect("always_off unary echo");
        assert_eq!(resp.grpc_status(), Some("0"));
        let envs = envelopes(&resp.body);
        serde_json::from_str::<Value>(&decode_echo_text(&envs[0].message)).unwrap()
    });
    assert_replaced_traceparent(always_off_seen["traceparent"][0].as_str().unwrap(), "00");
    assert_eq!(
        always_off_seen["tracestate"],
        serde_json::json!([CLIENT_TRACESTATE])
    );
    assert_eq!(
        always_off_seen["baggage"],
        serde_json::json!([CLIENT_BAGGAGE])
    );
    always_off_srv.stop();
    assert_eq!(always_off_collector.span_count(), 0);

    // Disabled OTel on gRPC passes client traceparent unchanged.
    let disabled_srv = Spawn::grpc(fixture("otel/grpc.php")).spawn();
    let disabled_addr = disabled_srv.grpc.clone().expect("grpc listener");
    let disabled_seen = rt.block_on(async {
        let mut conn = Conn::open(&disabled_addr, Wire::H2)
            .await
            .expect("connect disabled h2");
        let resp = tokio::time::timeout(
            Duration::from_secs(10),
            conn.grpc(ECHO_PATH, &md, &envelope(HI)),
        )
        .await
        .expect("disabled unary timeout")
        .expect("disabled unary echo");
        assert_eq!(resp.grpc_status(), Some("0"));
        let envs = envelopes(&resp.body);
        serde_json::from_str::<Value>(&decode_echo_text(&envs[0].message)).unwrap()
    });
    assert_eq!(
        disabled_seen["traceparent"],
        serde_json::json!([CLIENT_TRACEPARENT])
    );
}
