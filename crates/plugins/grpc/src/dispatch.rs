//! The `PhpDispatcher`: one call through the intake to PHP, the JSON transcoding, and the PHP reply, stream or status as a connectrpc response or error.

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
        ctx: RequestContext,
        request: Payload,
        format: CodecFormat,
    ) -> UnaryResult {
        let Some((path, method)) = self.0.schema.route(path) else {
            return Box::pin(async { Err(ConnectError::unimplemented("unknown method")) });
        };
        Box::pin(Arc::clone(&self.0).unary(method, path, ctx, request, format))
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
    let received_at = now_unix_f64();
    Ok(Call {
        method: path,
        protocol: ctx.protocol().unwrap_or(Protocol::Connect),
        metadata: std::mem::take(ctx.headers_mut()),
        deadline: ctx.deadline().map(|at| Deadline {
            at,
            unix: received_at + at.saturating_duration_since(Instant::now()).as_secs_f64(),
        }),
        remote: ctx
            .extensions_mut()
            .remove::<Addr>()
            .expect("serve puts an Addr on every connection"),
        message,
        received_at,
    })
}

/// Encodes one output message in the format of the client.
fn encode(
    schema: &Schema,
    method: Method,
    path: &str,
    format: CodecFormat,
    message: Bytes,
) -> Result<Bytes, ConnectError> {
    if format != CodecFormat::Json {
        return Ok(message);
    }
    match schema.proto_to_json(&method, &message) {
        Ok(json) => Ok(Bytes::from(json)),
        Err(e) => {
            tracing::warn!(target: "grpc", "{path}: the reply does not decode: {e:#}");
            Err(ConnectError::internal("internal error"))
        }
    }
}

/// A sender can close because PHP saw the deadline before the IO timer ran.
fn missing_reply(path: &str, until: Option<Instant>) -> ConnectError {
    if expired(until) {
        return ConnectError::deadline_exceeded("request deadline exceeded");
    }
    tracing::warn!(target: "grpc", "{path}: the app lost the call");
    ConnectError::internal("internal error")
}

impl Routes {
    async fn submit(&self, call: Call, reply: Reply) -> Result<(), ConnectError> {
        let bytes = call.message.len();
        let unit = Unit::Dispatcher(Box::new(CallState::new(call, reply)));
        self.intake
            .submit(unit, bytes)
            .await
            .map_err(|e| ConnectError::unavailable(e.to_string()))
    }

    async fn unary(
        self: Arc<Self>,
        method: Method,
        path: Arc<str>,
        mut ctx: RequestContext,
        request: Payload,
        format: CodecFormat,
    ) -> Result<EncodedResponse, ConnectError> {
        let span = GrpcSpan::start(
            self.tracer.as_ref(),
            &path,
            &mut ctx,
            self.server_addr.as_ref(),
        );
        let res = self.unary_inner(method, path, ctx, request, format).await;
        if let Some(span) = span {
            match &res {
                Ok(_) => span.finish_ok(),
                Err(err) => span.finish_err(err),
            }
        }
        res
    }

    async fn unary_inner(
        &self,
        method: Method,
        path: Arc<str>,
        mut ctx: RequestContext,
        request: Payload,
        format: CodecFormat,
    ) -> Result<EncodedResponse, ConnectError> {
        // connectrpc gives a Connect unary request to this handler for a method of each kind.
        if method.kind != MethodKind::Unary {
            return Err(ConnectError::unimplemented(format!(
                "{path} is a streaming method"
            )));
        }
        let plain_reply = plain_reply(&ctx);
        let call = call(
            &self.schema,
            method,
            Arc::clone(&path),
            &mut ctx,
            request.encoded()?,
            format,
        )?;
        drop(request);
        let protocol = call.protocol;
        let until = call.until();
        let (tx, reply) = oneshot::channel();
        self.submit(call, Reply::Unary(tx)).await?;
        // A closed channel means that PHP lost the call. The drop of this future closes the call for PHP.
        let Ok(reply) = reply.await else {
            return Err(missing_reply(&path, until));
        };
        let message = match reply.outcome {
            Ok(message) => message,
            Err(err) => {
                return Err(err
                    .with_headers(reply.headers)
                    .with_trailers(reply.trailers));
            }
        };
        let body = encode(&self.schema, method, &path, format, message)?;
        let mut response = EncodedResponse::new(EncodedBody::from(body));
        response.headers = reply.headers;
        response.trailers = reply.trailers;
        if plain_reply {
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
        );
        let plain_reply = plain_reply(&ctx);
        match self
            .prepare_stream(method, &path, &mut ctx, request, format)
            .await
        {
            Ok(PreparedStream { head, parts, until }) => {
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
                if let Some(span) = span {
                    span.finish_err(&err);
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
        self.submit(call, Reply::Stream(reply)).await?;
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
    span: Option<GrpcSpan>,
}

impl Body {
    fn finish_span_err(&mut self, err: &ConnectError) {
        if let Some(span) = self.span.take() {
            span.finish_err(err);
        }
    }

    /// Returns one message of the response stream, with the body for the next step. Returns None when PHP ended the stream with success. An error ends the stream and drops the body.
    async fn next(mut self) -> Result<Option<(EncodedBody, Self)>, ConnectError> {
        match self.parts.recv().await {
            Some(Part::Message(message)) => {
                match encode(&self.schema, self.method, &self.path, self.format, message) {
                    Ok(message) => Ok(Some((EncodedBody::from(message), self))),
                    Err(err) => {
                        self.finish_span_err(&err);
                        Err(err)
                    }
                }
            }
            Some(Part::End) => {
                if let Some(span) = self.span.take() {
                    span.finish_ok();
                }
                Ok(None)
            }
            Some(Part::Fail(err)) => {
                self.finish_span_err(&err);
                Err(err)
            }
            None => {
                let err = missing_reply(&self.path, self.until);
                self.finish_span_err(&err);
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rapira_sapi::work::Held;
    use std::time::Duration;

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
}
