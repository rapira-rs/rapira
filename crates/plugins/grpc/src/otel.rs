//! Host RPC server span lifecycle and W3C `traceparent` replacement.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Instant;

use connectrpc::{ConnectError, ErrorCode, Protocol, RequestContext};
use rapira_otel::opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, Tracer as _};
use rapira_otel::opentelemetry::{KeyValue, StringValue};
use rapira_otel::opentelemetry_sdk::trace::{SdkTracer, Span};
use rapira_otel::opentelemetry_semantic_conventions::trace::{
    CLIENT_ADDRESS, CLIENT_PORT, ERROR_TYPE, RPC_METHOD, RPC_RESPONSE_STATUS_CODE, RPC_SYSTEM_NAME,
    SERVER_ADDRESS, SERVER_PORT,
};
use rapira_otel::{Endpoint, SamplerHint};

/// Fits RPC system, method, server/client endpoint, response status, and error type in one allocation.
const INITIAL_ATTR_CAPACITY: usize = 8;

/// Tracks the active server span for one unary or server-streaming RPC call.
pub(crate) struct GrpcSpan {
    span: Span,
    protocol: Protocol,
    until: Option<Instant>,
    failure: Option<Failure>,
}

struct Failure {
    code: ErrorCode,
    message: Cow<'static, str>,
}

fn rpc_method_name(path: &Arc<str>) -> Arc<str> {
    if let Some(stripped) = path.strip_prefix('/') {
        Arc::from(stripped)
    } else {
        Arc::clone(path)
    }
}

fn collect_rpc_attributes(
    out: &mut Vec<KeyValue>,
    protocol: Protocol,
    method: Arc<str>,
    server_addr: Option<&Endpoint>,
    client_addr: Option<&Endpoint>,
) {
    out.push(KeyValue::new(RPC_SYSTEM_NAME, system_name(protocol)));
    out.push(KeyValue::new(RPC_METHOD, StringValue::from(method)));
    if let Some(ep) = server_addr {
        out.push(KeyValue::new(SERVER_ADDRESS, ep.addr.clone()));
        out.push(KeyValue::new(SERVER_PORT, ep.port));
    }
    if let Some(peer) = client_addr {
        out.push(KeyValue::new(CLIENT_ADDRESS, peer.addr.clone()));
        out.push(KeyValue::new(CLIENT_PORT, peer.port));
    }
}

impl GrpcSpan {
    /// Extracts the parent context, starts the server span, and replaces `traceparent` on `ctx`.
    pub(crate) fn start(
        tracer: Option<&SdkTracer>,
        sampler_hint: SamplerHint,
        path: &Arc<str>,
        ctx: &mut RequestContext,
        server_addr: Option<&Endpoint>,
    ) -> Option<Self> {
        let tracer = tracer?;
        let protocol = ctx.protocol().unwrap_or(Protocol::Connect);
        let until = ctx.deadline();

        let parent_cx = rapira_otel::extract_parent(ctx.headers());
        let prebuilt = sampler_hint.likely_recording(&parent_cx);

        let builder = if prebuilt {
            let method = rpc_method_name(path);
            let client_addr = ctx.extensions().get::<Endpoint>();
            let mut attrs = Vec::with_capacity(INITIAL_ATTR_CAPACITY);
            collect_rpc_attributes(
                &mut attrs,
                protocol,
                Arc::clone(&method),
                server_addr,
                client_addr,
            );
            let mut b = SpanBuilder::from_name(method.to_string()).with_kind(SpanKind::Server);
            b.attributes = Some(attrs);
            b
        } else {
            SpanBuilder::from_name("").with_kind(SpanKind::Server)
        };

        let mut span = tracer.build_with_context(builder, &parent_cx);
        rapira_otel::replace_traceparent(&span, ctx.headers_mut());
        if !span.is_recording() {
            return None;
        }

        if !prebuilt {
            let method = rpc_method_name(path);
            let client_addr = ctx.extensions().get::<Endpoint>();
            span.update_name(method.to_string());
            let mut attrs = Vec::with_capacity(INITIAL_ATTR_CAPACITY);
            collect_rpc_attributes(&mut attrs, protocol, method, server_addr, client_addr);
            span.set_attributes(attrs);
        }

        Some(Self {
            span,
            protocol,
            until,
            failure: None,
        })
    }

    /// The deadline can still replace the application status while ConnectRPC encodes it.
    pub(crate) fn set_failure(&mut self, err: &ConnectError) {
        let message = if is_server_error(err.code) {
            err.message.clone().map_or(Cow::Borrowed(""), Cow::Owned)
        } else {
            Cow::Borrowed("")
        };
        self.failure = Some(Failure {
            code: err.code,
            message,
        });
    }

    pub(crate) fn finish(mut self) {
        if let Some(failure) = self.failure.take() {
            self.finish_code(failure.code, failure.message);
            return;
        }
        let code = match self.protocol {
            Protocol::Grpc | Protocol::GrpcWeb => "OK",
            _ => "ok",
        };
        self.span
            .set_attribute(KeyValue::new(RPC_RESPONSE_STATUS_CODE, code));
        self.span.end();
    }

    /// Finishes the span with `DEADLINE_EXCEEDED` when the wire timeout fires.
    pub(crate) fn finish_deadline_exceeded(mut self) {
        self.failure = None;
        self.finish_code(
            ErrorCode::DeadlineExceeded,
            Cow::Borrowed("request deadline exceeded"),
        );
    }

    fn finish_code(&mut self, code: ErrorCode, message: Cow<'static, str>) {
        let code_str = status_code_str(self.protocol, code);
        self.span
            .set_attribute(KeyValue::new(RPC_RESPONSE_STATUS_CODE, code_str));
        if is_server_error(code) {
            self.span.set_attribute(KeyValue::new(ERROR_TYPE, code_str));
            self.span.set_status(Status::error(message));
        }
        self.span.end();
    }
}

impl Drop for GrpcSpan {
    fn drop(&mut self) {
        if !self.span.is_recording() {
            return;
        }
        if crate::call::expired(self.until) {
            self.finish_code(
                ErrorCode::DeadlineExceeded,
                Cow::Borrowed("request deadline exceeded"),
            );
        } else {
            self.finish_code(ErrorCode::Canceled, Cow::Borrowed(""));
        }
    }
}

fn system_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Grpc | Protocol::GrpcWeb => "grpc",
        _ => "connectrpc",
    }
}

fn status_code_str(protocol: Protocol, code: ErrorCode) -> &'static str {
    match protocol {
        Protocol::Grpc | Protocol::GrpcWeb => grpc_status_name(code),
        _ => code.as_str(),
    }
}

fn grpc_status_name(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::Canceled => "CANCELLED",
        ErrorCode::Unknown => "UNKNOWN",
        ErrorCode::InvalidArgument => "INVALID_ARGUMENT",
        ErrorCode::DeadlineExceeded => "DEADLINE_EXCEEDED",
        ErrorCode::NotFound => "NOT_FOUND",
        ErrorCode::AlreadyExists => "ALREADY_EXISTS",
        ErrorCode::PermissionDenied => "PERMISSION_DENIED",
        ErrorCode::ResourceExhausted => "RESOURCE_EXHAUSTED",
        ErrorCode::FailedPrecondition => "FAILED_PRECONDITION",
        ErrorCode::Aborted => "ABORTED",
        ErrorCode::OutOfRange => "OUT_OF_RANGE",
        ErrorCode::Unimplemented => "UNIMPLEMENTED",
        ErrorCode::Internal => "INTERNAL",
        ErrorCode::Unavailable => "UNAVAILABLE",
        ErrorCode::DataLoss => "DATA_LOSS",
        ErrorCode::Unauthenticated => "UNAUTHENTICATED",
        other => other.as_str(),
    }
}

fn is_server_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::Unknown
            | ErrorCode::DeadlineExceeded
            | ErrorCode::Unimplemented
            | ErrorCode::Internal
            | ErrorCode::Unavailable
            | ErrorCode::DataLoss
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use connectrpc::http::HeaderMap;
    use rapira_otel::opentelemetry::trace::TracerProvider as _;
    use rapira_otel::opentelemetry::{InstrumentationScope, Value};
    use rapira_otel::opentelemetry_sdk::error::OTelSdkResult;
    use rapira_otel::opentelemetry_sdk::trace::{
        Sampler, SdkTracerProvider, SpanData, SpanExporter,
    };

    use super::*;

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

    fn span_str_attr(span: &SpanData, key: &str) -> Option<String> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .and_then(|kv| match &kv.value {
                Value::String(s) => Some(s.as_str().to_owned()),
                _ => None,
            })
    }

    #[test]
    fn rpc_status_codes_and_server_error_classification() {
        struct Case {
            name: &'static str,
            code: ErrorCode,
            want_grpc: &'static str,
            want_connect: &'static str,
            want_server_error: bool,
        }
        let cases = [
            Case {
                name: "Canceled",
                code: ErrorCode::Canceled,
                want_grpc: "CANCELLED",
                want_connect: "canceled",
                want_server_error: false,
            },
            Case {
                name: "Unknown",
                code: ErrorCode::Unknown,
                want_grpc: "UNKNOWN",
                want_connect: "unknown",
                want_server_error: true,
            },
            Case {
                name: "InvalidArgument",
                code: ErrorCode::InvalidArgument,
                want_grpc: "INVALID_ARGUMENT",
                want_connect: "invalid_argument",
                want_server_error: false,
            },
            Case {
                name: "DeadlineExceeded",
                code: ErrorCode::DeadlineExceeded,
                want_grpc: "DEADLINE_EXCEEDED",
                want_connect: "deadline_exceeded",
                want_server_error: true,
            },
            Case {
                name: "NotFound",
                code: ErrorCode::NotFound,
                want_grpc: "NOT_FOUND",
                want_connect: "not_found",
                want_server_error: false,
            },
            Case {
                name: "AlreadyExists",
                code: ErrorCode::AlreadyExists,
                want_grpc: "ALREADY_EXISTS",
                want_connect: "already_exists",
                want_server_error: false,
            },
            Case {
                name: "PermissionDenied",
                code: ErrorCode::PermissionDenied,
                want_grpc: "PERMISSION_DENIED",
                want_connect: "permission_denied",
                want_server_error: false,
            },
            Case {
                name: "ResourceExhausted",
                code: ErrorCode::ResourceExhausted,
                want_grpc: "RESOURCE_EXHAUSTED",
                want_connect: "resource_exhausted",
                want_server_error: false,
            },
            Case {
                name: "FailedPrecondition",
                code: ErrorCode::FailedPrecondition,
                want_grpc: "FAILED_PRECONDITION",
                want_connect: "failed_precondition",
                want_server_error: false,
            },
            Case {
                name: "Aborted",
                code: ErrorCode::Aborted,
                want_grpc: "ABORTED",
                want_connect: "aborted",
                want_server_error: false,
            },
            Case {
                name: "OutOfRange",
                code: ErrorCode::OutOfRange,
                want_grpc: "OUT_OF_RANGE",
                want_connect: "out_of_range",
                want_server_error: false,
            },
            Case {
                name: "Unimplemented",
                code: ErrorCode::Unimplemented,
                want_grpc: "UNIMPLEMENTED",
                want_connect: "unimplemented",
                want_server_error: true,
            },
            Case {
                name: "Internal",
                code: ErrorCode::Internal,
                want_grpc: "INTERNAL",
                want_connect: "internal",
                want_server_error: true,
            },
            Case {
                name: "Unavailable",
                code: ErrorCode::Unavailable,
                want_grpc: "UNAVAILABLE",
                want_connect: "unavailable",
                want_server_error: true,
            },
            Case {
                name: "DataLoss",
                code: ErrorCode::DataLoss,
                want_grpc: "DATA_LOSS",
                want_connect: "data_loss",
                want_server_error: true,
            },
            Case {
                name: "Unauthenticated",
                code: ErrorCode::Unauthenticated,
                want_grpc: "UNAUTHENTICATED",
                want_connect: "unauthenticated",
                want_server_error: false,
            },
        ];

        for case in cases {
            assert_eq!(
                status_code_str(Protocol::Grpc, case.code),
                case.want_grpc,
                "{}",
                case.name
            );
            assert_eq!(
                status_code_str(Protocol::GrpcWeb, case.code),
                case.want_grpc,
                "{}",
                case.name
            );
            assert_eq!(
                status_code_str(Protocol::Connect, case.code),
                case.want_connect,
                "{}",
                case.name
            );
            assert_eq!(
                is_server_error(case.code),
                case.want_server_error,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn grpc_span_drop_and_sampling_lifecycle() {
        const PARENT_TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
        const PARENT_SPAN_ID: &str = "00f067aa0ba902b7";
        const INCOMING_TP: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        const INCOMING_TS: &str = "congo=t61rcWkgMzE";
        const INCOMING_BG: &str = "tenant=acme";

        struct Case {
            name: &'static str,
            sampler: Sampler,
            hint: SamplerHint,
            protocol: Protocol,
            deadline_offset_secs: Option<i64>,
            want_exported: usize,
            want_flags: &'static str,
            want_status_code: Option<&'static str>,
            want_error_type: Option<&'static str>,
            want_error_msg: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "gRPC drop without deadline records CANCELLED and Unset",
                sampler: Sampler::AlwaysOn,
                hint: SamplerHint::AlwaysRecord,
                protocol: Protocol::Grpc,
                deadline_offset_secs: None,
                want_exported: 1,
                want_flags: "01",
                want_status_code: Some("CANCELLED"),
                want_error_type: None,
                want_error_msg: None,
            },
            Case {
                name: "gRPC lazy path (unlikely hint on AlwaysOn) exports identical span",
                sampler: Sampler::AlwaysOn,
                hint: SamplerHint::Ratio { likely: false },
                protocol: Protocol::Grpc,
                deadline_offset_secs: None,
                want_exported: 1,
                want_flags: "01",
                want_status_code: Some("CANCELLED"),
                want_error_type: None,
                want_error_msg: None,
            },
            Case {
                name: "gRPC drop with future deadline records CANCELLED and Unset",
                sampler: Sampler::AlwaysOn,
                hint: SamplerHint::AlwaysRecord,
                protocol: Protocol::Grpc,
                deadline_offset_secs: Some(60),
                want_exported: 1,
                want_flags: "01",
                want_status_code: Some("CANCELLED"),
                want_error_type: None,
                want_error_msg: None,
            },
            Case {
                name: "gRPC drop with expired deadline records DEADLINE_EXCEEDED and Error",
                sampler: Sampler::AlwaysOn,
                hint: SamplerHint::AlwaysRecord,
                protocol: Protocol::Grpc,
                deadline_offset_secs: Some(-1),
                want_exported: 1,
                want_flags: "01",
                want_status_code: Some("DEADLINE_EXCEEDED"),
                want_error_type: Some("DEADLINE_EXCEEDED"),
                want_error_msg: Some("request deadline exceeded"),
            },
            Case {
                name: "Connect drop without deadline records lowercase canceled and Unset",
                sampler: Sampler::AlwaysOn,
                hint: SamplerHint::AlwaysRecord,
                protocol: Protocol::Connect,
                deadline_offset_secs: None,
                want_exported: 1,
                want_flags: "01",
                want_status_code: Some("canceled"),
                want_error_type: None,
                want_error_msg: None,
            },
            Case {
                name: "Connect drop with expired deadline records lowercase deadline_exceeded and Error",
                sampler: Sampler::AlwaysOn,
                hint: SamplerHint::AlwaysRecord,
                protocol: Protocol::Connect,
                deadline_offset_secs: Some(-1),
                want_exported: 1,
                want_flags: "01",
                want_status_code: Some("deadline_exceeded"),
                want_error_type: Some("deadline_exceeded"),
                want_error_msg: Some("request deadline exceeded"),
            },
            Case {
                name: "always_off sampler writes unsampled traceparent and exports zero spans",
                sampler: Sampler::AlwaysOff,
                hint: SamplerHint::NeverRecord,
                protocol: Protocol::Grpc,
                deadline_offset_secs: None,
                want_exported: 0,
                want_flags: "00",
                want_status_code: None,
                want_error_type: None,
                want_error_msg: None,
            },
        ];

        let path: Arc<str> = Arc::from("rapira.test.v1.EchoService/Echo");
        let ep = Endpoint::from_addr(([127, 0, 0, 1], 9000).into());
        let peer = Endpoint::from_addr(([10, 0, 0, 2], 45678).into());

        for case in cases {
            let exported = Arc::new(Mutex::new(Vec::new()));
            let provider = SdkTracerProvider::builder()
                .with_sampler(case.sampler)
                .with_simple_exporter(RecordingExporter {
                    exported: Arc::clone(&exported),
                })
                .build();
            let tracer =
                provider.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());

            let mut headers = HeaderMap::new();
            headers.insert("traceparent", INCOMING_TP.parse().unwrap());
            headers.insert("tracestate", INCOMING_TS.parse().unwrap());
            headers.insert("baggage", INCOMING_BG.parse().unwrap());
            let now = Instant::now();
            let deadline = case.deadline_offset_secs.map(|s| {
                if s >= 0 {
                    now + Duration::from_secs(s as u64)
                } else {
                    now - Duration::from_secs(s.unsigned_abs())
                }
            });
            let mut ctx = RequestContext::new(headers)
                .with_protocol(Some(case.protocol))
                .with_deadline(deadline);
            ctx.extensions_mut().insert(peer.clone());

            let span = GrpcSpan::start(Some(&tracer), case.hint, &path, &mut ctx, Some(&ep));
            assert_eq!(span.is_some(), case.want_exported > 0, "{}", case.name);

            let got_tp = ctx.header("traceparent").unwrap().to_str().unwrap();
            let parts: Vec<&str> = got_tp.split('-').collect();
            assert_eq!(parts.len(), 4, "{}", case.name);
            assert_eq!(parts[0], "00", "{}", case.name);
            assert_eq!(parts[1], PARENT_TRACE_ID, "{}", case.name);
            assert_eq!(parts[2].len(), 16, "{}", case.name);
            assert_ne!(parts[2], PARENT_SPAN_ID, "{}", case.name);
            assert_eq!(parts[3], case.want_flags, "{}", case.name);
            assert_eq!(
                ctx.header("tracestate").unwrap().to_str().unwrap(),
                INCOMING_TS,
                "{}",
                case.name
            );
            assert_eq!(
                ctx.header("baggage").unwrap().to_str().unwrap(),
                INCOMING_BG,
                "{}",
                case.name
            );

            drop(span);
            let _ = provider.shutdown();

            let spans = exported.lock().unwrap();
            assert_eq!(spans.len(), case.want_exported, "{}", case.name);
            if let Some(want_code) = case.want_status_code {
                let sp = &spans[0];
                assert_eq!(sp.name, "rapira.test.v1.EchoService/Echo", "{}", case.name);
                assert_eq!(
                    span_str_attr(sp, RPC_METHOD).as_deref(),
                    Some("rapira.test.v1.EchoService/Echo"),
                    "{}",
                    case.name
                );
                assert_eq!(
                    span_str_attr(sp, SERVER_ADDRESS).as_deref(),
                    Some("127.0.0.1"),
                    "{}",
                    case.name
                );
                assert_eq!(
                    span_str_attr(sp, CLIENT_ADDRESS).as_deref(),
                    Some("10.0.0.2"),
                    "{}",
                    case.name
                );
                assert_eq!(
                    span_str_attr(sp, RPC_RESPONSE_STATUS_CODE).as_deref(),
                    Some(want_code),
                    "{}",
                    case.name
                );
                assert_eq!(
                    span_str_attr(sp, ERROR_TYPE).as_deref(),
                    case.want_error_type,
                    "{}",
                    case.name
                );
                match (case.want_error_msg, &sp.status) {
                    (None, Status::Unset) => {}
                    (Some(want), Status::Error { description }) => {
                        assert_eq!(description.as_ref(), want, "{}", case.name);
                    }
                    other => panic!("{}: unexpected status {other:?}", case.name),
                }
            }
        }
    }
}
