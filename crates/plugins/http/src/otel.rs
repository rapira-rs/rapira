//! Host HTTP server span lifecycle and W3C `traceparent` replacement.

use std::str::FromStr as _;

use http::uri::Authority;
use http::{HeaderMap, Method, Request as HttpRequest, StatusCode, Version, header};
use hyper::body::Incoming;
use rapira_http_middleware::PeerAddr;
use rapira_otel::opentelemetry::KeyValue;
use rapira_otel::opentelemetry::trace::{Span as _, SpanBuilder, SpanKind, Status, Tracer as _};
use rapira_otel::opentelemetry_sdk::trace::{SdkTracer, Span};
use rapira_otel::opentelemetry_semantic_conventions::trace::{
    CLIENT_ADDRESS, CLIENT_PORT, ERROR_TYPE, HTTP_REQUEST_METHOD, HTTP_REQUEST_METHOD_ORIGINAL,
    HTTP_RESPONSE_STATUS_CODE, NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS, SERVER_PORT, URL_PATH,
    URL_QUERY, URL_SCHEME, USER_AGENT_ORIGINAL,
};

use crate::Config;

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

/// Extracts the parent context, starts the server span, and replaces `traceparent` on `req`.
pub(crate) fn start_request(
    tracer: &SdkTracer,
    req: &mut HttpRequest<Incoming>,
    remote: &PeerAddr,
    cfg: &Config,
) -> Option<HttpSpan> {
    let parent_cx = rapira_otel::extract_parent(req.headers());
    let canonical_method = known_method(req.method());
    let span_name = canonical_method.unwrap_or("HTTP");

    let mut span = tracer.build_with_context(
        SpanBuilder::from_name(span_name).with_kind(SpanKind::Server),
        &parent_cx,
    );
    rapira_otel::replace_traceparent(&span, req.headers_mut());
    if !span.is_recording() {
        return None;
    }

    span.set_attribute(KeyValue::new(
        HTTP_REQUEST_METHOD,
        canonical_method.unwrap_or("_OTHER"),
    ));
    if canonical_method.is_none() {
        span.set_attribute(KeyValue::new(
            HTTP_REQUEST_METHOD_ORIGINAL,
            req.method().as_str().to_owned(),
        ));
    }
    span.set_attribute(KeyValue::new(URL_SCHEME, "http"));
    span.set_attribute(KeyValue::new(URL_PATH, req.uri().path().to_owned()));
    if let Some(query) = req.uri().query() {
        span.set_attribute(KeyValue::new(URL_QUERY, query.to_owned()));
    }
    span.set_attribute(KeyValue::new(
        NETWORK_PROTOCOL_VERSION,
        protocol_version(req.version()),
    ));

    let (server_addr, server_port) = server_address_port(
        req.headers(),
        req.uri().authority(),
        &cfg.server_name,
        cfg.server_port,
    );
    span.set_attribute(KeyValue::new(SERVER_ADDRESS, server_addr));
    span.set_attribute(KeyValue::new(SERVER_PORT, server_port));

    if let PeerAddr::Inet(sa) = remote {
        span.set_attribute(KeyValue::new(CLIENT_ADDRESS, sa.ip().to_string()));
        span.set_attribute(KeyValue::new(CLIENT_PORT, i64::from(sa.port())));
    }
    if let Some(ua) = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
    {
        span.set_attribute(KeyValue::new(USER_AGENT_ORIGINAL, ua.to_owned()));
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

fn server_address_port(
    headers: &HeaderMap,
    uri_authority: Option<&Authority>,
    cfg_name: &str,
    cfg_port: u16,
) -> (String, i64) {
    let mut hosts = headers.get_all(header::HOST).iter();
    let header_authority = match (hosts.next(), hosts.next()) {
        (Some(h), None) => h
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| Authority::from_str(s).ok()),
        _ => None,
    };

    if let Some(auth) = header_authority.as_ref().or(uri_authority) {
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
}
