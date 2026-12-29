//! The `PhpDispatcher`: one call through the intake to PHP, the JSON transcoding, and the PHP reply, stream or status as a connectrpc response or error.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use connectrpc::dispatcher::{RequestStream, StreamingResult, UnaryResult};
use connectrpc::envelope::{HEADER_SIZE, flags};
use connectrpc::http_body::Frame;
use connectrpc::{
    CodecFormat, ConnectError, Dispatcher, EncodedBody, EncodedResponse, EncodedStream,
    MethodDescriptor, MethodKind, Payload, Protocol, RequestContext, Response, http,
};
use futures_util::stream;
use rapira_otel::opentelemetry_sdk::trace::SdkTracer;
use rapira_otel::{Endpoint, SamplerHint};
use rapira_sapi::Addr;
use rapira_sapi::work::{Intake, Unit, now_unix_f64};
use tokio::sync::{mpsc, oneshot};

use crate::call::{Call, CallState, Deadline, Head, Part, Reply, StreamReply, expired};
use crate::otel::GrpcSpan;
use crate::schema::{Method, Schema};

/// Routes the unary and server-streaming methods of the configured services to PHP.
pub(crate) struct PhpDispatcher(pub(crate) Arc<Routes>);

/// Each handler future owns one reference to the shared routes and intake.
pub(crate) struct Routes {
    pub(crate) schema: Arc<Schema>,
    pub(crate) intake: Intake,
    pub(crate) tracer: Option<SdkTracer>,
    pub(crate) sampler_hint: SamplerHint,
    pub(crate) server_addr: Option<Endpoint>,
}

/// Action taken by `serve` after `ConnectRpcService::call` returns a response.
pub(crate) enum ResponseAction {
    /// Call already completed cleanly or needs no per-frame tracking on `ResponseBody`.
    Done,
    /// Deadline expired before the response left `serve`; replace with protocol `DEADLINE_EXCEEDED`.
    ReplaceDeadlineExceeded,
    /// Streaming response started within deadline; continue tracking on `ResponseBody`.
    Stream { has_deadline: bool },
}

/// Action taken by `ResponseBody::poll_frame` after polling the inner body.
pub(crate) enum FrameAction {
    /// Forward the frame untouched.
    Pass,
    /// Deadline expired on this message or terminal boundary; replace body with `DEADLINE_EXCEEDED`.
    ReplaceDeadlineExceeded,
    /// Stream reached its terminal state and finished its span.
    Done,
}

/// Reports whether `frame` carries gRPC trailers, a Connect end-stream envelope, or a gRPC-Web trailer frame.
pub(crate) fn is_terminal_frame(frame: &Frame<Bytes>) -> bool {
    if frame.is_trailers() {
        return true;
    }
    let Some(data) = frame.data_ref() else {
        return false;
    };
    if data.len() < HEADER_SIZE {
        return false;
    }
    if data[0] & (flags::END_STREAM | flags::GRPC_WEB_TRAILER) == 0 {
        return false;
    }
    let payload_len = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
    payload_len == data.len() - HEADER_SIZE
}

#[derive(Clone, Copy)]
enum CallPhase {
    Unattached,
    Attached,
    Final,
    StreamHead,
    Streaming { step_polled: bool },
    StreamEnded { step_polled: bool },
    StreamDroppedEarly,
    Done,
}

/// Shared per-RPC deadline and span state passed through `http::Request` extensions.
#[derive(Clone)]
pub(crate) struct CallSlot(Arc<Mutex<CallSlotInner>>);

struct CallSlotInner {
    deadline: Option<Instant>,
    span: Option<GrpcSpan>,
    phase: CallPhase,
}

struct FrameStep {
    at_boundary: bool,
    stream_ended: bool,
}

impl CallSlot {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(CallSlotInner {
            deadline: None,
            span: None,
            phase: CallPhase::Unattached,
        })))
    }

    pub(crate) fn attach(&self, deadline: Option<Instant>, span: Option<GrpcSpan>) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner.deadline = deadline;
        inner.span = span;
        inner.phase = CallPhase::Attached;
    }

    pub(crate) fn stage_final(&self, failure: Option<&ConnectError>) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = failure
            && let Some(span) = &mut inner.span
        {
            span.set_failure(err);
        }
        inner.phase = CallPhase::Final;
    }

    pub(crate) fn stage_stream_head(&self) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner.phase = CallPhase::StreamHead;
    }

    pub(crate) fn mark_stream_part(&self) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner.phase = CallPhase::Streaming { step_polled: true };
    }

    pub(crate) fn record_stream_end(&self, failure: Option<&ConnectError>) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = failure
            && let Some(span) = &mut inner.span
        {
            span.set_failure(err);
        }
        inner.phase = CallPhase::StreamEnded { step_polled: true };
    }

    fn mark_stream_dropped_early(&self) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(inner.phase, CallPhase::Done) {
            inner.phase = CallPhase::StreamDroppedEarly;
        }
    }

    /// Reconciles deadline and span state once `ConnectRpcService::call` returns a response.
    pub(crate) fn on_response(&self) -> ResponseAction {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match inner.phase {
            CallPhase::Unattached | CallPhase::Done => ResponseAction::Done,
            CallPhase::Final => {
                inner.phase = CallPhase::Done;
                if expired(inner.deadline) {
                    if let Some(span) = inner.span.take() {
                        span.finish_deadline_exceeded();
                    }
                    return ResponseAction::ReplaceDeadlineExceeded;
                }
                if let Some(span) = inner.span.take() {
                    span.finish();
                }
                ResponseAction::Done
            }
            CallPhase::StreamHead => {
                if expired(inner.deadline) {
                    inner.phase = CallPhase::Done;
                    if let Some(span) = inner.span.take() {
                        span.finish_deadline_exceeded();
                    }
                    return ResponseAction::ReplaceDeadlineExceeded;
                }
                let has_deadline = inner.deadline.is_some();
                inner.phase = CallPhase::Streaming { step_polled: false };
                ResponseAction::Stream { has_deadline }
            }
            CallPhase::Attached
            | CallPhase::Streaming { .. }
            | CallPhase::StreamEnded { .. }
            | CallPhase::StreamDroppedEarly => {
                // `service.call` returned a response while the handler future dropped before staging:
                // `connectrpc::with_request_deadline` fired on the wire.
                inner.phase = CallPhase::Done;
                if let Some(span) = inner.span.take() {
                    span.finish_deadline_exceeded();
                }
                ResponseAction::Done
            }
        }
    }

    /// Reconciles streaming deadline and span state after `ResponseBody::poll_frame` yields a frame or EOF.
    pub(crate) fn on_frame(&self, frame: Option<&Frame<Bytes>>, end_stream: bool) -> FrameAction {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let step = match inner.phase {
            CallPhase::StreamDroppedEarly => {
                inner.phase = CallPhase::Done;
                if let Some(span) = inner.span.take() {
                    span.finish_deadline_exceeded();
                }
                return FrameAction::Done;
            }
            CallPhase::Done | CallPhase::Unattached => return FrameAction::Done,
            CallPhase::Streaming { step_polled } => {
                inner.phase = CallPhase::Streaming { step_polled: false };
                FrameStep {
                    at_boundary: step_polled,
                    stream_ended: false,
                }
            }
            CallPhase::StreamEnded { step_polled } => {
                inner.phase = CallPhase::StreamEnded { step_polled: false };
                FrameStep {
                    at_boundary: step_polled || frame.is_some(),
                    stream_ended: true,
                }
            }
            CallPhase::Attached | CallPhase::Final | CallPhase::StreamHead => FrameStep {
                at_boundary: false,
                stream_ended: false,
            },
        };
        if step.at_boundary && expired(inner.deadline) {
            inner.phase = CallPhase::Done;
            if let Some(span) = inner.span.take() {
                span.finish_deadline_exceeded();
            }
            return FrameAction::ReplaceDeadlineExceeded;
        }
        if step.stream_ended && (end_stream || frame.is_none_or(is_terminal_frame)) {
            inner.phase = CallPhase::Done;
            if let Some(span) = inner.span.take() {
                span.finish();
            }
            return FrameAction::Done;
        }
        if frame.is_none() {
            inner.phase = CallPhase::Done;
            drop(inner.span.take());
            return FrameAction::Done;
        }
        FrameAction::Pass
    }

    /// Finishes or cancels any remaining span when `ResponseBody` drops before its inner stream drops.
    pub(crate) fn on_body_drop(&self) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let phase = std::mem::replace(&mut inner.phase, CallPhase::Done);
        if let Some(span) = inner.span.take() {
            match phase {
                CallPhase::StreamDroppedEarly => span.finish_deadline_exceeded(),
                _ => drop(span),
            }
        }
    }
}

impl Dispatcher for PhpDispatcher {
    fn lookup(&self, path: &str) -> Option<MethodDescriptor> {
        self.0
            .schema
            .method(path)
            .map(|m| MethodDescriptor::from_kind(m.kind).with_idempotent(m.idempotent))
    }

    fn call_unary(
        &self,
        path: &str,
        mut ctx: RequestContext,
        request: Payload,
        format: CodecFormat,
    ) -> UnaryResult {
        let Some((path, method)) = self.0.schema.route(path) else {
            return Box::pin(async { Err(ConnectError::unimplemented("unknown method")) });
        };
        let routes = Arc::clone(&self.0);
        let deadline = ctx.deadline();
        let slot = routes.attach_slot(&path, &mut ctx);
        let plain = plain_reply(&ctx);
        // Connect can send a unary request to a streaming method.
        let prepared = if method.kind == MethodKind::Unary {
            request
                .encoded()
                .and_then(|bytes| call(&routes.schema, method, path, &mut ctx, bytes, format))
        } else {
            Err(ConnectError::unimplemented(format!(
                "{path} is a streaming method"
            )))
        };
        let call = match prepared {
            Ok(call) => call,
            Err(err) => {
                if let Some(slot) = &slot {
                    slot.stage_final(Some(&err));
                }
                return Box::pin(async move { Err(err) });
            }
        };
        let (tx, reply) = oneshot::channel();
        let state = Box::new(CallState::new(call, Reply::Unary(tx)));
        Box::pin(async move {
            let result: Result<EncodedResponse, ConnectError> = async {
                let call = state.request();
                let path = Arc::clone(&call.method);
                let protocol = call.protocol;
                routes.submit(state).await?;
                // A closed channel means that PHP lost the call. The drop of this future closes the call for PHP.
                let Ok(reply) = reply.await else {
                    return Err(missing_reply(&path, deadline));
                };
                let message = match reply.outcome {
                    Ok(message) => message,
                    Err(err) => {
                        return Err(err
                            .with_headers(reply.headers)
                            .with_trailers(reply.trailers));
                    }
                };
                let body = encode(&routes.schema, method, &path, format, message, deadline)?;
                let mut response = EncodedResponse::new(EncodedBody::from(body));
                response.headers = reply.headers;
                response.trailers = reply.trailers;
                if plain {
                    response.compress = Some(false);
                }
                // A Connect reply is compressed when the client accepts it, so a cache keys a Connect GET reply on Accept-Encoding. See https://www.rfc-editor.org/rfc/rfc9110#section-12.5.5
                if protocol == Protocol::Connect {
                    response.headers.append(
                        http::header::VARY,
                        http::HeaderValue::from_static("accept-encoding"),
                    );
                }
                Ok(response)
            }
            .await;
            if let Some(slot) = &slot {
                slot.stage_final(result.as_ref().err());
            }
            result
        })
    }

    fn call_server_streaming(
        &self,
        path: &str,
        ctx: RequestContext,
        request: Bytes,
        format: CodecFormat,
    ) -> StreamingResult {
        let Some((path, method)) = self.0.schema.route(path) else {
            return Box::pin(async { Err(ConnectError::unimplemented("unknown method")) });
        };
        Box::pin(Arc::clone(&self.0).server_streaming(method, path, ctx, request, format))
    }

    fn call_client_streaming(
        &self,
        _path: &str,
        _ctx: RequestContext,
        _requests: RequestStream,
        _format: CodecFormat,
    ) -> UnaryResult {
        Box::pin(async { Err(request_stream()) })
    }

    fn call_bidi_streaming(
        &self,
        _path: &str,
        _ctx: RequestContext,
        _requests: RequestStream,
        _format: CodecFormat,
    ) -> StreamingResult {
        Box::pin(async { Err(request_stream()) })
    }
}

/// `lookup` reports no method with a request stream, so connectrpc never calls these handlers.
fn request_stream() -> ConnectError {
    ConnectError::unimplemented("rapira serves unary and server-streaming methods only")
}

/// Most gRPC clients accept gzip on every call. As in grpc-go, a gRPC reply uses gzip only when the request did. See https://github.com/grpc/grpc-go/blob/v1.84.0/server.go#L1408-L1421
fn plain_reply(ctx: &RequestContext) -> bool {
    matches!(ctx.protocol(), Some(Protocol::Grpc | Protocol::GrpcWeb))
        && ctx.header("grpc-encoding").is_none_or(|v| v == "identity")
}

/// Builds the call of one request: its message as binary protobuf, and the request facts that PHP reads. It takes the headers out of `ctx`.
fn call(
    schema: &Schema,
    method: Method,
    path: Arc<str>,
    ctx: &mut RequestContext,
    body: Bytes,
    format: CodecFormat,
) -> Result<Call, ConnectError> {
    let received_at = now_unix_f64();
    let until = ctx.deadline();
    let deadline = until.map(|at| Deadline {
        at,
        unix: received_at + at.saturating_duration_since(Instant::now()).as_secs_f64(),
    });
    let message = match format {
        CodecFormat::Proto => body,
        CodecFormat::Json => schema
            .json_to_proto(&method, &body)
            .map_err(|e| ConnectError::invalid_argument(format!("{e:#}")))?
            .into(),
        _ => {
            return Err(ConnectError::unimplemented(format!(
                "codec {format:?} is not supported"
            )));
        }
    };
    check_deadline(until)?;
    Ok(Call {
        method: path,
        protocol: ctx.protocol().unwrap_or(Protocol::Connect),
        metadata: std::mem::take(ctx.headers_mut()),
        deadline,
        remote: ctx
            .extensions_mut()
            .remove::<Addr>()
            .expect("serve puts an Addr on every connection"),
        tls: ctx.extensions_mut().remove::<Arc<rapira_net::TlsInfo>>(),
        message,
        received_at,
    })
}

// Tokio polls the inner future first. A ready reply can finish conversion after its deadline.
fn check_deadline(until: Option<Instant>) -> Result<(), ConnectError> {
    if expired(until) {
        return Err(ConnectError::deadline_exceeded("request deadline exceeded"));
    }
    Ok(())
}

/// Encodes one output message in the format of the client.
pub fn encode(
    schema: &Schema,
    method: Method,
    path: &str,
    format: CodecFormat,
    message: Bytes,
    until: Option<Instant>,
) -> Result<Bytes, ConnectError> {
    let bytes = if format == CodecFormat::Json {
        schema
            .proto_to_json(&method, &message)
            .map_err(|e| {
                tracing::warn!(target: "grpc", "{path}: the reply does not decode: {e:#}");
                ConnectError::internal("internal error")
            })?
            .into()
    } else {
        message
    };
    check_deadline(until)?;
    Ok(bytes)
}

/// A sender can close because PHP saw the deadline before the IO timer ran.
fn missing_reply(path: &str, until: Option<Instant>) -> ConnectError {
    if let Err(err) = check_deadline(until) {
        return err;
    }
    tracing::warn!(target: "grpc", "{path}: the app lost the call");
    ConnectError::internal("internal error")
}

impl Routes {
    fn attach_slot(&self, path: &Arc<str>, ctx: &mut RequestContext) -> Option<CallSlot> {
        let deadline = ctx.deadline();
        let slot = ctx.extensions().get::<CallSlot>().cloned()?;
        let span = GrpcSpan::start(
            self.tracer.as_ref(),
            self.sampler_hint,
            path,
            ctx,
            self.server_addr.as_ref(),
        );
        if deadline.is_none() && span.is_none() {
            return None;
        }
        slot.attach(deadline, span);
        Some(slot)
    }

    async fn submit(&self, state: Box<CallState>) -> Result<(), ConnectError> {
        let bytes = state.request().message.len();
        self.intake
            .submit(Unit::Dispatcher(state), bytes)
            .await
            .map_err(|e| ConnectError::unavailable(e.to_string()))
    }

    async fn server_streaming(
        self: Arc<Self>,
        method: Method,
        path: Arc<str>,
        mut ctx: RequestContext,
        request: Bytes,
        format: CodecFormat,
    ) -> Result<Response<EncodedStream>, ConnectError> {
        let slot = self.attach_slot(&path, &mut ctx);
        let plain_reply = plain_reply(&ctx);
        match self
            .prepare_stream(method, &path, &mut ctx, request, format)
            .await
        {
            Ok(PreparedStream { head, parts, until }) => {
                if let Some(slot) = &slot {
                    slot.stage_stream_head();
                }
                let body = Body {
                    parts,
                    until,
                    schema: Arc::clone(&self.schema),
                    method,
                    path,
                    format,
                    slot,
                    done: false,
                };
                let mut response = Response::stream(stream::try_unfold(body, Body::next));
                response.headers = head.headers;
                response.trailers = head.trailers;
                if plain_reply {
                    response.compress = Some(false);
                }
                Ok(response)
            }
            Err(err) => {
                if let Some(slot) = &slot {
                    slot.stage_final(Some(&err));
                }
                Err(err)
            }
        }
    }

    async fn prepare_stream(
        &self,
        method: Method,
        path: &Arc<str>,
        ctx: &mut RequestContext,
        request: Bytes,
        format: CodecFormat,
    ) -> Result<PreparedStream, ConnectError> {
        let call = call(&self.schema, method, Arc::clone(path), ctx, request, format)?;
        let until = call.until();
        let (head_tx, head) = oneshot::channel();
        // The channel holds one message. When the buffers of the connection are full, hyper stops the poll of the body, so the generator waits at its yield.
        let (parts_tx, parts) = mpsc::channel(1);
        let reply = StreamReply::new(head_tx, parts_tx);
        self.submit(Box::new(CallState::new(call, Reply::Stream(reply))))
            .await?;
        // This future holds both receivers until the head arrives, so its drop closes the call for PHP.
        let head = head.await.map_err(|_| missing_reply(path, until))??;
        Ok(PreparedStream { head, parts, until })
    }
}

struct PreparedStream {
    head: Head,
    parts: mpsc::Receiver<Part>,
    until: Option<Instant>,
}

/// The body of a streaming response after its head. It holds the parts that PHP sends. Its drop closes the call for PHP.
struct Body {
    parts: mpsc::Receiver<Part>,
    /// PHP can detect an expired deadline before ConnectRPC polls the timer.
    until: Option<Instant>,
    schema: Arc<Schema>,
    method: Method,
    path: Arc<str>,
    format: CodecFormat,
    slot: Option<CallSlot>,
    done: bool,
}

impl Drop for Body {
    fn drop(&mut self) {
        if !self.done
            && self.until.is_some()
            && let Some(slot) = &self.slot
        {
            slot.mark_stream_dropped_early();
        }
    }
}

impl Body {
    /// Returns one message of the response stream, with the body for the next step. Returns None when PHP ended the stream with success. An error ends the stream and drops the body.
    async fn next(mut self) -> Result<Option<(EncodedBody, Self)>, ConnectError> {
        let next = match self.parts.recv().await {
            Some(Part::Message(message)) => encode(
                &self.schema,
                self.method,
                &self.path,
                self.format,
                message,
                self.until,
            )
            .map(Some),
            Some(Part::End) => Ok(None),
            Some(Part::Fail(err)) => Err(err),
            None => Err(missing_reply(&self.path, self.until)),
        };
        if let Ok(Some(message)) = next {
            if self.until.is_some()
                && let Some(slot) = &self.slot
            {
                slot.mark_stream_part();
            }
            return Ok(Some((EncodedBody::from(message), self)));
        }

        let terminal = match check_deadline(self.until) {
            Ok(()) => next.map(|_| None),
            Err(err) => Err(err),
        };
        self.done = true;
        if let Some(slot) = &self.slot {
            slot.record_stream_end(terminal.as_ref().err());
        }
        terminal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buffa_descriptor::DescriptorPool;
    use buffa_descriptor::generated::descriptor::{
        DescriptorProto, FileDescriptorProto, FileDescriptorSet,
    };
    use rapira_sapi::work::Held;
    use std::time::Duration;

    /// A slow reader can leave a complete message or the end of the stream ready after the deadline.
    #[tokio::test]
    async fn a_ready_stream_part_cannot_succeed_after_the_deadline() {
        let pool = DescriptorPool::new(FileDescriptorSet {
            file: vec![FileDescriptorProto {
                name: Some("empty.proto".into()),
                message_type: vec![DescriptorProto {
                    name: Some("Empty".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let empty = pool.message_index("Empty").unwrap();
        let json_plan = crate::json_budget::JsonPlan::new(&pool);
        let schema = Arc::new(Schema {
            pool: Arc::new(pool),
            json_plan,
            methods: Default::default(),
            services: Vec::new(),
        });
        struct Case {
            name: &'static str,
            part: Part,
        }
        for case in [
            Case {
                name: "message",
                part: Part::Message(Bytes::new()),
            },
            Case {
                name: "end of stream",
                part: Part::End,
            },
        ] {
            let (tx, parts) = mpsc::channel(1);
            tx.try_send(case.part).unwrap();
            let body = Body {
                parts,
                until: Some(Instant::now()),
                schema: Arc::clone(&schema),
                method: Method {
                    input: empty,
                    output: empty,
                    idempotent: false,
                    kind: MethodKind::ServerStreaming,
                },
                path: Arc::from("Echo/Watch"),
                format: CodecFormat::Json,
                slot: None,
                done: false,
            };
            let err = body.next().await.err().expect(case.name);
            assert_eq!(
                err.code,
                connectrpc::ErrorCode::DeadlineExceeded,
                "{}",
                case.name
            );
        }

        // A live deadline ending cleanly works without any task-local scope.
        let (tx, parts) = mpsc::channel(1);
        tx.try_send(Part::End).unwrap();
        let live_body = Body {
            parts,
            until: Some(Instant::now() + Duration::from_secs(60)),
            schema,
            method: Method {
                input: empty,
                output: empty,
                idempotent: false,
                kind: MethodKind::ServerStreaming,
            },
            path: Arc::from("Echo/Watch"),
            format: CodecFormat::Json,
            slot: None,
            done: false,
        };
        assert!(live_body.next().await.expect("live End succeeds").is_none());
    }

    #[test]
    fn the_unary_pull_observes_the_deadline_with_its_reply_receiver_open() {
        struct Case {
            name: &'static str,
            until: Option<Instant>,
            cancelled: bool,
        }
        let now = Instant::now();
        let cases = [
            Case {
                name: "no deadline",
                until: None,
                cancelled: false,
            },
            Case {
                name: "live deadline",
                until: Some(now + Duration::from_secs(60)),
                cancelled: false,
            },
            Case {
                name: "expired deadline",
                until: Some(now - Duration::from_millis(1)),
                cancelled: true,
            },
        ];
        for case in cases {
            let req = Call {
                method: Arc::from("rapira.test.v1.EchoService/Echo"),
                protocol: Protocol::Grpc,
                metadata: http::HeaderMap::new(),
                deadline: case.until.map(|at| Deadline { at, unix: 0.0 }),
                remote: Addr::Unix(None),
                tls: None,
                message: Bytes::new(),
                received_at: 0.0,
            };
            let (tx, _receiver) = oneshot::channel();
            let state = CallState::new(req, Reply::Unary(tx));
            assert_eq!(state.cancelled(), case.cancelled, "{}", case.name);
            assert_eq!(state.is_finalized(), case.cancelled, "{}", case.name);
        }
    }

    #[test]
    fn missing_reply_reports_deadline_exceeded_when_expired() {
        use connectrpc::ErrorCode;

        struct Case {
            name: &'static str,
            until: Option<Instant>,
            want: ErrorCode,
        }
        let now = Instant::now();
        for case in [
            Case {
                name: "no deadline",
                until: None,
                want: ErrorCode::Internal,
            },
            Case {
                name: "live deadline",
                until: Some(now + Duration::from_secs(60)),
                want: ErrorCode::Internal,
            },
            Case {
                name: "expired deadline",
                until: Some(now - Duration::from_millis(1)),
                want: ErrorCode::DeadlineExceeded,
            },
        ] {
            assert_eq!(
                missing_reply("Echo/Say", case.until).code,
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn call_slot_finishes_or_overrides_span_status_at_deadline() {
        use connectrpc::ErrorCode;
        use rapira_otel::opentelemetry::trace::TracerProvider as _;
        use rapira_otel::opentelemetry::{InstrumentationScope, Value};
        use rapira_otel::opentelemetry_sdk::error::OTelSdkResult;
        use rapira_otel::opentelemetry_sdk::trace::{
            Sampler, SdkTracerProvider, SpanData, SpanExporter,
        };
        use rapira_otel::opentelemetry_semantic_conventions::trace::{
            ERROR_TYPE, RPC_RESPONSE_STATUS_CODE,
        };

        #[derive(Clone, Debug)]
        struct RecordingExporter {
            exported: Arc<Mutex<Vec<SpanData>>>,
        }

        impl SpanExporter for RecordingExporter {
            async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
                self.exported.lock().unwrap().extend(batch);
                Ok(())
            }
        }

        struct Case {
            name: &'static str,
            expired: bool,
            failure: Option<ErrorCode>,
            want_replace: bool,
            want_span_status: &'static str,
            want_error_type: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "live deadline records OK on response",
                expired: false,
                failure: None,
                want_replace: false,
                want_span_status: "OK",
                want_error_type: None,
            },
            Case {
                name: "live deadline records staged application failure",
                expired: false,
                failure: Some(ErrorCode::NotFound),
                want_replace: false,
                want_span_status: "NOT_FOUND",
                want_error_type: None,
            },
            Case {
                name: "expired deadline overrides staged failure with DEADLINE_EXCEEDED",
                expired: true,
                failure: Some(ErrorCode::NotFound),
                want_replace: true,
                want_span_status: "DEADLINE_EXCEEDED",
                want_error_type: Some("DEADLINE_EXCEEDED"),
            },
        ];

        let path: Arc<str> = Arc::from("Echo/Say");
        for case in cases {
            let exported = Arc::new(Mutex::new(Vec::new()));
            let provider = SdkTracerProvider::builder()
                .with_sampler(Sampler::AlwaysOn)
                .with_simple_exporter(RecordingExporter {
                    exported: Arc::clone(&exported),
                })
                .build();
            let tracer =
                provider.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());
            let now = Instant::now();
            let deadline = if case.expired {
                now - Duration::from_millis(1)
            } else {
                now + Duration::from_secs(60)
            };
            let mut ctx = RequestContext::new(http::HeaderMap::new())
                .with_protocol(Some(Protocol::Grpc))
                .with_deadline(Some(deadline));
            let span = GrpcSpan::start(
                Some(&tracer),
                SamplerHint::AlwaysRecord,
                &path,
                &mut ctx,
                None,
            );
            let failure = case.failure.map(|code| ConnectError::new(code, "boom"));

            let slot = CallSlot::new();
            slot.attach(Some(deadline), span);
            slot.stage_final(failure.as_ref());
            let replaced = matches!(slot.on_response(), ResponseAction::ReplaceDeadlineExceeded);
            let _ = provider.shutdown();

            assert_eq!(replaced, case.want_replace, "{}", case.name);
            let spans = exported.lock().unwrap();
            assert_eq!(spans.len(), 1, "{}", case.name);
            let attr = |key: &str| {
                spans[0]
                    .attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == key)
                    .and_then(|kv| match &kv.value {
                        Value::String(s) => Some(s.as_str()),
                        _ => None,
                    })
            };
            assert_eq!(
                attr(RPC_RESPONSE_STATUS_CODE),
                Some(case.want_span_status),
                "{}",
                case.name
            );
            assert_eq!(attr(ERROR_TYPE), case.want_error_type, "{}", case.name);
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn stream_deadline_timeout_vs_client_cancel_records_distinct_span_status() {
        use connectrpc::handler::FnStreamingHandler;
        use connectrpc::http_body::Body as _;
        use connectrpc::{ConnectRpcBody, ConnectRpcService, DeadlinePolicy, Router};
        use futures_util::StreamExt as _;
        use rapira_otel::opentelemetry::trace::{Status as SpanStatus, TracerProvider as _};
        use rapira_otel::opentelemetry::{InstrumentationScope, Value};
        use rapira_otel::opentelemetry_sdk::error::OTelSdkResult;
        use rapira_otel::opentelemetry_sdk::trace::{
            Sampler, SdkTracerProvider, SpanData, SpanExporter,
        };
        use rapira_otel::opentelemetry_semantic_conventions::trace::{
            ERROR_TYPE, RPC_RESPONSE_STATUS_CODE,
        };
        use std::pin::Pin;
        use tower::Service as _;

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
                name: Some("empty.proto".into()),
                message_type: vec![DescriptorProto {
                    name: Some("Empty".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let empty = pool.message_index("Empty").unwrap();
        let json_plan = crate::json_budget::JsonPlan::new(&pool);
        let schema = Arc::new(Schema {
            pool: Arc::new(pool),
            json_plan,
            methods: Default::default(),
            services: Vec::new(),
        });

        let exported = Arc::new(Mutex::new(Vec::new()));
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_simple_exporter(RecordingExporter(Arc::clone(&exported)))
            .build();
        let tracer =
            provider.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());
        let path: Arc<str> = Arc::from("test.Svc/Watch");

        let held_senders = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new().route_server_stream(
            "test.Svc",
            "Watch",
            FnStreamingHandler::new({
                let schema = Arc::clone(&schema);
                let tracer = tracer.clone();
                let path = Arc::clone(&path);
                let held_senders = Arc::clone(&held_senders);
                move |mut ctx: RequestContext, _req: DescriptorProto| {
                    let schema = Arc::clone(&schema);
                    let tracer = tracer.clone();
                    let path = Arc::clone(&path);
                    let held_senders = Arc::clone(&held_senders);
                    async move {
                        let slot = ctx
                            .extensions()
                            .get::<CallSlot>()
                            .cloned()
                            .expect("CallSlot");
                        let span = GrpcSpan::start(
                            Some(&tracer),
                            SamplerHint::AlwaysRecord,
                            &path,
                            &mut ctx,
                            None,
                        );
                        let until = ctx.deadline();
                        slot.attach(until, span);
                        slot.stage_stream_head();
                        let (tx, parts) = mpsc::channel(1);
                        tx.try_send(Part::Message(Bytes::new())).unwrap();
                        held_senders.lock().unwrap().push(tx);
                        let body = Body {
                            parts,
                            until,
                            schema,
                            method: Method {
                                input: empty,
                                output: empty,
                                idempotent: false,
                                kind: MethodKind::ServerStreaming,
                            },
                            path,
                            format: CodecFormat::Proto,
                            slot: Some(slot),
                            done: false,
                        };
                        let stream = stream::try_unfold(body, Body::next)
                            .map(|res| res.map(|_| DescriptorProto::default()));
                        Ok(Response::stream(stream))
                    }
                }
            }),
        );
        let mut service = ConnectRpcService::new(router).with_deadline_policy(
            DeadlinePolicy::new()
                .with_default_timeout(Duration::from_secs(5))
                .with_enforce_on_streams(true),
        );

        // 1. Mid-stream DeadlineStream timeout drops `Body` during poll while wall-clock Instant has not elapsed.
        let slot = CallSlot::new();
        let mut req = http::Request::builder()
            .method(http::Method::POST)
            .uri("/test.Svc/Watch")
            .header(http::header::CONTENT_TYPE, "application/grpc+proto")
            .body(ConnectRpcBody::Full(
                Bytes::from_static(&[0, 0, 0, 0, 0]).into(),
            ))
            .unwrap();
        req.extensions_mut().insert(slot.clone());
        let resp = service.call(req).await.unwrap();
        assert!(matches!(
            slot.on_response(),
            ResponseAction::Stream { has_deadline: true }
        ));
        let mut resp_body = resp.into_body();
        let first = futures_util::future::poll_fn(|cx| Pin::new(&mut resp_body).poll_frame(cx))
            .await
            .expect("first message")
            .unwrap();
        assert!(first.is_data());
        assert!(matches!(
            slot.on_frame(Some(&first), false),
            FrameAction::Pass
        ));
        let second = futures_util::future::poll_fn(|cx| Pin::new(&mut resp_body).poll_frame(cx))
            .await
            .expect("deadline trailer")
            .unwrap();
        assert!(matches!(
            slot.on_frame(Some(&second), false),
            FrameAction::Done
        ));
        let trailers = second.into_trailers().expect("gRPC trailers");
        assert_eq!(trailers["grpc-status"], "4");

        // 2. Client disconnect runs `on_body_drop()` BEFORE `resp_body` drops `Body`, recording CANCELLED.
        let slot = CallSlot::new();
        let mut req = http::Request::builder()
            .method(http::Method::POST)
            .uri("/test.Svc/Watch")
            .header(http::header::CONTENT_TYPE, "application/grpc+proto")
            .body(ConnectRpcBody::Full(
                Bytes::from_static(&[0, 0, 0, 0, 0]).into(),
            ))
            .unwrap();
        req.extensions_mut().insert(slot.clone());
        let resp = service.call(req).await.unwrap();
        assert!(matches!(
            slot.on_response(),
            ResponseAction::Stream { has_deadline: true }
        ));
        let resp_body = resp.into_body();
        slot.on_body_drop();
        drop(resp_body);
        drop(held_senders);

        let _ = provider.shutdown();
        let spans = exported.lock().unwrap();
        assert_eq!(spans.len(), 2);
        fn attr<'a>(sp: &'a SpanData, key: &str) -> Option<&'a str> {
            sp.attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .and_then(|kv| match &kv.value {
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                })
        }
        assert_eq!(
            attr(&spans[0], RPC_RESPONSE_STATUS_CODE),
            Some("DEADLINE_EXCEEDED")
        );
        assert_eq!(attr(&spans[0], ERROR_TYPE), Some("DEADLINE_EXCEEDED"));
        assert!(matches!(
            &spans[0].status,
            SpanStatus::Error { description } if description.as_ref() == "request deadline exceeded"
        ));
        assert_eq!(attr(&spans[1], RPC_RESPONSE_STATUS_CODE), Some("CANCELLED"));
        assert_eq!(attr(&spans[1], ERROR_TYPE), None);
        assert_eq!(spans[1].status, SpanStatus::Unset);
    }

    #[test]
    fn call_slot_stream_action_and_terminal_frame_detection() {
        use rapira_otel::opentelemetry::InstrumentationScope;
        use rapira_otel::opentelemetry::trace::TracerProvider as _;
        use rapira_otel::opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};

        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .build();
        let tracer =
            provider.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());
        let path: Arc<str> = Arc::from("Echo/Watch");

        // An unattached slot needs no per-frame tracking on ResponseBody.
        assert!(matches!(
            CallSlot::new().on_response(),
            ResponseAction::Done
        ));

        // Untimed stream with a recording span uses span-only stream tracking.
        let mut ctx =
            RequestContext::new(http::HeaderMap::new()).with_protocol(Some(Protocol::Connect));
        let span = GrpcSpan::start(
            Some(&tracer),
            SamplerHint::AlwaysRecord,
            &path,
            &mut ctx,
            None,
        );
        let slot = CallSlot::new();
        slot.attach(None, span);
        slot.stage_stream_head();
        assert!(matches!(
            slot.on_response(),
            ResponseAction::Stream {
                has_deadline: false
            }
        ));
        slot.on_body_drop();

        // Timed stream without a span still tracks deadline boundaries.
        let slot = CallSlot::new();
        slot.attach(Some(Instant::now() + Duration::from_secs(60)), None);
        slot.stage_stream_head();
        assert!(matches!(
            slot.on_response(),
            ResponseAction::Stream { has_deadline: true }
        ));

        // Terminal frame detection covers trailers, Connect END_STREAM, and gRPC-Web trailers only.
        assert!(is_terminal_frame(&Frame::trailers(http::HeaderMap::new())));
        assert!(is_terminal_frame(&Frame::data(Bytes::from_static(
            b"\x02\x00\x00\x00\x02{}"
        ))));
        assert!(is_terminal_frame(&Frame::data(Bytes::from_static(
            b"\x80\x00\x00\x00\x00"
        ))));
        assert!(!is_terminal_frame(&Frame::data(Bytes::from_static(
            b"\x00\x00\x00\x00\x02{}"
        ))));
        assert!(!is_terminal_frame(&Frame::data(Bytes::from_static(
            b"\x01\x00\x00\x00\x02{}"
        ))));
        // Length mismatch rejects raw chained payload segments whose first byte has bit 0x02 or 0x80.
        assert!(!is_terminal_frame(&Frame::data(Bytes::from_static(
            b"\x80\x00\x00\x00\x99abc"
        ))));
        assert!(!is_terminal_frame(&Frame::data(Bytes::from_static(
            b"\x02\x00"
        ))));
    }
}
