//! Passes an HTTP/1.x request head through `httparse`, admission checks, request build, and `$uri` of dispatcher mode.
//! The first byte selects the superglobals, scheme, and server address. The rest is wire bytes.

#![no_main]

use std::sync::OnceLock;

use http::header::{HeaderName, HeaderValue};
use http::uri::Authority as UriAuthority;
use http::{HeaderMap, Method, Uri, Version};
use rapira_fuzz::safe_name;
use rapira_http::intake::{build_request, check_request};
use rapira_http::otel::{ConnCache, ServerInfo};
use rapira_http::php::uri_abs;
use rapira_http_middleware::{Peer, PeerAddr};
use rapira_otel::opentelemetry::InstrumentationScope;
use rapira_otel::opentelemetry::trace::{
    SpanBuilder, SpanKind, TraceContextExt as _, Tracer as _, TracerProvider as _,
};
use rapira_otel::opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};
use rapira_sapi::types::Chunks;

const MAX_BODY: usize = 1024;
const SERVER: &str = "127.0.0.1:8000";

static TRACER_ON: OnceLock<SdkTracer> = OnceLock::new();
static TRACER_OFF: OnceLock<SdkTracer> = OnceLock::new();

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

fn check_otel_and_server_addr(parts: &http::request::Parts, flags: u8) {
    let cfg_name = if flags & 1 == 0 { "127.0.0.1" } else { "::1" };
    let cfg_port = if flags & 1 == 0 { 8000 } else { 8123 };
    let info = ServerInfo::new(cfg_name, cfg_port);
    let cache = ConnCache::default();
    let server = cache.server_endpoint(&parts.headers, parts.uri.authority(), &info);
    let addr = server.addr.as_str();
    let port = server.port;
    let repeat = cache.server_endpoint(&parts.headers, parts.uri.authority(), &info);
    assert_eq!((addr, port), (repeat.addr.as_str(), repeat.port));
    let fallback = cache.server_endpoint(&HeaderMap::new(), None, &info);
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
    if host_values.len() != 1 && parts.uri.authority().is_none() {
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
    if parent_sc.is_valid() {
        assert_eq!(segs[1], parent_sc.trace_id().to_string());
        assert_ne!(segs[2], parent_sc.span_id().to_string());
    }
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Some((&flags, wire)) = data.split_first() else {
        return;
    };
    let superglobals = flags & 2 != 0;
    let https = flags & 4 != 0;

    let mut raw_headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut raw_headers);
    let Ok(httparse::Status::Complete(_)) = parsed.parse(wire) else {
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
    let version = match parsed.version {
        Some(0) => Version::HTTP_10,
        Some(1) => Version::HTTP_11,
        _ => return,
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
            rapira_sapi::types::Authority::Explicit(b) => Some(b.as_ref()),
        };
        assert!(
            resolved.is_some_and(|a| !a.is_empty()),
            "HTTP/1.1 must require non-empty Host"
        );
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
        https,
        received_at: 0.0,
    };
    let built = build_request(
        parts.method,
        parts.uri,
        parts.version,
        parts.headers,
        authority,
        Chunks::default(),
        peer,
    );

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
});
