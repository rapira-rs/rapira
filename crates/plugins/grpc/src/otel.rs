//! Host RPC server span lifecycle and W3C `traceparent` replacement.

use std::time::Instant;

use connectrpc::{ConnectError, ErrorCode, Protocol, RequestContext};
use rapira_net::ListenAddr;
use rapira_otel::opentelemetry::KeyValue;
use rapira_otel::opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, Tracer as _};
use rapira_otel::opentelemetry_sdk::trace::{SdkTracer, Span};
use rapira_otel::opentelemetry_semantic_conventions::trace::{
    CLIENT_ADDRESS, CLIENT_PORT, ERROR_TYPE, RPC_METHOD, RPC_RESPONSE_STATUS_CODE, RPC_SYSTEM_NAME,
    SERVER_ADDRESS, SERVER_PORT,
};
use rapira_sapi::Addr;

/// Tracks the active server span for one unary or server-streaming RPC call.
pub(crate) struct GrpcSpan {
    span: Option<Span>,
    protocol: Protocol,
    until: Option<Instant>,
}

impl GrpcSpan {
    /// Extracts the parent context, starts the server span, and replaces `traceparent` on `ctx`.
    pub(crate) fn start(
        tracer: Option<&SdkTracer>,
        path: &str,
        ctx: &mut RequestContext,
        server_addr: &ListenAddr,
    ) -> Self {
        let protocol = ctx.protocol().unwrap_or(Protocol::Connect);
        let until = ctx.deadline();
        let Some(tracer) = tracer else {
            return Self {
                span: None,
                protocol,
                until,
            };
        };

        let parent_cx = rapira_otel::extract_parent(ctx.headers_mut());
        let rpc_method = path.strip_prefix('/').unwrap_or(path);
        let mut span = tracer.build_with_context(
            SpanBuilder::from_name(rpc_method.to_owned()).with_kind(SpanKind::Server),
            &parent_cx,
        );
        rapira_otel::replace_traceparent(&span, ctx.headers_mut());
        if !span.is_recording() {
            return Self {
                span: None,
                protocol,
                until,
            };
        }

        span.set_attribute(KeyValue::new(RPC_SYSTEM_NAME, system_name(protocol)));
        span.set_attribute(KeyValue::new(RPC_METHOD, rpc_method.to_owned()));
        if let ListenAddr::Tcp(sa) = server_addr {
            span.set_attribute(KeyValue::new(SERVER_ADDRESS, sa.ip().to_string()));
            span.set_attribute(KeyValue::new(SERVER_PORT, i64::from(sa.port())));
        }
        if let Some(Addr::Inet(sa)) = ctx.extensions_mut().get::<Addr>() {
            span.set_attribute(KeyValue::new(CLIENT_ADDRESS, sa.ip().to_string()));
            span.set_attribute(KeyValue::new(CLIENT_PORT, i64::from(sa.port())));
        }

        Self {
            span: Some(span),
            protocol,
            until,
        }
    }

    /// Ends the span after a successful unary or server-streaming RPC reply.
    pub(crate) fn finish_ok(&mut self) {
        let Some(mut span) = self.span.take() else {
            return;
        };
        let code = match self.protocol {
            Protocol::Grpc | Protocol::GrpcWeb => "OK",
            Protocol::Connect | _ => "ok",
        };
        span.set_attribute(KeyValue::new(RPC_RESPONSE_STATUS_CODE, code));
        span.end();
    }

    /// Ends the span with a protocol error code and marks server-side failures as errors.
    pub(crate) fn finish_err(&mut self, err: &ConnectError) {
        self.finish_code(err.code, err.message.as_deref());
    }

    fn finish_code(&mut self, code: ErrorCode, message: Option<&str>) {
        let Some(mut span) = self.span.take() else {
            return;
        };
        let code_str = status_code_str(self.protocol, code);
        span.set_attribute(KeyValue::new(RPC_RESPONSE_STATUS_CODE, code_str));
        if is_server_error(code) {
            span.set_attribute(KeyValue::new(ERROR_TYPE, code_str));
            span.set_status(Status::error(message.unwrap_or_default().to_owned()));
        }
        span.end();
    }
}

impl Drop for GrpcSpan {
    fn drop(&mut self) {
        if self.span.is_none() {
            return;
        }
        if crate::call::expired(self.until) {
            self.finish_code(
                ErrorCode::DeadlineExceeded,
                Some("request deadline exceeded"),
            );
        } else {
            self.finish_code(ErrorCode::Canceled, None);
        }
    }
}

fn system_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Grpc | Protocol::GrpcWeb => "grpc",
        Protocol::Connect | _ => "connectrpc",
    }
}

fn status_code_str(protocol: Protocol, code: ErrorCode) -> &'static str {
    match protocol {
        Protocol::Grpc | Protocol::GrpcWeb => grpc_status_name(code),
        Protocol::Connect | _ => code.as_str(),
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
    use super::*;

    #[test]
    fn rpc_status_codes_and_server_error_classification() {
        struct Case {
            code: ErrorCode,
            want_grpc: &'static str,
            want_connect: &'static str,
            want_server_error: bool,
        }
        let cases = [
            Case {
                code: ErrorCode::Canceled,
                want_grpc: "CANCELLED",
                want_connect: "canceled",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::Unknown,
                want_grpc: "UNKNOWN",
                want_connect: "unknown",
                want_server_error: true,
            },
            Case {
                code: ErrorCode::InvalidArgument,
                want_grpc: "INVALID_ARGUMENT",
                want_connect: "invalid_argument",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::DeadlineExceeded,
                want_grpc: "DEADLINE_EXCEEDED",
                want_connect: "deadline_exceeded",
                want_server_error: true,
            },
            Case {
                code: ErrorCode::NotFound,
                want_grpc: "NOT_FOUND",
                want_connect: "not_found",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::AlreadyExists,
                want_grpc: "ALREADY_EXISTS",
                want_connect: "already_exists",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::PermissionDenied,
                want_grpc: "PERMISSION_DENIED",
                want_connect: "permission_denied",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::ResourceExhausted,
                want_grpc: "RESOURCE_EXHAUSTED",
                want_connect: "resource_exhausted",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::FailedPrecondition,
                want_grpc: "FAILED_PRECONDITION",
                want_connect: "failed_precondition",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::Aborted,
                want_grpc: "ABORTED",
                want_connect: "aborted",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::OutOfRange,
                want_grpc: "OUT_OF_RANGE",
                want_connect: "out_of_range",
                want_server_error: false,
            },
            Case {
                code: ErrorCode::Unimplemented,
                want_grpc: "UNIMPLEMENTED",
                want_connect: "unimplemented",
                want_server_error: true,
            },
            Case {
                code: ErrorCode::Internal,
                want_grpc: "INTERNAL",
                want_connect: "internal",
                want_server_error: true,
            },
            Case {
                code: ErrorCode::Unavailable,
                want_grpc: "UNAVAILABLE",
                want_connect: "unavailable",
                want_server_error: true,
            },
            Case {
                code: ErrorCode::DataLoss,
                want_grpc: "DATA_LOSS",
                want_connect: "data_loss",
                want_server_error: true,
            },
            Case {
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
                "{:?}",
                case.code
            );
            assert_eq!(
                status_code_str(Protocol::GrpcWeb, case.code),
                case.want_grpc,
                "{:?}",
                case.code
            );
            assert_eq!(
                status_code_str(Protocol::Connect, case.code),
                case.want_connect,
                "{:?}",
                case.code
            );
            assert_eq!(
                is_server_error(case.code),
                case.want_server_error,
                "{:?}",
                case.code
            );
        }
    }
}
