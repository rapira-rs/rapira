mod cache;
mod config;

pub use config::{Section, Settings, resolve};

use std::borrow::Cow;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes, BytesMut};
use http::{HeaderMap, HeaderValue, Method, header};
use httpdate::HttpDate;
use rapira_http_middleware::coding::{NegotiatedEncoding, compressible};
use rapira_http_middleware::{
    BodyStream, Middleware, Phases, RepresentationMeta, RequestCtx, RequestStep, ResponseHead,
    ShortResponse,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf, SeekFrom, Take};

use cache::{CachedFile, CachingBackend, FileBody, VfsBackend};

enum StaticDir {
    Disk(CachingBackend),
    Vfs(VfsBackend),
}

/// Pass missing and inaccessible files to the application.
pub struct StaticFiles {
    dir: StaticDir,
    root: Arc<Path>,
    forbid: Arc<[String]>,
}

const DISK_CHUNK: usize = 128 * 1024;

/// Keep large bundle responses in bounded chunks during compression.
struct MemoryStream(Bytes);

impl BodyStream for MemoryStream {
    fn poll_next_chunk(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Bytes>>> {
        let n = self.0.len().min(DISK_CHUNK);
        Poll::Ready((n > 0).then(|| Ok(self.0.split_to(n))))
    }
}

struct DiskStream {
    file: Take<tokio::fs::File>,
    buf: BytesMut,
    check_growth: bool,
}

impl BodyStream for DiskStream {
    fn poll_next_chunk(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Bytes>>> {
        let this = self.get_mut();
        if this.buf.is_empty() {
            let remaining = this.file.limit();
            if remaining == 0 {
                return Poll::Ready(None);
            }
            this.buf.reserve(remaining.min(DISK_CHUNK as u64) as usize);
            let len = ready!(tokio_util::io::poll_read_buf(
                Pin::new(&mut this.file),
                cx,
                &mut this.buf
            ))?;
            if len == 0 {
                return Poll::Ready(Some(Err(io::ErrorKind::UnexpectedEof.into())));
            }
        }
        // The consumer stops at Content-Length. Hold the last chunk until the EOF check completes.
        if this.file.limit() == 0 && this.check_growth {
            let mut byte = [0];
            let mut probe = ReadBuf::new(&mut byte);
            ready!(Pin::new(this.file.get_mut()).poll_read(cx, &mut probe))?;
            if !probe.filled().is_empty() {
                return Poll::Ready(Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "static file grew during read",
                ))));
            }
        }
        Poll::Ready(Some(Ok(this.buf.split().freeze())))
    }
}

impl StaticFiles {
    /// A relative root resolves against the process working directory.
    pub fn new(root: PathBuf, forbid: Vec<String>) -> Self {
        let root: Arc<Path> = root.into();
        let forbid: Arc<[String]> = forbid.into();
        let dir = match rapira_bundle::vfs() {
            Some(vfs) if root.to_str().is_some_and(|s| vfs.is_under_mount(s, None)) => {
                StaticDir::Vfs(VfsBackend::new(vfs, &root, Arc::clone(&forbid)))
            }
            _ => StaticDir::Disk(CachingBackend::new(Arc::clone(&root), Arc::clone(&forbid))),
        };
        Self { dir, root, forbid }
    }

    fn relative_path<'a>(&self, path: &'a str) -> Option<Cow<'a, str>> {
        if path.ends_with('/') {
            return None;
        }
        let decoded = percent_encoding::percent_decode_str(path.trim_start_matches('/'))
            .decode_utf8()
            .ok()?;
        if decoded.starts_with('/') {
            return None;
        }
        let rel = match decoded {
            Cow::Borrowed(s) => Cow::Borrowed(s.trim_end_matches('/')),
            Cow::Owned(mut s) => {
                let len = s.trim_end_matches('/').len();
                s.truncate(len);
                Cow::Owned(s)
            }
        };
        cache::is_allowed_target(Path::new(rel.as_ref()), &self.forbid).then_some(rel)
    }

    /// Decode the URL once. A decoded leading slash would replace the root on join.
    pub fn file_path(&self, path: &str) -> Option<PathBuf> {
        self.relative_path(path)
            .map(|rel| self.root.join(rel.as_ref()))
    }
}

fn is_miss(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::InvalidFilename
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::NotADirectory
    )
}

impl Middleware for StaticFiles {
    fn phases(&self) -> Phases {
        Phases::REQUEST
    }

    fn on_request<'a>(&'a self, req: &'a mut RequestCtx) -> RequestStep<'a> {
        if req.method != Method::GET && req.method != Method::HEAD {
            return RequestStep::Next;
        }
        let Some(rel) = self.relative_path(req.uri.path()) else {
            return RequestStep::Next;
        };
        match &self.dir {
            StaticDir::Vfs(dir) => match dir.open(rel.as_ref()) {
                Ok(file) => RequestStep::Respond(respond_memory(req, file)),
                Err(err) if is_miss(&err) => RequestStep::Next,
                Err(err) => {
                    tracing::error!(target: "http", "static file read failed for {}: {err}", req.uri.path());
                    RequestStep::Respond(ShortResponse::full(ResponseHead::new(500), Bytes::new()))
                }
            },
            StaticDir::Disk(dir) => {
                if let Some(file) = dir.lookup_fresh(Path::new(rel.as_ref())) {
                    return RequestStep::Respond(respond_memory(req, file));
                }
                let rel = PathBuf::from(rel.into_owned());
                RequestStep::Async(Box::pin(async move {
                    match dir.open(rel).await {
                        Ok(file) => match respond(req, file).await {
                            Ok(res) => Some(res),
                            Err(err) if is_miss(&err) => None,
                            Err(err) => {
                                tracing::error!(target: "http", "static file read failed for {}: {err}", req.uri.path());
                                Some(ShortResponse::full(ResponseHead::new(500), Bytes::new()))
                            }
                        },
                        Err(err) if is_miss(&err) => None,
                        Err(err) => {
                            tracing::error!(target: "http", "static file read failed for {}: {err}", req.uri.path());
                            Some(ShortResponse::full(ResponseHead::new(500), Bytes::new()))
                        }
                    }
                }))
            }
        }
    }
}

/// A comma inside an opaque tag belongs to the tag.
fn tag_matches(value: &HeaderValue, tag: Option<&HeaderValue>, weak: bool) -> bool {
    if value.as_bytes().trim_ascii() == b"*" {
        return true;
    }
    let Some(tag) = tag else { return false };
    let mut quoted = false;
    value
        .as_bytes()
        .split(|&b| {
            if b == b'"' {
                quoted = !quoted;
            }
            b == b',' && !quoted
        })
        .any(|part| {
            let mut candidate = part.trim_ascii();
            if weak {
                candidate = candidate.strip_prefix(b"W/").unwrap_or(candidate);
            }
            candidate == tag.as_bytes()
        })
}

pub enum Selection {
    Full,
    Partial(Range<u64>),
    NotModified,
    PreconditionFailed,
    Unsatisfiable,
}

/// Evaluate preconditions before ranges on the same snapshot.
/// https://www.rfc-editor.org/rfc/rfc9110#section-13.2.2
pub fn select(
    method: &Method,
    headers: &HeaderMap,
    tag: Option<&HeaderValue>,
    modified: Option<HttpDate>,
    full: &RepresentationMeta,
    negotiated: Option<&NegotiatedEncoding>,
) -> Selection {
    let date = |name| {
        let mut values = headers.get_all(name).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().ok()?.parse::<HttpDate>().ok(),
            _ => None,
        }
    };
    // Both If-Match and If-Range compare the selected representation.
    // A coded response has only a weak tag.
    let strong_tag = || {
        tag.filter(|_| {
            !negotiated.is_some_and(|enc| {
                compressible(full.content_type.as_bytes(), Some(full.len), enc.min_size)
            })
        })
    };
    if headers.contains_key(header::IF_MATCH) {
        let strong = strong_tag();
        if !headers
            .get_all(header::IF_MATCH)
            .iter()
            .any(|v| tag_matches(v, strong, false))
        {
            return Selection::PreconditionFailed;
        }
    } else if let Some(time) = modified
        && let Some(since) = date(header::IF_UNMODIFIED_SINCE)
        && time > since
    {
        return Selection::PreconditionFailed;
    }
    if headers.contains_key(header::IF_NONE_MATCH) {
        if headers
            .get_all(header::IF_NONE_MATCH)
            .iter()
            .any(|v| tag_matches(v, tag, true))
        {
            return Selection::NotModified;
        }
    } else if let Some(time) = modified
        && let Some(since) = date(header::IF_MODIFIED_SINCE)
        && time <= since
    {
        return Selection::NotModified;
    }
    if method != Method::GET {
        return Selection::Full;
    }
    let mut values = headers.get_all(header::RANGE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Selection::Full;
    };
    // https://www.rfc-editor.org/rfc/rfc9110#section-13.1.5
    let mut if_range = headers.get_all(header::IF_RANGE).iter();
    if let Some(value) = if_range.next()
        && (if_range.next().is_some() || Some(value) != strong_tag())
    {
        return Selection::Full;
    }
    // RFC 9110 section 14.2: ignore a Range header with an unknown range unit.
    // https://www.rfc-editor.org/rfc/rfc9110#section-14.2
    let Some((unit, rest)) = value.to_str().ok().and_then(|v| v.split_once('=')) else {
        return Selection::Full;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return Selection::Full;
    }
    // Ignore empty list elements and send only single ranges.
    // https://www.rfc-editor.org/rfc/rfc9110#section-5.6.1.2
    let mut count = 0usize;
    let mut selected = None;
    for spec in rest
        .split(',')
        .map(|s| s.trim_matches([' ', '\t']))
        .filter(|s| !s.is_empty())
    {
        let Some(range) = byte_range(spec, full.len) else {
            return Selection::Unsatisfiable;
        };
        count += 1;
        if selected.is_none() && !range.is_empty() {
            selected = Some(range);
        }
    }
    match (count, selected) {
        (1, Some(range)) => Selection::Partial(range),
        (2.., Some(_)) => Selection::Full,
        _ => Selection::Unsatisfiable,
    }
}

/// Decimal positions can exceed u64. A large start is outside the file.
/// A large end or suffix includes all remaining bytes.
/// https://www.rfc-editor.org/rfc/rfc9110#section-14.1.2
fn byte_range(spec: &str, size: u64) -> Option<Range<u64>> {
    fn decimal(value: &str) -> Option<u64> {
        if value.is_empty() || !value.as_bytes().iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(value.parse().unwrap_or(u64::MAX))
    }

    let (first, last) = spec.split_once('-')?;
    if first.is_empty() {
        let suffix = decimal(last)?;
        return Some(size.saturating_sub(suffix)..size);
    }
    let start = decimal(first)?;
    let end = if last.is_empty() {
        size
    } else {
        let end = decimal(last)?;
        let first_norm = first.trim_start_matches('0');
        let last_norm = last.trim_start_matches('0');
        if (first_norm.len(), first_norm) > (last_norm.len(), last_norm) {
            return None;
        }
        end.saturating_add(1).min(size)
    };
    Some(start..end)
}

enum PreparedHead {
    Immediate(ShortResponse),
    Body {
        head: ResponseHead,
        range: Range<u64>,
    },
}

fn prepare_head(req: &mut RequestCtx, file: &CachedFile) -> PreparedHead {
    let size = file.meta.len;
    let modified = (req.headers.contains_key(header::IF_UNMODIFIED_SINCE)
        || req.headers.contains_key(header::IF_MODIFIED_SINCE))
    .then(|| file.meta.modified().map(HttpDate::from))
    .flatten();
    let full = RepresentationMeta {
        content_type: file.mime.clone(),
        len: size,
    };
    let selected = select(
        &req.method,
        &req.headers,
        file.etag.as_ref(),
        modified,
        &full,
        req.extensions.get(),
    );
    let mut head = ResponseHead::new(200);
    if let Some(tag) = &file.etag {
        head.headers.insert(header::ETAG, tag.clone());
    }
    if let Some(last_modified) = &file.last_modified {
        head.headers
            .insert(header::LAST_MODIFIED, last_modified.clone());
    }
    let range = match selected {
        Selection::PreconditionFailed => {
            return PreparedHead::Immediate(ShortResponse::full(
                ResponseHead::new(412),
                Bytes::new(),
            ));
        }
        Selection::NotModified => {
            req.extensions.insert(full);
            head.status = 304;
            return PreparedHead::Immediate(ShortResponse::full(head, Bytes::new()));
        }
        Selection::Unsatisfiable => {
            head.status = 416;
            head.headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}")).expect("file size"),
            );
            return PreparedHead::Immediate(ShortResponse::full(head, Bytes::new()));
        }
        Selection::Partial(range) => {
            req.extensions.insert(full.clone());
            head.status = 206;
            let value = format!("bytes {}-{}/{size}", range.start, range.end - 1);
            head.headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&value).expect("file range"),
            );
            range
        }
        Selection::Full => 0..size,
    };
    let len = range.end - range.start;
    head.known_len = Some(len);
    head.headers
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    head.headers.insert(header::CONTENT_TYPE, full.content_type);
    if req.method == Method::HEAD || len == 0 {
        return PreparedHead::Immediate(ShortResponse::full(head, Bytes::new()));
    }
    PreparedHead::Body { head, range }
}

fn finish_memory(head: ResponseHead, mut body: Bytes, range: Range<u64>) -> ShortResponse {
    body.truncate(range.end as usize);
    body.advance(range.start as usize);
    if body.len() <= cache::MAX_FILE as usize {
        return ShortResponse::full(head, body);
    }
    ShortResponse {
        body: body.split_to(DISK_CHUNK),
        rest: Some(Box::new(MemoryStream(body))),
        head,
    }
}

fn respond_memory(req: &mut RequestCtx, file: CachedFile) -> ShortResponse {
    match prepare_head(req, &file) {
        PreparedHead::Immediate(res) => res,
        PreparedHead::Body { head, range } => match file.body {
            FileBody::Memory(body) => finish_memory(head, body, range),
            FileBody::Disk(_) => unreachable!("memory path receives FileBody::Memory"),
        },
    }
}

async fn respond(req: &mut RequestCtx, file: CachedFile) -> io::Result<ShortResponse> {
    let (head, range) = match prepare_head(req, &file) {
        PreparedHead::Immediate(res) => return Ok(res),
        PreparedHead::Body { head, range } => (head, range),
    };
    let len = range.end - range.start;
    let mut stream = match file.body {
        FileBody::Memory(body) => return Ok(finish_memory(head, body, range)),
        FileBody::Disk(mut file) => {
            if range.start != 0 {
                file.seek(SeekFrom::Start(range.start)).await?;
            }
            DiskStream {
                file: file.take(len),
                buf: BytesMut::new(),
                check_growth: head.status != 206,
            }
        }
    };
    let body = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next_chunk(cx))
        .await
        .ok_or(io::ErrorKind::UnexpectedEof)??;
    if stream.file.limit() == 0 {
        return Ok(ShortResponse::full(head, body));
    }
    Ok(ShortResponse {
        head,
        body,
        rest: Some(Box::new(stream)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffixes_match_the_end_of_the_file_name_in_ascii_case() {
        struct Case {
            name: &'static str,
            path: &'static str,
            eligible: bool,
        }
        let cases = [
            Case {
                name: "mixed case compound suffix",
                path: "/archive.TaR.Gz",
                eligible: false,
            },
            Case {
                name: "suffix before the end",
                path: "/archive.tar.gz.txt",
                eligible: true,
            },
            Case {
                name: "shorter than the suffix",
                path: "/a",
                eligible: true,
            },
            Case {
                name: "suffix window starts inside a UTF-8 character",
                path: "/ééx",
                eligible: true,
            },
        ];
        let files = StaticFiles::new(PathBuf::from("/"), vec![".TaR.gZ".into(), ".LOG".into()]);
        for case in cases {
            assert_eq!(
                files.file_path(case.path).is_some(),
                case.eligible,
                "{}",
                case.name
            );
        }
    }

    /// The middleware cannot check an undecodable path against the dot and forbid rules, so the path is never eligible.
    #[test]
    fn an_undecodable_path_is_never_eligible() {
        let st = StaticFiles::new(PathBuf::from("/"), vec![".php".into()]);
        assert!(st.file_path("/%FF.css").is_none());
    }

    #[test]
    fn trailing_slash_and_empty_paths_are_not_eligible() {
        struct Case {
            name: &'static str,
            path: &'static str,
            eligible: bool,
        }
        let cases = [
            Case {
                name: "root slash",
                path: "/",
                eligible: false,
            },
            Case {
                name: "directory trailing slash",
                path: "/assets/",
                eligible: false,
            },
            Case {
                name: "file path with trailing slash",
                path: "/style.css/",
                eligible: false,
            },
            Case {
                name: "repeated slashes",
                path: "///",
                eligible: false,
            },
            Case {
                name: "percent-encoded slash only",
                path: "/%2F",
                eligible: false,
            },
            Case {
                name: "empty path",
                path: "",
                eligible: false,
            },
            Case {
                name: "forbidden suffix with percent-encoded trailing slash",
                path: "/index.php%2F",
                eligible: false,
            },
            Case {
                name: "allowed file with percent-encoded trailing slash",
                path: "/style.css%2F",
                eligible: true,
            },
            Case {
                name: "allowed file",
                path: "/style.css",
                eligible: true,
            },
        ];
        let st = StaticFiles::new(PathBuf::from("/"), vec![".php".into()]);
        for case in cases {
            assert_eq!(
                st.file_path(case.path).is_some(),
                case.eligible,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn select_handles_range_units_and_preconditions() {
        let full = RepresentationMeta {
            content_type: HeaderValue::from_static("text/plain"),
            len: 10,
        };
        struct Case {
            name: &'static str,
            method: Method,
            headers: &'static [(&'static str, &'static str)],
            want: Selection,
        }
        let modified = Some(HttpDate::from(
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
        ));
        let tag = HeaderValue::from_static("\"v1\"");
        let cases = [
            Case {
                name: "unknown range unit is ignored per RFC 9110 section 14.2",
                method: Method::GET,
                headers: &[("range", "items=0-5")],
                want: Selection::Full,
            },
            Case {
                name: "syntactically invalid header without equals is ignored",
                method: Method::GET,
                headers: &[("range", "not-a-range")],
                want: Selection::Full,
            },
            Case {
                name: "uppercase BYTES range unit is accepted",
                method: Method::GET,
                headers: &[("range", "BYTES=0-3")],
                want: Selection::Partial(0..4),
            },
            Case {
                name: "empty elements do not turn one range into a list",
                method: Method::GET,
                headers: &[("range", "bytes=, 0-3 ,\t,")],
                want: Selection::Partial(0..4),
            },
            Case {
                name: "positions with leading zeroes are decimal",
                method: Method::GET,
                headers: &[("range", "bytes=0002-0008")],
                want: Selection::Partial(2..9),
            },
            Case {
                name: "an open range can start with zeroes",
                method: Method::GET,
                headers: &[("range", "bytes=0009-")],
                want: Selection::Partial(9..10),
            },
            Case {
                name: "the suffix length can start with zeroes",
                method: Method::GET,
                headers: &[("range", "bytes=-0004")],
                want: Selection::Partial(6..10),
            },
            Case {
                name: "a last position above u64 ends at the file end",
                method: Method::GET,
                headers: &[("range", "bytes=3-18446744073709551616")],
                want: Selection::Partial(3..10),
            },
            Case {
                name: "a leading plus sign is not a digit",
                method: Method::GET,
                headers: &[("range", "bytes=+1-3")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "invalid bytes range spec returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=bad")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "out of bounds bytes range returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=100-200")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "HEAD ignores Range",
                method: Method::HEAD,
                headers: &[("range", "bytes=0-3")],
                want: Selection::Full,
            },
            Case {
                name: "If-Modified-Since equal to modified returns 304",
                method: Method::GET,
                headers: &[("if-modified-since", "Tue, 14 Nov 2023 22:13:20 GMT")],
                want: Selection::NotModified,
            },
            Case {
                name: "If-Unmodified-Since older than modified returns 412",
                method: Method::GET,
                headers: &[("if-unmodified-since", "Tue, 14 Nov 2023 22:13:19 GMT")],
                want: Selection::PreconditionFailed,
            },
            Case {
                name: "repeated If-Modified-Since headers are ignored",
                method: Method::GET,
                headers: &[
                    ("if-modified-since", "Tue, 14 Nov 2023 22:13:20 GMT"),
                    ("if-modified-since", "Tue, 14 Nov 2023 22:13:20 GMT"),
                ],
                want: Selection::Full,
            },
            Case {
                name: "repeated If-Unmodified-Since headers are ignored",
                method: Method::GET,
                headers: &[
                    ("if-unmodified-since", "Tue, 14 Nov 2023 22:13:19 GMT"),
                    ("if-unmodified-since", "Tue, 14 Nov 2023 22:13:19 GMT"),
                ],
                want: Selection::Full,
            },
            Case {
                name: "suffix range exceeding file length selects whole file",
                method: Method::GET,
                headers: &[("range", "bytes=-20")],
                want: Selection::Partial(0..10),
            },
            Case {
                name: "suffix range within file length selects tail",
                method: Method::GET,
                headers: &[("range", "bytes=-4")],
                want: Selection::Partial(6..10),
            },
            Case {
                name: "zero suffix range returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=-0")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "inverted byte range returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=5-2")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "valid multi-range list falls back to full response",
                method: Method::GET,
                headers: &[("range", "bytes=0-1, 3-4")],
                want: Selection::Full,
            },
            Case {
                name: "multi-range list with invalid trailing spec returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=0-1, bad")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "multi-range list with inverted spec returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=0-1, 5-2")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "multi-range list with overflowing inverted spec returns 416",
                method: Method::GET,
                headers: &[(
                    "range",
                    "bytes=0-1, 18446744073709551616-18446744073709551615",
                )],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "multi-range list with zero suffix and satisfiable range returns full",
                method: Method::GET,
                headers: &[("range", "bytes=0-1, -0")],
                want: Selection::Full,
            },
            Case {
                name: "multi-range list with all out-of-bounds ranges returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=100-200, 300-400")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "repeated Range headers are ignored",
                method: Method::GET,
                headers: &[("range", "bytes=0-3"), ("range", "bytes=4-5")],
                want: Selection::Full,
            },
            Case {
                name: "repeated If-Range headers fall back to full response",
                method: Method::GET,
                headers: &[
                    ("if-range", "\"v1\""),
                    ("if-range", "\"stale\""),
                    ("range", "bytes=0-3"),
                ],
                want: Selection::Full,
            },
        ];
        for case in cases {
            let headers = header_map(case.headers);
            let got = select(&case.method, &headers, Some(&tag), modified, &full, None);
            assert_selection(got, case.want, case.name);
        }
    }

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for &(name, value) in pairs {
            headers.append(
                http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    fn assert_selection(got: Selection, want: Selection, name: &str) {
        match (got, want) {
            (Selection::Partial(got), Selection::Partial(want)) => assert_eq!(got, want, "{name}"),
            (got, want) => assert_eq!(
                std::mem::discriminant(&got),
                std::mem::discriminant(&want),
                "{name}"
            ),
        }
    }

    #[test]
    fn select_checks_representation_length_and_coding() {
        use rapira_http_middleware::coding::Encoding;

        struct Case {
            name: &'static str,
            content_type: &'static str,
            len: u64,
            negotiated: Option<NegotiatedEncoding>,
            headers: &'static [(&'static str, &'static str)],
            want: Selection,
        }
        let gzip = Some(NegotiatedEncoding {
            encoding: Encoding::Gzip,
            min_size: 64,
        });
        let tag = HeaderValue::from_static("\"v1\"");
        let cases = [
            Case {
                name: "multi-range on empty file returns 416",
                content_type: "text/plain",
                len: 0,
                negotiated: None,
                headers: &[("range", "bytes=0-1, 2-3")],
                want: Selection::Unsatisfiable,
            },
            Case {
                name: "compressible file rejects identity If-Match when coding is negotiated",
                content_type: "text/plain",
                len: 100,
                negotiated: gzip,
                headers: &[("if-match", "\"v1\"")],
                want: Selection::PreconditionFailed,
            },
            Case {
                name: "compressible file falls back to full on identity If-Range when coding is negotiated",
                content_type: "text/plain",
                len: 100,
                negotiated: gzip,
                headers: &[("if-range", "\"v1\""), ("range", "bytes=0-3")],
                want: Selection::Full,
            },
            Case {
                name: "incompressible file keeps strong tag with negotiated coding",
                content_type: "image/png",
                len: 100,
                negotiated: gzip,
                headers: &[
                    ("if-match", "\"v1\""),
                    ("if-range", "\"v1\""),
                    ("range", "bytes=0-3"),
                ],
                want: Selection::Partial(0..4),
            },
            Case {
                name: "file below min_size keeps strong tag with negotiated coding",
                content_type: "text/plain",
                len: 32,
                negotiated: gzip,
                headers: &[
                    ("if-match", "\"v1\""),
                    ("if-range", "\"v1\""),
                    ("range", "bytes=0-3"),
                ],
                want: Selection::Partial(0..4),
            },
        ];
        for case in cases {
            let full = RepresentationMeta {
                content_type: HeaderValue::from_static(case.content_type),
                len: case.len,
            };
            let headers = header_map(case.headers);
            let got = select(
                &Method::GET,
                &headers,
                Some(&tag),
                None,
                &full,
                case.negotiated.as_ref(),
            );
            assert_selection(got, case.want, case.name);
        }
    }

    #[test]
    fn finish_memory_keeps_cached_files_full_up_to_max_file() {
        struct Case {
            name: &'static str,
            len: usize,
            want_stream: bool,
        }
        let cases = [
            Case {
                name: "cached asset at 256 KiB returns ShortResponse::full",
                len: cache::MAX_FILE as usize,
                want_stream: false,
            },
            Case {
                name: "memory asset above 256 KiB splits into bounded stream",
                len: cache::MAX_FILE as usize + 1,
                want_stream: true,
            },
        ];
        for case in cases {
            let body = Bytes::from(vec![b'a'; case.len]);
            let resp = finish_memory(ResponseHead::new(200), body, 0..case.len as u64);
            assert_eq!(resp.rest.is_some(), case.want_stream, "{}", case.name);
        }
    }
}
