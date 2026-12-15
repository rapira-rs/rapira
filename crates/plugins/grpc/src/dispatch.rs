//! The `PhpDispatcher`: one call through the intake to PHP, the JSON transcoding, and the PHP reply, stream or status as a connectrpc response or error.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use connectrpc::dispatcher::{RequestStream, StreamingResult, UnaryResult};
use connectrpc::{
    CodecFormat, ConnectError, Dispatcher, EncodedBody, EncodedResponse, EncodedStream,
    MethodDescriptor, MethodKind, Payload, Protocol, RequestContext, Response, http,
};
use futures_util::stream;
use rapira_otel::opentelemetry_sdk::trace::SdkTracer;
use rapira_sapi::Addr;
use rapira_sapi::work::{Intake, Unit, now_unix_f64};
use tokio::sync::{mpsc, oneshot};

use crate::call::{Call, CallState, Deadline, Head, Part, Reply, StreamReply, expired};
use crate::otel::{GrpcSpan, ServerEndpoint};
use crate::schema::{Method, Schema};

/// Routes the unary and server-streaming methods of the configured services to PHP.
pub(crate) struct PhpDispatcher(pub(crate) Arc<Routes>);

/// Each handler future owns one reference to the shared routes and intake.
pub(crate) struct Routes {
    pub(crate) schema: Arc<Schema>,
    pub(crate) intake: Intake,
    pub(crate) tracer: Option<SdkTracer>,
    pub(crate) server_addr: Option<ServerEndpoint>,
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
        let span = GrpcSpan::start(
            routes.tracer.as_ref(),
            &path,
            &mut ctx,
            routes.server_addr.as_ref(),
        )
        .map(Box::new);
        let deadline = ctx.deadline();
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
                return Box::pin(async move {
                    TimedReply::stage(deadline, span, Some(&err));
                    Err(err)
                });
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
            TimedReply::stage(deadline, span, result.as_ref().err());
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

pub(crate) struct TimedReply {
    deadline: Instant,
    span: Option<Box<GrpcSpan>>,
}

tokio::task_local! {
    pub(crate) static TIMED_REPLY: RefCell<Option<TimedReply>>;
}

impl TimedReply {
    // ConnectRPC still has to build the head, compress the message or encode the trailers.
    pub(crate) fn stage(
        until: Option<Instant>,
        mut span: Option<Box<GrpcSpan>>,
        failure: Option<&ConnectError>,
    ) {
        if let Some(err) = failure
            && let Some(span) = &mut span
        {
            span.set_failure(err);
        }
        if let Some(deadline) = until {
            TIMED_REPLY.with(|reply| *reply.borrow_mut() = Some(Self { deadline, span }));
        } else if let Some(span) = span {
            span.finish();
        }
    }

    pub(crate) fn finish(self) -> Result<(), ConnectError> {
        // On expiry, GrpcSpan::drop records DEADLINE_EXCEEDED and replaces the pending status.
        check_deadline(Some(self.deadline))?;
        if let Some(span) = self.span {
            span.finish();
        }
        Ok(())
    }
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
        let span = GrpcSpan::start(
            self.tracer.as_ref(),
            &path,
            &mut ctx,
            self.server_addr.as_ref(),
        )
        .map(Box::new);
        let plain_reply = plain_reply(&ctx);
        match self
            .prepare_stream(method, &path, &mut ctx, request, format)
            .await
        {
            Ok(PreparedStream { head, parts, until }) => {
                TimedReply::stage(until, None, None);
                let body = Body {
                    parts,
                    until,
                    schema: Arc::clone(&self.schema),
                    method,
                    path,
                    format,
                    span,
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
                TimedReply::stage(ctx.deadline(), span, Some(&err));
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
    span: Option<Box<GrpcSpan>>,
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
            TimedReply::stage(self.until, None, None);
            return Ok(Some((EncodedBody::from(message), self)));
        }

        check_deadline(self.until)?;
        // ConnectRPC sends buffered messages before the terminal frame. Keep the span
        // and deadline here until the transport asks for that frame.
        if self.until.is_some() && TIMED_REPLY.with(|reply| reply.borrow().is_some()) {
            tokio::task::yield_now().await;
        }
        TimedReply::stage(self.until, self.span, next.as_ref().err());
        next.map(|_| None)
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
        let schema = Arc::new(Schema {
            pool: Arc::new(pool),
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
                span: None,
            };
            let err = body.next().await.err().expect(case.name);
            assert_eq!(
                err.code,
                connectrpc::ErrorCode::DeadlineExceeded,
                "{}",
                case.name
            );
        }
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
    fn timed_reply_finishes_or_overrides_span_status_at_deadline() {
        use std::sync::Mutex;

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
            want_finish_err: Option<ErrorCode>,
            want_span_status: &'static str,
            want_error_type: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "live deadline records OK on finish",
                expired: false,
                failure: None,
                want_finish_err: None,
                want_span_status: "OK",
                want_error_type: None,
            },
            Case {
                name: "live deadline records staged application failure",
                expired: false,
                failure: Some(ErrorCode::NotFound),
                want_finish_err: None,
                want_span_status: "NOT_FOUND",
                want_error_type: None,
            },
            Case {
                name: "expired deadline overrides staged failure with DEADLINE_EXCEEDED",
                expired: true,
                failure: Some(ErrorCode::NotFound),
                want_finish_err: Some(ErrorCode::DeadlineExceeded),
                want_span_status: "DEADLINE_EXCEEDED",
                want_error_type: Some("DEADLINE_EXCEEDED"),
            },
        ];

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
            let span = GrpcSpan::start(Some(&tracer), "/Echo/Say", &mut ctx, None).map(Box::new);
            let failure = case.failure.map(|code| ConnectError::new(code, "boom"));

            let finish_err = TIMED_REPLY.sync_scope(RefCell::new(None), || {
                TimedReply::stage(Some(deadline), span, failure.as_ref());
                TIMED_REPLY
                    .with(RefCell::take)
                    .expect("staged reply")
                    .finish()
                    .err()
                    .map(|e| e.code)
            });
            let _ = provider.shutdown();

            assert_eq!(finish_err, case.want_finish_err, "{}", case.name);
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
}
