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

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, HeaderValue, Method, header};
use httpdate::HttpDate;
use rapira_http_middleware::{
    BodyStream, Middleware, Phases, RepresentationMeta, RequestCtx, RequestStep, ResponseHead,
    ShortResponse,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom, Take};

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

const CHUNK: usize = 64 * 1024;

/// Keep large bundle responses in bounded chunks during compression.
struct MemoryStream(Bytes);

impl BodyStream for MemoryStream {
    fn poll_next_chunk(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Bytes>>> {
        let n = self.0.len().min(CHUNK);
        Poll::Ready((n > 0).then(|| Ok(self.0.split_to(n))))
    }
}

struct DiskStream {
    file: Take<tokio::fs::File>,
    buf: BytesMut,
    remaining: u64,
    check_growth: bool,
}

impl BodyStream for DiskStream {
    fn poll_next_chunk(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Bytes>>> {
        let this = self.get_mut();
        if this.remaining == 0 && !this.check_growth {
            return Poll::Ready(None);
        }
        // Reserve one byte past remaining on full responses to detect growth without a 64 KiB EOF allocation.
        let cap = if this.check_growth {
            this.remaining.saturating_add(1).min(CHUNK as u64) as usize
        } else {
            this.remaining.min(CHUNK as u64) as usize
        };
        this.buf.reserve(cap);
        let len = ready!(tokio_util::io::poll_read_buf(
            Pin::new(&mut this.file),
            cx,
            &mut this.buf
        ))? as u64;
        if len == 0 {
            return if this.remaining == 0 {
                Poll::Ready(None)
            } else {
                Poll::Ready(Some(Err(io::ErrorKind::UnexpectedEof.into())))
            };
        }
        this.remaining = this.remaining.checked_sub(len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "static file grew during read")
        })?;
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

    /// Decode the URL once. A decoded leading slash would replace the root on join.
    pub fn file_path(&self, path: &str) -> Option<PathBuf> {
        if path.ends_with('/') {
            return None;
        }
        let decoded = percent_encoding::percent_decode_str(path.trim_start_matches('/'))
            .decode_utf8()
            .ok()?;
        if decoded.starts_with('/') {
            return None;
        }
        let rel = Path::new(decoded.trim_end_matches('/'));
        cache::is_allowed_target(rel, &self.forbid).then(|| self.root.join(rel))
    }

    async fn serve(&self, req: &mut RequestCtx, path: PathBuf) -> io::Result<ShortResponse> {
        let mime = mime_guess::from_path(&path)
            .first_raw()
            .unwrap_or("application/octet-stream");
        let file = match &self.dir {
            StaticDir::Disk(dir) => dir.open(path).await?,
            StaticDir::Vfs(dir) => dir.open(&path)?,
        };
        respond(req, file, HeaderValue::from_static(mime)).await
    }
}

impl Middleware for StaticFiles {
    fn phases(&self) -> Phases {
        Phases::REQUEST
    }

    fn on_request<'a>(&'a self, req: &'a mut RequestCtx) -> RequestStep<'a> {
        if req.method != Method::GET && req.method != Method::HEAD {
            return RequestStep::Next;
        }
        let Some(path) = self.file_path(req.uri.path()) else {
            return RequestStep::Next;
        };
        RequestStep::Async(Box::pin(async move {
            match self.serve(req, path).await {
                Ok(res) => Some(res),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::IsADirectory
                            | io::ErrorKind::InvalidFilename
                            | io::ErrorKind::InvalidInput
                            | io::ErrorKind::NotADirectory
                    ) =>
                {
                    None
                }
                Err(err) => {
                    tracing::error!(target: "http", "static file read failed for {}: {err}", req.uri.path());
                    Some(ShortResponse::full(ResponseHead::new(500), Bytes::new()))
                }
            }
        }))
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
    size: u64,
) -> Selection {
    let date = |name| {
        let mut values = headers.get_all(name).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().ok()?.parse::<HttpDate>().ok(),
            _ => None,
        }
    };
    if headers.contains_key(header::IF_MATCH) {
        if !headers
            .get_all(header::IF_MATCH)
            .iter()
            .any(|v| tag_matches(v, tag, false))
        {
            return Selection::PreconditionFailed;
        }
    } else if let (Some(since), Some(time)) = (date(header::IF_UNMODIFIED_SINCE), modified)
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
    } else if let (Some(since), Some(time)) = (date(header::IF_MODIFIED_SINCE), modified)
        && time <= since
    {
        return Selection::NotModified;
    }
    // Only GET supports ranges. If-Range requires the current strong tag.
    if method != Method::GET
        || headers
            .get(header::IF_RANGE)
            .is_some_and(|v| Some(v) != tag)
    {
        return Selection::Full;
    }
    let Some(value) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return Selection::Full;
    };
    // RFC 9110 section 14.2: ignore a Range header with an unknown range unit.
    // https://www.rfc-editor.org/rfc/rfc9110#section-14.2
    let Some((unit, rest)) = value.split_once('=') else {
        return Selection::Full;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return Selection::Full;
    }
    let normalized = if unit == "bytes" {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(format!("bytes={rest}"))
    };
    let Ok(mut parsed) = http_range_header::parse_range_header(&normalized) else {
        return Selection::Unsatisfiable;
    };
    // This server sends one range or the full file.
    if parsed.ranges.len() > 1 {
        return Selection::Full;
    }
    if size == 0 {
        return Selection::Unsatisfiable;
    }
    // RFC 9110 section 14.1.2: a suffix longer than the representation selects the whole file.
    // https://www.rfc-editor.org/rfc/rfc9110#section-14.1.2
    if let [range] = parsed.ranges.as_mut_slice()
        && let http_range_header::StartPosition::FromLast(suffix) = &mut range.start
    {
        *suffix = (*suffix).min(size);
    }
    if let Ok(ranges) = parsed.validate(size)
        && let [range] = ranges.as_slice()
    {
        Selection::Partial(*range.start()..*range.end() + 1)
    } else {
        Selection::Unsatisfiable
    }
}

async fn respond(
    req: &mut RequestCtx,
    file: CachedFile,
    mime: HeaderValue,
) -> io::Result<ShortResponse> {
    let size = file.meta.len;
    let modified = (req.headers.contains_key(header::IF_UNMODIFIED_SINCE)
        || req.headers.contains_key(header::IF_MODIFIED_SINCE))
    .then(|| file.meta.modified().map(HttpDate::from))
    .flatten();
    let selected = select(
        &req.method,
        &req.headers,
        file.etag.as_ref(),
        modified,
        size,
    );
    let mut head = ResponseHead::new(200);
    if let Some(tag) = file.etag {
        head.headers.insert(header::ETAG, tag);
    }
    if let Some(last_modified) = file.last_modified {
        head.headers.insert(header::LAST_MODIFIED, last_modified);
    }
    let range = match selected {
        Selection::PreconditionFailed => {
            return Ok(ShortResponse::full(ResponseHead::new(412), Bytes::new()));
        }
        Selection::NotModified => {
            req.extensions.insert(RepresentationMeta {
                content_type: mime,
                known_len: Some(size),
            });
            head.status = 304;
            return Ok(ShortResponse::full(head, Bytes::new()));
        }
        Selection::Unsatisfiable => {
            head.status = 416;
            head.headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}")).expect("file size"),
            );
            return Ok(ShortResponse::full(head, Bytes::new()));
        }
        Selection::Partial(range) => {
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
    head.headers.insert(header::CONTENT_TYPE, mime);
    if req.method == Method::HEAD || len == 0 {
        return Ok(ShortResponse::full(head, Bytes::new()));
    }
    let mut stream = match file.body {
        FileBody::Memory(bytes) => {
            let mut body = bytes.slice(range.start as usize..range.end as usize);
            if body.len() <= CHUNK {
                return Ok(ShortResponse::full(head, body));
            }
            return Ok(ShortResponse {
                body: body.split_to(CHUNK),
                rest: Some(Box::new(MemoryStream(body))),
                head,
            });
        }
        FileBody::Disk(mut file) => {
            if range.start != 0 {
                file.seek(SeekFrom::Start(range.start)).await?;
            }
            // Read past the expected end on a full response to detect file growth.
            let check_growth = head.status != 206;
            let limit = if check_growth { u64::MAX } else { len };
            DiskStream {
                file: file.take(limit),
                buf: BytesMut::new(),
                remaining: len,
                check_growth,
            }
        }
    };
    let body = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next_chunk(cx))
        .await
        .ok_or(io::ErrorKind::UnexpectedEof)??;
    if stream.remaining == 0 {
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
        #[derive(Debug, PartialEq, Eq)]
        enum Want {
            Full,
            Partial(u64, u64),
            Unsatisfiable,
            NotModified,
            PreconditionFailed,
        }
        struct Case {
            name: &'static str,
            method: Method,
            headers: &'static [(&'static str, &'static str)],
            want: Want,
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
                want: Want::Full,
            },
            Case {
                name: "syntactically invalid header without equals is ignored",
                method: Method::GET,
                headers: &[("range", "not-a-range")],
                want: Want::Full,
            },
            Case {
                name: "uppercase BYTES range unit is accepted",
                method: Method::GET,
                headers: &[("range", "BYTES=0-3")],
                want: Want::Partial(0, 4),
            },
            Case {
                name: "invalid bytes range spec returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=bad")],
                want: Want::Unsatisfiable,
            },
            Case {
                name: "out of bounds bytes range returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=100-200")],
                want: Want::Unsatisfiable,
            },
            Case {
                name: "HEAD ignores Range",
                method: Method::HEAD,
                headers: &[("range", "bytes=0-3")],
                want: Want::Full,
            },
            Case {
                name: "If-Modified-Since equal to modified returns 304",
                method: Method::GET,
                headers: &[("if-modified-since", "Tue, 14 Nov 2023 22:13:20 GMT")],
                want: Want::NotModified,
            },
            Case {
                name: "If-Unmodified-Since older than modified returns 412",
                method: Method::GET,
                headers: &[("if-unmodified-since", "Tue, 14 Nov 2023 22:13:19 GMT")],
                want: Want::PreconditionFailed,
            },
            Case {
                name: "repeated If-Modified-Since headers are ignored",
                method: Method::GET,
                headers: &[
                    ("if-modified-since", "Tue, 14 Nov 2023 22:13:20 GMT"),
                    ("if-modified-since", "Tue, 14 Nov 2023 22:13:20 GMT"),
                ],
                want: Want::Full,
            },
            Case {
                name: "repeated If-Unmodified-Since headers are ignored",
                method: Method::GET,
                headers: &[
                    ("if-unmodified-since", "Tue, 14 Nov 2023 22:13:19 GMT"),
                    ("if-unmodified-since", "Tue, 14 Nov 2023 22:13:19 GMT"),
                ],
                want: Want::Full,
            },
            Case {
                name: "suffix range exceeding file length selects whole file",
                method: Method::GET,
                headers: &[("range", "bytes=-20")],
                want: Want::Partial(0, 10),
            },
            Case {
                name: "suffix range within file length selects tail",
                method: Method::GET,
                headers: &[("range", "bytes=-4")],
                want: Want::Partial(6, 10),
            },
            Case {
                name: "zero suffix range returns 416",
                method: Method::GET,
                headers: &[("range", "bytes=-0")],
                want: Want::Unsatisfiable,
            },
        ];
        for case in cases {
            let mut headers = HeaderMap::new();
            for &(name, value) in case.headers {
                headers.append(
                    http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                );
            }
            let got = match select(&case.method, &headers, Some(&tag), modified, 10) {
                Selection::Full => Want::Full,
                Selection::Partial(r) => Want::Partial(r.start, r.end),
                Selection::Unsatisfiable => Want::Unsatisfiable,
                Selection::NotModified => Want::NotModified,
                Selection::PreconditionFailed => Want::PreconditionFailed,
            };
            assert_eq!(got, case.want, "{}", case.name);
        }
    }
}
