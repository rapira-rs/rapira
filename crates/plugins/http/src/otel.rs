//! Host HTTP server span lifecycle and W3C `traceparent` replacement.

use std::cell::{OnceCell, RefCell};
use std::str::FromStr as _;

use crate::middleware::PeerAddr;
use http::uri::Authority;
use http::{HeaderMap, HeaderValue, Method, StatusCode, Version, header, request::Parts};
use rapira_otel::opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, Tracer as _};
use rapira_otel::opentelemetry::{KeyValue, StringValue};
use rapira_otel::opentelemetry_sdk::trace::{SdkTracer, Span};
use rapira_otel::opentelemetry_semantic_conventions::trace::{
    CLIENT_ADDRESS, CLIENT_PORT, ERROR_TYPE, HTTP_REQUEST_METHOD, HTTP_REQUEST_METHOD_ORIGINAL,
    HTTP_RESPONSE_STATUS_CODE, NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS, SERVER_PORT, URL_PATH,
    URL_QUERY, URL_SCHEME, USER_AGENT_ORIGINAL,
};
use rapira_otel::{Endpoint, SamplerHint};

/// Fits standard HTTP request attributes plus `http.response.status_code` and `error.type` in one allocation.
const INITIAL_ATTR_CAPACITY: usize = 12;

/// OpenTelemetry defaults and sampling hint for one HTTP IO thread.
pub struct ServerInfo {
    default_server: Endpoint,
    server_port: u16,
    sampler_hint: SamplerHint,
}

impl ServerInfo {
    pub fn new(name: &str, server_port: u16, sampler_hint: SamplerHint) -> Self {
        Self {
            default_server: Endpoint::from_host_port(name, server_port),
            server_port,
            sampler_hint,
        }
    }
}

struct CachedHost {
    raw: Box<[u8]>,
    endpoint: Endpoint,
}

/// Per-connection cache for repeated OpenTelemetry peer and `Host` attributes.
#[derive(Default)]
pub struct ConnCache {
    client: OnceCell<Option<Endpoint>>,
    last_host: RefCell<Option<CachedHost>>,
}

impl ConnCache {
    fn client_endpoint(&self, remote: &PeerAddr) -> Option<Endpoint> {
        self.client
            .get_or_init(|| match remote {
                PeerAddr::Inet(sa) => Some(Endpoint::from_addr(*sa)),
                PeerAddr::Unix(_) => None,
            })
            .clone()
    }

    fn cached_endpoint(
        &self,
        raw: &[u8],
        parse: impl FnOnce() -> Option<Endpoint>,
    ) -> Option<Endpoint> {
        let mut last_host = self.last_host.borrow_mut();
        if let Some(cached) = last_host.as_ref()
            && cached.raw.as_ref() == raw
        {
            return Some(cached.endpoint.clone());
        }
        let endpoint = parse()?;
        *last_host = Some(CachedHost {
            raw: Box::from(raw),
            endpoint: endpoint.clone(),
        });
        Some(endpoint)
    }

    pub fn server_endpoint(
        &self,
        version: Version,
        headers: &HeaderMap,
        uri_authority: Option<&Authority>,
        info: &ServerInfo,
    ) -> Endpoint {
        if matches!(version, Version::HTTP_2 | Version::HTTP_3)
            && let Some(auth) = uri_authority
            && let Some(endpoint) = self.cached_endpoint(auth.as_str().as_bytes(), || {
                endpoint_from_authority(auth, info.server_port)
            })
        {
            return endpoint;
        }

        let mut hosts = headers.get_all(header::HOST).iter();
        if let (Some(h), None) = (hosts.next(), hosts.next())
            && let Some(endpoint) =
                self.cached_endpoint(h.as_bytes(), || parse_host_header(h, info.server_port))
        {
            return endpoint;
        }

        if !matches!(version, Version::HTTP_2 | Version::HTTP_3)
            && let Some(auth) = uri_authority
            && let Some(endpoint) = endpoint_from_authority(auth, info.server_port)
        {
            return endpoint;
        }

        info.default_server.clone()
    }
}

/// Tracks the active server span for one HTTP request through flush or failure.
pub(crate) struct HttpSpan {
    span: Span,
    error_set: bool,
}

impl HttpSpan {
    /// Records the final HTTP status code and marks 5xx responses as errors.
    pub(crate) fn record_status(&mut self, status: StatusCode) {
        self.span.set_attribute(KeyValue::new(
            HTTP_RESPONSE_STATUS_CODE,
            i64::from(status.as_u16()),
        ));
        if status.is_server_error() {
            self.span
                .set_attribute(KeyValue::new(ERROR_TYPE, status.as_str().to_owned()));
            self.span.set_status(Status::error(""));
            self.error_set = true;
        }
    }

    /// Ends the span after response bytes flush cleanly to the socket.
    pub(crate) fn finish(mut self) {
        self.span.end();
    }

    /// Ends the span with an error when the connection, stream, or write fails.
    pub(crate) fn abort(mut self, error_type: &'static str, message: &'static str) {
        if !self.error_set {
            self.span
                .set_attribute(KeyValue::new(ERROR_TYPE, error_type));
            self.span.set_status(Status::error(message));
        }
        self.span.end();
    }
}

fn collect_request_attributes(
    out: &mut Vec<KeyValue>,
    parts: &Parts,
    canonical_method: Option<&'static str>,
    https: bool,
    remote: &PeerAddr,
    conn_cache: &ConnCache,
    info: &ServerInfo,
) {
    out.push(KeyValue::new(
        HTTP_REQUEST_METHOD,
        canonical_method.unwrap_or("_OTHER"),
    ));
    if canonical_method.is_none() {
        out.push(KeyValue::new(
            HTTP_REQUEST_METHOD_ORIGINAL,
            parts.method.as_str().to_owned(),
        ));
    }
    out.push(KeyValue::new(
        URL_SCHEME,
        if https { "https" } else { "http" },
    ));
    let path = parts.uri.path();
    let path_val = if path == "/" {
        StringValue::from("/")
    } else {
        StringValue::from(path.to_owned())
    };
    out.push(KeyValue::new(URL_PATH, path_val));
    if let Some(query) = parts.uri.query() {
        out.push(KeyValue::new(URL_QUERY, query.to_owned()));
    }
    out.push(KeyValue::new(
        NETWORK_PROTOCOL_VERSION,
        protocol_version(parts.version),
    ));

    let server =
        conn_cache.server_endpoint(parts.version, &parts.headers, parts.uri.authority(), info);
    out.push(KeyValue::new(SERVER_ADDRESS, server.addr));
    out.push(KeyValue::new(SERVER_PORT, server.port));

    if let Some(client) = conn_cache.client_endpoint(remote) {
        out.push(KeyValue::new(CLIENT_ADDRESS, client.addr));
        out.push(KeyValue::new(CLIENT_PORT, client.port));
    }
    if let Some(ua) = parts
        .headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        out.push(KeyValue::new(USER_AGENT_ORIGINAL, ua.to_owned()));
    }
}

/// Extracts the parent context, starts the server span, and replaces `traceparent` on `parts`.
pub(crate) fn start_request(
    tracer: &SdkTracer,
    parts: &mut Parts,
    https: bool,
    remote: &PeerAddr,
    conn_cache: &ConnCache,
    info: &ServerInfo,
) -> Option<HttpSpan> {
    let parent_cx = rapira_otel::extract_parent(&parts.headers);
    let canonical_method = known_method(&parts.method);
    let span_name = canonical_method.unwrap_or("HTTP");

    let mut builder = SpanBuilder::from_name(span_name).with_kind(SpanKind::Server);
    let prebuilt = info.sampler_hint.likely_recording(&parent_cx);
    if prebuilt {
        let mut attrs = Vec::with_capacity(INITIAL_ATTR_CAPACITY);
        collect_request_attributes(
            &mut attrs,
            parts,
            canonical_method,
            https,
            remote,
            conn_cache,
            info,
        );
        builder.attributes = Some(attrs);
    }

    let mut span = tracer.build_with_context(builder, &parent_cx);
    rapira_otel::replace_traceparent(&span, &mut parts.headers);
    if !span.is_recording() {
        return None;
    }

    if !prebuilt {
        let mut attrs = Vec::with_capacity(INITIAL_ATTR_CAPACITY);
        collect_request_attributes(
            &mut attrs,
            parts,
            canonical_method,
            https,
            remote,
            conn_cache,
            info,
        );
        span.set_attributes(attrs);
    }

    Some(HttpSpan {
        span,
        error_set: false,
    })
}

fn known_method(method: &Method) -> Option<&'static str> {
    match *method {
        Method::GET => Some("GET"),
        Method::HEAD => Some("HEAD"),
        Method::POST => Some("POST"),
        Method::PUT => Some("PUT"),
        Method::DELETE => Some("DELETE"),
        Method::CONNECT => Some("CONNECT"),
        Method::OPTIONS => Some("OPTIONS"),
        Method::TRACE => Some("TRACE"),
        Method::PATCH => Some("PATCH"),
        Method::QUERY => Some("QUERY"),
        _ => None,
    }
}

fn protocol_version(version: Version) -> &'static str {
    match version {
        Version::HTTP_10 => "1.0",
        Version::HTTP_2 => "2",
        Version::HTTP_3 => "3",
        _ => "1.1",
    }
}

fn endpoint_from_authority(auth: &Authority, default_port: u16) -> Option<Endpoint> {
    let host = auth.host().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return None;
    }
    let port = auth.port_u16().unwrap_or(default_port);
    Some(Endpoint::from_host_port(host, port))
}

fn parse_host_header(h: &HeaderValue, cfg_port: u16) -> Option<Endpoint> {
    let s = h.to_str().ok()?.trim();
    if s.is_empty() {
        return None;
    }
    let auth = Authority::from_str(s).ok()?;
    endpoint_from_authority(&auth, cfg_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_method_normalization_matches_semconv() {
        struct Case {
            name: &'static str,
            raw: &'static str,
            want_method: &'static str,
            want_original: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "GET is known",
                raw: "GET",
                want_method: "GET",
                want_original: None,
            },
            Case {
                name: "HEAD is known",
                raw: "HEAD",
                want_method: "HEAD",
                want_original: None,
            },
            Case {
                name: "POST is known",
                raw: "POST",
                want_method: "POST",
                want_original: None,
            },
            Case {
                name: "PUT is known",
                raw: "PUT",
                want_method: "PUT",
                want_original: None,
            },
            Case {
                name: "DELETE is known",
                raw: "DELETE",
                want_method: "DELETE",
                want_original: None,
            },
            Case {
                name: "CONNECT is known",
                raw: "CONNECT",
                want_method: "CONNECT",
                want_original: None,
            },
            Case {
                name: "OPTIONS is known",
                raw: "OPTIONS",
                want_method: "OPTIONS",
                want_original: None,
            },
            Case {
                name: "TRACE is known",
                raw: "TRACE",
                want_method: "TRACE",
                want_original: None,
            },
            Case {
                name: "PATCH is known",
                raw: "PATCH",
                want_method: "PATCH",
                want_original: None,
            },
            Case {
                name: "QUERY is known",
                raw: "QUERY",
                want_method: "QUERY",
                want_original: None,
            },
            Case {
                name: "mixed case GeT falls back to _OTHER",
                raw: "GeT",
                want_method: "_OTHER",
                want_original: Some("GeT"),
            },
            Case {
                name: "WebDAV PROPFIND falls back to _OTHER",
                raw: "PROPFIND",
                want_method: "_OTHER",
                want_original: Some("PROPFIND"),
            },
        ];

        for case in cases {
            let method = Method::from_bytes(case.raw.as_bytes()).unwrap();
            let known = known_method(&method);
            let got_method = known.unwrap_or("_OTHER");
            let got_original = known.is_none().then(|| method.as_str());
            assert_eq!(got_method, case.want_method, "{}", case.name);
            assert_eq!(got_original, case.want_original, "{}", case.name);
        }
    }

    #[test]
    fn server_address_and_port_resolution() {
        struct Case {
            name: &'static str,
            hosts: &'static [&'static str],
            uri_auth: Option<&'static str>,
            want_addr: &'static str,
            want_port: i64,
        }
        let cases = [
            Case {
                name: "Host with port overrides config",
                hosts: &["api.example.com:8443"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 8443,
            },
            Case {
                name: "Host without port keeps host and falls back to config port",
                hosts: &["api.example.com"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 8000,
            },
            Case {
                name: "IPv6 literal strips brackets",
                hosts: &["[::1]:9090"],
                uri_auth: None,
                want_addr: "::1",
                want_port: 9090,
            },
            Case {
                name: "missing Host uses URI authority",
                hosts: &[],
                uri_auth: Some("backend.internal:7000"),
                want_addr: "backend.internal",
                want_port: 7000,
            },
            Case {
                name: "duplicate or invalid Host falls back to config",
                hosts: &["one.test", "two.test"],
                uri_auth: None,
                want_addr: "configured.local",
                want_port: 8000,
            },
            Case {
                name: "malformed Host falls back to config",
                hosts: &["bad host!"],
                uri_auth: None,
                want_addr: "configured.local",
                want_port: 8000,
            },
            Case {
                name: "port zero is preserved",
                hosts: &["api.example.com:0"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 0,
            },
            Case {
                name: "port 65535 is preserved",
                hosts: &["api.example.com:65535"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 65535,
            },
            Case {
                name: "overflowing port falls back to config port",
                hosts: &["api.example.com:65536"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 8000,
            },
            Case {
                name: "empty port after colon falls back to config port",
                hosts: &["api.example.com:"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 8000,
            },
            Case {
                name: "non-numeric port falls back to config port",
                hosts: &["api.example.com:abc"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 8000,
            },
            Case {
                name: "leading-zero port matches u16 parse",
                hosts: &["api.example.com:00080"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 80,
            },
            Case {
                name: "userinfo prefix extracts host and port via Authority",
                hosts: &["user@api.example.com:8443"],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 8443,
            },
            Case {
                name: "empty host before port falls back to config",
                hosts: &[":8080"],
                uri_auth: None,
                want_addr: "configured.local",
                want_port: 8000,
            },
            Case {
                name: "surrounding whitespace in Host is trimmed",
                hosts: &["  api.example.com:8443  "],
                uri_auth: None,
                want_addr: "api.example.com",
                want_port: 8443,
            },
            Case {
                name: "IPv6 literal without port falls back to config port",
                hosts: &["[::1]"],
                uri_auth: None,
                want_addr: "::1",
                want_port: 8000,
            },
        ];

        for case in cases {
            let mut headers = HeaderMap::new();
            for &h in case.hosts {
                headers.append(header::HOST, h.parse().unwrap());
            }
            let uri_auth = case.uri_auth.map(|s| Authority::from_str(s).unwrap());
            let info = ServerInfo::new("configured.local", 8000, SamplerHint::AlwaysRecord);
            let server = ConnCache::default().server_endpoint(
                Version::HTTP_11,
                &headers,
                uri_auth.as_ref(),
                &info,
            );
            assert_eq!(server.addr.as_str(), case.want_addr, "{}", case.name);
            assert_eq!(server.port, case.want_port, "{}", case.name);
        }

        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "host.example:9000".parse().unwrap());
        let uri_auth = Authority::from_str("authority.example:8443").unwrap();
        let info = ServerInfo::new("configured.local", 8000, SamplerHint::AlwaysRecord);
        let h2_cache = ConnCache::default();
        let h2_server = h2_cache.server_endpoint(Version::HTTP_2, &headers, Some(&uri_auth), &info);
        assert_eq!(h2_server.addr.as_str(), "authority.example");
        assert_eq!(h2_server.port, 8443);
        assert_eq!(
            h2_cache.last_host.borrow().as_ref().map(|c| c.raw.as_ref()),
            Some(b"authority.example:8443".as_slice())
        );
        let h2_cached = h2_cache.server_endpoint(Version::HTTP_2, &headers, Some(&uri_auth), &info);
        assert_eq!(h2_cached.addr.as_str(), "authority.example");
        assert_eq!(h2_cached.port, 8443);
        let h2_host_fallback =
            ConnCache::default().server_endpoint(Version::HTTP_2, &headers, None, &info);
        assert_eq!(h2_host_fallback.addr.as_str(), "host.example");
        assert_eq!(h2_host_fallback.port, 9000);
        assert_eq!(protocol_version(Version::HTTP_2), "2");
        let h3_server =
            ConnCache::default().server_endpoint(Version::HTTP_3, &headers, Some(&uri_auth), &info);
        assert_eq!(h3_server.addr.as_str(), "authority.example");
        assert_eq!(h3_server.port, 8443);
        let h3_host_fallback =
            ConnCache::default().server_endpoint(Version::HTTP_3, &headers, None, &info);
        assert_eq!(h3_host_fallback.addr.as_str(), "host.example");
        assert_eq!(h3_host_fallback.port, 9000);
        assert_eq!(protocol_version(Version::HTTP_3), "3");
    }

    #[test]
    fn conn_cache_caches_host_and_client_attributes() {
        let info = ServerInfo::new("configured.local", 8000, SamplerHint::AlwaysRecord);
        let cache = ConnCache::default();

        struct Step {
            name: &'static str,
            hosts: &'static [&'static str],
            uri_auth: Option<&'static str>,
            want_addr: &'static str,
            want_port: i64,
            want_cached_raw: Option<&'static [u8]>,
        }
        let steps = [
            Step {
                name: "initial valid Host populates cache",
                hosts: &["one.example:8080"],
                uri_auth: None,
                want_addr: "one.example",
                want_port: 8080,
                want_cached_raw: Some(b"one.example:8080"),
            },
            Step {
                name: "repeated Host hits cache",
                hosts: &["one.example:8080"],
                uri_auth: None,
                want_addr: "one.example",
                want_port: 8080,
                want_cached_raw: Some(b"one.example:8080"),
            },
            Step {
                name: "invalid Host falls back to uri_authority without poisoning cache",
                hosts: &["bad host!"],
                uri_auth: Some("fallback.internal:7000"),
                want_addr: "fallback.internal",
                want_port: 7000,
                want_cached_raw: Some(b"one.example:8080"),
            },
            Step {
                name: "duplicate Host falls back to info default without poisoning cache",
                hosts: &["a.test", "b.test"],
                uri_auth: None,
                want_addr: "configured.local",
                want_port: 8000,
                want_cached_raw: Some(b"one.example:8080"),
            },
            Step {
                name: "new valid Host replaces cached entry",
                hosts: &["two.example:9090"],
                uri_auth: None,
                want_addr: "two.example",
                want_port: 9090,
                want_cached_raw: Some(b"two.example:9090"),
            },
        ];

        for step in steps {
            let mut headers = HeaderMap::new();
            for &h in step.hosts {
                headers.append(header::HOST, h.parse().unwrap());
            }
            let uri_auth = step.uri_auth.map(|s| Authority::from_str(s).unwrap());
            let server =
                cache.server_endpoint(Version::HTTP_11, &headers, uri_auth.as_ref(), &info);
            assert_eq!(server.addr.as_str(), step.want_addr, "{}", step.name);
            assert_eq!(server.port, step.want_port, "{}", step.name);
            assert_eq!(
                cache.last_host.borrow().as_ref().map(|c| c.raw.as_ref()),
                step.want_cached_raw,
                "{}",
                step.name
            );
        }

        let inet_remote = PeerAddr::Inet(([10, 0, 0, 5], 54321).into());
        let client = cache
            .client_endpoint(&inet_remote)
            .expect("inet peer must cache endpoint");
        assert_eq!(client.addr.as_str(), "10.0.0.5");
        assert_eq!(client.port, 54321);
        // Repeat call reuses cached OnceCell entry.
        let cached_client = cache
            .client_endpoint(&PeerAddr::Unix(None))
            .expect("OnceCell must reuse cached inet endpoint");
        assert_eq!(cached_client.addr.as_str(), "10.0.0.5");
        assert_eq!(cached_client.port, 54321);
        let unix_cache = ConnCache::default();
        assert!(unix_cache.client_endpoint(&PeerAddr::Unix(None)).is_none());
    }

    #[test]
    fn start_request_prebuilt_and_lazy_paths_export_identical_attributes() {
        use std::sync::{Arc, Mutex};

        use rapira_otel::opentelemetry::InstrumentationScope;
        use rapira_otel::opentelemetry::trace::TracerProvider as _;
        use rapira_otel::opentelemetry_sdk::error::OTelSdkResult;
        use rapira_otel::opentelemetry_sdk::trace::{
            Sampler, SdkTracerProvider, SpanData, SpanExporter,
        };

        #[derive(Clone, Debug)]
        struct LocalExporter(Arc<Mutex<Vec<SpanData>>>);

        impl SpanExporter for LocalExporter {
            async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
                self.0.lock().unwrap().extend(batch);
                Ok(())
            }
        }

        let exported = Arc::new(Mutex::new(Vec::new()));
        let provider_on = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_simple_exporter(LocalExporter(Arc::clone(&exported)))
            .build();
        let tracer_on =
            provider_on.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());

        let provider_off = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOff)
            .with_simple_exporter(LocalExporter(Arc::clone(&exported)))
            .build();
        let tracer_off =
            provider_off.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());

        let provider_parent = SdkTracerProvider::builder()
            .with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOn)))
            .with_simple_exporter(LocalExporter(Arc::clone(&exported)))
            .build();
        let tracer_parent =
            provider_parent.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());

        let remote = PeerAddr::Inet(([127, 0, 0, 1], 40000).into());

        struct Case {
            name: &'static str,
            uri: &'static str,
            https: bool,
            want_path: &'static str,
            want_query: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "root path uses static slash",
                uri: "/",
                https: false,
                want_path: "/",
                want_query: None,
            },
            Case {
                name: "non-root path with query",
                uri: "/items?page=2",
                https: false,
                want_path: "/items",
                want_query: Some("page=2"),
            },
            Case {
                name: "https request records https scheme",
                uri: "/secure",
                https: true,
                want_path: "/secure",
                want_query: None,
            },
        ];

        for case in cases {
            let lazy_info = ServerInfo::new("configured.local", 8000, SamplerHint::NeverRecord);
            let prebuilt_info =
                ServerInfo::new("configured.local", 8000, SamplerHint::AlwaysRecord);
            let cache = ConnCache::default();

            for info in [&lazy_info, &prebuilt_info] {
                let (mut parts, ()) = http::Request::builder()
                    .method("GET")
                    .uri(case.uri)
                    .header(header::HOST, "api.example.com:8443")
                    .header(header::USER_AGENT, "bench/1.0")
                    .body(())
                    .unwrap()
                    .into_parts();
                let mut span =
                    start_request(&tracer_on, &mut parts, case.https, &remote, &cache, info)
                        .expect("AlwaysOn span must record");
                span.record_status(StatusCode::OK);
                span.finish();
            }

            let mut want = vec![
                KeyValue::new(HTTP_REQUEST_METHOD, "GET"),
                KeyValue::new(URL_SCHEME, if case.https { "https" } else { "http" }),
                KeyValue::new(URL_PATH, case.want_path),
            ];
            if let Some(q) = case.want_query {
                want.push(KeyValue::new(URL_QUERY, q));
            }
            want.extend([
                KeyValue::new(NETWORK_PROTOCOL_VERSION, "1.1"),
                KeyValue::new(SERVER_ADDRESS, "api.example.com"),
                KeyValue::new(SERVER_PORT, 8443_i64),
                KeyValue::new(CLIENT_ADDRESS, "127.0.0.1"),
                KeyValue::new(CLIENT_PORT, 40000_i64),
                KeyValue::new(USER_AGENT_ORIGINAL, "bench/1.0"),
                KeyValue::new(HTTP_RESPONSE_STATUS_CODE, 200_i64),
            ]);

            let spans = exported.lock().unwrap();
            let pair = &spans[spans.len() - 2..];
            assert_eq!(pair[0].attributes, want, "{} (lazy)", case.name);
            assert_eq!(pair[1].attributes, want, "{} (prebuilt)", case.name);
        }

        let parent_info = ServerInfo::new(
            "configured.local",
            8000,
            SamplerHint::ParentBased { root_likely: true },
        );
        let cache = ConnCache::default();
        let count_before_parent = exported.lock().unwrap().len();
        for (tp, want_recorded) in [
            (
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00",
                false,
            ),
            (
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                true,
            ),
            (
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00",
                false,
            ),
        ] {
            let (mut parts, ()) = http::Request::builder()
                .method("GET")
                .uri("/")
                .header(header::HOST, "api.example.com:8443")
                .header("traceparent", tp)
                .body(())
                .unwrap()
                .into_parts();
            let span = start_request(
                &tracer_parent,
                &mut parts,
                false,
                &remote,
                &cache,
                &parent_info,
            );
            assert_eq!(span.is_some(), want_recorded, "traceparent={tp}");
            if let Some(span) = span {
                span.finish();
            }
        }
        assert_eq!(exported.lock().unwrap().len(), count_before_parent + 1);

        let off_info = ServerInfo::new("configured.local", 8000, SamplerHint::NeverRecord);
        let count_before_off = exported.lock().unwrap().len();
        let (mut off_parts, ()) = http::Request::builder()
            .method("GET")
            .uri("/")
            .header(header::HOST, "api.example.com:8443")
            .body(())
            .unwrap()
            .into_parts();
        assert!(
            start_request(
                &tracer_off,
                &mut off_parts,
                false,
                &remote,
                &cache,
                &off_info
            )
            .is_none()
        );
        assert_eq!(exported.lock().unwrap().len(), count_before_off);

        let _ = provider_on.shutdown();
        let _ = provider_off.shutdown();
        let _ = provider_parent.shutdown();
    }
}
