//! Host HTTP server span lifecycle and W3C `traceparent` replacement.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::str::FromStr as _;
use std::sync::Arc;

use http::uri::Authority;
use http::{HeaderMap, HeaderValue, Method, StatusCode, Version, header, request::Parts};
use rapira_http_middleware::PeerAddr;
use rapira_otel::opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, Tracer as _};
use rapira_otel::opentelemetry::{KeyValue, StringValue};
use rapira_otel::opentelemetry_sdk::trace::{SdkTracer, Span};
use rapira_otel::opentelemetry_semantic_conventions::trace::{
    CLIENT_ADDRESS, CLIENT_PORT, ERROR_TYPE, HTTP_REQUEST_METHOD, HTTP_REQUEST_METHOD_ORIGINAL,
    HTTP_RESPONSE_STATUS_CODE, NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS, SERVER_PORT, URL_PATH,
    URL_QUERY, URL_SCHEME, USER_AGENT_ORIGINAL,
};

use crate::Config;

/// Fits standard HTTP request attributes plus `http.response.status_code` and `error.type` in one allocation.
const INITIAL_ATTR_CAPACITY: usize = 12;

#[derive(Clone)]
struct Endpoint {
    addr: StringValue,
    port: i64,
}

struct ParsedHost<'a> {
    host: Cow<'a, str>,
    port: i64,
}

/// Per-shard OpenTelemetry server defaults with a shard-local refcounted server name.
pub(crate) struct OtelShard {
    default_server: Endpoint,
    server_port: u16,
    likely_recording: Cell<bool>,
}

impl OtelShard {
    pub(crate) fn new(cfg: &Config) -> Self {
        Self {
            default_server: Endpoint {
                addr: StringValue::from(Arc::<str>::from(cfg.server_name.as_str())),
                port: i64::from(cfg.server_port),
            },
            server_port: cfg.server_port,
            likely_recording: Cell::new(false),
        }
    }
}

struct CachedHost {
    raw: Box<[u8]>,
    endpoint: Endpoint,
}

/// `!Send` per-connection cache for repeated OpenTelemetry peer and `Host` attributes.
pub(crate) struct ConnCache {
    client: OnceCell<Option<Endpoint>>,
    last_host: RefCell<Option<CachedHost>>,
}

impl ConnCache {
    pub(crate) fn new() -> Self {
        Self {
            client: OnceCell::new(),
            last_host: RefCell::new(None),
        }
    }

    fn client_endpoint(&self, remote: &PeerAddr) -> Option<Endpoint> {
        self.client
            .get_or_init(|| match remote {
                PeerAddr::Inet(sa) => {
                    let ip: Arc<str> = Arc::from(sa.ip().to_string());
                    Some(Endpoint {
                        addr: StringValue::from(ip),
                        port: i64::from(sa.port()),
                    })
                }
                PeerAddr::Unix(_) => None,
            })
            .clone()
    }

    fn server_endpoint(
        &self,
        headers: &HeaderMap,
        uri_authority: Option<&Authority>,
        shard: &OtelShard,
    ) -> Endpoint {
        let mut hosts = headers.get_all(header::HOST).iter();
        if let (Some(h), None) = (hosts.next(), hosts.next()) {
            let raw = h.as_bytes();
            if let Some(cached) = self.last_host.borrow().as_ref()
                && cached.raw.as_ref() == raw
            {
                return cached.endpoint.clone();
            }
            if let Some(parsed) = parse_host_header(h, shard.server_port) {
                let endpoint = Endpoint {
                    addr: StringValue::from(Arc::<str>::from(parsed.host.as_ref())),
                    port: parsed.port,
                };
                *self.last_host.borrow_mut() = Some(CachedHost {
                    raw: Box::from(raw),
                    endpoint: endpoint.clone(),
                });
                return endpoint;
            }
        }

        if let Some(auth) = uri_authority {
            let host = auth.host().trim_start_matches('[').trim_end_matches(']');
            if !host.is_empty() {
                let port = auth.port_u16().unwrap_or(shard.server_port);
                return Endpoint {
                    addr: StringValue::from(host.to_owned()),
                    port: i64::from(port),
                };
            }
        }

        shard.default_server.clone()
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
    remote: &PeerAddr,
    conn_cache: &ConnCache,
    shard: &OtelShard,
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
    out.push(KeyValue::new(URL_SCHEME, "http"));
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

    let server = conn_cache.server_endpoint(&parts.headers, parts.uri.authority(), shard);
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
    remote: &PeerAddr,
    conn_cache: &ConnCache,
    shard: &OtelShard,
) -> Option<HttpSpan> {
    let parent_cx = rapira_otel::extract_parent(&parts.headers);
    let canonical_method = known_method(&parts.method);
    let span_name = canonical_method.unwrap_or("HTTP");

    let mut builder = SpanBuilder::from_name(span_name).with_kind(SpanKind::Server);
    let prebuilt = shard.likely_recording.get();
    if prebuilt {
        let mut attrs = Vec::with_capacity(INITIAL_ATTR_CAPACITY);
        collect_request_attributes(
            &mut attrs,
            parts,
            canonical_method,
            remote,
            conn_cache,
            shard,
        );
        builder.attributes = Some(attrs);
    }

    let mut span = tracer.build_with_context(builder, &parent_cx);
    rapira_otel::replace_traceparent(&span, &mut parts.headers);
    let recording = span.is_recording();
    if recording != prebuilt {
        shard.likely_recording.set(recording);
    }
    if !recording {
        return None;
    }

    if !prebuilt {
        let mut attrs = Vec::with_capacity(INITIAL_ATTR_CAPACITY);
        collect_request_attributes(
            &mut attrs,
            parts,
            canonical_method,
            remote,
            conn_cache,
            shard,
        );
        span.set_attributes(attrs);
    }

    Some(HttpSpan {
        span,
        error_set: false,
    })
}

fn known_method(method: &Method) -> Option<&'static str> {
    if *method == Method::GET {
        Some("GET")
    } else if *method == Method::HEAD {
        Some("HEAD")
    } else if *method == Method::POST {
        Some("POST")
    } else if *method == Method::PUT {
        Some("PUT")
    } else if *method == Method::DELETE {
        Some("DELETE")
    } else if *method == Method::CONNECT {
        Some("CONNECT")
    } else if *method == Method::OPTIONS {
        Some("OPTIONS")
    } else if *method == Method::TRACE {
        Some("TRACE")
    } else if *method == Method::PATCH {
        Some("PATCH")
    } else if method.as_str() == "QUERY" {
        Some("QUERY")
    } else {
        None
    }
}

fn protocol_version(version: Version) -> &'static str {
    match version {
        Version::HTTP_10 => "1.0",
        _ => "1.1",
    }
}

/// Parses plain ASCII `host` or `host:port` values without allocating an `Authority`.
fn parse_simple_host_port(s: &str, cfg_port: u16) -> Option<ParsedHost<'_>> {
    let bytes = s.as_bytes();
    let mut colon = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b.is_ascii_alphanumeric() || b == b'.' || b == b'-' {
            continue;
        }
        if b == b':' {
            colon = Some(i);
            break;
        }
        return None;
    }
    let Some(colon) = colon else {
        return (!s.is_empty()).then_some(ParsedHost {
            host: Cow::Borrowed(s),
            port: i64::from(cfg_port),
        });
    };
    if colon == 0 {
        return None;
    }
    let port_bytes = &bytes[colon + 1..];
    if port_bytes.is_empty() {
        return None;
    }
    let mut port: u32 = 0;
    for &b in port_bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        port = port * 10 + u32::from(b - b'0');
        if port > u32::from(u16::MAX) {
            return None;
        }
    }
    Some(ParsedHost {
        host: Cow::Borrowed(&s[..colon]),
        port: i64::from(port),
    })
}

fn parse_host_header(h: &HeaderValue, cfg_port: u16) -> Option<ParsedHost<'_>> {
    let s = h.to_str().ok()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(parsed) = parse_simple_host_port(s, cfg_port) {
        return Some(parsed);
    }
    let auth = Authority::from_str(s).ok()?;
    let host = auth.host().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return None;
    }
    let port = auth.port_u16().unwrap_or(cfg_port);
    Some(ParsedHost {
        host: Cow::Owned(host.to_owned()),
        port: i64::from(port),
    })
}

pub fn server_address_port(
    headers: &HeaderMap,
    uri_authority: Option<&Authority>,
    cfg_name: &str,
    cfg_port: u16,
) -> (String, i64) {
    let mut hosts = headers.get_all(header::HOST).iter();
    if let (Some(h), None) = (hosts.next(), hosts.next())
        && let Some(parsed) = parse_host_header(h, cfg_port)
    {
        return (parsed.host.into_owned(), parsed.port);
    }

    if let Some(auth) = uri_authority {
        let host = auth.host().trim_start_matches('[').trim_end_matches(']');
        if !host.is_empty() {
            let port = auth.port_u16().unwrap_or(cfg_port);
            return (host.to_owned(), i64::from(port));
        }
    }

    (cfg_name.to_owned(), i64::from(cfg_port))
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
            let (addr, port) =
                server_address_port(&headers, uri_auth.as_ref(), "configured.local", 8000);
            assert_eq!(addr, case.want_addr, "{}", case.name);
            assert_eq!(port, case.want_port, "{}", case.name);
        }
    }

    #[test]
    fn conn_cache_caches_host_and_client_attributes() {
        use rapira_net::ListenAddr;
        use std::path::PathBuf;
        use std::time::Duration;

        let cfg = Config {
            listen: ListenAddr::Tcp(([127, 0, 0, 1], 8000).into()),
            server_name: "configured.local".to_owned(),
            server_port: 8000,
            max_body_size: 1024,
            superglobals: false,
            write_timeout: Duration::from_secs(1),
            keepalive_timeout: Duration::from_secs(1),
            middleware: Vec::new(),
            uploads: None,
            sendfile_root: PathBuf::new(),
        };
        let shard = OtelShard::new(&cfg);
        let cache = ConnCache::new();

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
                name: "duplicate Host falls back to shard default without poisoning cache",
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
            let server = cache.server_endpoint(&headers, uri_auth.as_ref(), &shard);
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
        let unix_cache = ConnCache::new();
        assert!(unix_cache.client_endpoint(&PeerAddr::Unix(None)).is_none());
    }

    #[test]
    fn start_request_prebuilt_and_lazy_paths_export_identical_attributes() {
        use std::path::PathBuf;
        use std::sync::Mutex;
        use std::time::Duration;

        use rapira_net::ListenAddr;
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

        let cfg = Config {
            listen: ListenAddr::Tcp(([127, 0, 0, 1], 8000).into()),
            server_name: "configured.local".to_owned(),
            server_port: 8000,
            max_body_size: 1024,
            superglobals: false,
            write_timeout: Duration::from_secs(1),
            keepalive_timeout: Duration::from_secs(1),
            middleware: Vec::new(),
            uploads: None,
            sendfile_root: PathBuf::new(),
        };
        let remote = PeerAddr::Inet(([127, 0, 0, 1], 40000).into());

        struct Case {
            name: &'static str,
            uri: &'static str,
            want_path: &'static str,
            want_query: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "root path uses static slash",
                uri: "/",
                want_path: "/",
                want_query: None,
            },
            Case {
                name: "non-root path with query",
                uri: "/items?page=2",
                want_path: "/items",
                want_query: Some("page=2"),
            },
        ];

        for case in cases {
            let shard = OtelShard::new(&cfg);
            let cache = ConnCache::new();
            assert!(!shard.likely_recording.get(), "{}", case.name);

            for _ in 0..2 {
                let (mut parts, ()) = http::Request::builder()
                    .method("GET")
                    .uri(case.uri)
                    .header(header::HOST, "api.example.com:8443")
                    .header(header::USER_AGENT, "bench/1.0")
                    .body(())
                    .unwrap()
                    .into_parts();
                let mut span = start_request(&tracer_on, &mut parts, &remote, &cache, &shard)
                    .expect("AlwaysOn span must record");
                assert!(shard.likely_recording.get(), "{}", case.name);
                span.record_status(StatusCode::OK);
                span.finish();
            }

            let mut want = vec![
                KeyValue::new(HTTP_REQUEST_METHOD, "GET"),
                KeyValue::new(URL_SCHEME, "http"),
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

        let shard = OtelShard::new(&cfg);
        let cache = ConnCache::new();
        let (mut warm_parts, ()) = http::Request::builder()
            .method("GET")
            .uri("/")
            .header(header::HOST, "api.example.com:8443")
            .body(())
            .unwrap()
            .into_parts();
        start_request(&tracer_on, &mut warm_parts, &remote, &cache, &shard)
            .unwrap()
            .finish();
        assert!(shard.likely_recording.get());
        let count_before_off = exported.lock().unwrap().len();

        let (mut off_parts, ()) = http::Request::builder()
            .method("GET")
            .uri("/")
            .header(header::HOST, "api.example.com:8443")
            .body(())
            .unwrap()
            .into_parts();
        assert!(start_request(&tracer_off, &mut off_parts, &remote, &cache, &shard).is_none());
        assert!(!shard.likely_recording.get());
        assert_eq!(exported.lock().unwrap().len(), count_before_off);

        let _ = provider_on.shutdown();
        let _ = provider_off.shutdown();
    }
}
