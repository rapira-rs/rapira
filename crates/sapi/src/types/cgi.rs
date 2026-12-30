use http::Method;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderName};
use std::borrow::Cow;
use std::ffi::{CStr, CString};

use super::body::CgiBody;
use super::{Addr, Authority, Request, ResponseHeaders};

/// CGI response head passed from classic and worker modes to [`CgiResponder`].
#[derive(Debug)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: ResponseHeaders,
}

impl ResponseHead {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: ResponseHeaders::new(),
        }
    }
}

/// Direct response sink for classic and worker CGI modes.
pub trait CgiResponder: Send + 'static {
    fn is_cancelled(&self) -> bool;

    fn respond(self: Box<Self>, head: ResponseHead, body: Vec<u8>, truncated: bool);

    /// Starts incremental streaming on `\flush()`. Returns `false` if the receiver closed or cancelled.
    /// Dropping the responder before `finish_stream()` aborts the stream.
    fn start_stream(&mut self, head: ResponseHead, declared_cl: Option<u64>, body: Vec<u8>)
    -> bool;

    /// Sends one body chunk on an open stream. Returns `false` if the stream closed or was interrupted.
    fn write_chunk(&mut self, chunk: &[u8]) -> bool;

    /// Completes an open stream cleanly.
    fn finish_stream(self: Box<Self>);
}

/// Parses a non-empty ASCII decimal `Content-Length` without signs or overflow.
pub fn parse_content_length(raw: &[u8]) -> Option<u64> {
    if raw.is_empty() {
        return None;
    }
    let mut val: u64 = 0;
    for &b in raw {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(val)
}

/// Returns the declared `Content-Length` if at least one header is present and every value parses to the same non-negative integer.
pub fn parse_declared_content_length(headers: &ResponseHeaders) -> Option<u64> {
    let mut declared: Option<u64> = None;
    for val in headers.get_all(CONTENT_LENGTH) {
        let len = parse_content_length(val.as_bytes().trim_ascii())?;
        if let Some(prev) = declared
            && prev != len
        {
            return None;
        }
        declared = Some(len);
    }
    declared
}

/// The CGI `Status` pseudo-field. php-src passes it as a plain header line.
/// https://www.rfc-editor.org/rfc/rfc3875#section-6.3.3
static STATUS: HeaderName = HeaderName::from_static("status");

pub(super) fn status_field_code(value: &[u8]) -> Option<u16> {
    let digits: &[u8] = value
        .split(|b| b.is_ascii_whitespace())
        .find(|token| !token.is_empty())?;
    let code: u16 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    (100..=599).contains(&code).then_some(code)
}

/// The CGI input stays valid until the PHP thread unbinds the exchange.
pub(crate) struct CgiRequest {
    pub method: Cow<'static, CStr>,
    pub query: Cow<'static, CStr>,
    pub uri: Cow<'static, CStr>,
    pub path_len: usize,
    pub ctype: Option<CString>,
    pub authorization: Option<CString>,
    pub remote: Addr,
    pub https: bool,
    pub protocol: &'static str,
    /// Synthesized `HTTP_HOST` for HTTP/2 and HTTP/3 requests that carry `:authority` without a `Host` header.
    pub http_host: Option<http::uri::Authority>,
    pub headers: crate::callbacks::CgiHeaders,
    pub body: CgiBody,
}

/// A NUL byte cannot cross the CGI boundary, so the value becomes empty.
pub(crate) fn cgi_cstring(field: &str, bytes: impl Into<Vec<u8>>) -> CString {
    CString::new(bytes).unwrap_or_else(|_| {
        tracing::warn!(target: "rapira", "{field} carries a NUL byte; registered empty");
        CString::default()
    })
}

pub fn cgi_method(method: &Method) -> Cow<'static, CStr> {
    match *method {
        Method::GET => Cow::Borrowed(c"GET"),
        Method::POST => Cow::Borrowed(c"POST"),
        Method::PUT => Cow::Borrowed(c"PUT"),
        Method::DELETE => Cow::Borrowed(c"DELETE"),
        Method::HEAD => Cow::Borrowed(c"HEAD"),
        Method::OPTIONS => Cow::Borrowed(c"OPTIONS"),
        Method::PATCH => Cow::Borrowed(c"PATCH"),
        Method::CONNECT => Cow::Borrowed(c"CONNECT"),
        Method::TRACE => Cow::Borrowed(c"TRACE"),
        Method::QUERY => Cow::Borrowed(c"QUERY"),
        _ => Cow::Owned(cgi_cstring("REQUEST_METHOD", method.as_str().as_bytes())),
    }
}

impl From<Request> for CgiRequest {
    fn from(r: Request) -> Self {
        let uri_str = r.uri.as_str();
        let (path, query) = uri_str.split_once('?').unwrap_or((uri_str, ""));
        let path_len = path.len();
        let query = if query.is_empty() {
            Cow::Borrowed(c"")
        } else {
            Cow::Owned(cgi_cstring("QUERY_STRING", query.as_bytes()))
        };
        let uri = if uri_str == "/" {
            Cow::Borrowed(c"/")
        } else {
            Cow::Owned(cgi_cstring("REQUEST_URI", uri_str.as_bytes()))
        };
        let authorization = r
            .headers
            .get(AUTHORIZATION)
            .map(|v| cgi_cstring("Authorization", v.as_bytes()));
        let ctype = r
            .headers
            .get(CONTENT_TYPE)
            .map(|v| cgi_cstring("CONTENT_TYPE", v.as_bytes()));
        let http_host = if matches!(r.protocol, "HTTP/2.0" | "HTTP/3.0")
            && !r.headers.contains_key(http::header::HOST)
        {
            match &r.authority {
                Authority::Explicit(a) => Some(a.clone()),
                Authority::None | Authority::HostHeader => None,
            }
        } else {
            None
        };
        Self {
            method: cgi_method(&r.method),
            query,
            path_len: path_len.min(uri.to_bytes().len()),
            uri,
            authorization,
            ctype,
            remote: r.remote,
            https: r.https,
            protocol: r.protocol,
            http_host,
            headers: crate::callbacks::CgiHeaders::new(r.headers),
            body: r.body.into(),
        }
    }
}

const MAX_BUFFERED_BODY: usize = 1 << 30;
/// Coalescing threshold for buffered writes once streaming has started via `\flush()`.
pub(super) const STREAM_FLUSH_THRESHOLD: usize = 64 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContentCap {
    declared: u64,
    remaining: u64,
    warned: bool,
}

impl ContentCap {
    fn new(declared: u64) -> Self {
        Self {
            declared,
            remaining: declared,
            warned: false,
        }
    }

    fn accept(&mut self, len: usize) -> usize {
        let fit = (len as u64).min(self.remaining) as usize;
        if fit < len && !self.warned {
            tracing::warn!(
                target: "php",
                "response body exceeds declared Content-Length ({} bytes); dropping surplus bytes",
                self.declared
            );
            self.warned = true;
        }
        self.remaining -= fit as u64;
        fit
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    NotSent,
    HeadSent,
    /// Body output starts during the handler, not during the teardown flush.
    BodyStreamed,
    /// Response head went onto the wire via `\flush()`.
    Streaming(Option<ContentCap>),
}

/// Encapsulated per-request CGI exchange state for classic and worker modes.
pub struct CgiExchange {
    req: CgiRequest,
    responder: Option<Box<dyn CgiResponder>>,
    pub(super) head: Option<ResponseHead>,
    pub(super) body: Vec<u8>,
    stream: StreamState,
    /// True while the teardown flush runs. Its output does not count as a streamed body.
    tearing_down: bool,
    /// Remembers a failed early flush or a handler error through shutdown.
    errored: bool,
}

impl CgiExchange {
    /// Builds the CGI view here, because the http plugin calls it on the IO thread.
    pub fn new(req: Request, responder: Box<dyn CgiResponder>) -> Self {
        Self {
            req: req.into(),
            responder: Some(responder),
            head: None,
            body: Vec::new(),
            stream: StreamState::NotSent,
            tearing_down: false,
            errored: false,
        }
    }

    #[inline]
    pub(crate) fn req(&self) -> &CgiRequest {
        &self.req
    }

    #[inline]
    pub(crate) fn req_mut(&mut self) -> &mut CgiRequest {
        &mut self.req
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.responder.as_ref().is_none_or(|r| r.is_cancelled())
    }

    pub(crate) fn head_committed(&self) -> bool {
        self.stream != StreamState::NotSent
    }

    /// Commits headers once if no head has been sent yet, running `build` only when needed.
    #[inline]
    pub(crate) fn send_headers(&mut self, build: impl FnOnce() -> (u16, ResponseHeaders)) {
        if self.stream == StreamState::NotSent {
            let (status, headers) = build();
            self.commit_head(status, headers);
        }
    }

    /// Buffers response body bytes from PHP `ub_write`, committing an implicit head on first write.
    /// Once streaming starts via `\flush()`, coalesces up to 64 KiB and drains onto the wire.
    /// Returns `Err(())` and seals or aborts the exchange when the client cancelled or the buffer cap is exceeded.
    pub(crate) fn write_body(
        &mut self,
        data: &[u8],
        fallback_status: impl FnOnce() -> u16,
    ) -> Result<usize, ()> {
        if matches!(self.stream, StreamState::Streaming(_)) {
            return self.write_streaming(data);
        }
        if self.stream == StreamState::NotSent {
            self.commit_head(fallback_status(), ResponseHeaders::new());
        }
        if let Some(responder) = &self.responder {
            if responder.is_cancelled() {
                self.finish(false);
                return Err(());
            }
            if self.body.len().saturating_add(data.len()) > MAX_BUFFERED_BODY {
                tracing::error!(
                    target: "rapira",
                    "response body exceeds the host buffer cap ({} + {} > {MAX_BUFFERED_BODY} bytes); aborting the request",
                    self.body.len(),
                    data.len()
                );
                self.finish(true);
                return Err(());
            }
            if self.body.is_empty() && !data.is_empty() {
                let cap = if self.tearing_down {
                    data.len()
                } else {
                    data.len().max(4096)
                };
                self.body.reserve(cap);
            }
            self.body.extend_from_slice(data);
            if !self.tearing_down {
                self.stream = StreamState::BodyStreamed;
            }
        }
        Ok(data.len())
    }

    /// Flushes the response head and any buffered bytes onto the wire. Returns `false` if the client cancelled or the write failed.
    pub(crate) fn flush(&mut self, fallback_status: impl FnOnce() -> u16) -> bool {
        if self.tearing_down || self.responder.is_none() {
            return true;
        }
        if self.is_cancelled() {
            self.abort_streaming();
            return false;
        }
        if matches!(self.stream, StreamState::Streaming(_)) {
            return self.flush_stream_buffer();
        }

        if self.stream == StreamState::NotSent {
            self.commit_head(fallback_status(), ResponseHeaders::new());
        }
        let head = self.head.take().unwrap_or_else(|| ResponseHead::new(200));
        let bodiless = self.is_bodiless_head(head.status);
        let declared_cl = parse_declared_content_length(&head.headers);
        let mut body = std::mem::take(&mut self.body);
        let cap = if bodiless {
            body.clear();
            None
        } else {
            declared_cl.map(|cl| {
                let mut cap = ContentCap::new(cl);
                let fit = cap.accept(body.len());
                body.truncate(fit);
                cap
            })
        };
        let sealed = bodiless || cap.is_some_and(|c| c.remaining == 0);
        self.stream = StreamState::Streaming(cap);
        let started = self
            .responder
            .as_mut()
            .is_some_and(|r| r.start_stream(head, declared_cl, body));
        if !started {
            self.abort_streaming();
            return false;
        }
        if sealed && let Some(responder) = self.responder.take() {
            responder.finish_stream();
        }
        true
    }

    fn is_bodiless_head(&self, status: u16) -> bool {
        status < 200 || matches!(status, 204 | 304) || self.req.method.as_ref() == c"HEAD"
    }

    fn abort_streaming(&mut self) {
        self.body.clear();
        self.responder = None;
    }

    fn flush_stream_buffer(&mut self) -> bool {
        if self.body.is_empty() {
            return true;
        }
        let ok = self
            .responder
            .as_mut()
            .is_some_and(|r| r.write_chunk(&self.body));
        self.body.clear();
        if !ok {
            self.abort_streaming();
        }
        ok
    }

    fn write_streaming(&mut self, data: &[u8]) -> Result<usize, ()> {
        if self.tearing_down && self.errored {
            return Ok(data.len());
        }
        let StreamState::Streaming(cap) = &mut self.stream else {
            unreachable!("write_streaming requires StreamState::Streaming");
        };
        if let Some(cap) = cap
            && cap.remaining == 0
        {
            cap.accept(data.len());
            return Ok(data.len());
        }
        let Some(responder) = &self.responder else {
            return Ok(data.len());
        };
        if responder.is_cancelled() {
            self.abort_streaming();
            return Err(());
        }
        if data.is_empty() {
            return Ok(0);
        }
        let (accepted, reached_cl) = match cap {
            Some(cap) => {
                let fit = cap.accept(data.len());
                (&data[..fit], cap.remaining == 0)
            }
            None => (data, false),
        };
        let total = self.body.len().saturating_add(accepted.len());
        let fits_buf = if reached_cl {
            !self.body.is_empty() && total <= STREAM_FLUSH_THRESHOLD
        } else {
            total < STREAM_FLUSH_THRESHOLD
        };
        if fits_buf {
            if self.body.is_empty() {
                self.body
                    .reserve(accepted.len().clamp(4096, STREAM_FLUSH_THRESHOLD));
            }
            self.body.extend_from_slice(accepted);
            if reached_cl && !self.flush_stream_buffer() {
                return Err(());
            }
        } else {
            if !self.flush_stream_buffer() {
                return Err(());
            }
            if reached_cl || accepted.len() >= STREAM_FLUSH_THRESHOLD {
                let ok = self
                    .responder
                    .as_mut()
                    .is_some_and(|r| r.write_chunk(accepted));
                if !ok {
                    self.abort_streaming();
                    return Err(());
                }
            } else {
                self.body.extend_from_slice(accepted);
            }
        }
        if reached_cl && let Some(responder) = self.responder.take() {
            responder.finish_stream();
        }
        Ok(data.len())
    }

    /// Marks the exchange as tearing down so teardown writes stay buffered instead of starting a stream.
    pub(crate) fn begin_teardown(&mut self) {
        self.tearing_down = true;
    }

    pub(crate) fn mark_errored(&mut self, errored: bool) {
        self.errored |= errored;
    }

    pub(crate) fn errored(&self) -> bool {
        self.errored
    }

    /// Sends the response at rapira_finish_request or during shutdown.
    pub(crate) fn finish_response(&mut self, failed: bool) {
        self.errored |= failed;
        self.end(self.errored);
    }

    /// The seal of a cycle. A failure gets a 500 head when none was sent, and a body cut mid-stream gets no content-length or aborts the open stream.
    pub(crate) fn end(&mut self, errored: bool) {
        if matches!(self.stream, StreamState::Streaming(_)) {
            if errored {
                self.abort_streaming();
            } else if self.flush_stream_buffer()
                && let Some(responder) = self.responder.take()
            {
                responder.finish_stream();
            }
            return;
        }
        let truncated = errored && self.stream == StreamState::BodyStreamed;
        if errored && self.stream == StreamState::NotSent {
            self.commit_head(500, ResponseHeaders::new());
        }
        self.finish(truncated);
    }

    /// The seal of a unit the worker does not serve: the status head, then End.
    pub fn refuse(&mut self, status: u16) {
        if self.stream == StreamState::NotSent {
            self.commit_head(status, ResponseHeaders::new());
        }
        self.finish(false);
    }

    fn commit_head(&mut self, mut status: u16, mut headers: ResponseHeaders) {
        for value in headers.get_all(&STATUS) {
            match status_field_code(value.as_bytes()) {
                Some(code) => status = code,
                None => tracing::warn!(
                    target: "php",
                    "ignored malformed Status field {:?}; status stays {status}",
                    String::from_utf8_lossy(value.as_bytes())
                ),
            }
        }
        headers.remove(&STATUS);
        self.head = Some(ResponseHead { status, headers });
        self.stream = StreamState::HeadSent;
    }

    /// Seals the buffered response through the responder; the responder applies transport framing rules.
    fn finish(&mut self, truncated: bool) {
        let body = std::mem::take(&mut self.body);
        let Some(responder) = self.responder.take() else {
            return;
        };
        let head = self.head.take().unwrap_or_else(|| ResponseHead::new(200));
        responder.respond(head, body, truncated);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Chunks, RequestUri};
    use http::header::{HOST, HeaderValue};

    #[test]
    fn cgi_request_sets_http_host_from_authority_on_h2_and_h3_only_without_host() {
        struct Case {
            name: &'static str,
            protocol: &'static str,
            authority: Authority,
            host_header: Option<&'static str>,
            want: Option<&'static [u8]>,
        }
        let cases = [
            Case {
                name: "http2 with explicit authority and no Host synthesizes HTTP_HOST",
                protocol: "HTTP/2.0",
                authority: Authority::Explicit(http::uri::Authority::from_static(
                    "example.test:8443",
                )),
                host_header: None,
                want: Some(b"example.test:8443"),
            },
            Case {
                name: "http3 with explicit authority and no Host synthesizes HTTP_HOST",
                protocol: "HTTP/3.0",
                authority: Authority::Explicit(http::uri::Authority::from_static(
                    "example.test:8443",
                )),
                host_header: None,
                want: Some(b"example.test:8443"),
            },
            Case {
                name: "http3 with existing Host leaves http_host empty",
                protocol: "HTTP/3.0",
                authority: Authority::Explicit(http::uri::Authority::from_static(
                    "example.test:8443",
                )),
                host_header: Some("example.test:8443"),
                want: None,
            },
            Case {
                name: "http2 with existing Host leaves http_host empty",
                protocol: "HTTP/2.0",
                authority: Authority::Explicit(http::uri::Authority::from_static(
                    "example.test:8443",
                )),
                host_header: Some("example.test:8443"),
                want: None,
            },
            Case {
                name: "http2 without explicit authority leaves http_host empty",
                protocol: "HTTP/2.0",
                authority: Authority::None,
                host_header: None,
                want: None,
            },
            Case {
                name: "http11 with explicit authority does not synthesize HTTP_HOST",
                protocol: "HTTP/1.1",
                authority: Authority::Explicit(http::uri::Authority::from_static("example.test")),
                host_header: None,
                want: None,
            },
        ];

        for case in cases {
            let mut headers = http::HeaderMap::new();
            if let Some(h) = case.host_header {
                headers.insert(HOST, HeaderValue::from_static(h));
            }
            let req = Request {
                method: Method::GET,
                uri: RequestUri::Static("/"),
                target: None,
                authority: case.authority,
                https: true,
                protocol: case.protocol,
                remote: Addr::Inet(([127, 0, 0, 1], 40000).into()),
                server: Addr::Inet(([127, 0, 0, 1], 8443).into()),
                tls: None,
                headers,
                body: Chunks::default(),
                received_at: 0.0,
            };
            let cgi = CgiRequest::from(req);
            assert_eq!(
                cgi.http_host.as_ref().map(|a| a.as_str().as_bytes()),
                case.want,
                "{}",
                case.name
            );
        }
    }
}
