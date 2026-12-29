//! Inbound HTTP request admission, Phase-1 middleware execution, body/multipart reading, and SAPI `Request` construction.

#[cfg(test)]
mod tests;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use crate::middleware::{MiddlewareChain, Peer, RequestCtx, ShortCircuit};
use bytes::{Bytes, BytesMut};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{Extensions, HeaderMap, Method, Request as HttpRequest, StatusCode, Version};
use http_body::{Body, Frame};
use http_body_util::BodyExt;
use rapira_sapi::Request;
use rapira_sapi::types::{Authority, Chunks, RequestUri};
use rapira_sapi::work::BudgetLease;

use crate::multipart::{self, MultipartBody};

/// Frames smaller than this coalesce into one buffer when multiple frames arrive.
const COALESCE_MAX: usize = 16 << 10;

/// Validated request head metadata produced once before middleware or body reads.
#[derive(Debug)]
pub struct AdmittedHead {
    pub authority: Authority,
    pub content_length: Option<u64>,
}

/// Limits for head admission and body reads.
pub(crate) struct IntakeLimits<'a> {
    pub superglobals: bool,
    pub max_body_size: usize,
    pub body_timeout: Duration,
    pub uploads: Option<&'a Arc<multipart::Uploads>>,
}

/// Result of synchronous head admission: either ready immediately on the empty-body fast path, or pending async work.
pub(crate) enum Admit<B> {
    Ready(Dispatch),
    Pending(PendingIntake<B>),
}

/// Request waiting on Phase-1 middleware or non-empty body reads.
pub(crate) struct PendingIntake<B> {
    ctx: RequestCtx,
    body: B,
    admitted: AdmittedHead,
}

/// Result of completing asynchronous intake before SAPI submission.
// Returned by value and immediately consumed; boxing `Request` adds a per-POST allocation.
#[expect(clippy::large_enum_variant)]
pub(crate) enum Prepared {
    Short(ShortCircuit),
    Dispatch(Dispatch),
}

pub struct Dispatch {
    pub request: Request,
    pub(crate) multipart: Option<Box<MultipartBody>>,
    /// The pool counts only bytes that stay in memory.
    pub(crate) budget_bytes: usize,
    pub(crate) budget_lease: Option<BudgetLease>,
    pub(crate) extensions: Extensions,
}

pub use rapira_sapi::types::parse_content_length;

/// True when `name` contains only ASCII letters, digits, and `-`, so `HTTP_*` CGI mangling cannot alias another header.
#[inline]
fn is_safe_field_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Drops request headers whose names could alias a CGI `HTTP_*` variable.
pub fn drop_unsafe_field_names(headers: &mut HeaderMap) {
    if headers.keys().all(|name| is_safe_field_name(name.as_str())) {
        return;
    }

    // Removal can move the last field into an earlier position in $_SERVER.
    // https://docs.rs/http/1.6.0/src/http/header/map.rs.html#1760-1766
    let fields = std::mem::take(headers);
    headers.reserve(fields.keys_len() - 1);
    let mut keep = false;
    headers.extend(fields.into_iter().filter(|(name, _)| {
        // A repeated value has no name. It belongs to the preceding field.
        // https://docs.rs/http/1.6.0/src/http/header/map.rs.html#2151-2153
        if let Some(name) = name {
            keep = is_safe_field_name(name.as_str());
        }
        keep
    }));
}

/// Maps a transport body-read error to the HTTP status sent to the client.
pub(crate) trait BodyReadError {
    fn status(&self) -> StatusCode;
}

/// Optional transport-level body budget accounting for protocol request bodies.
pub(crate) trait BodyBudget {
    fn release_spooled(&mut self, _bytes: usize) {}
    fn take_budget_lease(&mut self) -> Option<BudgetLease> {
        None
    }
}

fn is_reg_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
        )
}

fn is_valid_reg_name(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().copied().all(is_reg_name_byte)
}

/// Validates an HTTP/2 or HTTP/3 `:authority` or `Host` value without heap allocation.
/// Rejects empty values, non-UTF-8, userinfo, empty hosts, invalid IPv6 literals, and invalid or empty ports.
fn validate_authority_bytes(raw: &[u8]) -> Option<(&str, Option<u16>)> {
    if raw.is_empty() || raw.contains(&b'@') {
        return None;
    }
    let (host_bytes, rest) = if raw.starts_with(b"[") {
        let close = raw.iter().position(|&b| b == b']')?;
        let inner = std::str::from_utf8(&raw[1..close]).ok()?;
        inner.parse::<std::net::Ipv6Addr>().ok()?;
        (&raw[..=close], &raw[close + 1..])
    } else {
        let (h, r) = match raw.iter().position(|&b| b == b':') {
            Some(idx) => (&raw[..idx], &raw[idx..]),
            None => (raw, &b""[..]),
        };
        if !is_valid_reg_name(h) {
            return None;
        }
        (h, r)
    };
    let port = if rest.is_empty() {
        None
    } else {
        let port_bytes = rest.strip_prefix(b":")?;
        if port_bytes.is_empty() || !port_bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(std::str::from_utf8(port_bytes).ok()?.parse::<u16>().ok()?)
    };
    let host = std::str::from_utf8(host_bytes).ok()?;
    Some((host, port))
}

/// Validates Host, `:authority`, and Content-Length before middleware or body reads.
pub fn check_request(
    parts: &mut http::request::Parts,
    superglobals: bool,
    max_body_size: usize,
) -> Result<AdmittedHead, StatusCode> {
    let mut hosts = parts.headers.get_all(HOST).iter();
    let first_host = hosts.next();
    if hosts.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let host_bytes = first_host.map(|v| v.as_bytes().trim_ascii());
    let uri_authority = parts.uri.authority();

    let authority = match parts.version {
        Version::HTTP_2 | Version::HTTP_3 => {
            if matches!(host_bytes, Some(b"")) {
                return Err(StatusCode::BAD_REQUEST);
            }
            if parts.method == Method::CONNECT {
                if uri_authority.is_none() {
                    return Err(StatusCode::BAD_REQUEST);
                }
            } else if parts.uri.path_and_query().is_none() {
                return Err(StatusCode::BAD_REQUEST);
            }
            match (uri_authority, host_bytes) {
                (Some(uri_auth), Some(host_raw)) => {
                    let (u_host, u_port) = validate_authority_bytes(uri_auth.as_str().as_bytes())
                        .ok_or(StatusCode::BAD_REQUEST)?;
                    let (h_host, h_port) =
                        validate_authority_bytes(host_raw).ok_or(StatusCode::BAD_REQUEST)?;
                    if !u_host.eq_ignore_ascii_case(h_host) || u_port != h_port {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    Authority::Explicit(uri_auth.clone())
                }
                (Some(uri_auth), None) => {
                    validate_authority_bytes(uri_auth.as_str().as_bytes())
                        .ok_or(StatusCode::BAD_REQUEST)?;
                    Authority::Explicit(uri_auth.clone())
                }
                (None, Some(host_raw)) => {
                    validate_authority_bytes(host_raw).ok_or(StatusCode::BAD_REQUEST)?;
                    Authority::HostHeader
                }
                (None, None) => return Err(StatusCode::BAD_REQUEST),
            }
        }
        _ => match host_bytes {
            Some(b"") | None if parts.version == Version::HTTP_11 => {
                return Err(StatusCode::BAD_REQUEST);
            }
            Some(b) if !b.is_empty() => Authority::HostHeader,
            _ => match uri_authority {
                Some(a) if !a.as_str().is_empty() => Authority::Explicit(a.clone()),
                _ => Authority::None,
            },
        },
    };

    let content_length = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|v| parse_content_length(v.as_bytes().trim_ascii()));
    if let Some(cl) = content_length
        && cl > max_body_size as u64
    {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }

    if superglobals {
        drop_unsafe_field_names(&mut parts.headers);
    }

    Ok(AdmittedHead {
        authority,
        content_length,
    })
}

/// Prepare the request for PHP and keep the extensions for the response hooks.
pub fn build_request(ctx: RequestCtx, authority: Authority, body: ReadBody) -> Dispatch {
    let protocol = match ctx.version {
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_2 => "HTTP/2.0",
        Version::HTTP_3 => "HTTP/3.0",
        _ => "HTTP/1.1",
    };
    let uri = ctx.uri;
    let target = match ctx.version {
        Version::HTTP_2 | Version::HTTP_3 if ctx.method == Method::CONNECT => {
            uri.authority().map(|a| a.as_str().as_bytes().to_vec())
        }
        Version::HTTP_2 | Version::HTTP_3 => None,
        _ => uri.authority().map(|_| uri.to_string().into_bytes()),
    };
    let req_uri = match uri.path_and_query() {
        None => RequestUri::Static("/"),
        Some(pq) => match pq.as_str() {
            "/" => RequestUri::Static("/"),
            s if s.starts_with('/') || s == "*" => RequestUri::Parsed(uri),
            // Display restores the leading slash that an authority-only absolute-form omits, so "http://h?q" gives "/?q".
            // https://github.com/hyperium/http/blob/v1.5.0/src/uri/path.rs#L277-L291
            _ => RequestUri::Owned(pq.to_string()),
        },
    };
    let https = ctx.peer.tls.is_some();
    let request = Request {
        method: ctx.method,
        uri: req_uri,
        // For the origin and asterisk forms the target equals uri, which PHP uses when this is None.
        target,
        authority,
        https,
        protocol,
        remote: ctx.peer.remote,
        server: ctx.peer.server,
        tls: ctx.peer.tls,
        received_at: ctx.peer.received_at,
        body: body.chunks,
        headers: ctx.headers,
    };
    Dispatch {
        request,
        multipart: body.multipart,
        budget_bytes: body.budget_bytes,
        budget_lease: body.budget_lease,
        extensions: ctx.extensions,
    }
}

/// Polls `fut` once immediately; allocates or resets `sleep` only if the first poll returns `Pending`.
async fn timeout_lazy<F: Future>(
    dur: Duration,
    sleep: &mut Option<Pin<Box<tokio::time::Sleep>>>,
    fut: F,
) -> Result<F::Output, ()> {
    let mut fut = std::pin::pin!(fut);
    let mut armed = false;
    std::future::poll_fn(|cx| {
        if let Poll::Ready(out) = fut.as_mut().poll(cx) {
            return Poll::Ready(Ok(out));
        }
        let s = match sleep {
            Some(s) => {
                if !armed {
                    s.as_mut().reset(tokio::time::Instant::now() + dur);
                    armed = true;
                }
                s
            }
            None => {
                armed = true;
                sleep.insert(Box::pin(tokio::time::sleep(dur)))
            }
        };
        if s.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(()));
        }
        Poll::Pending
    })
    .await
}

/// Holds an in-progress streaming multipart parser on the async task so network waits do not pin a blocking thread.
/// Dropping an unfinished parser offloads partial spool file unlinks to the blocking pool.
struct ParserGuard(Option<Box<multipart::Parser>>);

impl Drop for ParserGuard {
    fn drop(&mut self) {
        if let Some(parser) = self.0.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn_blocking(move || drop(parser));
        }
    }
}

enum MultipartStep {
    More(Box<multipart::Parser>),
    Done(Box<MultipartBody>),
}

/// Coalesces small raw body frames while keeping single-frame bodies allocation-free.
#[derive(Default)]
struct RawBodyBuf {
    first: Option<Bytes>,
    parts: Vec<Bytes>,
    small: BytesMut,
}

impl RawBodyBuf {
    fn push(&mut self, data: Bytes) {
        if self.parts.is_empty() && self.small.is_empty() {
            let Some(prev) = self.first.take() else {
                self.first = Some(data);
                return;
            };
            if prev.len() < COALESCE_MAX && data.len() < COALESCE_MAX {
                self.small.reserve(prev.len() + data.len());
                self.small.extend_from_slice(&prev);
            } else {
                self.parts.push(prev);
            }
        }
        self.push_multi(data);
    }

    fn push_multi(&mut self, data: Bytes) {
        if data.len() < COALESCE_MAX {
            self.small.extend_from_slice(&data);
            if self.small.len() >= COALESCE_MAX {
                self.parts.push(self.small.split().freeze());
            }
            return;
        }
        if !self.small.is_empty() {
            self.parts.push(self.small.split().freeze());
        }
        self.parts.push(data);
    }

    fn into_chunks(mut self) -> Chunks {
        if let Some(one) = self.first {
            return Chunks::single(one);
        }
        if !self.small.is_empty() {
            self.parts.push(self.small.split().freeze());
        }
        Chunks::new(self.parts)
    }
}

enum BodyMode<'a> {
    Raw(RawBodyBuf),
    /// Opened lazily on the first non-empty body byte so an empty POST reaches PHP raw.
    /// Runs `multipart::Parser` on the blocking thread pool so file spooling and error-path unlinks run outside the IO task.
    Multipart {
        content_type: &'a [u8],
        uploads: &'a Arc<multipart::Uploads>,
        size_hint: Option<usize>,
        parser: ParserGuard,
    },
}

/// Returns the `Content-Type` bytes for a single multipart upload header, rejecting repeated multipart `Content-Type` headers.
fn multipart_content_type(headers: &HeaderMap, enabled: bool) -> Result<Option<&[u8]>, StatusCode> {
    if !enabled {
        return Ok(None);
    }
    let mut cts = headers.get_all(CONTENT_TYPE).iter();
    let Some(first) = cts.next() else {
        return Ok(None);
    };
    let first_bytes = first.as_bytes();
    let mut has_second = false;
    let mut any_multipart = multipart::is_multipart(first_bytes);
    for extra in cts {
        has_second = true;
        if multipart::is_multipart(extra.as_bytes()) {
            any_multipart = true;
        }
    }
    if !any_multipart {
        Ok(None)
    } else if has_second {
        Err(StatusCode::BAD_REQUEST)
    } else {
        Ok(Some(first_bytes))
    }
}

#[derive(Default)]
pub struct ReadBody {
    chunks: Chunks,
    multipart: Option<Box<MultipartBody>>,
    budget_bytes: usize,
    budget_lease: Option<BudgetLease>,
}

impl ReadBody {
    pub fn raw(chunks: Chunks) -> Self {
        Self {
            budget_bytes: chunks.len(),
            chunks,
            multipart: None,
            budget_lease: None,
        }
    }
}

fn finish_multipart(
    mp: Box<MultipartBody>,
    total: usize,
    budget_lease: Option<BudgetLease>,
) -> ReadBody {
    let budget_bytes = total.saturating_sub(mp.spooled_bytes());
    ReadBody {
        chunks: Chunks::default(),
        multipart: Some(mp),
        budget_bytes,
        budget_lease,
    }
}

fn frame_data<E: BodyReadError>(
    frame: Result<Frame<Bytes>, E>,
    total: &mut usize,
    max_body_size: usize,
) -> Result<Bytes, StatusCode> {
    // PHP has no request trailer API.
    let data = frame
        .map_err(|err| err.status())?
        .into_data()
        .unwrap_or_default();
    *total = total.saturating_add(data.len());
    if *total > max_body_size {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    Ok(data)
}

async fn read_request_body<B: Body<Data = Bytes> + BodyBudget + Unpin>(
    mut body: B,
    mut mode: BodyMode<'_>,
    max_body_size: usize,
    timeout: Duration,
) -> Result<ReadBody, StatusCode>
where
    B::Error: BodyReadError,
{
    let mut total: usize = 0;
    let mut released_spooled: usize = 0;
    let mut sleep: Option<Pin<Box<tokio::time::Sleep>>> = None;

    while let Some(frame_res) = match timeout_lazy(timeout, &mut sleep, body.frame()).await {
        Ok(next) => next,
        Err(()) => return Err(StatusCode::REQUEST_TIMEOUT),
    } {
        let data = frame_data(frame_res, &mut total, max_body_size)?;
        if data.is_empty() {
            continue;
        }
        match &mut mode {
            BodyMode::Raw(raw) => raw.push(data),
            BodyMode::Multipart {
                content_type,
                uploads,
                size_hint,
                parser,
            } => {
                // Stop at eight frames or when the batch reaches 128 KiB.
                // Yield once for a pending frame before starting the write.
                let mut last = body.is_end_stream();
                let start = total - data.len();
                let mut batch = Vec::new();
                while !last && total - start < 128 << 10 && batch.len() < 7 {
                    let next = tokio::select! {
                        biased;
                        frame = body.frame() => frame,
                        _ = tokio::task::yield_now() => break,
                    };
                    let Some(frame) = next else {
                        last = true;
                        break;
                    };
                    let part = frame_data(frame, &mut total, max_body_size);
                    last = part.is_err() || body.is_end_stream();
                    batch.push(part);
                }
                let mut current = match parser.0.take() {
                    Some(current) => current,
                    None => Box::new(multipart::Parser::new(
                        &multipart::boundary(content_type)?,
                        Arc::clone(uploads),
                        *size_hint,
                    )),
                };
                let step = tokio::task::spawn_blocking(move || {
                    current.feed_batch(&data, batch)?;
                    if last {
                        current
                            .finish()
                            .map(|body| MultipartStep::Done(Box::new(body)))
                    } else {
                        Ok(MultipartStep::More(current))
                    }
                })
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
                match step {
                    MultipartStep::Done(mp) => {
                        let delta = mp.spooled_bytes().saturating_sub(released_spooled);
                        if delta > 0 {
                            body.release_spooled(delta);
                        }
                        return Ok(finish_multipart(mp, total, body.take_budget_lease()));
                    }
                    MultipartStep::More(current) => {
                        let spooled = current.spooled_bytes();
                        let delta = spooled.saturating_sub(released_spooled);
                        if delta > 0 {
                            body.release_spooled(delta);
                            released_spooled = spooled;
                        }
                        parser.0 = Some(current);
                    }
                }
            }
        }
    }

    match mode {
        BodyMode::Raw(raw) => {
            let chunks = raw.into_chunks();
            Ok(ReadBody {
                budget_bytes: chunks.len(),
                chunks,
                multipart: None,
                budget_lease: body.take_budget_lease(),
            })
        }
        BodyMode::Multipart { mut parser, .. } => {
            let Some(parser) = parser.0.take() else {
                return Ok(ReadBody::default());
            };
            let mp = tokio::task::spawn_blocking(move || parser.finish().map(Box::new))
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
            let delta = mp.spooled_bytes().saturating_sub(released_spooled);
            if delta > 0 {
                body.release_spooled(delta);
            }
            Ok(finish_multipart(mp, total, body.take_budget_lease()))
        }
    }
}

/// Runs synchronous head admission; returns `Admit::Ready` immediately when no Phase-1 middleware or body read is needed.
pub(crate) fn admit<B: Body<Data = Bytes> + Unpin>(
    req: HttpRequest<B>,
    peer: Peer,
    chain: &MiddlewareChain,
    limits: &IntakeLimits<'_>,
) -> Result<Admit<B>, StatusCode> {
    let (mut parts, body) = req.into_parts();
    let admitted = check_request(&mut parts, limits.superglobals, limits.max_body_size)?;
    let ctx = RequestCtx::new(parts, peer);

    if !chain.has_request() && body.is_end_stream() {
        multipart_content_type(&ctx.headers, limits.uploads.is_some())?;
        return Ok(Admit::Ready(build_request(
            ctx,
            admitted.authority,
            ReadBody::default(),
        )));
    }

    Ok(Admit::Pending(PendingIntake {
        ctx,
        body,
        admitted,
    }))
}

impl<B: Body<Data = Bytes> + BodyBudget + Unpin> PendingIntake<B>
where
    B::Error: BodyReadError,
{
    /// Completes Phase-1 middleware, body/multipart reading, and SAPI `Request` construction.
    pub(crate) async fn finish(
        self,
        chain: &MiddlewareChain,
        limits: &IntakeLimits<'_>,
        on_read_body: impl AsyncFnOnce(),
    ) -> Result<Prepared, StatusCode> {
        let Self {
            mut ctx,
            body,
            admitted,
        } = self;

        if chain.has_request()
            && let Some(reply) = chain.run_request(&mut ctx).await
        {
            return Ok(Prepared::Short(reply));
        }

        let content_type = multipart_content_type(&ctx.headers, limits.uploads.is_some())?;
        let read = if body.is_end_stream() {
            ReadBody::default()
        } else {
            on_read_body().await;
            let mode = match (content_type, limits.uploads) {
                (Some(content_type), Some(uploads)) => BodyMode::Multipart {
                    content_type,
                    uploads,
                    size_hint: admitted
                        .content_length
                        .and_then(|n| usize::try_from(n).ok()),
                    parser: ParserGuard(None),
                },
                _ => BodyMode::Raw(RawBodyBuf::default()),
            };
            read_request_body(body, mode, limits.max_body_size, limits.body_timeout).await?
        };

        Ok(Prepared::Dispatch(build_request(
            ctx,
            admitted.authority,
            read,
        )))
    }
}
