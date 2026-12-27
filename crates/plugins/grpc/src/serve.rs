//! The accept loop, one connectrpc connection per socket, and the drain at the stop.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Result, anyhow};
use bytes::Bytes;
use connectrpc::envelope::HEADER_SIZE;
use connectrpc::http_body::{Body, Frame, SizeHint};
use connectrpc::server::serve_connection;
use connectrpc::service::DEFAULT_MAX_MESSAGE_SIZE;
use connectrpc::{
    Chain, CompressionRegistry, ConnectError, ConnectRpcBody, ConnectRpcService, ConnectionConfig,
    ConnectionInfo, GzipProvider, Limits, Router, http,
};
use connectrpc_health::Status;
use rapira_net::{Connections, Serve};
use rapira_otel::{Endpoint, Otel, SamplerHint};
use rapira_sapi::Addr;
use rapira_sapi::work::Intake;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tower::Service as _;

use crate::Server;
use crate::dispatch::{CallSlot, FrameAction, PhpDispatcher, ResponseAction, Routes};

/// Counts one call in flight until it drops, also when the client leaves first.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn start(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Relaxed);
        Self(Arc::clone(count))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

fn deadline_exceeded_response(
    req_content_type: Option<&http::HeaderValue>,
) -> http::Response<ConnectRpcBody> {
    let mut headers = http::HeaderMap::new();
    if let Some(content_type) = req_content_type {
        headers.insert(http::header::CONTENT_TYPE, content_type.clone());
    }
    ConnectError::deadline_exceeded("request deadline exceeded").into_http_response(&headers)
}

/// Keep the call in the drain count until the transport drops the response body.
struct ResponseBody {
    inner: ConnectRpcBody,
    slot: Option<CallSlot>,
    req_content_type: Option<http::HeaderValue>,
    _call: InFlight,
}

impl Drop for ResponseBody {
    fn drop(&mut self) {
        // Runs before `self.inner` drops `Body`, so client disconnects are distinguishable
        // from `DeadlineStream` dropping `Body` during `poll_frame`.
        if let Some(slot) = self.slot.take() {
            slot.on_body_drop();
        }
    }
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let body = self.get_mut();
        let polled = Pin::new(&mut body.inner).poll_frame(cx);
        let Poll::Ready(opt) = polled else {
            return Poll::Pending;
        };
        let Some(slot) = &body.slot else {
            return Poll::Ready(opt);
        };
        let frame_ref = opt.as_ref().and_then(|res| res.as_ref().ok());
        match slot.on_frame(frame_ref) {
            FrameAction::Pass => Poll::Ready(opt),
            FrameAction::Done => {
                body.slot = None;
                Poll::Ready(opt)
            }
            FrameAction::ReplaceDeadlineExceeded => {
                body.slot = None;
                let content_type = body.req_content_type.take();
                body.inner = deadline_exceeded_response(content_type.as_ref()).into_body();
                Pin::new(&mut body.inner).poll_frame(cx)
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

fn needs_call_slot(has_tracer: bool, has_default_timeout: bool, headers: &http::HeaderMap) -> bool {
    has_tracer
        || has_default_timeout
        || headers.contains_key("grpc-timeout")
        || headers.contains_key("connect-timeout-ms")
}

/// Everything the accept loop hands to a connection, and the drain that follows it.
struct Serving {
    service: ConnectRpcService<Chain<Router, PhpDispatcher>>,
    connection: ConnectionConfig,
    health: watch::Sender<Status>,
    connections: Connections,
    inflight: Arc<AtomicUsize>,
    has_tracer: bool,
    has_default_timeout: bool,
}

impl Serving {
    fn spawn<I>(&self, io: I, info: ConnectionInfo)
    where
        I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut stop = self.health.subscribe();
        let draining = stop.clone();
        let inflight = Arc::clone(&self.inflight);
        let has_tracer = self.has_tracer;
        let has_default_timeout = self.has_default_timeout;
        let mut service = self.service.clone();
        let service = tower::service_fn(move |mut req: http::Request<_>| {
            let http1 = req.version() < http::Version::HTTP_2;
            let draining = draining.clone();
            let counted = InFlight::start(&inflight);
            let (slot, req_content_type) =
                if needs_call_slot(has_tracer, has_default_timeout, req.headers()) {
                    let slot = CallSlot::new();
                    let content_type = req.headers().get(http::header::CONTENT_TYPE).cloned();
                    req.extensions_mut().insert(slot.clone());
                    (Some(slot), content_type)
                } else {
                    (None, None)
                };
            let call = service.call(req);
            async move {
                let mut response = call.await?;
                let mut stream_slot = None;
                let mut stream_content_type = None;
                if let Some(slot) = slot {
                    match slot.on_response() {
                        ResponseAction::Done => {}
                        ResponseAction::ReplaceDeadlineExceeded => {
                            response = deadline_exceeded_response(req_content_type.as_ref());
                        }
                        ResponseAction::Stream => {
                            stream_slot = Some(slot);
                            stream_content_type = req_content_type;
                        }
                    }
                }
                status_in_trailers(response.headers_mut());
                if http1 && *draining.borrow() == Status::NotServing {
                    response.headers_mut().insert(
                        http::header::CONNECTION,
                        http::HeaderValue::from_static("close"),
                    );
                }
                Ok::<_, Infallible>(response.map(|inner| ResponseBody {
                    inner,
                    slot: stream_slot,
                    req_content_type: stream_content_type,
                    _call: counted,
                }))
            }
        });
        let connection = serve_connection(io, info, service, self.connection.clone(), async move {
            let _ = stop.changed().await;
        });
        self.connections.spawn(async move {
            let closed = connection.await;
            tracing::debug!(target: "grpc", "connection closed: {:?}", closed.reason());
        });
    }

    /// Waits for the open connections after the listener stops or fails.
    async fn drain(self, run: Result<()>, grace: Duration) -> Result<()> {
        self.health.send_replace(Status::NotServing);
        drop(self.health);
        tracing::info!(target: "grpc", "draining open connections");
        let drained = self.connections.drain(grace).await;
        let cut = self.inflight.load(Relaxed);
        let drain_err = (!drained && cut > 0).then(|| {
            anyhow!("grpc drain timed out after {grace:?}; {cut} call(s) in flight were cut")
        });
        if let Err(err) = run {
            if let Some(drain_err) = drain_err {
                tracing::warn!(target: "grpc", "{drain_err}");
            }
            return Err(err);
        }
        if let Some(drain_err) = drain_err {
            return Err(drain_err);
        }
        tracing::info!(target: "grpc", "drained cleanly; accept loop stopped");
        Ok(())
    }
}

impl Serve for Serving {
    fn spawn_tcp(&self, stream: std::net::TcpStream, peer: std::net::SocketAddr) {
        match tokio::net::TcpStream::from_std(stream) {
            Ok(stream) => {
                let mut info = ConnectionInfo::new().with_peer_addr(peer);
                info.extensions_mut().insert(Addr::Inet(peer));
                info.extensions_mut().insert(Endpoint::from_addr(peer));
                self.spawn(stream, info);
            }
            Err(e) => {
                tracing::debug!(target: "grpc", "registering tcp connection from {peer}: {e}");
            }
        }
    }

    fn spawn_unix(&self, stream: std::os::unix::net::UnixStream, peer: Option<std::path::PathBuf>) {
        match tokio::net::UnixStream::from_std(stream) {
            Ok(stream) => {
                let mut info = ConnectionInfo::new();
                info.extensions_mut().insert(Addr::Unix(peer));
                self.spawn(stream, info);
            }
            Err(e) => tracing::debug!(target: "grpc", "registering unix connection: {e}"),
        }
    }
}

/// A gRPC error carries its whole status in the trailers. connectrpc also copies the code and the message into the head. A client that takes the status from the head, such as tonic, then drops the details and the trailers. See https://github.com/connectrpc/connect-rust/issues/286. Only that copy puts these fields in a head, because PHP cannot set a `grpc-` field.
fn status_in_trailers(headers: &mut http::HeaderMap) {
    const GRPC_STATUS: http::HeaderName = http::HeaderName::from_static("grpc-status");
    if headers.remove(&GRPC_STATUS).is_some() {
        headers.remove("grpc-message");
    }
}

pub(crate) async fn serve(
    server: Server,
    intake: Intake,
    otel: Option<Arc<Otel>>,
    stop: watch::Receiver<bool>,
    drain_grace: Duration,
) -> Result<()> {
    let inflight = Arc::new(AtomicUsize::new(0));
    let has_tracer = otel.is_some();
    let has_default_timeout = server.deadlines.default_timeout().is_some();
    let dispatcher = PhpDispatcher(Arc::new(Routes {
        schema: server.schema,
        intake,
        tracer: otel.as_deref().map(Otel::tracer),
        sampler_hint: otel
            .as_deref()
            .map_or(SamplerHint::NeverRecord, Otel::sampler_hint),
        server_addr: match server.listener.addr() {
            rapira_net::ListenAddr::Tcp(sa) => Some(Endpoint::from_addr(*sa)),
            rapira_net::ListenAddr::Unix(_) => None,
        },
    }));
    // The plugin routes come first, so a configured service cannot hide health or reflection.
    let mut service = ConnectRpcService::new(Chain(server.router, dispatcher))
        // Only the wire limit includes the envelope. ConnectRPC checks the message size separately.
        .with_limits(
            Limits::default().with_max_request_body_size(DEFAULT_MAX_MESSAGE_SIZE + HEADER_SIZE),
        )
        .with_deadline_policy(server.deadlines)
        // The default registry offers every codec that the build compiles, zstd included.
        // The default policy compresses a reply of 1 KiB or more for a client that accepts gzip. The dispatcher turns it off per reply.
        .with_compression(CompressionRegistry::new().register(GzipProvider::default()));
    // The chain applies to PHP, health, reflection and unknown RPC paths.
    for interceptor in server.interceptors {
        service = service.with_interceptor_arc(interceptor);
    }
    let serving = Serving {
        service,
        connection: server.connection,
        health: server.health,
        connections: Connections::default(),
        inflight,
        has_tracer,
        has_default_timeout,
    };
    let run = server.listener.run(stop, &serving).await;
    serving.drain(run, drain_grace).await
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;

    use buffa_descriptor::DescriptorPool;
    use rapira_sapi::queue::PoolQueue;

    use super::*;
    use crate::schema::Schema;

    fn test_serving(router: Router) -> (Serving, watch::Receiver<Status>, Arc<AtomicUsize>) {
        let (_queue, intake) = PoolQueue::new();
        let pool = DescriptorPool::decode(&[]).expect("empty descriptor pool");
        let json_plan = crate::json_budget::JsonPlan::new(&pool);
        let schema = Arc::new(Schema {
            pool: Arc::new(pool),
            json_plan,
            methods: HashMap::new(),
            services: Vec::new(),
        });
        let inflight = Arc::new(AtomicUsize::new(0));
        let dispatcher = PhpDispatcher(Arc::new(Routes {
            schema,
            intake,
            tracer: None,
            sampler_hint: SamplerHint::NeverRecord,
            server_addr: None,
        }));
        let service = ConnectRpcService::new(Chain(router, dispatcher));
        let (health_tx, health_rx) = watch::channel(Status::Serving);
        let serving = Serving {
            service,
            connection: ConnectionConfig::default(),
            health: health_tx,
            connections: Connections::default(),
            inflight: Arc::clone(&inflight),
            has_tracer: false,
            has_default_timeout: true,
        };
        (serving, health_rx, inflight)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn drain_runs_after_listener_error_and_preserves_primary_error() {
        struct Case {
            name: &'static str,
            run_err: Option<&'static str>,
            connection_finishes: bool,
            want_err_contains: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "clean stop drains active connection and returns Ok",
                run_err: None,
                connection_finishes: true,
                want_err_contains: None,
            },
            Case {
                name: "listener error drains active connection before returning listener error",
                run_err: Some("listener failed"),
                connection_finishes: true,
                want_err_contains: Some("listener failed"),
            },
            Case {
                name: "listener error with stuck inflight call drains for grace and returns listener error",
                run_err: Some("listener failed"),
                connection_finishes: false,
                want_err_contains: Some("listener failed"),
            },
            Case {
                name: "clean stop with stuck inflight call returns drain timeout error",
                run_err: None,
                connection_finishes: false,
                want_err_contains: Some("grpc drain timed out"),
            },
        ];

        for case in cases {
            let (serving, mut health_rx, inflight) = test_serving(Router::new());
            let finished = Arc::new(AtomicBool::new(false));
            let finished_clone = Arc::clone(&finished);
            let inflight_clone = Arc::clone(&inflight);
            let mut conn_health = health_rx.clone();
            let finishes = case.connection_finishes;
            serving.connections.spawn(async move {
                let _guard = InFlight::start(&inflight_clone);
                if finishes {
                    let _ = conn_health.wait_for(|&s| s == Status::NotServing).await;
                    finished_clone.store(true, Relaxed);
                } else {
                    std::future::pending::<()>().await;
                }
            });
            tokio::task::yield_now().await;

            let run = match case.run_err {
                Some(msg) => Err(anyhow!(msg)),
                None => Ok(()),
            };
            let got = serving.drain(run, Duration::from_millis(30)).await;
            assert_eq!(
                *health_rx.borrow_and_update(),
                Status::NotServing,
                "{}",
                case.name
            );
            assert_eq!(
                finished.load(Relaxed),
                case.connection_finishes,
                "{}",
                case.name
            );
            match case.want_err_contains {
                None => assert!(got.is_ok(), "{}: got={got:?}", case.name),
                Some(needle) => {
                    let msg = format!("{:#}", got.expect_err(case.name));
                    assert!(msg.contains(needle), "{}: msg={msg}", case.name);
                }
            }
        }
    }

    struct MemStream {
        rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl MemStream {
        fn pair() -> (Self, Self) {
            let (a_tx, b_rx) = tokio::sync::mpsc::unbounded_channel();
            let (b_tx, a_rx) = tokio::sync::mpsc::unbounded_channel();
            (
                Self {
                    rx: a_rx,
                    tx: Some(a_tx),
                    buf: Vec::new(),
                    pos: 0,
                },
                Self {
                    rx: b_rx,
                    tx: Some(b_tx),
                    buf: Vec::new(),
                    pos: 0,
                },
            )
        }
    }

    impl AsyncRead for MemStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            dst: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            while self.pos == self.buf.len() {
                match self.rx.poll_recv(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(None) => return Poll::Ready(Ok(())),
                    Poll::Ready(Some(chunk)) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                }
            }
            let n = dst.remaining().min(self.buf.len() - self.pos);
            dst.put_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for MemStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let Some(tx) = &self.tx else {
                return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
            };
            if tx.send(buf.to_vec()).is_err() {
                return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
            }
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.tx = None;
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn expired_reply_is_replaced_with_protocol_deadline_error() {
        use std::time::Instant;

        use buffa_descriptor::generated::descriptor::DescriptorProto;
        use connectrpc::handler::{FnHandler, FnStreamingHandler};
        use connectrpc::{RequestContext, Response};

        let make_router = || {
            Router::new()
                .route(
                    "test.Svc",
                    "Unary",
                    FnHandler::new(|ctx: RequestContext, _req: DescriptorProto| async move {
                        let slot = ctx.extensions().get::<CallSlot>().expect("CallSlot");
                        slot.attach(Some(Instant::now() - Duration::from_millis(1)), None);
                        slot.stage_final(None);
                        Ok(Response::new(DescriptorProto::default()))
                    }),
                )
                .route_server_stream(
                    "test.Svc",
                    "Stream",
                    FnStreamingHandler::new(
                        |ctx: RequestContext, _req: DescriptorProto| async move {
                            let slot = ctx
                                .extensions()
                                .get::<CallSlot>()
                                .cloned()
                                .expect("CallSlot");
                            slot.attach(Some(Instant::now() + Duration::from_secs(60)), None);
                            slot.stage_stream_head();
                            let parts = futures_util::stream::once(async move {
                                slot.attach(Some(Instant::now() - Duration::from_millis(1)), None);
                                slot.mark_stream_part();
                                Ok(DescriptorProto::default())
                            });
                            Ok(Response::stream(parts))
                        },
                    ),
                )
        };

        struct Case {
            name: &'static str,
            path: &'static str,
            content_type: &'static str,
            body: &'static [u8],
            want_status: &'static str,
            want_body_contains: &'static str,
            forbid_head_contains: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "Connect unary late expiry returns HTTP 504 JSON",
                path: "/test.Svc/Unary",
                content_type: "application/proto",
                body: b"",
                want_status: "HTTP/1.1 504",
                want_body_contains: "\"code\":\"deadline_exceeded\"",
                forbid_head_contains: None,
            },
            Case {
                name: "gRPC-Web unary late expiry returns status 4 trailer frame",
                path: "/test.Svc/Unary",
                content_type: "application/grpc-web+proto",
                body: &[0, 0, 0, 0, 0],
                want_status: "HTTP/1.1 200",
                want_body_contains: "grpc-status: 4\r\n",
                forbid_head_contains: Some("grpc-status:"),
            },
            Case {
                name: "gRPC-Web streaming mid-stream expiry returns status 4 trailer frame",
                path: "/test.Svc/Stream",
                content_type: "application/grpc-web+proto",
                body: &[0, 0, 0, 0, 0],
                want_status: "HTTP/1.1 200",
                want_body_contains: "grpc-status: 4\r\n",
                forbid_head_contains: Some("grpc-status:"),
            },
            Case {
                name: "Connect streaming mid-stream expiry returns end-stream error envelope",
                path: "/test.Svc/Stream",
                content_type: "application/connect+proto",
                body: &[0, 0, 0, 0, 0],
                want_status: "HTTP/1.1 200",
                want_body_contains: "\"code\":\"deadline_exceeded\"",
                forbid_head_contains: None,
            },
        ];

        for case in cases {
            let (serving, _health, _inflight) = test_serving(make_router());
            let (server_io, mut client_io) = MemStream::pair();
            serving.spawn(server_io, ConnectionInfo::new());

            let mut req = format!(
                "POST {} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                case.path,
                case.content_type,
                case.body.len()
            )
            .into_bytes();
            req.extend_from_slice(case.body);
            client_io.tx.as_ref().unwrap().send(req).unwrap();

            let mut raw = Vec::new();
            while let Some(chunk) = client_io.rx.recv().await {
                raw.extend_from_slice(&chunk);
            }
            let text = String::from_utf8_lossy(&raw);
            let (head, body) = text
                .split_once("\r\n\r\n")
                .unwrap_or_else(|| panic!("{}: invalid HTTP response: {text:?}", case.name));
            assert!(
                head.starts_with(case.want_status),
                "{}: head={head:?}",
                case.name
            );
            if let Some(forbidden) = case.forbid_head_contains {
                assert!(
                    !head.to_ascii_lowercase().contains(forbidden),
                    "{}: unexpected header in {head:?}",
                    case.name
                );
            }
            assert!(
                body.contains(case.want_body_contains),
                "{}: body={body:?}",
                case.name
            );
            serving.drain(Ok(()), Duration::from_secs(1)).await.unwrap();
        }

        // gRPC delivers status in HTTP/2 trailing HEADERS (Frame::trailers).
        let (mut serving, _health, inflight) = test_serving(make_router());
        let slot = CallSlot::new();
        let mut req = http::Request::builder()
            .method(http::Method::POST)
            .uri("/test.Svc/Stream")
            .header(http::header::CONTENT_TYPE, "application/grpc+proto")
            .body(connectrpc::ConnectRpcBody::Full(
                Bytes::from_static(&[0, 0, 0, 0, 0]).into(),
            ))
            .unwrap();
        req.extensions_mut().insert(slot.clone());
        let response = serving.service.call(req).await.unwrap();
        assert!(matches!(slot.on_response(), ResponseAction::Stream));
        let mut body = ResponseBody {
            inner: response.into_body(),
            slot: Some(slot),
            req_content_type: Some(http::HeaderValue::from_static("application/grpc+proto")),
            _call: InFlight::start(&inflight),
        };
        let frame = futures_util::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .expect("trailer frame")
            .unwrap();
        let trailers = frame.into_trailers().expect("gRPC Frame::trailers");
        assert_eq!(trailers["grpc-status"], "4");
        assert!(
            futures_util::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
                .await
                .is_none()
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn wire_timeout_records_deadline_exceeded_even_before_wall_clock_advances() {
        use std::sync::Mutex;

        use buffa_descriptor::generated::descriptor::{
            DescriptorProto, FileDescriptorProto, FileDescriptorSet, MethodDescriptorProto,
            ServiceDescriptorProto,
        };
        use connectrpc::{DeadlinePolicy, MethodKind};
        use rapira_otel::opentelemetry::trace::{Status as SpanStatus, TracerProvider as _};
        use rapira_otel::opentelemetry::{InstrumentationScope, Value};
        use rapira_otel::opentelemetry_sdk::error::OTelSdkResult;
        use rapira_otel::opentelemetry_sdk::trace::{
            Sampler, SdkTracerProvider, SpanData, SpanExporter,
        };
        use rapira_otel::opentelemetry_semantic_conventions::trace::{
            ERROR_TYPE, RPC_RESPONSE_STATUS_CODE,
        };

        use crate::schema::Method;

        #[derive(Clone, Debug)]
        struct RecordingExporter(Arc<Mutex<Vec<SpanData>>>);

        impl SpanExporter for RecordingExporter {
            async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
                self.0.lock().unwrap().extend(batch);
                Ok(())
            }
        }

        let pool = DescriptorPool::new(FileDescriptorSet {
            file: vec![FileDescriptorProto {
                name: Some("echo.proto".into()),
                package: Some("test.v1".into()),
                message_type: vec![DescriptorProto {
                    name: Some("Empty".into()),
                    ..Default::default()
                }],
                service: vec![ServiceDescriptorProto {
                    name: Some("Svc".into()),
                    method: vec![
                        MethodDescriptorProto {
                            name: Some("Unary".into()),
                            input_type: Some(".test.v1.Empty".into()),
                            output_type: Some(".test.v1.Empty".into()),
                            ..Default::default()
                        },
                        MethodDescriptorProto {
                            name: Some("Watch".into()),
                            input_type: Some(".test.v1.Empty".into()),
                            output_type: Some(".test.v1.Empty".into()),
                            server_streaming: Some(true),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let empty = pool.message_index("test.v1.Empty").unwrap();
        let json_plan = crate::json_budget::JsonPlan::new(&pool);
        let mut methods = HashMap::new();
        methods.insert(
            Arc::from("test.v1.Svc/Unary"),
            Method {
                input: empty,
                output: empty,
                idempotent: false,
                kind: MethodKind::Unary,
            },
        );
        methods.insert(
            Arc::from("test.v1.Svc/Watch"),
            Method {
                input: empty,
                output: empty,
                idempotent: false,
                kind: MethodKind::ServerStreaming,
            },
        );
        let schema = Arc::new(Schema {
            pool: Arc::new(pool),
            json_plan,
            methods,
            services: Vec::new(),
        });

        let exported = Arc::new(Mutex::new(Vec::new()));
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_simple_exporter(RecordingExporter(Arc::clone(&exported)))
            .build();
        let tracer =
            provider.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());

        let (_queue, intake) = PoolQueue::new();
        let dispatcher = PhpDispatcher(Arc::new(Routes {
            schema,
            intake,
            tracer: Some(tracer),
            sampler_hint: SamplerHint::AlwaysRecord,
            server_addr: None,
        }));
        let mut service = ConnectRpcService::new(Chain(Router::new(), dispatcher))
            .with_deadline_policy(
                DeadlinePolicy::new()
                    .with_default_timeout(Duration::from_secs(5))
                    .with_enforce_on_streams(true),
            );

        // Both unary and stream-head wire timeouts fire under Tokio's paused clock while
        // wall-clock `std::time::Instant` has not reached the 5 s deadline.
        for path in ["/test.v1.Svc/Unary", "/test.v1.Svc/Watch"] {
            let slot = CallSlot::new();
            let mut req = http::Request::builder()
                .method(http::Method::POST)
                .uri(path)
                .header(http::header::CONTENT_TYPE, "application/grpc+proto")
                .body(ConnectRpcBody::Full(
                    Bytes::from_static(&[0, 0, 0, 0, 0]).into(),
                ))
                .unwrap();
            req.extensions_mut().insert(Addr::Unix(None));
            req.extensions_mut().insert(slot.clone());
            let resp = service.call(req).await.unwrap();
            assert_eq!(resp.headers()["grpc-status"], "4", "{path}");
            assert!(matches!(slot.on_response(), ResponseAction::Done), "{path}");
        }

        let _ = provider.shutdown();
        let spans = exported.lock().unwrap();
        assert_eq!(spans.len(), 2, "expected unary and stream-head spans");
        for sp in spans.iter() {
            let attr = |key: &str| {
                sp.attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == key)
                    .and_then(|kv| match &kv.value {
                        Value::String(s) => Some(s.as_str()),
                        _ => None,
                    })
            };
            assert_eq!(
                attr(RPC_RESPONSE_STATUS_CODE),
                Some("DEADLINE_EXCEEDED"),
                "span {}",
                sp.name
            );
            assert_eq!(
                attr(ERROR_TYPE),
                Some("DEADLINE_EXCEEDED"),
                "span {}",
                sp.name
            );
            assert!(
                matches!(&sp.status, SpanStatus::Error { description } if description.as_ref() == "request deadline exceeded"),
                "span {} status {:?}",
                sp.name,
                sp.status
            );
        }
    }
}
