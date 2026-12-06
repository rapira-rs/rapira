//! In-process mock OTLP HTTP/gRPC collector and query helpers for OpenTelemetry E2E tests.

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
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::common::v1::any_value::Value as ProtoValue;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message as _;
use tests::wire::submit;
use tests::{Resp, drain_resp_deadline, poll, req};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};

use crate::harness::{Server, diagnostics};

pub(crate) const REQ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub(crate) enum CollectorProto {
    Http,
    Grpc,
}

#[derive(Clone)]
pub(crate) struct CapturedExport {
    pub(crate) path: String,
    pub(crate) headers: HeaderMap,
    pub(crate) request: ExportTraceServiceRequest,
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

pub(crate) struct ExportGate {
    entered_rx: watch::Receiver<bool>,
    release_tx: watch::Sender<bool>,
}

impl ExportGate {
    pub(crate) fn wait_entered(&self, srv: &Server) {
        poll(REQ_TIMEOUT, || (*self.entered_rx.borrow()).then_some(()))
            .unwrap_or_else(|| panic!("collector gate was not entered\n{}", diagnostics(srv)));
    }

    pub(crate) fn release(&self) {
        let _ = self.release_tx.send(true);
    }
}

impl Drop for ExportGate {
    fn drop(&mut self) {
        self.release();
    }
}

pub(crate) struct MockCollector {
    pub(crate) addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedExport>>>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockCollector {
    pub(crate) fn start(proto: CollectorProto) -> Self {
        Self::start_with_gate(proto, None)
    }

    pub(crate) fn start_gated(proto: CollectorProto) -> (Self, ExportGate) {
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

    pub(crate) fn exports(&self) -> Vec<CapturedExport> {
        self.captured.lock().unwrap().clone()
    }

    pub(crate) fn span_count(&self) -> usize {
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

pub(crate) fn send_req(addr: SocketAddr, request: http::Request<Vec<u8>>) -> Resp {
    let uri = request.uri().to_string();
    let mut rx = submit(addr, request).unwrap_or_else(|e| panic!("HTTP {uri}: {e}"));
    drain_resp_deadline(&mut rx, Instant::now() + REQ_TIMEOUT)
        .unwrap_or_else(|| panic!("HTTP {uri}: no response within {REQ_TIMEOUT:?}"))
}

pub(crate) fn get(addr: SocketAddr, path: &str) -> Resp {
    send_req(addr, req(path))
}

pub(crate) fn scrape(addr: SocketAddr) -> BTreeMap<String, u64> {
    let resp = get(addr, "/metrics");
    assert_eq!(resp.status(), 200, "{}", resp.body_string());
    tests::metrics::samples(&resp.body_string())
}

pub(crate) fn wait_observability(srv: &Server, addr: SocketAddr) {
    poll(REQ_TIMEOUT, || {
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok()
    })
    .unwrap_or_else(|| panic!("observability did not open\n{}", diagnostics(srv)));
}

pub(crate) fn wait_spans(
    srv: &Server,
    collector: &MockCollector,
    min_spans: usize,
) -> Vec<CapturedExport> {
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

pub(crate) fn attrs_map(kvs: &[KeyValue]) -> HashMap<String, ProtoValue> {
    kvs.iter()
        .filter_map(|kv| {
            kv.value
                .as_ref()
                .and_then(|v| v.value.as_ref())
                .map(|val| (kv.key.clone(), val.clone()))
        })
        .collect()
}

pub(crate) fn find_span<'a>(
    exports: &'a [CapturedExport],
    name: &str,
) -> (&'a ResourceSpans, &'a ScopeSpans, &'a Span) {
    find_spans(exports, name)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("span named {name:?} not found in captured exports"))
}

pub(crate) fn find_spans<'a>(
    exports: &'a [CapturedExport],
    name: &str,
) -> Vec<(&'a ResourceSpans, &'a ScopeSpans, &'a Span)> {
    let mut out = Vec::new();
    for export in exports {
        for rs in &export.request.resource_spans {
            for ss in &rs.scope_spans {
                for sp in &ss.spans {
                    if sp.name == name {
                        out.push((rs, ss, sp));
                    }
                }
            }
        }
    }
    out
}
