//! W3C Trace Context extraction and host `traceparent` replacement.

use http::HeaderMap;
use http::header::{HeaderName, HeaderValue};
use opentelemetry::Context;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::SpanContext;
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;

pub const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Extracts the parent span context and trace state from request headers without leaking thread-local context.
pub fn extract_parent(headers: &HeaderMap) -> Context {
    let valid_tp = headers
        .get(TRACEPARENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_valid_traceparent);
    if !valid_tp {
        return Context::new();
    }
    TraceContextPropagator::new().extract_with_context(&Context::new(), &HeaderExtractor(headers))
}

/// Validates W3C `traceparent` field lengths, lowercase hex, non-zero IDs, and version rules.
///
/// `opentelemetry_sdk`'s `TraceContextPropagator` uses `from_str_radix` without length checks.
/// See <https://www.w3.org/TR/trace-context/#traceparent-header-field-values>.
fn is_valid_traceparent(raw: &str) -> bool {
    let b = raw.trim_matches([' ', '\t']).as_bytes();
    if b.len() < 55 || b[2] != b'-' || b[35] != b'-' || b[52] != b'-' {
        return false;
    }
    let ver = &b[0..2];
    let tid = &b[3..35];
    let sid = &b[36..52];
    let flags = &b[53..55];
    if ver == b"ff" {
        return false;
    }
    if ver == b"00" && b.len() != 55 {
        return false;
    }
    if ver != b"00" && b.len() > 55 && (b[55] != b'-' || b.len() == 56) {
        return false;
    }
    let lower_hex = |s: &[u8]| s.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    let nonzero = |s: &[u8]| s.iter().any(|&c| c != b'0');
    lower_hex(ver)
        && lower_hex(tid)
        && nonzero(tid)
        && lower_hex(sid)
        && nonzero(sid)
        && lower_hex(flags)
}

/// Formats `sc` as a 55-byte W3C `traceparent` header value (`00-<trace-id>-<span-id>-<flags>`).
///
/// See <https://www.w3.org/TR/trace-context/#traceparent-header-field-values>.
pub fn format_traceparent(sc: &SpanContext) -> [u8; 55] {
    let mut out = [b'0'; 55];
    out[2] = b'-';
    out[35] = b'-';
    out[52] = b'-';

    write_hex(&sc.trace_id().to_bytes(), &mut out[3..35]);
    write_hex(&sc.span_id().to_bytes(), &mut out[36..52]);
    write_hex(&[sc.trace_flags().to_u8()], &mut out[53..55]);
    out
}

/// Replaces every `traceparent` header in `headers` with `sc` and leaves `tracestate` and `baggage` unchanged.
pub fn replace_traceparent(headers: &mut HeaderMap, sc: &SpanContext) {
    if !sc.is_valid() {
        return;
    }
    let buf = format_traceparent(sc);
    let val = HeaderValue::from_bytes(&buf).expect("W3C traceparent bytes are valid HTTP header");
    headers.insert(TRACEPARENT, val);
}

#[inline]
fn write_hex(src: &[u8], dst: &mut [u8]) {
    for (i, &byte) in src.iter().enumerate() {
        dst[i * 2] = HEX[(byte >> 4) as usize];
        dst[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{SpanId, TraceContextExt, TraceFlags, TraceId, TraceState};
    use std::str::FromStr;

    fn headers_from(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &(k, v) in pairs {
            map.append(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        map
    }

    #[test]
    fn extract_parent_handles_valid_and_invalid_headers() {
        struct Case {
            name: &'static str,
            headers: &'static [(&'static str, &'static str)],
            want_valid: bool,
            want_sampled: bool,
            want_trace_id: &'static str,
            want_span_id: &'static str,
            want_tracestate: &'static str,
        }
        let cases = [
            Case {
                name: "valid sampled traceparent with tracestate",
                headers: &[
                    (
                        "traceparent",
                        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                    ),
                    ("tracestate", "rojo=00f067aa0ba902b7,congo=t61rcWkgMzE"),
                ],
                want_valid: true,
                want_sampled: true,
                want_trace_id: "4bf92f3577b34da6a3ce929d0e0e4736",
                want_span_id: "00f067aa0ba902b7",
                want_tracestate: "rojo=00f067aa0ba902b7,congo=t61rcWkgMzE",
            },
            Case {
                name: "valid unsampled traceparent",
                headers: &[(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00",
                )],
                want_valid: true,
                want_sampled: false,
                want_trace_id: "4bf92f3577b34da6a3ce929d0e0e4736",
                want_span_id: "00f067aa0ba902b7",
                want_tracestate: "",
            },
            Case {
                name: "missing traceparent",
                headers: &[("tracestate", "rojo=1")],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "uppercase hex traceparent is rejected",
                headers: &[(
                    "traceparent",
                    "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
                )],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "all-zero trace id is rejected",
                headers: &[(
                    "traceparent",
                    "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
                )],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "all-zero span id is rejected",
                headers: &[(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
                )],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "version ff is rejected",
                headers: &[(
                    "traceparent",
                    "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "short traceparent is rejected",
                headers: &[("traceparent", "00-1234-5678-01")],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "uppercase version is rejected",
                headers: &[(
                    "traceparent",
                    "0A-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "version 00 with extra suffix is rejected",
                headers: &[(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
                )],
                want_valid: false,
                want_sampled: false,
                want_trace_id: "",
                want_span_id: "",
                want_tracestate: "",
            },
            Case {
                name: "version 01 with extra dash suffix is accepted",
                headers: &[(
                    "traceparent",
                    "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
                )],
                want_valid: true,
                want_sampled: true,
                want_trace_id: "4bf92f3577b34da6a3ce929d0e0e4736",
                want_span_id: "00f067aa0ba902b7",
                want_tracestate: "",
            },
        ];

        for case in cases {
            let map = headers_from(case.headers);
            let cx = extract_parent(&map);
            let sc = cx.span().span_context().clone();
            assert_eq!(sc.is_valid(), case.want_valid, "{}", case.name);
            if case.want_valid {
                assert!(sc.is_remote(), "{}", case.name);
                assert_eq!(sc.is_sampled(), case.want_sampled, "{}", case.name);
                assert_eq!(
                    sc.trace_id(),
                    TraceId::from_hex(case.want_trace_id).unwrap(),
                    "{}",
                    case.name
                );
                assert_eq!(
                    sc.span_id(),
                    SpanId::from_hex(case.want_span_id).unwrap(),
                    "{}",
                    case.name
                );
                assert_eq!(
                    sc.trace_state().header(),
                    case.want_tracestate,
                    "{}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn replace_traceparent_rewrites_only_traceparent_and_keeps_other_headers() {
        let host_sc = SpanContext::new(
            TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap(),
            SpanId::from_hex("1122334455667788").unwrap(),
            TraceFlags::SAMPLED,
            false,
            TraceState::from_str("vendor=abc").unwrap(),
        );
        let want_tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-1122334455667788-01";

        let mut headers = headers_from(&[
            (
                "traceparent",
                "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-00",
            ),
            (
                "traceparent",
                "00-cccccccccccccccccccccccccccccccc-dddddddddddddddd-01",
            ),
            ("tracestate", "client=1"),
            ("baggage", "userId=42"),
        ]);
        replace_traceparent(&mut headers, &host_sc);

        let tps: Vec<_> = headers.get_all(TRACEPARENT).iter().collect();
        assert_eq!(tps.len(), 1);
        assert_eq!(tps[0].to_str().unwrap(), want_tp);
        assert_eq!(headers.get("tracestate").unwrap(), "client=1");
        assert_eq!(headers.get("baggage").unwrap(), "userId=42");

        let mut without_tracestate = HeaderMap::new();
        replace_traceparent(&mut without_tracestate, &host_sc);
        assert_eq!(without_tracestate.get(TRACEPARENT).unwrap(), want_tp);
        assert!(without_tracestate.get("tracestate").is_none());

        let mut unchanged = headers_from(&[("tracestate", "x=1")]);
        replace_traceparent(&mut unchanged, &SpanContext::NONE);
        assert!(unchanged.get(TRACEPARENT).is_none());
        assert_eq!(unchanged.get("tracestate").unwrap(), "x=1");
    }
}
