//! End-to-end tests for `Rapira\OpenTelemetry\*`, `rapira_otel_spans_dropped_total`, and OTLP exports.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::io::Read as _;
use std::net::{SocketAddr, TcpStream};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use http::{HeaderMap, StatusCode};
use http_body::{Body, Frame};
use http_body_util::BodyExt as _;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoValue;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::trace::v1::{
    ResourceSpans, ScopeSpans, Span, Status, span, status,
};
use prost::Message as _;
use rapira_config::Mode;
use tests::wire::submit;
use tests::{Resp, drain_resp_deadline, fixture, poll, req, server_log};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};

use crate::harness::{Server, Spawn, diagnostics, free_port};

const REQ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum CollectorProto {
    Http,
    Grpc,
}

#[derive(Clone)]
struct CapturedExport {
    path: String,
    headers: HeaderMap,
    request: ExportTraceServiceRequest,
}

enum MockBody {
    Bytes(Option<Bytes>),
    Grpc {
        frame_sent: bool,
        trailers_sent: bool,
    },
}

impl MockBody {
    fn bytes(data: impl Into<Bytes>) -> Self {
        let data = data.into();
        Self::Bytes((!data.is_empty()).then_some(data))
    }

    fn grpc_ok() -> Self {
        Self::Grpc {
            frame_sent: false,
            trailers_sent: false,
        }
    }
}

impl Body for MockBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut *self {
            Self::Bytes(slot) => Poll::Ready(slot.take().map(|b| Ok(Frame::data(b)))),
            Self::Grpc {
                frame_sent,
                trailers_sent,
            } => {
                if !*frame_sent {
                    *frame_sent = true;
                    return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(&[
                        0, 0, 0, 0, 0,
                    ])))));
                }
                if !*trailers_sent {
                    *trailers_sent = true;
                    let mut trailers = HeaderMap::new();
                    trailers.insert("grpc-status", "0".parse().unwrap());
                    return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
                }
                Poll::Ready(None)
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Bytes(slot) => slot.is_none(),
            Self::Grpc {
                frame_sent,
                trailers_sent,
            } => *frame_sent && *trailers_sent,
        }
    }
}

struct GateInner {
    first_entered: AtomicBool,
    entered_tx: watch::Sender<bool>,
    release_rx: watch::Receiver<bool>,
}

struct ExportGate {
    entered_rx: watch::Receiver<bool>,
    release_tx: watch::Sender<bool>,
}

impl ExportGate {
    fn wait_entered(&self, srv: &Server) {
        poll(REQ_TIMEOUT, || (*self.entered_rx.borrow()).then_some(()))
            .unwrap_or_else(|| panic!("collector gate was not entered\n{}", diagnostics(srv)));
    }

    fn release(&self) {
        let _ = self.release_tx.send(true);
    }
}

impl Drop for ExportGate {
    fn drop(&mut self) {
        self.release();
    }
}

struct MockCollector {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedExport>>>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockCollector {
    fn start(proto: CollectorProto) -> Self {
        Self::start_with_gate(proto, None)
    }

    fn start_gated(proto: CollectorProto) -> (Self, ExportGate) {
        let (entered_tx, entered_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        let gate = Arc::new(GateInner {
            first_entered: AtomicBool::new(false),
            entered_tx,
            release_rx,
        });
        (
            Self::start_with_gate(proto, Some(gate)),
            ExportGate {
                entered_rx,
                release_tx,
            },
        )
    }

    fn start_with_gate(proto: CollectorProto, gate: Option<Arc<GateInner>>) -> Self {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_task = Arc::clone(&captured);
        let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("mock-otlp".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("mock otlp runtime");
                rt.block_on(async move {
                    let listener = TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("bind mock otlp listener");
                    let addr = listener.local_addr().expect("mock otlp local addr");
                    addr_tx.send(addr).expect("send mock otlp addr");

                    tokio::pin!(stop_rx);
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            accepted = listener.accept() => {
                                let Ok((stream, _)) = accepted else {
                                    break;
                                };
                                let sink = Arc::clone(&captured_task);
                                let gate = gate.clone();
                                tokio::spawn(async move {
                                    let svc = service_fn(move |req| {
                                        handle_export(proto, req, Arc::clone(&sink), gate.clone())
                                    });
                                    let io = TokioIo::new(stream);
                                    let _ = match proto {
                                        CollectorProto::Http => hyper::server::conn::http1::Builder::new()
                                            .serve_connection(io, svc)
                                            .await,
                                        CollectorProto::Grpc => hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                                            .serve_connection(io, svc)
                                            .await,
                                    };
                                });
                            }
                        }
                    }
                });
            })
            .expect("spawn mock otlp thread");

        let addr = addr_rx.recv().expect("receive mock otlp addr");
        Self {
            addr,
            captured,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    fn exports(&self) -> Vec<CapturedExport> {
        self.captured.lock().unwrap().clone()
    }

    fn span_count(&self) -> usize {
        self.captured
            .lock()
            .unwrap()
            .iter()
            .map(count_request_spans)
            .sum()
    }
}

impl Drop for MockCollector {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn count_request_spans(export: &CapturedExport) -> usize {
    export
        .request
        .resource_spans
        .iter()
        .flat_map(|r| &r.scope_spans)
        .map(|s| s.spans.len())
        .sum()
}

fn decompress(bytes: &[u8], encoding: Option<&str>) -> anyhow::Result<Vec<u8>> {
    match encoding.map(str::trim) {
        None | Some("") | Some("identity") => Ok(bytes.to_vec()),
        Some("gzip") => {
            let mut out = Vec::new();
            GzDecoder::new(bytes).read_to_end(&mut out)?;
            Ok(out)
        }
        Some("zstd") => Ok(zstd::stream::decode_all(bytes)?),
        Some(other) => anyhow::bail!("unsupported encoding `{other}`"),
    }
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/json"))
}

async fn handle_export(
    proto: CollectorProto,
    req: Request<Incoming>,
    captured: Arc<Mutex<Vec<CapturedExport>>>,
    gate: Option<Arc<GateInner>>,
) -> Result<Response<MockBody>, Infallible> {
    let (parts, body) = req.into_parts();
    let collected = match body.collect().await {
        Ok(b) => b.to_bytes(),
        Err(err) => {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(MockBody::bytes(format!("body read error: {err}")))
                .unwrap());
        }
    };

    let decoded = match proto {
        CollectorProto::Http => decode_http_request(&parts.headers, &collected),
        CollectorProto::Grpc => decode_grpc_request(&parts.headers, &collected),
    };

    let request = match decoded {
        Ok(r) => r,
        Err(err) => {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(MockBody::bytes(format!("decode error: {err:#}")))
                .unwrap());
        }
    };

    if let Some(gate) = gate
        && !gate.first_entered.swap(true, Ordering::AcqRel)
    {
        let _ = gate.entered_tx.send(true);
        let mut rx = gate.release_rx.clone();
        let _ = rx.wait_for(|&released| released).await;
    }

    captured.lock().unwrap().push(CapturedExport {
        path: parts.uri.path().to_owned(),
        headers: parts.headers.clone(),
        request,
    });

    let resp = match proto {
        CollectorProto::Http => {
            if is_json_content_type(&parts.headers) {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(MockBody::bytes("{}"))
                    .unwrap()
            } else {
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/x-protobuf")
                    .body(MockBody::bytes(
                        ExportTraceServiceResponse::default().encode_to_vec(),
                    ))
                    .unwrap()
            }
        }
        CollectorProto::Grpc => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/grpc")
            .body(MockBody::grpc_ok())
            .unwrap(),
    };
    Ok(resp)
}

fn decode_http_request(
    headers: &HeaderMap,
    body: &[u8],
) -> anyhow::Result<ExportTraceServiceRequest> {
    let enc = headers
        .get("content-encoding")
        .and_then(|v| v.to_str().ok());
    let raw = decompress(body, enc)?;
    if is_json_content_type(headers) {
        Ok(serde_json::from_slice(&raw)?)
    } else {
        Ok(ExportTraceServiceRequest::decode(raw.as_slice())?)
    }
}

fn decode_grpc_request(
    headers: &HeaderMap,
    body: &[u8],
) -> anyhow::Result<ExportTraceServiceRequest> {
    anyhow::ensure!(body.len() >= 5, "truncated gRPC frame header");
    let compressed = body[0];
    let len = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
    anyhow::ensure!(body.len() >= 5 + len, "truncated gRPC frame payload");
    let payload = &body[5..5 + len];
    let raw = if compressed == 1 {
        let enc = headers.get("grpc-encoding").and_then(|v| v.to_str().ok());
        decompress(payload, enc)?
    } else {
        payload.to_vec()
    };
    Ok(ExportTraceServiceRequest::decode(raw.as_slice())?)
}

fn get(addr: SocketAddr, path: &str) -> Resp {
    let mut rx = submit(addr, req(path)).unwrap_or_else(|e| panic!("GET {path}: {e}"));
    drain_resp_deadline(&mut rx, Instant::now() + REQ_TIMEOUT)
        .unwrap_or_else(|| panic!("GET {path}: no response within {REQ_TIMEOUT:?}"))
}

fn scrape(addr: SocketAddr) -> BTreeMap<String, u64> {
    let resp = get(addr, "/metrics");
    assert_eq!(resp.status(), 200, "{}", resp.body_string());
    tests::metrics::samples(&resp.body_string())
}

fn wait_observability(srv: &Server, addr: SocketAddr) {
    poll(REQ_TIMEOUT, || {
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok()
    })
    .unwrap_or_else(|| panic!("observability did not open\n{}", diagnostics(srv)));
}

fn wait_spans(srv: &Server, collector: &MockCollector, min_spans: usize) -> Vec<CapturedExport> {
    poll(REQ_TIMEOUT, || {
        (collector.span_count() >= min_spans).then(|| collector.exports())
    })
    .unwrap_or_else(|| {
        panic!(
            "expected >= {min_spans} spans, got {}\n{}",
            collector.span_count(),
            diagnostics(srv)
        )
    })
}

fn attrs_map(kvs: &[KeyValue]) -> HashMap<String, ProtoValue> {
    kvs.iter()
        .filter_map(|kv| {
            kv.value
                .as_ref()
                .and_then(|v| v.value.as_ref())
                .map(|val| (kv.key.clone(), val.clone()))
        })
        .collect()
}

fn find_span<'a>(
    exports: &'a [CapturedExport],
    name: &str,
) -> (&'a ResourceSpans, &'a ScopeSpans, &'a Span) {
    for export in exports {
        for rs in &export.request.resource_spans {
            for ss in &rs.scope_spans {
                for sp in &ss.spans {
                    if sp.name == name {
                        return (rs, ss, sp);
                    }
                }
            }
        }
    }
    panic!("span named {name:?} not found in captured exports");
}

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
        let obs = SocketAddr::from(([127, 0, 0, 1], free_port()));
        let mut spawn =
            Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php")).toml(&format!(
                "[observability]\nlisten = \"{obs}\"\n[observability.metrics]\n{}",
                case.extra_toml
            ));
        for &(k, v) in case.env_vars {
            spawn = spawn.env(k, v);
        }
        let srv = spawn.spawn();
        wait_observability(&srv, obs);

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
    let obs = SocketAddr::from(([127, 0, 0, 1], free_port()));

    let srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .json_log()
        .env("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip")
        .env(
            "OTEL_RESOURCE_ATTRIBUTES",
            "service.name=ignored-env,deployment.environment=e2e",
        )
        .env("OTEL_BSP_SCHEDULE_DELAY", "100")
        .toml(&format!(
            "[observability]\nlisten = \"{obs}\"\n[observability.metrics]\n\
             [otel]\nendpoint = \"http://{}\"\nprotocol = \"http/protobuf\"\n\
             service_name = \"rapira-e2e-svc\"\n\
             [otel.headers]\nuser-agent = \"rapira-e2e/1.0\"\nx-literal = \"100%safe\"\n",
            collector.addr
        ))
        .spawn();
    wait_observability(&srv, obs);

    let resp = get(srv.addr, "/export-rich");
    assert_eq!(resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(resp.body_string(), "rich-ok");

    let exports = wait_spans(&srv, &collector, 3);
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
    let exports = wait_spans(&srv, &http_collector, 1);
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
    let exports = wait_spans(&srv, &grpc_collector, 1);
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
    assert_eq!(collector.span_count(), 1);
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

#[test]
fn otel_queue_full_drops_increment_metrics_counter() {
    let (collector, gate) = MockCollector::start_gated(CollectorProto::Http);
    let obs = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("otel/dispatcher.php"))
        .env("OTEL_BSP_MAX_QUEUE_SIZE", "2")
        .env("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", "1")
        .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
        .toml(&format!(
            "[observability]\nlisten = \"{obs}\"\n[observability.metrics]\n\
             [otel]\nendpoint = \"http://{}\"\nprotocol = \"http/protobuf\"\n\
             service_name = \"queue-drop-svc\"\n",
            collector.addr
        ))
        .spawn();
    wait_observability(&srv, obs);

    let resp = get(srv.addr, "/export-one");
    assert_eq!(resp.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(resp.body_string(), "one-ok");
    gate.wait_entered(&srv);

    let burst = get(srv.addr, "/export-burst");
    assert_eq!(burst.status(), 200, "{}", diagnostics(&srv));
    assert_eq!(burst.body_string(), "burst-ok");

    let metrics = scrape(obs);
    assert_eq!(
        metrics.get("rapira_otel_spans_dropped_total").copied(),
        Some(3),
        "{metrics:#?}"
    );

    gate.release();
    srv.stop();
    assert_eq!(collector.span_count(), 3);
}
