//! End-to-end tests for `Rapira\OpenTelemetry\*`, `rapira_otel_spans_dropped_total`, and OTLP exports.

use std::time::{Duration, Instant};

use opentelemetry_proto::tonic::common::v1::AnyValue;
use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoValue;
use opentelemetry_proto::tonic::trace::v1::{Status, span, status};
use rapira_config::Mode;
use tests::{fixture, poll, server_log};

use crate::harness::{
    EXIT_OK, Server, Spawn, assert_exit_code, diagnostics, get, scrape, signal, wait_log_contains,
};
use crate::otel_collector::{
    CollectorProto, ExportGate, MockCollector, REQ_TIMEOUT, attrs_map, find_span, wait_spans,
};

#[test]
fn otel_php_types_defaults_and_disabled_noop() {
    struct Case<'a> {
        name: &'a str,
        extra_toml: &'a str,
        env_vars: &'a [(&'a str, &'a str)],
    }

    let cases = [
        Case {
            name: "otel unconfigured",
            extra_toml: "",
            env_vars: &[],
        },
        Case {
            name: "OTEL_SDK_DISABLED=true",
            extra_toml: "[otel]\nprotocol = \"http/protobuf\"\n",
            env_vars: &[("OTEL_SDK_DISABLED", "true")],
        },
    ];

    for case in cases {
        let mut spawn = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
            .observability("[observability.metrics]")
            .toml(case.extra_toml);
        for &(k, v) in case.env_vars {
            spawn = spawn.env(k, v);
        }
        let srv = spawn.spawn();
        let obs = srv.observability_addr();

        let resp = get(srv.addr, "/types");
        assert_eq!(resp.status(), 200, "{}: {}", case.name, diagnostics(&srv));
        assert_eq!(resp.body_string(), "types-ok", "{}", case.name);

        let metrics = scrape(obs);
        assert!(
            !metrics.contains_key("rapira_otel_spans_dropped_total"),
            "{}: unexpected otel drop metric: {metrics:#?}",
            case.name
        );
    }
}

#[test]
fn otel_http_protobuf_exports_php_spans_normalizes_and_counts_drops() {
    let collector = MockCollector::start(CollectorProto::Http);

    let srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .json_log()
        .env("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip")
        .env(
            "OTEL_RESOURCE_ATTRIBUTES",
            "service.name=ignored-env,deployment.environment=e2e",
        )
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .observability("[observability.metrics]")
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nprotocol = \"http/protobuf\"\n\
             service_name = \"rapira-e2e-svc\"\n\
             [otel.headers]\nuser-agent = \"rapira-e2e/1.0\"\nx-literal = \"100%safe\"\n",
            collector.addr
        ))
        .spawn();
    let obs = srv.observability_addr();

    let resp = get(srv.addr, "/export-rich");
    assert_eq!(resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(resp.body_string(), "rich-ok");

    let exports = wait_spans(&srv, &collector, 4);
    assert_eq!(exports[0].path, "/v1/traces");
    assert_eq!(
        exports[0]
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/x-protobuf")
    );
    assert_eq!(
        exports[0]
            .headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    assert_eq!(
        exports[0]
            .headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok()),
        Some("rapira-e2e/1.0")
    );
    assert_eq!(
        exports[0]
            .headers
            .get("x-literal")
            .and_then(|v| v.to_str().ok()),
        Some("100%safe")
    );

    let (rs, ss, sp) = find_span(&exports, "span\u{FFFD}");
    let res_attrs = attrs_map(&rs.resource.as_ref().unwrap().attributes);
    assert_eq!(
        res_attrs.get("service.name"),
        Some(&ProtoValue::StringValue("rapira-e2e-svc".to_owned()))
    );
    assert_eq!(
        res_attrs.get("deployment.environment"),
        Some(&ProtoValue::StringValue("e2e".to_owned()))
    );

    let scope: &InstrumentationScope = ss.scope.as_ref().unwrap();
    assert_eq!(scope.name, "scope\u{FFFD}");
    assert_eq!(scope.version, "1.\u{FFFD}0");
    assert_eq!(ss.schema_url, "https://example.com/\u{FFFD}schema");
    let scope_attrs = attrs_map(&scope.attributes);
    assert_eq!(scope_attrs.len(), 1);
    assert_eq!(
        scope_attrs.get("7"),
        Some(&ProtoValue::StringValue("seven".to_owned()))
    );

    assert_eq!(
        sp.trace_id,
        vec![
            0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e,
            0x47, 0x36
        ]
    );
    assert_eq!(
        sp.span_id,
        vec![0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7]
    );
    assert_eq!(
        sp.parent_span_id,
        vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
    );
    assert_eq!(sp.kind, span::SpanKind::Client as i32);
    assert_eq!(sp.start_time_unix_nano, 5_000_000_000);
    assert_eq!(sp.end_time_unix_nano, 1_000_000_000);
    assert_eq!(sp.flags, 0x301);
    assert_eq!(sp.trace_state, "rojo=00f067aa0ba902b7");
    let status: &Status = sp.status.as_ref().unwrap();
    assert_eq!(status.code, status::StatusCode::Error as i32);
    assert_eq!(status.message, "boom\u{FFFD}");

    let span_attrs = attrs_map(&sp.attributes);
    assert_eq!(span_attrs.len(), 10);
    assert_eq!(span_attrs.get("42"), Some(&ProtoValue::BoolValue(true)));
    assert_eq!(
        span_attrs.get("ref"),
        Some(&ProtoValue::StringValue("via-ref".to_owned()))
    );
    assert_eq!(
        span_attrs.get("depth_ok"),
        Some(&ProtoValue::StringValue(format!(
            "{}1{}",
            "[".repeat(63),
            "]".repeat(63)
        )))
    );
    assert!(!span_attrs.contains_key("depth_drop"));
    assert_eq!(
        span_attrs.get("dup\u{FFFD}"),
        Some(&ProtoValue::StringValue("second".to_owned()))
    );
    let Some(ProtoValue::ArrayValue(ints)) = span_attrs.get("ints") else {
        panic!("expected ints ArrayValue: {:?}", span_attrs.get("ints"));
    };
    assert_eq!(
        ints.values,
        vec![
            AnyValue {
                value: Some(ProtoValue::IntValue(1))
            },
            AnyValue {
                value: Some(ProtoValue::IntValue(2))
            },
            AnyValue {
                value: Some(ProtoValue::IntValue(3))
            },
        ]
    );
    let Some(ProtoValue::ArrayValue(bools)) = span_attrs.get("bools") else {
        panic!("expected bools ArrayValue: {:?}", span_attrs.get("bools"));
    };
    assert_eq!(
        bools.values,
        vec![
            AnyValue {
                value: Some(ProtoValue::BoolValue(true))
            },
            AnyValue {
                value: Some(ProtoValue::BoolValue(false))
            },
        ]
    );
    let Some(ProtoValue::ArrayValue(floats)) = span_attrs.get("floats") else {
        panic!("expected floats ArrayValue: {:?}", span_attrs.get("floats"));
    };
    assert_eq!(
        floats.values,
        vec![
            AnyValue {
                value: Some(ProtoValue::DoubleValue(1.0))
            },
            AnyValue {
                value: Some(ProtoValue::DoubleValue(2.5))
            },
        ]
    );
    let Some(ProtoValue::ArrayValue(strs)) = span_attrs.get("strs") else {
        panic!("expected strs ArrayValue: {:?}", span_attrs.get("strs"));
    };
    assert_eq!(
        strs.values,
        vec![
            AnyValue {
                value: Some(ProtoValue::StringValue("a".to_owned()))
            },
            AnyValue {
                value: Some(ProtoValue::StringValue("b\u{FFFD}".to_owned()))
            },
        ]
    );
    let Some(ProtoValue::ArrayValue(empty)) = span_attrs.get("empty") else {
        panic!("expected empty ArrayValue");
    };
    assert!(empty.values.is_empty());
    let Some(ProtoValue::StringValue(meta_json)) = span_attrs.get("meta") else {
        panic!("expected JSON string in meta: {:?}", span_attrs.get("meta"));
    };
    assert!(meta_json.contains("https://rapira.rs/\u{00e9}"));
    let parsed_meta: serde_json::Value = serde_json::from_str(meta_json).unwrap();
    assert_eq!(parsed_meta["nan"], "NaN");
    assert_eq!(parsed_meta["inf"], "Infinity");
    assert_eq!(parsed_meta["ninf"], "-Infinity");
    assert_eq!(parsed_meta["mix"][0], 1);
    assert!(parsed_meta["mix"][1].is_null());
    assert_eq!(parsed_meta["mix"][2], "x\u{FFFD}");

    assert_eq!(sp.dropped_attributes_count, 17);
    assert_eq!(sp.dropped_events_count, 3);
    assert_eq!(sp.dropped_links_count, 6);

    assert_eq!(sp.events.len(), 1);
    assert_eq!(sp.events[0].name, "ev\u{FFFD}");
    assert_eq!(sp.events[0].time_unix_nano, 2_000_000_000);
    assert_eq!(sp.events[0].dropped_attributes_count, 3);
    let ev_attrs = attrs_map(&sp.events[0].attributes);
    assert_eq!(ev_attrs.len(), 1);
    assert_eq!(
        ev_attrs.get("k"),
        Some(&ProtoValue::StringValue("v".to_owned()))
    );

    assert_eq!(sp.links.len(), 2);
    assert_eq!(sp.links[0].trace_id, vec![0xaa; 16]);
    assert_eq!(sp.links[0].span_id, vec![0xbb; 8]);
    assert_eq!(sp.links[0].flags, 0x305);
    assert_eq!(sp.links[0].trace_state, "congo=ucfJifl5GOE");
    assert_eq!(sp.links[0].dropped_attributes_count, 2);
    let link_attrs = attrs_map(&sp.links[0].attributes);
    assert_eq!(link_attrs.len(), 1);
    assert_eq!(link_attrs.get("lk"), Some(&ProtoValue::IntValue(1)));
    assert_eq!(sp.links[1].trace_id, vec![0u8; 16]);
    assert_eq!(sp.links[1].span_id, vec![0u8; 8]);
    assert_eq!(sp.links[1].flags, 0x100);
    assert!(sp.links[1].trace_state.is_empty());

    let (_, _, zero_parent) = find_span(&exports, "");
    assert!(zero_parent.parent_span_id.is_empty());
    assert_eq!(zero_parent.flags, 0x101);
    assert_eq!(zero_parent.start_time_unix_nano, 0);
    assert_eq!(zero_parent.end_time_unix_nano, 100);
    let zero_status = zero_parent.status.as_ref().unwrap();
    assert_eq!(zero_status.code, status::StatusCode::Unset as i32);
    assert!(zero_status.message.is_empty());

    let (_, _, consumer) = find_span(&exports, "consumer.op");
    assert_eq!(consumer.kind, span::SpanKind::Consumer as i32);
    let consumer_status = consumer.status.as_ref().unwrap();
    assert_eq!(consumer_status.code, status::StatusCode::Ok as i32);
    assert!(consumer_status.message.is_empty());

    let metrics = scrape(obs);
    assert_eq!(
        metrics.get("rapira_otel_spans_dropped_total").copied(),
        Some(3),
        "{metrics:#?}"
    );

    let otel_warns: Vec<_> = server_log::records(&srv.log_file())
        .into_iter()
        .filter(|r| r.target == "otel" && r.level == tracing::Level::WARN)
        .map(|r| r.message)
        .collect();
    assert_eq!(otel_warns.len(), 4, "{otel_warns:#?}");
    assert!(
        otel_warns
            .iter()
            .any(|m| m.contains("invalid or all-zero parentSpanId"))
    );
    assert!(otel_warns.iter().any(|m| m.contains("invalid traceId")));
    assert!(otel_warns.iter().any(|m| m.contains("invalid spanId")));
}

#[test]
fn otel_http_json_and_grpc_transports_export_php_spans() {
    // 1. OTLP http/json
    let http_collector = MockCollector::start(CollectorProto::Http);
    let srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nprotocol = \"http/json\"\nservice_name = \"json-svc\"\n",
            http_collector.addr
        ))
        .spawn();
    let resp = get(srv.addr, "/export-one");
    assert_eq!(resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(resp.body_string(), "one-ok");
    let exports = wait_spans(&srv, &http_collector, 2);
    assert_eq!(exports[0].path, "/v1/traces");
    assert_eq!(
        exports[0]
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let (rs, ss, sp) = find_span(&exports, "simple.op");
    assert_eq!(
        attrs_map(&rs.resource.as_ref().unwrap().attributes).get("service.name"),
        Some(&ProtoValue::StringValue("json-svc".to_owned()))
    );
    assert_eq!(ss.scope.as_ref().unwrap().name, "simple.scope");
    assert_eq!(ss.scope.as_ref().unwrap().version, "0.1.0");
    assert_eq!(sp.kind, span::SpanKind::Producer as i32);
    let json_status = sp.status.as_ref().unwrap();
    assert_eq!(json_status.code, status::StatusCode::Ok as i32);
    assert!(json_status.message.is_empty());
    assert_eq!(
        attrs_map(&sp.attributes).get("mode"),
        Some(&ProtoValue::StringValue("dispatcher".to_owned()))
    );
    drop(srv);

    // 2. OTLP gRPC configured with OTEL_* environment variables only
    let grpc_collector = MockCollector::start(CollectorProto::Grpc);
    let srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .env("OTEL_TRACES_EXPORTER", "otlp")
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
        .env(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            &format!("http://{}", grpc_collector.addr),
        )
        .env("OTEL_EXPORTER_OTLP_TRACES_COMPRESSION", "gzip")
        .env("OTEL_SERVICE_NAME", "grpc-env-svc")
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .spawn();
    let resp = get(srv.addr, "/export-one");
    assert_eq!(resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(resp.body_string(), "one-ok");
    let exports = wait_spans(&srv, &grpc_collector, 2);
    assert_eq!(
        exports[0].path,
        "/opentelemetry.proto.collector.trace.v1.TraceService/Export"
    );
    assert_eq!(
        exports[0]
            .headers
            .get("grpc-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let (rs, _, sp) = find_span(&exports, "simple.op");
    assert_eq!(
        attrs_map(&rs.resource.as_ref().unwrap().attributes).get("service.name"),
        Some(&ProtoValue::StringValue("grpc-env-svc".to_owned()))
    );
    let grpc_status = sp.status.as_ref().unwrap();
    assert_eq!(grpc_status.code, status::StatusCode::Ok as i32);
    assert!(grpc_status.message.is_empty());
    assert_eq!(
        attrs_map(&sp.attributes).get("mode"),
        Some(&ProtoValue::StringValue("dispatcher".to_owned()))
    );
}

#[test]
fn otel_toml_headers_override_env_headers_on_collision() {
    struct Case {
        name: &'static str,
        collector_proto: CollectorProto,
        protocol: &'static str,
    }
    let cases = [
        Case {
            name: "http/protobuf",
            collector_proto: CollectorProto::Http,
            protocol: "http/protobuf",
        },
        Case {
            name: "grpc",
            collector_proto: CollectorProto::Grpc,
            protocol: "grpc",
        },
    ];

    for case in cases {
        let collector = MockCollector::start(case.collector_proto);
        let srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
            .env("OTEL_BSP_SCHEDULE_DELAY", "100")
            .env(
                "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
                "x-shared=from-env,x-env-only=from-env",
            )
            .toml(&format!(
                "[otel]\nendpoint = \"http://{}\"\nprotocol = \"{}\"\n\
                 [otel.headers]\nx-shared = \"from-toml\"\nx-toml-only = \"100%safe\"\n",
                collector.addr, case.protocol
            ))
            .spawn();
        let resp = get(srv.addr, "/export-one");
        assert_eq!(resp.status(), 200, "{}: {}", case.name, diagnostics(&srv));
        let exports = wait_spans(&srv, &collector, 2);
        let headers = &exports[0].headers;
        assert_eq!(
            headers.get("x-shared").and_then(|v| v.to_str().ok()),
            Some("from-toml"),
            "{}",
            case.name
        );
        assert_eq!(
            headers.get("x-env-only").and_then(|v| v.to_str().ok()),
            Some("from-env"),
            "{}",
            case.name
        );
        assert_eq!(
            headers.get("x-toml-only").and_then(|v| v.to_str().ok()),
            Some("100%safe"),
            "{}",
            case.name
        );
    }
}

#[test]
fn otel_classic_mode_and_shutdown_flush() {
    let collector = MockCollector::start(CollectorProto::Http);
    let mut srv = Spawn::http(Mode::Classic, fixture("otel/classic.php"))
        .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
        .toml(&format!(
            "[otel]\nendpoint = \"http://{}\"\nservice_name = \"classic-svc\"\n",
            collector.addr
        ))
        .spawn();

    let resp = get(srv.addr, "/");
    assert_eq!(resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(resp.body_string(), "ok");
    assert_eq!(
        collector.span_count(),
        0,
        "span must wait for batch schedule or shutdown flush"
    );

    let stop_start = Instant::now();
    srv.stop();
    let stop_elapsed = stop_start.elapsed();
    assert!(
        stop_elapsed < Duration::from_secs(10),
        "shutdown took {stop_elapsed:?}"
    );

    let exports = collector.exports();
    assert_eq!(collector.span_count(), 2);
    let (_, _, sp) = find_span(&exports, "classic.op");
    assert_eq!(sp.kind, span::SpanKind::Server as i32);
    let classic_status = sp.status.as_ref().unwrap();
    assert_eq!(classic_status.code, status::StatusCode::Ok as i32);
    assert!(classic_status.message.is_empty());
    assert_eq!(
        attrs_map(&sp.attributes).get("mode"),
        Some(&ProtoValue::StringValue("classic".to_owned()))
    );
}

fn start_gated_export(collector: &MockCollector, gate: &ExportGate, concurrency: &str) -> Server {
    let srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .env("OTEL_BSP_MAX_QUEUE_SIZE", "3")
        .env("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", "2")
        .env("OTEL_BSP_MAX_CONCURRENT_EXPORTS", concurrency)
        .env("OTEL_BSP_EXPORT_TIMEOUT", "10000")
        .env("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "10000")
        .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
        .observability("[observability.metrics]")
        .toml(&format!(
            "[server]\nstop_timeout_secs = 1\n\
             [otel]\nendpoint = \"http://{}\"\nprotocol = \"http/protobuf\"\n\
             service_name = \"queue-drop-svc\"\n",
            collector.addr
        ))
        .spawn();
    let resp = get(srv.addr, "/export-one");
    assert_eq!(resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(resp.body_string(), "one-ok");
    gate.wait_entered(&srv);
    srv
}

fn fill_queue(collector: &MockCollector, gate: &ExportGate) -> Server {
    let srv = start_gated_export(collector, gate, "1");
    let obs = srv.observability_addr();
    let burst = get(srv.addr, "/export-burst");
    assert_eq!(burst.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(burst.body_string(), "burst-ok");

    // The first export holds both spans from /export-one. The queue accepts
    // three of the five PHP spans and drops the rest and the host span.
    poll(REQ_TIMEOUT, || {
        (scrape(obs).get("rapira_otel_spans_dropped_total").copied() == Some(3)).then_some(())
    })
    .unwrap_or_else(|| {
        let m = scrape(obs);
        panic!(
            "expected 3 dropped spans, got {m:#?}\n{}",
            diagnostics(&srv)
        );
    });

    srv
}

fn wait_for_stop(srv: &mut Server) {
    let status = srv.wait_exit(Duration::from_secs(2));
    assert_exit_code(status, EXIT_OK, srv);
}

#[test]
fn otel_stop_exports_accepted_spans_in_order_when_the_collector_resumes() {
    let (collector, gate) = MockCollector::start_gated(CollectorProto::Http);
    let mut srv = fill_queue(&collector, &gate);
    signal(srv.pid(), libc::SIGQUIT);
    assert!(
        wait_log_contains(&srv, "BatchSpanProcessor.Shutdown", REQ_TIMEOUT),
        "{}",
        diagnostics(&srv)
    );
    gate.release();
    wait_for_stop(&mut srv);
    let log = std::fs::read_to_string(srv.log_file()).expect("read server log");
    assert!(!log.contains("OpenTelemetry shutdown"), "{log}");

    // Shutdown must flush the last span before the scheduled export.
    let exports = collector.exports();
    assert_eq!(exports.len(), 3, "{log}");
    assert_eq!(collector.span_count(), 5, "{log}");
    find_span(&exports[..1], "simple.op");
    find_span(&exports[..1], "GET");
    let (_, burst, _) = find_span(&exports[1..2], "burst.0");
    assert_eq!(burst.spans[0].name, "burst.0");
    assert_eq!(burst.spans[1].name, "burst.1");
    find_span(&exports[2..], "burst.2");
}

fn assert_export_timeout(mut srv: Server) {
    let start = Instant::now();
    signal(srv.pid(), libc::SIGQUIT);
    wait_for_stop(&mut srv);
    let elapsed = start.elapsed();
    let log = std::fs::read_to_string(srv.log_file()).expect("read server log");
    assert!(log.contains("OpenTelemetry shutdown timed out"), "{log}");
    assert!(
        (Duration::from_millis(900)..Duration::from_secs(2)).contains(&elapsed),
        "shutdown took {elapsed:?}\n{log}"
    );
}

#[test]
fn otel_full_queue_counts_drops_and_keeps_the_stop_deadline() {
    let (collector, gate) = MockCollector::start_gated(CollectorProto::Http);
    assert_export_timeout(fill_queue(&collector, &gate));
}

#[test]
fn otel_stop_waits_for_an_in_flight_concurrent_export_with_an_empty_queue() {
    let (collector, gate) = MockCollector::start_gated(CollectorProto::Http);
    assert_export_timeout(start_gated_export(&collector, &gate, "2"));
}
