use bytes::{Buf, Bytes};
use http::Method;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderName};
use std::borrow::Cow;
use std::ffi::{CStr, CString};
use std::sync::{Arc, Mutex, MutexGuard};

pub type RequestHeaders = http::HeaderMap;
pub type ResponseHeaders = http::HeaderMap;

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

pub use rapira_net::PeerAddr as Addr;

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

/// Inline single-frame storage avoids a `Vec<Bytes>` heap allocation on single-chunk POST bodies.
#[derive(Default)]
enum ChunkParts {
    #[default]
    Empty,
    Single([Bytes; 1]),
    Many(Vec<Bytes>),
}

impl ChunkParts {
    #[inline]
    fn as_slice(&self) -> &[Bytes] {
        match self {
            Self::Empty => &[],
            Self::Single(one) => one.as_slice(),
            Self::Many(many) => many.as_slice(),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [Bytes] {
        match self {
            Self::Empty => &mut [],
            Self::Single(one) => one,
            Self::Many(parts) => parts,
        }
    }
}

#[derive(Default)]
struct ChunkPosition {
    part: usize,
    /// A seek can skip bytes in parts that PHP has not buffered yet.
    offset: usize,
}

impl ChunkPosition {
    fn read(&mut self, parts: &[Bytes], dst: &mut [u8]) -> usize {
        let mut copied = 0;
        while copied < dst.len()
            && let Some(part) = parts.get(self.part)
        {
            if self.offset < part.len() {
                let take = (part.len() - self.offset).min(dst.len() - copied);
                dst[copied..copied + take].copy_from_slice(&part[self.offset..self.offset + take]);
                self.offset += take;
                copied += take;
                if self.offset < part.len() {
                    break;
                }
            }
            self.offset -= part.len();
            self.part += 1;
        }
        copied
    }
}

/// The raw body as the transport delivered it. It has one part per received data frame, and it leaves out empty frames. Each consumer makes its one copy from the parts.
#[derive(Default)]
pub struct Chunks {
    parts: ChunkParts,
    /// The sum of the part lengths.
    len: usize,
}

impl Chunks {
    pub fn single(bytes: Bytes) -> Self {
        if bytes.is_empty() {
            return Self::default();
        }
        let len = bytes.len();
        Self {
            parts: ChunkParts::Single([bytes]),
            len,
        }
    }

    pub fn new(mut parts: Vec<Bytes>) -> Self {
        parts.retain(|p| !p.is_empty());
        let len = parts.iter().map(Bytes::len).sum();
        let storage = if parts.is_empty() {
            ChunkParts::Empty
        } else {
            match <[Bytes; 1]>::try_from(parts) {
                Ok(one) => ChunkParts::Single(one),
                Err(many) => ChunkParts::Many(many),
            }
        };
        Self {
            parts: storage,
            len,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn parts(&self) -> &[Bytes] {
        self.parts.as_slice()
    }
}

/// Keep the original Content-Length when a parser consumes the transport.
pub struct CgiBody {
    pub(crate) len: usize,
    source: ChunkParts,
    shared: Option<Arc<BodyData>>,
}

impl From<Chunks> for CgiBody {
    fn from(body: Chunks) -> Self {
        Self {
            len: body.len,
            source: body.parts,
            shared: None,
        }
    }
}

impl CgiBody {
    fn share(&mut self) -> &Arc<BodyData> {
        self.shared.get_or_insert_with(|| {
            Arc::new(BodyData::Input(Box::new(Mutex::new(InputBuffer {
                parts: std::mem::take(&mut self.source),
                ..InputBuffer::default()
            }))))
        })
    }

    /// PHP gives the form handler the unread suffix. Existing handles keep
    /// their buffer. A second parse starts with an empty transport.
    pub fn buffer_form(&mut self) {
        let body = match self.shared.as_deref() {
            None => Chunks {
                parts: std::mem::take(&mut self.source),
                len: self.len,
            },
            Some(BodyData::Input(input)) => lock_input(input).take_unread(),
            Some(BodyData::Fixed(_)) => Chunks::default(),
        };
        self.shared = Some(Arc::new(BodyData::Fixed(body)));
    }

    /// Each PHP stream starts at byte zero of its own view of the input.
    pub fn cursor(&mut self, view: BodyView) -> BodyCursor {
        if matches!(view, BodyView::Raw) && self.shared.is_none() {
            let body = Chunks {
                parts: std::mem::take(&mut self.source),
                len: self.len,
            };
            self.shared = Some(Arc::new(BodyData::Fixed(body)));
        }
        let data = self.share();
        let data = match (view, data.as_ref()) {
            // After a size warning the handler sees only the current buffer.
            // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/php_variables.c#L439-L450
            (BodyView::Form, BodyData::Input(input)) => {
                let input = lock_input(input);
                Arc::new(BodyData::Fixed(input.snapshot()))
            }
            _ => Arc::clone(data),
        };
        BodyCursor {
            data,
            chunk: ChunkPosition::default(),
            stream_offset: 0,
        }
    }

    /// The multipart parser consumes bytes without adding them to `php://input`.
    pub fn read_post(&mut self, dst: &mut [u8]) -> usize {
        let BodyData::Input(input) = self.share().as_ref() else {
            return 0;
        };
        lock_input(input).read_post(dst)
    }
}

fn lock_input(input: &Mutex<InputBuffer>) -> MutexGuard<'_, InputBuffer> {
    input.lock().unwrap_or_else(|e| e.into_inner())
}

enum BodyData {
    Fixed(Chunks),
    /// Boxed so `BodyData` keeps the size of `Fixed(Chunks)` on the fast path.
    Input(Box<Mutex<InputBuffer>>),
}

// PHP advances the transport by the read size, independent of the seek
// position. Multipart reads advance the transport without filling the buffer.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/standard/php_fopen_wrapper.c#L74-L102
#[derive(Default)]
struct InputBuffer {
    parts: ChunkParts,
    /// The first unread frame. Earlier slots hold buffered bytes or are empty
    /// if the multipart parser consumed them.
    next: usize,
    consumed: usize,
    buffered: usize,
    /// Unread bytes in the last buffered frame.
    unbuffered_tail: usize,
    /// A parser can consume the tail without growing the list of frames.
    pending: Bytes,
}

impl InputBuffer {
    // A warning leaves the transport intact. Trim only the copy for the form handler.
    fn snapshot(&self) -> Chunks {
        if self.buffered == 0 {
            return Chunks::default();
        }
        let slice = &self.parts.as_slice()[..self.next];
        if let [part] = slice {
            debug_assert!(self.unbuffered_tail < part.len());
            let mut part = part.clone();
            part.truncate(part.len() - self.unbuffered_tail);
            return Chunks::single(part);
        }
        let mut parts: Vec<Bytes> = slice.iter().filter(|p| !p.is_empty()).cloned().collect();
        if let Some(last) = parts.last_mut() {
            debug_assert!(self.unbuffered_tail < last.len());
            last.truncate(last.len() - self.unbuffered_tail);
        }
        Chunks::new(parts)
    }

    fn take_unread(&mut self) -> Chunks {
        self.split_unread_tail();
        let len = self.parts.as_slice().len();
        if self.next == len {
            return Chunks::single(std::mem::take(&mut self.pending));
        }
        if self.next == 0 {
            return match std::mem::take(&mut self.parts) {
                ChunkParts::Empty => Chunks::default(),
                ChunkParts::Single([one]) => Chunks::single(one),
                ChunkParts::Many(parts) => Chunks::new(parts),
            };
        }
        let ChunkParts::Many(parts) = &mut self.parts else {
            unreachable!("0 < next < len requires multiple frames");
        };
        let tail = parts.split_off(self.next);
        if self.pending.is_empty() {
            Chunks::new(tail)
        } else {
            let mut out = Vec::with_capacity(1 + tail.len());
            out.push(std::mem::take(&mut self.pending));
            out.extend(tail);
            Chunks::new(out)
        }
    }

    fn fill(&mut self, count: usize) {
        if !self.pending.is_empty() {
            let unread = std::mem::take(&mut self.pending);
            match &mut self.parts {
                ChunkParts::Single([first]) => {
                    self.parts = ChunkParts::Many(vec![std::mem::take(first), unread]);
                }
                ChunkParts::Many(parts) => parts.insert(self.next, unread),
                ChunkParts::Empty => unreachable!("a partial read needs a frame"),
            }
        }
        while self.unbuffered_tail < count
            && let Some(bytes) = self.parts.as_slice().get(self.next)
        {
            self.unbuffered_tail += bytes.len();
            self.next += 1;
        }
        let take = count.min(self.unbuffered_tail);
        self.unbuffered_tail -= take;
        self.consumed += take;
        self.buffered += take;
    }

    /// Splits the unread tail off the last buffered part into `pending`.
    /// Each part is nonempty and `fill()` stops once `unbuffered_tail >= count`, so
    /// `unbuffered_tail` stays strictly less than `parts[next - 1].len()`.
    fn split_unread_tail(&mut self) {
        if self.unbuffered_tail == 0 {
            return;
        }
        let last = &mut self.parts.as_mut_slice()[self.next - 1];
        debug_assert!(self.unbuffered_tail < last.len());
        self.pending = last.split_off(last.len() - self.unbuffered_tail);
        self.unbuffered_tail = 0;
    }

    fn read_post(&mut self, dst: &mut [u8]) -> usize {
        self.split_unread_tail();
        let mut copied = self.pending.len().min(dst.len());
        self.pending.copy_to_slice(&mut dst[..copied]);
        while copied < dst.len()
            && let Some(part) = self.parts.as_mut_slice().get_mut(self.next)
        {
            let take = part.len().min(dst.len() - copied);
            part.copy_to_slice(&mut dst[copied..copied + take]);
            copied += take;
            if part.is_empty() {
                // A retained input must release each frame that the parser consumes.
                *part = Bytes::new();
                self.next += 1;
            }
        }
        self.consumed += copied;
        copied
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyView {
    /// No parser can consume bytes from this request.
    Raw = 0,
    /// `php://input` shares the transport with a parser.
    Input = 1,
    /// The URL-encoded POST handler reads the SAPI buffer.
    Form = 2,
}

impl BodyView {
    pub(crate) fn from_ffi(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Raw),
            1 => Some(Self::Input),
            2 => Some(Self::Form),
            _ => None,
        }
    }
}

/// Independent seekable cursor over the request bytes.
pub struct BodyCursor {
    data: Arc<BodyData>,
    chunk: ChunkPosition,
    stream_offset: usize,
}

impl BodyCursor {
    pub(crate) fn fixed_len(&self) -> Option<usize> {
        match self.data.as_ref() {
            BodyData::Fixed(body) => Some(body.len),
            BodyData::Input(_) => None,
        }
    }

    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let bytes = match self.data.as_ref() {
            BodyData::Fixed(body) => self.chunk.read(body.parts(), dst),
            BodyData::Input(input) => {
                let mut input = lock_input(input);
                if self.stream_offset.saturating_add(dst.len()) > input.consumed {
                    input.fill(dst.len());
                }
                let count = dst
                    .len()
                    .min(input.buffered.saturating_sub(self.stream_offset));
                self.chunk.read(input.parts.as_slice(), &mut dst[..count])
            }
        };
        self.stream_offset += bytes;
        bytes
    }

    /// Repositions the cursor following `php_stream_memory_seek` semantics. Returns `None` on invalid whence or negative target position.
    pub fn seek(&mut self, offset: i64, whence: i32) -> Option<i64> {
        let base = match whence {
            libc::SEEK_SET => 0,
            libc::SEEK_CUR => self.stream_offset,
            libc::SEEK_END => match self.data.as_ref() {
                BodyData::Fixed(body) => body.len,
                BodyData::Input(input) => lock_input(input).buffered,
            },
            _ => return None,
        };
        let target = i64::try_from(base).ok()?.checked_add(offset)?;
        self.stream_offset = usize::try_from(target).ok()?;
        self.chunk = ChunkPosition {
            part: 0,
            offset: self.stream_offset,
        };
        Some(target)
    }
}

/// Origin-form or asterisk-form URI kept zero-copy from `http::Uri` when possible.
pub enum RequestUri {
    Static(&'static str),
    Parsed(http::Uri),
    Owned(String),
}

impl RequestUri {
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            Self::Parsed(u) => u.path_and_query().map_or("/", |pq| pq.as_str()),
            Self::Owned(s) => s.as_str(),
        }
    }
}

/// Request authority kept zero-copy from the `Host` header in `Request.headers` on the common HTTP/1.1 path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authority {
    None,
    HostHeader,
    Explicit(Bytes),
}

pub struct Request {
    pub method: Method,
    pub uri: RequestUri,
    /// The request-target bytes. A plugin can rebuild them from its parsed URI. None uses the bytes of `uri`.
    pub target: Option<Vec<u8>>,
    /// The authority byte for byte as the client named it.
    pub authority: Authority,
    pub https: bool,
    /// The wire and CGI spelling, for example "HTTP/2.0". The exchange view maps it to the contract spelling.
    pub protocol: &'static str,
    pub remote: Addr,
    pub server: Addr,
    pub headers: RequestHeaders,
    pub body: Chunks,
    /// Unix seconds.
    pub received_at: f64,
}

impl Request {
    #[inline]
    pub fn authority_bytes(&self) -> Option<&[u8]> {
        match &self.authority {
            Authority::None => None,
            Authority::HostHeader => self.headers.get(HOST).map(|v| v.as_bytes().trim_ascii()),
            Authority::Explicit(b) => Some(b.as_ref()),
        }
    }
}

/// The CGI `Status` pseudo-field. php-src passes it as a plain header line.
/// https://www.rfc-editor.org/rfc/rfc3875#section-6.3.3
static STATUS: HeaderName = HeaderName::from_static("status");

fn status_field_code(value: &[u8]) -> Option<u16> {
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
            headers: crate::callbacks::CgiHeaders::new(r.headers),
            body: r.body.into(),
        }
    }
}

const MAX_BUFFERED_BODY: usize = 1 << 30;
/// Coalescing threshold for buffered writes once streaming has started via `\flush()`.
const STREAM_FLUSH_THRESHOLD: usize = 64 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    NotSent,
    HeadSent,
    /// Body output starts during the handler, not during the teardown flush.
    BodyStreamed,
    /// Response head went onto the wire via `\flush()`.
    Streaming {
        bodiless: bool,
        declared_cl: Option<u64>,
        sent: u64,
        cl_warned: bool,
    },
}

/// Encapsulated per-request CGI exchange state for classic and worker modes.
pub struct CgiExchange {
    req: CgiRequest,
    responder: Option<Box<dyn CgiResponder>>,
    head: Option<ResponseHead>,
    body: Vec<u8>,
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
        if matches!(self.stream, StreamState::Streaming { .. }) {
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
                self.body.reserve(data.len().max(4096));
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
        if matches!(self.stream, StreamState::Streaming { .. }) {
            return self.flush_stream_buffer();
        }

        if self.stream == StreamState::NotSent {
            self.commit_head(fallback_status(), ResponseHeaders::new());
        }
        let head = self.head.take().unwrap_or_else(|| ResponseHead::new(200));
        let bodiless = self.is_bodiless_head(head.status);
        let declared_cl = parse_declared_content_length(&head.headers);
        let mut body = std::mem::take(&mut self.body);
        let mut cl_warned = false;
        let mut sent = 0u64;
        let mut sealed_at_cl = false;
        if bodiless {
            body.clear();
        } else if let Some(cl) = declared_cl {
            let len = body.len() as u64;
            if len > cl {
                tracing::warn!(
                    target: "php",
                    "response body exceeds declared Content-Length ({cl} bytes); dropping surplus bytes"
                );
                body.truncate(cl as usize);
                cl_warned = true;
            }
            sent = body.len() as u64;
            sealed_at_cl = sent == cl;
        }
        self.stream = StreamState::Streaming {
            bodiless,
            declared_cl,
            sent,
            cl_warned,
        };
        let started = self
            .responder
            .as_mut()
            .is_some_and(|r| r.start_stream(head, declared_cl, body));
        if !started {
            self.abort_streaming();
            return false;
        }
        if sealed_at_cl && let Some(responder) = self.responder.take() {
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

    fn send_stream_chunk(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let ok = self
            .responder
            .as_mut()
            .is_some_and(|r| r.write_chunk(bytes));
        if !ok {
            self.abort_streaming();
        }
        ok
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
        let StreamState::Streaming {
            bodiless,
            declared_cl,
            sent,
            cl_warned,
        } = &mut self.stream
        else {
            unreachable!("write_streaming requires StreamState::Streaming");
        };
        if *bodiless {
            if self.responder.as_ref().is_some_and(|r| r.is_cancelled()) {
                self.abort_streaming();
                return Err(());
            }
            return Ok(data.len());
        }
        if let Some(cl) = *declared_cl
            && *sent >= cl
        {
            if !data.is_empty() && !*cl_warned {
                tracing::warn!(
                    target: "php",
                    "response body exceeds declared Content-Length ({cl} bytes); dropping surplus bytes"
                );
                *cl_warned = true;
            }
            return Ok(data.len());
        }
        if self.responder.is_none() {
            return Ok(data.len());
        }
        if self.responder.as_ref().is_some_and(|r| r.is_cancelled()) {
            self.abort_streaming();
            return Err(());
        }
        if data.is_empty() {
            return Ok(0);
        }
        let accepted = match *declared_cl {
            Some(cl) => {
                let remaining = (cl - *sent).min(usize::MAX as u64) as usize;
                if data.len() > remaining {
                    if !*cl_warned {
                        tracing::warn!(
                            target: "php",
                            "response body exceeds declared Content-Length ({cl} bytes); dropping surplus bytes"
                        );
                        *cl_warned = true;
                    }
                    &data[..remaining]
                } else {
                    data
                }
            }
            None => data,
        };
        *sent += accepted.len() as u64;
        let reached_cl = declared_cl.is_some_and(|cl| *sent == cl);

        if reached_cl {
            let ok = if !self.body.is_empty()
                && self.body.len().saturating_add(accepted.len()) <= STREAM_FLUSH_THRESHOLD
            {
                self.body.extend_from_slice(accepted);
                self.flush_stream_buffer()
            } else {
                self.flush_stream_buffer() && self.send_stream_chunk(accepted)
            };
            if !ok {
                return Err(());
            }
            if let Some(responder) = self.responder.take() {
                responder.finish_stream();
            }
            return Ok(data.len());
        }

        if self.body.len().saturating_add(accepted.len()) >= STREAM_FLUSH_THRESHOLD {
            if !self.flush_stream_buffer() {
                return Err(());
            }
            if accepted.len() >= STREAM_FLUSH_THRESHOLD {
                if !self.send_stream_chunk(accepted) {
                    return Err(());
                }
            } else {
                self.body.extend_from_slice(accepted);
            }
        } else {
            if self.body.is_empty() {
                self.body
                    .reserve(accepted.len().clamp(4096, STREAM_FLUSH_THRESHOLD));
            }
            self.body.extend_from_slice(accepted);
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
        if matches!(self.stream, StreamState::Streaming { .. }) {
            let Some(mut responder) = self.responder.take() else {
                self.body.clear();
                return;
            };
            if errored {
                self.body.clear();
                drop(responder);
                return;
            }
            if !self.body.is_empty() {
                let ok = responder.write_chunk(&self.body);
                self.body.clear();
                if !ok {
                    drop(responder);
                    return;
                }
            }
            responder.finish_stream();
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
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    struct TestResponder {
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        log: Arc<Mutex<Vec<String>>>,
        streaming: bool,
        finished: bool,
    }

    impl Drop for TestResponder {
        fn drop(&mut self) {
            if self.streaming && !self.finished {
                self.log.lock().unwrap().push("abort".to_owned());
            }
        }
    }

    impl CgiResponder for TestResponder {
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn respond(self: Box<Self>, head: ResponseHead, body: Vec<u8>, truncated: bool) {
            self.log.lock().unwrap().push(format!(
                "respond {} truncated={truncated} body={}",
                head.status,
                String::from_utf8_lossy(&body)
            ));
        }

        fn start_stream(
            &mut self,
            head: ResponseHead,
            declared_cl: Option<u64>,
            body: Vec<u8>,
        ) -> bool {
            if self.is_cancelled() {
                return false;
            }
            self.streaming = true;
            self.log.lock().unwrap().push(format!(
                "start {} cl={declared_cl:?} body={}",
                head.status,
                String::from_utf8_lossy(&body)
            ));
            true
        }

        fn write_chunk(&mut self, chunk: &[u8]) -> bool {
            if self.is_cancelled() {
                return false;
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("chunk {}", String::from_utf8_lossy(chunk)));
            true
        }

        fn finish_stream(mut self: Box<Self>) {
            self.finished = true;
            self.log.lock().unwrap().push("finish".to_owned());
        }
    }

    pub(crate) fn responder(cancelled: bool) -> (Box<dyn CgiResponder>, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        (
            Box::new(TestResponder {
                cancelled: Arc::new(std::sync::atomic::AtomicBool::new(cancelled)),
                log: Arc::clone(&log),
                streaming: false,
                finished: false,
            }),
            log,
        )
    }

    struct ControllableResponder {
        responder: Box<dyn CgiResponder>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        log: Arc<Mutex<Vec<String>>>,
    }

    fn controllable_responder() -> ControllableResponder {
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let log = Arc::new(Mutex::new(Vec::new()));
        ControllableResponder {
            responder: Box::new(TestResponder {
                cancelled: Arc::clone(&cancelled),
                log: Arc::clone(&log),
                streaming: false,
                finished: false,
            }),
            cancelled,
            log,
        }
    }

    #[test]
    fn status_field_code_takes_the_leading_integer() {
        assert_eq!(status_field_code(b"404"), Some(404));
        assert_eq!(status_field_code(b"404 Not Found"), Some(404));
        assert_eq!(status_field_code(b"  503   "), Some(503));
    }

    /// An unparseable or out-of-range value leaves the status unchanged; the caller drops the field in both cases.
    #[test]
    fn status_field_code_rejects_implausible_values() {
        assert_eq!(status_field_code(b""), None);
        assert_eq!(status_field_code(b"Not Found"), None);
        assert_eq!(status_field_code(b"99"), None);
        assert_eq!(status_field_code(b"600"), None);
        assert_eq!(status_field_code(b"70000"), None);
    }

    pub(crate) fn empty_request() -> Request {
        Request {
            method: Method::GET,
            uri: RequestUri::Static(""),
            target: None,
            authority: Authority::None,
            https: false,
            protocol: "HTTP/1.1",
            remote: Addr::Inet(([127, 0, 0, 1], 8080).into()),
            server: Addr::Inet(([127, 0, 0, 1], 8080).into()),
            headers: RequestHeaders::new(),
            body: Chunks::default(),
            received_at: 0.0,
        }
    }

    fn head_of(status: u16, headers: &[(&str, &str)]) -> ResponseHead {
        let (resp, _log) = responder(false);
        let mut ex = CgiExchange::new(empty_request(), resp);
        let mut hdrs = ResponseHeaders::new();
        for (k, v) in headers {
            hdrs.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                http::HeaderValue::from_str(v).unwrap(),
            );
        }
        ex.send_headers(|| (status, hdrs));
        ex.head.expect("send_headers records a head")
    }

    /// The seal publishes the reply once: a failure gets a 500 head when none was sent, a body cut mid-stream gets no content-length, and a refusal gets its status head.
    #[test]
    fn the_seal_applies_the_verdict_once() {
        struct Case {
            name: &'static str,
            /// The head the cycle committed before the seal.
            head: Option<u16>,
            body: &'static str,
            teardown_write: bool,
            seal: fn(&mut CgiExchange),
            want: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "a buffered reply ends as one response",
                head: Some(200),
                body: "ok",
                teardown_write: true,
                seal: |c| c.end(false),
                want: &["respond 200 truncated=false body=ok"],
            },
            Case {
                name: "a failure before any head sends a 500",
                head: None,
                body: "",
                teardown_write: false,
                seal: |c| c.end(true),
                want: &["respond 500 truncated=false body="],
            },
            Case {
                name: "a failure after teardown flush keeps the head and buffered body without truncation",
                head: Some(200),
                body: "ok",
                teardown_write: true,
                seal: |c| c.end(true),
                want: &["respond 200 truncated=false body=ok"],
            },
            Case {
                name: "a failure after a streamed body marks truncation",
                head: Some(200),
                body: "part",
                teardown_write: false,
                seal: |c| c.end(true),
                want: &["respond 200 truncated=true body=part"],
            },
            Case {
                name: "a second seal sends nothing",
                head: Some(200),
                body: "ok",
                teardown_write: true,
                seal: |c| {
                    c.end(false);
                    c.end(true);
                },
                want: &["respond 200 truncated=false body=ok"],
            },
            Case {
                name: "a refusal sends the status head",
                head: None,
                body: "",
                teardown_write: false,
                seal: |c| c.refuse(503),
                want: &["respond 503 truncated=false body="],
            },
        ];
        for case in cases {
            let (resp, log) = responder(false);
            let mut ex = CgiExchange::new(empty_request(), resp);
            if let Some(status) = case.head {
                ex.send_headers(|| (status, ResponseHeaders::new()));
            }
            if case.teardown_write {
                ex.begin_teardown();
            }
            if !case.body.is_empty() {
                assert_eq!(
                    ex.write_body(case.body.as_bytes(), || 200),
                    Ok(case.body.len()),
                    "{}",
                    case.name
                );
            }
            (case.seal)(&mut ex);
            assert_eq!(log.lock().unwrap().as_slice(), case.want, "{}", case.name);
        }
    }

    #[test]
    fn write_body_and_send_headers_invariants() {
        struct Case {
            name: &'static str,
            cancelled: bool,
            first_head: Option<u16>,
            second_head: Option<u16>,
            write: &'static [u8],
            fallback_status: u16,
            want_write_ok: bool,
            want_log: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "write_body commits implicit fallback status when no head was sent",
                cancelled: false,
                first_head: None,
                second_head: None,
                write: b"hi",
                fallback_status: 201,
                want_write_ok: true,
                want_log: &["respond 201 truncated=false body=hi"],
            },
            Case {
                name: "second send_headers is ignored after head is committed",
                cancelled: false,
                first_head: Some(202),
                second_head: Some(404),
                write: b"ok",
                fallback_status: 200,
                want_write_ok: true,
                want_log: &["respond 202 truncated=false body=ok"],
            },
            Case {
                name: "write_body on cancelled client returns Err and seals without truncation",
                cancelled: true,
                first_head: Some(200),
                second_head: None,
                write: b"drop",
                fallback_status: 200,
                want_write_ok: false,
                want_log: &["respond 200 truncated=false body="],
            },
        ];
        for case in cases {
            let (resp, log) = responder(case.cancelled);
            let mut ex = CgiExchange::new(empty_request(), resp);
            if let Some(s) = case.first_head {
                ex.send_headers(|| (s, ResponseHeaders::new()));
            }
            if let Some(s) = case.second_head {
                ex.send_headers(|| {
                    assert!(
                        case.first_head.is_none(),
                        "{}: second send_headers must not invoke builder",
                        case.name
                    );
                    (s, ResponseHeaders::new())
                });
            }
            let res = ex.write_body(case.write, || case.fallback_status);
            assert_eq!(res.is_ok(), case.want_write_ok, "{}", case.name);
            ex.end(false);
            assert_eq!(
                log.lock().unwrap().as_slice(),
                case.want_log,
                "{}",
                case.name
            );
        }
    }

    /// The `Status:` field sets the code, never reaches the client, and matches case-insensitively, because php-src passes the spelling of the app.
    #[test]
    fn commit_head_consumes_the_status_field() {
        let head = head_of(200, &[("status", "404 Not Found"), ("X-Keep", "kept")]);
        assert_eq!(head.status, 404);
        assert_eq!(head.headers.len(), 1);
        assert!(head.headers.contains_key(HeaderName::from_static("x-keep")));
    }

    /// The host still removes an unparseable `Status:` and invents no code. A forwarded `Status:` would put a literal `Status:` field on the wire.
    #[test]
    fn commit_head_drops_an_unparseable_status_without_changing_the_code() {
        let head = head_of(201, &[("Status", "NotFound")]);
        assert_eq!(head.status, 201);
        assert!(head.headers.is_empty());
    }

    /// RFC 3875 §6.3.3 makes `Status` the script's own result code, so it overrides the code php-src already recorded.
    #[test]
    fn commit_head_lets_the_status_field_override_the_recorded_code() {
        assert_eq!(head_of(500, &[("Status", "404")]).status, 404);
    }

    /// A read fills the buffer across the part boundaries and is short only at the end of the body.
    #[test]
    fn chunks_read_in_order_across_the_parts() {
        struct Case {
            name: &'static str,
            parts: &'static [&'static [u8]],
            /// The buffer length of each read, in order.
            reads: &'static [usize],
            /// The bytes that each read gives.
            want: &'static [&'static [u8]],
        }
        let cases = [
            Case {
                name: "a read crosses the seam between two parts",
                parts: &[b"abc", b"def"],
                reads: &[4, 4, 1],
                want: &[b"abcd", b"ef", b""],
            },
            Case {
                name: "a read longer than the rest gives the rest",
                parts: &[b"abc", b"def"],
                reads: &[2, 10, 4],
                want: &[b"ab", b"cdef", b""],
            },
            Case {
                name: "a zero-length read in the middle moves nothing",
                parts: &[b"abc", b"def"],
                reads: &[2, 0, 4],
                want: &[b"ab", b"", b"cdef"],
            },
            Case {
                name: "an empty part changes nothing",
                parts: &[b"abc", b"", b"def"],
                reads: &[4, 4],
                want: &[b"abcd", b"ef"],
            },
            Case {
                name: "an empty body reads nothing",
                parts: &[],
                reads: &[4],
                want: &[b""],
            },
        ];
        for case in cases {
            let mut body = CgiBody::from(Chunks::new(
                case.parts.iter().map(|p| Bytes::from_static(p)).collect(),
            ));
            let mut got: Vec<Vec<u8>> = Vec::new();
            for &n in case.reads {
                let mut buf = vec![0; n];
                let read = body.read_post(&mut buf);
                got.push(buf[..read].to_vec());
            }
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn opening_input_does_not_consume_a_multipart_body() {
        let mut chunks = CgiBody::from(Chunks::new(vec![
            Bytes::from_static(b"hello "),
            Bytes::from_static(b"world"),
        ]));
        let mut cursor = chunks.cursor(BodyView::Input);
        let mut from_read = [0; 11];
        assert_eq!(chunks.read_post(&mut from_read), 11);
        assert_eq!(&from_read, b"hello world");
        assert_eq!(cursor.read(&mut [0; 16]), 0);
    }

    #[test]
    fn failed_body_cursor_seek_keeps_existing_position() {
        struct Case {
            name: &'static str,
            offset: i64,
            whence: i32,
        }
        let cases = [
            Case {
                name: "negative SEEK_SET fails without moving cursor",
                offset: -1,
                whence: libc::SEEK_SET,
            },
            Case {
                name: "negative SEEK_CUR past start fails without moving cursor",
                offset: -10,
                whence: libc::SEEK_CUR,
            },
            Case {
                name: "unknown whence fails without moving cursor",
                offset: 0,
                whence: 99,
            },
        ];
        for case in cases {
            let mut chunks = CgiBody::from(Chunks::new(vec![
                Bytes::from_static(b"hello "),
                Bytes::from_static(b"world"),
            ]));
            let mut cursor = chunks.cursor(BodyView::Input);
            let mut head = [0u8; 6];
            assert_eq!(cursor.read(&mut head), 6, "{}", case.name);
            assert_eq!(cursor.seek(case.offset, case.whence), None, "{}", case.name);
            let mut tail = [0u8; 5];
            assert_eq!(cursor.read(&mut tail), 5, "{}", case.name);
            assert_eq!(&tail, b"world", "{}", case.name);
        }
    }

    #[test]
    fn body_cursor_seek_and_buffer_transitions() {
        struct SeekCase {
            name: &'static str,
            view: BodyView,
            first_read: usize,
            offset: i64,
            whence: i32,
            want_pos: i64,
            second_read: usize,
            want_bytes: &'static [u8],
            want_fixed_len: Option<usize>,
        }
        let seek_cases = [
            SeekCase {
                name: "raw cursor SEEK_END reads the tail",
                view: BodyView::Raw,
                first_read: 0,
                offset: -5,
                whence: libc::SEEK_END,
                want_pos: 6,
                second_read: 5,
                want_bytes: b"world",
                want_fixed_len: Some(11),
            },
            SeekCase {
                name: "raw cursor SEEK_CUR rewinds across chunk boundary",
                view: BodyView::Raw,
                first_read: 8,
                offset: -4,
                whence: libc::SEEK_CUR,
                want_pos: 4,
                second_read: 4,
                want_bytes: b"o wo",
                want_fixed_len: Some(11),
            },
            SeekCase {
                name: "input cursor SEEK_SET past buffered bytes fills on read",
                view: BodyView::Input,
                first_read: 2,
                offset: 4,
                whence: libc::SEEK_SET,
                want_pos: 4,
                second_read: 5,
                // fill(5) advances buffered from 2 to 7, so offset 4..7 yields "o w".
                want_bytes: b"o w",
                want_fixed_len: None,
            },
            SeekCase {
                name: "input cursor SEEK_END uses currently buffered length",
                view: BodyView::Input,
                first_read: 4,
                offset: -2,
                whence: libc::SEEK_END,
                want_pos: 2,
                second_read: 4,
                want_bytes: b"llo ",
                want_fixed_len: None,
            },
        ];
        for case in seek_cases {
            let mut body = CgiBody::from(Chunks::new(vec![
                Bytes::from_static(b"hello "),
                Bytes::from_static(b"world"),
            ]));
            let mut cursor = body.cursor(case.view);
            assert_eq!(cursor.fixed_len(), case.want_fixed_len, "{}", case.name);
            if case.first_read > 0 {
                let mut head = vec![0; case.first_read];
                assert_eq!(cursor.read(&mut head), case.first_read, "{}", case.name);
            }
            assert_eq!(
                cursor.seek(case.offset, case.whence),
                Some(case.want_pos),
                "{}",
                case.name
            );
            let mut got = vec![0; case.second_read];
            let n = cursor.read(&mut got);
            assert_eq!(&got[..n], case.want_bytes, "{}", case.name);
        }

        // Form snapshot sees only already-buffered bytes; buffer_form moves the unread suffix,
        // and a second buffer_form or read_post on Fixed returns empty.
        let mut body = CgiBody::from(Chunks::new(vec![
            Bytes::from_static(b"a=1&"),
            Bytes::from_static(b"b=2&c=3"),
        ]));
        let mut input = body.cursor(BodyView::Input);
        let mut prefix = [0u8; 6];
        assert_eq!(input.read(&mut prefix), 6);
        assert_eq!(&prefix, b"a=1&b=");

        let mut warn_form = body.cursor(BodyView::Form);
        assert_eq!(warn_form.fixed_len(), Some(6));
        let mut buf = [0u8; 16];
        let n = warn_form.read(&mut buf);
        assert_eq!(&buf[..n], b"a=1&b=");

        body.buffer_form();
        let mut parsed = body.cursor(BodyView::Form);
        assert_eq!(parsed.fixed_len(), Some(5));
        let n = parsed.read(&mut buf);
        assert_eq!(&buf[..n], b"2&c=3");
        assert_eq!(body.read_post(&mut buf), 0);

        body.buffer_form();
        assert_eq!(body.cursor(BodyView::Input).read(&mut buf), 0);
        assert_eq!(BodyView::from_ffi(0), Some(BodyView::Raw));
        assert_eq!(BodyView::from_ffi(1), Some(BodyView::Input));
        assert_eq!(BodyView::from_ffi(2), Some(BodyView::Form));
        assert_eq!(BodyView::from_ffi(3), None);
    }

    #[test]
    fn input_buffer_snapshot_take_unread_and_pending_fill_invariants() {
        // 1. After read_post empties frame 0, snapshot must emit zero empty frames.
        let mut buf = InputBuffer {
            parts: ChunkParts::Many(vec![
                Bytes::from_static(b"aa"),
                Bytes::from_static(b"bbcc"),
                Bytes::from_static(b"dd"),
            ]),
            ..InputBuffer::default()
        };
        let mut post = [0u8; 2];
        assert_eq!(buf.read_post(&mut post), 2);
        assert_eq!(&post, b"aa");
        let empty_snap = buf.snapshot();
        assert!(empty_snap.is_empty());
        assert!(
            empty_snap.parts().is_empty(),
            "empty snapshot must not retain empty frames"
        );

        // Fill 2 bytes from frame 1 ("bb") while leaving "cc" unbuffered; snapshot must omit empty frame 0.
        buf.fill(2);
        let partial_snap = buf.snapshot();
        assert_eq!(partial_snap.len(), 2);
        assert!(
            partial_snap.parts().iter().all(|p| !p.is_empty()),
            "snapshot must omit empty frames: {:?}",
            partial_snap.parts()
        );

        // Partial read_post leaves pending ("c"), then fill re-inserts pending into Many and buffers it.
        let mut one = [0u8; 1];
        assert_eq!(buf.read_post(&mut one), 1);
        assert_eq!(&one, b"c");
        buf.fill(2);
        let after_pending = buf.snapshot();
        assert_eq!(after_pending.len(), 4);
        assert!(after_pending.parts().iter().all(|p| !p.is_empty()));

        // 2. Single frame: fill -> partial read_post -> fill promotes Single to Many cleanly.
        let mut single = CgiBody::from(Chunks::single(Bytes::from_static(b"abcdef")));
        let mut input = single.cursor(BodyView::Input);
        let mut head = [0u8; 2];
        assert_eq!(input.read(&mut head), 2);
        assert_eq!(&head, b"ab");
        let mut skipped = [0u8; 1];
        assert_eq!(single.read_post(&mut skipped), 1);
        assert_eq!(&skipped, b"c");
        let mut rest = [0u8; 8];
        let n = input.read(&mut rest);
        assert_eq!(&rest[..n], b"def");

        // 3. take_unread on unread Single and unread Many frames, plus mid-Many with existing cursor.
        let mut unread_single = CgiBody::from(Chunks::single(Bytes::from_static(b"solo")));
        let _ = unread_single.cursor(BodyView::Input);
        unread_single.buffer_form();
        let mut out = [0u8; 8];
        let n = unread_single.cursor(BodyView::Form).read(&mut out);
        assert_eq!(&out[..n], b"solo");

        let mut unread_many = CgiBody::from(Chunks::new(vec![
            Bytes::from_static(b"ab"),
            Bytes::from_static(b"cd"),
        ]));
        let _ = unread_many.cursor(BodyView::Input);
        unread_many.buffer_form();
        let n = unread_many.cursor(BodyView::Form).read(&mut out);
        assert_eq!(&out[..n], b"abcd");

        let mut mid = CgiBody::from(Chunks::new(vec![
            Bytes::from_static(b"11"),
            Bytes::from_static(b"2233"),
            Bytes::from_static(b"44"),
        ]));
        let mut post2 = [0u8; 2];
        assert_eq!(mid.read_post(&mut post2), 2);
        let mut retained = mid.cursor(BodyView::Input);
        // read_post consumed 2 bytes without buffering them, so reading 3 bytes triggers fill(3).
        let mut first = [0u8; 3];
        assert_eq!(retained.read(&mut first), 3);
        assert_eq!(&first, b"223");
        mid.buffer_form();
        let n = mid.cursor(BodyView::Form).read(&mut out);
        assert_eq!(&out[..n], b"344");
        // Existing cursor can rewind and re-read its buffered bytes without index corruption.
        assert_eq!(retained.seek(0, libc::SEEK_SET), Some(0));
        let n = retained.read(&mut out);
        assert_eq!(&out[..n], b"223");
    }

    #[test]
    fn cgi_method_maps_all_standard_and_custom_methods() {
        struct Case {
            raw: &'static str,
            want: &'static [u8],
        }
        let cases = [
            Case {
                raw: "GET",
                want: b"GET",
            },
            Case {
                raw: "POST",
                want: b"POST",
            },
            Case {
                raw: "PUT",
                want: b"PUT",
            },
            Case {
                raw: "DELETE",
                want: b"DELETE",
            },
            Case {
                raw: "HEAD",
                want: b"HEAD",
            },
            Case {
                raw: "OPTIONS",
                want: b"OPTIONS",
            },
            Case {
                raw: "PATCH",
                want: b"PATCH",
            },
            Case {
                raw: "CONNECT",
                want: b"CONNECT",
            },
            Case {
                raw: "TRACE",
                want: b"TRACE",
            },
            Case {
                raw: "QUERY",
                want: b"QUERY",
            },
            Case {
                raw: "query",
                want: b"query",
            },
            Case {
                raw: "Custom-Long-Method-Name",
                want: b"Custom-Long-Method-Name",
            },
        ];
        for case in cases {
            let method = Method::from_bytes(case.raw.as_bytes()).unwrap();
            assert_eq!(cgi_method(&method).to_bytes(), case.want, "{}", case.raw);
        }
    }

    #[test]
    fn parse_declared_content_length_rules() {
        struct Case {
            name: &'static str,
            values: &'static [&'static str],
            want: Option<u64>,
        }
        let cases = [
            Case {
                name: "absent header returns none",
                values: &[],
                want: None,
            },
            Case {
                name: "single decimal value parses",
                values: &["42"],
                want: Some(42),
            },
            Case {
                name: "surrounding ascii whitespace is trimmed",
                values: &["  128 \t "],
                want: Some(128),
            },
            Case {
                name: "zero is valid",
                values: &["0"],
                want: Some(0),
            },
            Case {
                name: "u64 max parses",
                values: &["18446744073709551615"],
                want: Some(u64::MAX),
            },
            Case {
                name: "overflow above u64 max returns none",
                values: &["18446744073709551616"],
                want: None,
            },
            Case {
                name: "empty value returns none",
                values: &[""],
                want: None,
            },
            Case {
                name: "plus sign returns none",
                values: &["+10"],
                want: None,
            },
            Case {
                name: "negative value returns none",
                values: &["-1"],
                want: None,
            },
            Case {
                name: "non-digit returns none",
                values: &["10b"],
                want: None,
            },
            Case {
                name: "identical duplicate values parse",
                values: &["10", " 10 "],
                want: Some(10),
            },
            Case {
                name: "conflicting duplicate values return none",
                values: &["10", "20"],
                want: None,
            },
            Case {
                name: "valid followed by invalid returns none",
                values: &["10", "bad"],
                want: None,
            },
        ];
        for case in cases {
            let mut headers = ResponseHeaders::new();
            for &v in case.values {
                headers.append(CONTENT_LENGTH, http::HeaderValue::from_str(v).unwrap());
            }
            assert_eq!(
                parse_declared_content_length(&headers),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn flush_streaming_lifecycle_and_errors() {
        enum Op {
            Head(u16, &'static [(&'static str, &'static str)]),
            Write(&'static [u8]),
            Flush,
            Cancel,
            FinishResponse(bool),
            End(bool),
        }
        struct Case {
            name: &'static str,
            method: Method,
            ops: &'static [Op],
            want_ops_ok: &'static [bool],
            want_log: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "head-only flush starts stream and later writes flush cleanly",
                method: Method::GET,
                ops: &[
                    Op::Head(200, &[("content-type", "text/event-stream")]),
                    Op::Flush,
                    Op::Write(b"a"),
                    Op::Write(b"b"),
                    Op::Flush,
                    Op::Flush,
                    Op::Write(b"c"),
                    Op::End(false),
                ],
                want_ops_ok: &[true, true, true, true, true, true, true, true],
                want_log: &["start 200 cl=None body=", "chunk ab", "chunk c", "finish"],
            },
            Case {
                name: "flush without prior head uses fallback status",
                method: Method::GET,
                ops: &[Op::Flush, Op::End(false)],
                want_ops_ok: &[true, true],
                want_log: &["start 201 cl=None body=", "finish"],
            },
            Case {
                name: "error after flush drops trailing bytes and aborts stream",
                method: Method::GET,
                ops: &[
                    Op::Head(200, &[]),
                    Op::Write(b"sent"),
                    Op::Flush,
                    Op::Write(b"unsent"),
                    Op::End(true),
                ],
                want_ops_ok: &[true, true, true, true, true],
                want_log: &["start 200 cl=None body=sent", "abort"],
            },
            Case {
                name: "error after head-only flush aborts stream",
                method: Method::GET,
                ops: &[Op::Head(200, &[]), Op::Flush, Op::End(true)],
                want_ops_ok: &[true, true, true],
                want_log: &["start 200 cl=None body=", "abort"],
            },
            Case {
                name: "finish_response after flush finishes stream and ignores later writes and flushes",
                method: Method::GET,
                ops: &[
                    Op::Head(200, &[]),
                    Op::Write(b"one"),
                    Op::Flush,
                    Op::Write(b"two"),
                    Op::FinishResponse(false),
                    Op::Write(b"after"),
                    Op::Flush,
                    Op::End(false),
                ],
                want_ops_ok: &[true, true, true, true, true, true, true, true],
                want_log: &["start 200 cl=None body=one", "chunk two", "finish"],
            },
            Case {
                name: "failed finish_response after flush aborts stream",
                method: Method::GET,
                ops: &[
                    Op::Head(200, &[]),
                    Op::Write(b"part"),
                    Op::Flush,
                    Op::FinishResponse(true),
                    Op::End(true),
                ],
                want_ops_ok: &[true, true, true, true, true],
                want_log: &["start 200 cl=None body=part", "abort"],
            },
            Case {
                name: "cancelled client before flush returns Err without starting stream",
                method: Method::GET,
                ops: &[Op::Head(200, &[]), Op::Cancel, Op::Flush, Op::End(false)],
                want_ops_ok: &[true, true, false, true],
                want_log: &[],
            },
            Case {
                name: "cancelled client after flush aborts on next flush",
                method: Method::GET,
                ops: &[
                    Op::Head(200, &[]),
                    Op::Write(b"first"),
                    Op::Flush,
                    Op::Cancel,
                    Op::Flush,
                    Op::End(false),
                ],
                want_ops_ok: &[true, true, true, true, false, true],
                want_log: &["start 200 cl=None body=first", "abort"],
            },
            Case {
                name: "cancelled client after flush aborts on next write",
                method: Method::GET,
                ops: &[
                    Op::Head(200, &[]),
                    Op::Flush,
                    Op::Cancel,
                    Op::Write(b"x"),
                    Op::End(false),
                ],
                want_ops_ok: &[true, true, true, false, true],
                want_log: &["start 200 cl=None body=", "abort"],
            },
            Case {
                name: "HEAD flush drops body bytes and preserves declared length",
                method: Method::HEAD,
                ops: &[
                    Op::Head(200, &[("content-length", "11")]),
                    Op::Write(b"ignored"),
                    Op::Flush,
                    Op::Write(b"more"),
                    Op::End(false),
                ],
                want_ops_ok: &[true, true, true, true, true],
                want_log: &["start 200 cl=Some(11) body=", "finish"],
            },
            Case {
                name: "204 flush drops body bytes",
                method: Method::GET,
                ops: &[
                    Op::Head(204, &[]),
                    Op::Write(b"ignored"),
                    Op::Flush,
                    Op::Write(b"more"),
                    Op::End(false),
                ],
                want_ops_ok: &[true, true, true, true, true],
                want_log: &["start 204 cl=None body=", "finish"],
            },
        ];

        for case in cases {
            let ControllableResponder {
                responder: resp,
                cancelled,
                log,
            } = controllable_responder();
            let mut req = empty_request();
            req.method = case.method.clone();
            let mut ex = CgiExchange::new(req, resp);
            let mut got_ok = Vec::new();
            for op in case.ops {
                let ok = match op {
                    Op::Head(status, fields) => {
                        let mut hdrs = ResponseHeaders::new();
                        for (k, v) in *fields {
                            hdrs.append(
                                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                                http::HeaderValue::from_str(v).unwrap(),
                            );
                        }
                        ex.send_headers(|| (*status, hdrs));
                        true
                    }
                    Op::Write(bytes) => ex.write_body(bytes, || 201).is_ok(),
                    Op::Flush => ex.flush(|| 201),
                    Op::Cancel => {
                        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                        true
                    }
                    Op::FinishResponse(failed) => {
                        ex.finish_response(*failed);
                        true
                    }
                    Op::End(errored) => {
                        ex.end(*errored);
                        true
                    }
                };
                got_ok.push(ok);
            }
            assert_eq!(got_ok, case.want_ops_ok, "{}", case.name);
            assert_eq!(
                log.lock().unwrap().as_slice(),
                case.want_log,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn flush_streaming_content_length_enforcement() {
        struct Case {
            name: &'static str,
            cl_headers: &'static [&'static str],
            before_flush: &'static [u8],
            after_flush: &'static [&'static [u8]],
            want_log: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "exact match on initial flush seals immediately",
                cl_headers: &["5"],
                before_flush: b"01234",
                after_flush: &[b"extra"],
                want_log: &["start 200 cl=Some(5) body=01234", "finish"],
            },
            Case {
                name: "overrun on initial flush truncates to declared length and seals",
                cl_headers: &["5"],
                before_flush: b"0123456789",
                after_flush: &[b"more"],
                want_log: &["start 200 cl=Some(5) body=01234", "finish"],
            },
            Case {
                name: "exact match across later writes coalesces and seals",
                cl_headers: &["5"],
                before_flush: b"01",
                after_flush: &[b"2", b"34", b"surplus"],
                want_log: &["start 200 cl=Some(5) body=01", "chunk 234", "finish"],
            },
            Case {
                name: "overrun on later write caps to remaining bytes and seals",
                cl_headers: &["5"],
                before_flush: b"012",
                after_flush: &[b"3456789", b"more"],
                want_log: &["start 200 cl=Some(5) body=012", "chunk 34", "finish"],
            },
            Case {
                name: "zero declared content-length seals immediately and drops later writes",
                cl_headers: &["0"],
                before_flush: b"ignored",
                after_flush: &[b"more"],
                want_log: &["start 200 cl=Some(0) body=", "finish"],
            },
            Case {
                name: "conflicting duplicate content-length falls back to chunked",
                cl_headers: &["3", "5"],
                before_flush: b"0123",
                after_flush: &[b"45"],
                want_log: &["start 200 cl=None body=0123", "chunk 45", "finish"],
            },
            Case {
                name: "invalid content-length falls back to chunked",
                cl_headers: &["abc"],
                before_flush: b"0123",
                after_flush: &[b"45"],
                want_log: &["start 200 cl=None body=0123", "chunk 45", "finish"],
            },
        ];
        for case in cases {
            let (resp, log) = responder(false);
            let mut ex = CgiExchange::new(empty_request(), resp);
            let mut hdrs = ResponseHeaders::new();
            for &cl in case.cl_headers {
                hdrs.append(CONTENT_LENGTH, http::HeaderValue::from_str(cl).unwrap());
            }
            ex.send_headers(|| (200, hdrs));
            if !case.before_flush.is_empty() {
                assert_eq!(
                    ex.write_body(case.before_flush, || 200),
                    Ok(case.before_flush.len()),
                    "{}",
                    case.name
                );
            }
            assert!(ex.flush(|| 200), "{}", case.name);
            for &chunk in case.after_flush {
                assert_eq!(
                    ex.write_body(chunk, || 200),
                    Ok(chunk.len()),
                    "{}",
                    case.name
                );
            }
            assert!(ex.flush(|| 200), "{}", case.name);
            ex.end(false);
            assert_eq!(
                log.lock().unwrap().as_slice(),
                case.want_log,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn flush_streaming_coalesces_up_to_threshold_and_exceeds_buffer_cap() {
        struct CountingResponder {
            chunks: Arc<Mutex<Vec<usize>>>,
            total: Arc<Mutex<u64>>,
            finished: Arc<std::sync::atomic::AtomicBool>,
        }
        impl CgiResponder for CountingResponder {
            fn is_cancelled(&self) -> bool {
                false
            }
            fn respond(self: Box<Self>, _head: ResponseHead, _body: Vec<u8>, _truncated: bool) {
                unreachable!("streamed response must not use one-shot respond");
            }
            fn start_stream(
                &mut self,
                _head: ResponseHead,
                _declared_cl: Option<u64>,
                body: Vec<u8>,
            ) -> bool {
                if !body.is_empty() {
                    self.chunks.lock().unwrap().push(body.len());
                    *self.total.lock().unwrap() += body.len() as u64;
                }
                true
            }
            fn write_chunk(&mut self, chunk: &[u8]) -> bool {
                self.chunks.lock().unwrap().push(chunk.len());
                *self.total.lock().unwrap() += chunk.len() as u64;
                true
            }
            fn finish_stream(self: Box<Self>) {
                self.finished
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }

        let chunks = Arc::new(Mutex::new(Vec::new()));
        let total = Arc::new(Mutex::new(0u64));
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resp = Box::new(CountingResponder {
            chunks: Arc::clone(&chunks),
            total: Arc::clone(&total),
            finished: Arc::clone(&finished),
        });
        let mut ex = CgiExchange::new(empty_request(), resp);
        ex.send_headers(|| (200, ResponseHeaders::new()));
        assert!(ex.flush(|| 200));

        // Three 24 KiB writes coalesce to 48 KiB before the third crosses 64 KiB and drains.
        let part = vec![b'x'; 24 << 10];
        assert_eq!(ex.write_body(&part, || 200), Ok(part.len()));
        assert_eq!(ex.write_body(&part, || 200), Ok(part.len()));
        assert!(chunks.lock().unwrap().is_empty());
        assert_eq!(ex.write_body(&part, || 200), Ok(part.len()));
        assert_eq!(chunks.lock().unwrap().as_slice(), &[48 << 10]);

        // Writing past MAX_BUFFERED_BODY (1 GiB) streams directly without hitting the buffered cap.
        let one_mib = vec![b'y'; 1 << 20];
        for _ in 0..1025 {
            assert_eq!(ex.write_body(&one_mib, || 200), Ok(one_mib.len()));
        }
        ex.end(false);
        assert!(finished.load(std::sync::atomic::Ordering::Relaxed));
        let want_total = (3 * (24 << 10) as u64) + (1025 * (1 << 20) as u64);
        assert_eq!(*total.lock().unwrap(), want_total);
        assert!(want_total > MAX_BUFFERED_BODY as u64);
    }

    #[test]
    fn teardown_suppresses_implicit_flush_and_errored_streaming_writes() {
        // Unflushed response with teardown implicit flush stays buffered until end().
        let (resp, log) = responder(false);
        let mut ex = CgiExchange::new(empty_request(), resp);
        ex.begin_teardown();
        ex.mark_errored(true);
        assert!(!ex.head_committed());
        assert!(ex.flush(|| 200));
        assert!(!ex.head_committed());
        ex.end(true);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            &["respond 500 truncated=false body="]
        );

        // Already-streaming errored exchange drops large teardown writes and aborts cleanly.
        let (resp, log) = responder(false);
        let mut ex = CgiExchange::new(empty_request(), resp);
        ex.send_headers(|| (200, ResponseHeaders::new()));
        assert!(ex.head_committed());
        assert_eq!(ex.write_body(b"sent", || 200), Ok(4));
        assert!(ex.flush(|| 200));
        ex.begin_teardown();
        ex.mark_errored(true);
        let big = vec![b'z'; STREAM_FLUSH_THRESHOLD + 1];
        assert_eq!(ex.write_body(&big, || 200), Ok(big.len()));
        assert!(ex.flush(|| 200));
        ex.end(true);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            &["start 200 cl=None body=sent", "abort"]
        );
    }
}
