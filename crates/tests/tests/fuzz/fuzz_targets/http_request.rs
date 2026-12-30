//! Checks HTTP/1.x admission, the Dispatcher URI and Worker input streams.
//! The first byte selects CGI, the scheme, the server address and the read order.

#![no_main]

use std::str::FromStr as _;
use std::sync::{Arc, OnceLock};

use http::header::{HeaderName, HeaderValue};
use http::uri::Authority as UriAuthority;
use http::{HeaderMap, Method, Uri, Version};
use rapira_fuzz::{safe_name, split};
use rapira_http::intake::{ReadBody, build_request, check_request};
use rapira_http::otel::{ConnCache, ServerInfo};
use rapira_http::php::uri_abs;
use rapira_http::middleware::{Peer, PeerAddr, RequestCtx};
use rapira_otel::opentelemetry::InstrumentationScope;
use rapira_otel::opentelemetry::trace::{
    SpanBuilder, SpanKind, TraceContextExt as _, TraceState, Tracer as _, TracerProvider as _,
};
use rapira_otel::opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};
use rapira_sapi::types::{BodyView, CgiBody, Chunks, Request, TlsInfo, cgi_method};

const MAX_BODY: usize = 1024;
const SERVER: &str = "127.0.0.1:8000";
// POSIX whence constants for BodyCursor::seek.
const SEEK_SET: i32 = 0;
const SEEK_CUR: i32 = 1;
const SEEK_END: i32 = 2;

static TRACER_ON: OnceLock<SdkTracer> = OnceLock::new();
static TRACER_OFF: OnceLock<SdkTracer> = OnceLock::new();
static FUZZ_TLS: OnceLock<Arc<TlsInfo>> = OnceLock::new();

fn fuzz_tls() -> &'static Arc<TlsInfo> {
    FUZZ_TLS.get_or_init(|| {
        Arc::new(TlsInfo {
            version: "TLSv1.3",
            cipher: Some("TLS_AES_128_GCM_SHA256"),
            negotiated_protocol: None,
            requested_server_name: None,
            cert_serial: None,
            cert_organization: None,
            cert_fingerprint: None,
        })
    })
}

fn fuzz_tracer(sampled: bool) -> &'static SdkTracer {
    let slot = if sampled { &TRACER_ON } else { &TRACER_OFF };
    slot.get_or_init(|| {
        let sampler = if sampled {
            Sampler::AlwaysOn
        } else {
            Sampler::AlwaysOff
        };
        let provider = SdkTracerProvider::builder().with_sampler(sampler).build();
        provider.tracer_with_scope(InstrumentationScope::builder("rapira-fuzz").build())
    })
}

fn header_values(headers: &HeaderMap, name: &str) -> Vec<Vec<u8>> {
    headers
        .get_all(name)
        .iter()
        .map(|v| v.as_bytes().to_vec())
        .collect()
}

struct ExpectedTraceparent<'a> {
    trace_id: &'a str,
    span_id: &'a str,
    sampled: bool,
}

fn expected_w3c_traceparent(raw: &HeaderValue) -> Option<ExpectedTraceparent<'_>> {
    let s = raw.to_str().ok()?.trim();
    let mut parts = s.split('-');
    let version = parts.next()?;
    let tid = parts.next()?;
    let sid = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if version != "00" || tid.len() != 32 || sid.len() != 16 || flags.len() != 2 {
        return None;
    }
    let lower_hex = |p: &str| p.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !lower_hex(tid) || !lower_hex(sid) || !lower_hex(flags) {
        return None;
    }
    if tid.bytes().all(|b| b == b'0') || sid.bytes().all(|b| b == b'0') {
        return None;
    }
    let flag_byte = u8::from_str_radix(flags, 16).ok()?;
    Some(ExpectedTraceparent {
        trace_id: tid,
        span_id: sid,
        sampled: (flag_byte & 1) != 0,
    })
}

fn expected_tracestate(headers: &HeaderMap) -> TraceState {
    let mut joined = String::new();
    for (i, val) in headers.get_all("tracestate").iter().enumerate() {
        let Ok(s) = val.to_str() else {
            return TraceState::default();
        };
        if i > 0 {
            joined.push(',');
        }
        joined.push_str(s);
    }
    if joined.is_empty() {
        return TraceState::default();
    }
    TraceState::from_str(&joined).unwrap_or_default()
}

fn check_otel_and_server_addr(parts: &http::request::Parts, flags: u8) {
    let cfg_name = if flags & 1 == 0 { "127.0.0.1" } else { "::1" };
    let cfg_port = if flags & 1 == 0 { 8000 } else { 8123 };
    let info = ServerInfo::new(cfg_name, cfg_port, rapira_otel::SamplerHint::AlwaysRecord);
    let cache = ConnCache::default();
    let server =
        cache.server_endpoint(parts.version, &parts.headers, parts.uri.authority(), &info);
    let addr = server.addr.as_str();
    let port = server.port;
    let repeat =
        cache.server_endpoint(parts.version, &parts.headers, parts.uri.authority(), &info);
    assert_eq!((addr, port), (repeat.addr.as_str(), repeat.port));
    let fallback = cache.server_endpoint(parts.version, &HeaderMap::new(), None, &info);
    assert_eq!(
        (fallback.addr.as_str(), fallback.port),
        (cfg_name, i64::from(cfg_port))
    );
    assert!(!addr.is_empty(), "server.address must be non-empty");
    assert!(
        !addr.starts_with('[') && !addr.ends_with(']'),
        "server.address must strip IPv6 brackets: {addr:?}"
    );
    assert!(
        (0..=i64::from(u16::MAX)).contains(&port),
        "server.port out of range: {port}"
    );

    let host_values: Vec<_> = parts.headers.get_all(http::header::HOST).iter().collect();
    let h2_authority = if matches!(parts.version, Version::HTTP_2 | Version::HTTP_3) {
        parts.uri.authority().and_then(|auth| {
            let host = auth.host().trim_start_matches('[').trim_end_matches(']');
            (!host.is_empty()).then_some((host, auth.port_u16().unwrap_or(cfg_port)))
        })
    } else {
        None
    };
    if let Some((want_host, want_port)) = h2_authority {
        assert_eq!(addr, want_host);
        assert_eq!(port, i64::from(want_port));
    } else if host_values.len() != 1 && parts.uri.authority().is_none() {
        assert_eq!(addr, cfg_name);
        assert_eq!(port, i64::from(cfg_port));
    } else if host_values.len() == 1
        && let Ok(s) = host_values[0].to_str()
        && let Ok(auth) = UriAuthority::try_from(s.trim())
    {
        let h = auth.host().trim_start_matches('[').trim_end_matches(']');
        if !h.is_empty() {
            assert_eq!(addr, h);
            assert_eq!(port, i64::from(auth.port_u16().unwrap_or(cfg_port)));
        }
    }

    let mut otel_headers = parts.headers.clone();
    let orig_tracestate = header_values(&otel_headers, "tracestate");
    let orig_baggage = header_values(&otel_headers, "baggage");

    let sampled = flags & 8 == 0;
    let parent_cx = rapira_otel::extract_parent(&otel_headers);
    let span = fuzz_tracer(sampled).build_with_context(
        SpanBuilder::from_name("HTTP").with_kind(SpanKind::Server),
        &parent_cx,
    );
    rapira_otel::replace_traceparent(&span, &mut otel_headers);

    assert_eq!(header_values(&otel_headers, "tracestate"), orig_tracestate);
    assert_eq!(header_values(&otel_headers, "baggage"), orig_baggage);

    let tps = header_values(&otel_headers, "traceparent");
    assert_eq!(tps.len(), 1, "must emit exactly one traceparent");
    assert_eq!(tps[0].len(), 55, "traceparent must be 55 bytes");
    let tp = std::str::from_utf8(&tps[0]).expect("ASCII traceparent");
    let segs: Vec<&str> = tp.split('-').collect();
    assert_eq!(segs.len(), 4, "bad traceparent format: {tp}");
    assert_eq!(segs[0], "00", "bad version in {tp}");
    assert_eq!(segs[1].len(), 32);
    assert!(
        segs[1]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_ne!(segs[1], "00000000000000000000000000000000");
    assert_eq!(segs[2].len(), 16);
    assert!(
        segs[2]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_ne!(segs[2], "0000000000000000");
    assert_eq!(segs[3], if sampled { "01" } else { "00" });

    let parent_sc = parent_cx.span().span_context().clone();
    let orig_traceparents: Vec<&HeaderValue> =
        parts.headers.get_all("traceparent").iter().collect();
    if orig_traceparents.len() != 1 {
        assert!(
            !parent_sc.is_valid(),
            "extract_parent must reject {} traceparent headers",
            orig_traceparents.len()
        );
        assert!(
            parent_sc.trace_state().header().is_empty(),
            "extract_parent must drop tracestate when traceparent count != 1"
        );
    } else if let Some(want) = expected_w3c_traceparent(orig_traceparents[0]) {
        assert!(parent_sc.is_valid(), "valid W3C traceparent must extract");
        assert_eq!(parent_sc.trace_id().to_string(), want.trace_id);
        assert_eq!(parent_sc.span_id().to_string(), want.span_id);
        assert_eq!(parent_sc.is_sampled(), want.sampled);
        assert!(parent_sc.is_remote());
    }
    if parent_sc.is_valid() {
        assert_eq!(
            parent_sc.trace_state().header(),
            expected_tracestate(&parts.headers).header(),
            "tracestate must combine multiple headers in order with commas"
        );
        assert_eq!(segs[1], parent_sc.trace_id().to_string());
        assert_ne!(segs[2], parent_sc.span_id().to_string());
    }
}

// The parser gets the bytes after the input buffer. New input streams see
// the form parser's buffer or the prefix from before multipart parsing.
fn check_input(request: Request, bytes: &[u8], flags: u8) {
    let mut body = CgiBody::from(request.body);
    let mut buf = [0; MAX_BODY];
    if !request.headers.contains_key(http::header::CONTENT_TYPE) {
        let mut first = body.cursor(BodyView::Raw);
        let mut second = body.cursor(BodyView::Raw);
        let head = bytes.len().min(usize::from(flags >> 6));
        assert_eq!(first.read(&mut buf[..head]), head);
        assert_eq!(&buf[..head], &bytes[..head]);
        drop(body);
        assert_eq!(second.seek(-1, SEEK_SET), None);
        let mid = bytes.len() / 2;
        assert_eq!(second.seek(mid as i64, SEEK_SET), Some(mid as i64));
        let read = second.read(&mut buf);
        assert_eq!(&buf[..read], &bytes[mid..]);
        assert_eq!(second.seek(-(bytes.len() as i64), SEEK_END), Some(0));
        let read = second.read(&mut buf);
        assert_eq!(&buf[..read], bytes);
        if !bytes.is_empty() {
            assert_eq!(second.seek(-1, SEEK_CUR), Some((bytes.len() - 1) as i64));
            assert_eq!(second.read(&mut buf[..1]), 1);
            assert_eq!(buf[0], *bytes.last().unwrap());
        }
        let read = first.read(&mut buf);
        assert_eq!(&buf[..read], &bytes[head..]);
        return;
    }

    let mut first = (flags & 16 != 0).then(|| body.cursor(BodyView::Input));
    let form = flags & 32 != 0;
    let head = if let Some(first) = &mut first {
        let head = bytes.len().min(1 + usize::from(flags >> 6));
        for dst in &mut buf[..head] {
            assert_eq!(first.read(std::slice::from_mut(dst)), 1);
        }
        assert_eq!(&buf[..head], &bytes[..head]);
        // Seeking inside the buffered prefix moves the cursor without consuming more transport bytes.
        assert_eq!(first.seek(-1, SEEK_SET), None);
        let back = head / 2;
        assert_eq!(first.seek(back as i64, SEEK_SET), Some(back as i64));
        let reread = first.read(&mut buf[..head - back]);
        assert_eq!(reread, head - back);
        assert_eq!(&buf[..reread], &bytes[back..head]);
        assert_eq!(first.seek(0, SEEK_END), Some(head as i64));
        head
    } else {
        0
    };
    let mut parsed = &bytes[head..];
    if form {
        if first.is_some() && flags & 64 != 0 {
            // A size warning leaves the current buffer for the POST handler.
            let read = body.cursor(BodyView::Form).read(&mut buf);
            assert_eq!(read, head);
            assert_eq!(&buf[..head], &bytes[..head]);
        }
        body.buffer_form();
        let mut reader = body.cursor(BodyView::Form);
        assert_eq!(reader.read(&mut buf), parsed.len());
    } else {
        // The multipart parser can stop before it consumes the last part.
        if flags & 128 != 0 {
            parsed = &parsed[..parsed.len() / 2];
        }
        assert_eq!(body.read_post(&mut buf[..parsed.len()]), parsed.len());
    }
    assert_eq!(&buf[..parsed.len()], parsed);
    let mut second = body.cursor(BodyView::Input);
    if form {
        body.buffer_form();
        assert_eq!(body.cursor(BodyView::Input).read(&mut buf), 0);
    }
    drop(body);

    let read = second.read(&mut buf);
    if form {
        assert_eq!(&buf[..read], parsed);
        if let Some(mut first) = first {
            assert_eq!(first.read(&mut buf), 0);
        }
    } else {
        let tail = &bytes[head + parsed.len()..];
        assert_eq!(read, head + tail.len());
        assert_eq!(&buf[..head], &bytes[..head]);
        assert_eq!(&buf[head..read], tail);
        assert_eq!(second.seek(0, SEEK_SET), Some(0));
        let reread = second.read(&mut buf);
        assert_eq!(reread, head + tail.len());
        assert_eq!(&buf[..head], &bytes[..head]);
        assert_eq!(&buf[head..reread], tail);
        if let Some(mut first) = first {
            let read = first.read(&mut buf);
            assert_eq!(&buf[..read], tail);
            assert_eq!(first.read(&mut buf), 0);
        }
    }
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Some((&flags, wire)) = data.split_first() else {
        return;
    };
    let superglobals = flags & 2 != 0;
    let https = flags & 4 != 0;

    let wire = &wire[..];
    let mut alt_version = None;
    let mut rewritten = Vec::new();
    let parse_wire = if let Some(eol) = wire.windows(2).position(|w| w == b"\r\n")
        && (wire[..eol].ends_with(b" HTTP/2.0") || wire[..eol].ends_with(b" HTTP/3.0"))
    {
        alt_version = Some(if wire[..eol].ends_with(b" HTTP/3.0") {
            Version::HTTP_3
        } else {
            Version::HTTP_2
        });
        rewritten.extend_from_slice(&wire[..eol - 3]);
        rewritten.extend_from_slice(b"1.1");
        rewritten.extend_from_slice(&wire[eol..]);
        rewritten.as_slice()
    } else {
        wire
    };
    let mut raw_headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut raw_headers);
    let Ok(httparse::Status::Complete(end)) = parsed.parse(parse_wire) else {
        return;
    };
    let Some(method_str) = parsed.method else {
        return;
    };
    let Ok(method) = Method::from_bytes(method_str.as_bytes()) else {
        return;
    };
    let Some(path_str) = parsed.path else {
        return;
    };
    let Ok(uri) = Uri::try_from(path_str) else {
        return;
    };
    let version = if let Some(v) = alt_version {
        v
    } else {
        match parsed.version {
            Some(0) => Version::HTTP_10,
            Some(1) => Version::HTTP_11,
            _ => return,
        }
    };
    let mut headers = HeaderMap::new();
    for h in parsed.headers.iter() {
        let Ok(name) = HeaderName::from_bytes(h.name.as_bytes()) else {
            return;
        };
        let Ok(val) = HeaderValue::from_bytes(h.value) else {
            return;
        };
        headers.append(name, val);
    }

    let mut req = http::Request::new(());
    *req.method_mut() = method;
    *req.uri_mut() = uri;
    *req.version_mut() = version;
    *req.headers_mut() = headers;
    let (mut parts, ()) = req.into_parts();
    check_otel_and_server_addr(&parts, flags);

    let authority = match check_request(&mut parts, superglobals, MAX_BODY) {
        Ok(admitted) => admitted.authority,
        Err(status) => {
            assert!(matches!(status.as_u16(), 400 | 413));
            return;
        }
    };

    if parts.version == Version::HTTP_11 {
        let resolved = match &authority {
            rapira_sapi::types::Authority::None => None,
            rapira_sapi::types::Authority::HostHeader => parts
                .headers
                .get(http::header::HOST)
                .map(|v| v.as_bytes().trim_ascii()),
            rapira_sapi::types::Authority::Explicit(a) => Some(a.as_str().as_bytes()),
        };
        assert!(
            resolved.is_some_and(|a| !a.is_empty()),
            "HTTP/1.1 must require non-empty Host"
        );
    }
    let assert_valid_h2_auth = |auth: &UriAuthority, label: &str| {
        let raw = auth.as_str();
        assert!(!raw.contains('@'), "HTTP/2 must reject userinfo in {label}");
        let host = auth.host();
        assert!(
            !host.is_empty() && !host.trim_start_matches('[').trim_end_matches(']').is_empty(),
            "HTTP/2 must reject empty host in {label}: {raw:?}"
        );
        let rest = raw
            .strip_prefix(host)
            .expect("authority starts with its host");
        if !rest.is_empty() {
            let port_str = rest
                .strip_prefix(':')
                .expect("authority suffix after host starts with colon");
            assert!(
                !port_str.is_empty()
                    && port_str.bytes().all(|b| b.is_ascii_digit())
                    && port_str.parse::<u16>().is_ok(),
                "HTTP/2 must reject invalid port in {label}: {raw:?}"
            );
        }
    };
    if matches!(parts.version, Version::HTTP_2 | Version::HTTP_3) {
        assert_ne!(
            authority,
            rapira_sapi::types::Authority::None,
            "HTTP/2 must require :authority or Host"
        );
        if let Some(uri_auth) = parts.uri.authority() {
            assert_valid_h2_auth(uri_auth, ":authority");
            if let Some(host_val) = parts.headers.get(http::header::HOST) {
                let host_auth = UriAuthority::try_from(host_val.as_bytes().trim_ascii())
                    .expect("HTTP/2 admitted valid Host");
                assert_valid_h2_auth(&host_auth, "Host");
                assert!(
                    uri_auth.host().eq_ignore_ascii_case(host_auth.host())
                        && uri_auth.port_u16() == host_auth.port_u16(),
                    "HTTP/2 or HTTP/3 admitted mismatched :authority and Host"
                );
            }
            assert_eq!(
                authority,
                rapira_sapi::types::Authority::Explicit(uri_auth.clone()),
                "HTTP/2 :authority takes precedence over Host"
            );
        } else if let Some(host_val) = parts.headers.get(http::header::HOST) {
            let trimmed = host_val.as_bytes().trim_ascii();
            assert!(!trimmed.is_empty(), "HTTP/2 must reject empty Host");
            let host_auth = UriAuthority::try_from(trimmed).expect("HTTP/2 admitted valid Host");
            assert_valid_h2_auth(&host_auth, "Host");
            assert_eq!(
                authority,
                rapira_sapi::types::Authority::HostHeader,
                "HTTP/2 without :authority uses HostHeader"
            );
        }
    }
    if superglobals {
        for name in parts.headers.keys() {
            assert!(safe_name(name), "unsafe CGI header leaked: {name}");
        }
    }

    let local = if flags & 1 == 0 { SERVER } else { "[::1]:8123" };
    let peer = Peer {
        remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
        server: PeerAddr::Inet(local.parse().unwrap()),
        tls: https.then(|| Arc::clone(fuzz_tls())),
        received_at: 0.0,
    };
    let bytes = &parse_wire[end..parse_wire.len().min(end + MAX_BODY)];
    let expected_headers = parts.headers.clone();
    let built = build_request(
        RequestCtx::new(parts, peer),
        authority,
        ReadBody::raw(Chunks::new(split(bytes))),
    )
    .request;
    assert_eq!(built.headers, expected_headers, "built request headers");
    assert_eq!(built.method.as_str(), method_str, "wire method");
    assert_eq!(
        cgi_method(&built.method).to_bytes(),
        method_str.as_bytes(),
        "CGI method"
    );
    if matches!(version, Version::HTTP_2 | Version::HTTP_3) {
        let want_proto = if version == Version::HTTP_3 {
            "HTTP/3.0"
        } else {
            "HTTP/2.0"
        };
        assert_eq!(built.protocol, want_proto, "HTTP/2+ CGI protocol");
        if built.method == Method::CONNECT {
            assert_eq!(
                built.target.as_deref(),
                built.authority_bytes(),
                "HTTP/2 CONNECT target must be authority"
            );
        } else {
            assert!(
                built.target.is_none(),
                "HTTP/2 non-CONNECT target must come from :path"
            );
        }
    }

    let uri_abs_str = uri_abs(&built);
    let a = built.authority_bytes().unwrap_or(local.as_bytes());
    if http::uri::Authority::try_from(a).is_ok() {
        let u = Uri::try_from(uri_abs_str.as_str())
            .unwrap_or_else(|e| panic!("$uri {uri_abs_str}: {e}"));
        assert_eq!(
            u.scheme_str(),
            Some(if https { "https" } else { "http" }),
            "$uri scheme"
        );
        assert_eq!(
            u.authority().map(|x| x.as_str().as_bytes()),
            Some(a),
            "$uri authority"
        );
        let uri_str = built.uri.as_str();
        let path = if uri_str == "*" { "/" } else { uri_str };
        assert_eq!(
            u.path_and_query().map(|p| p.as_str()),
            Some(path),
            "$uri path"
        );
    }
    check_input(built, bytes, flags);
});
