//! Push-based HTTP response compression middleware (`gzip` and `zstd`).
//!
//! The request hook parses `Accept-Encoding`. The response hook checks the
//! status, headers, MIME type and body size. The connection task encodes small
//! complete bodies and small interactive chunks inline. It sends file streams
//! and large bodies to the blocking pool for compression.

mod config;

use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use flate2::Compression;
use flate2::write::GzEncoder;
use http::Extensions;
use http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, ETAG, HeaderValue, VARY,
};
use rapira_http_middleware::coding::{Encoding, NegotiatedEncoding, compressible};
use rapira_http_middleware::{
    BodyEncoder, FlushMode, Middleware, Phases, RepresentationMeta, RequestCtx, RequestStep,
    ResponseHead,
};
use zstd::zstd_safe::{self, CParameter, InBuffer, OutBuffer, ResetDirective};

pub use config::{Section, Settings, resolve};

const ZSTD_POOL_CAP: usize = 32;
const ZSTD_POOL_MAX_BYTES: usize = 64 << 20;
const ZSTD_OUT_STEP: usize = 4096;

fn zstd_err(code: zstd_safe::ErrorCode) -> io::Error {
    use zstd_safe::zstd_sys::ZSTD_ErrorCode::ZSTD_error_memory_allocation;
    if zstd_safe::is_error_kind(code, ZSTD_error_memory_allocation) {
        return io::Error::from(io::ErrorKind::OutOfMemory);
    }
    io::Error::other(zstd_safe::get_error_name(code))
}

struct IdleZstd {
    ctx: zstd_safe::CCtx<'static>,
    bytes: usize,
}

#[derive(Default)]
struct IdleZstdPool {
    entries: Vec<IdleZstd>,
    bytes: usize,
}

struct ZstdPool {
    level: i32,
    max_idle: usize,
    idle: Mutex<IdleZstdPool>,
}

impl ZstdPool {
    fn new(level: i32) -> Self {
        let max_idle = thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, ZSTD_POOL_CAP);
        Self {
            level,
            max_idle,
            idle: Mutex::new(IdleZstdPool::default()),
        }
    }

    fn take(&self) -> io::Result<zstd_safe::CCtx<'static>> {
        let cached = {
            let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
            idle.entries.pop().map(|entry| {
                idle.bytes -= entry.bytes;
                entry.ctx
            })
        };
        if let Some(mut ctx) = cached
            && ctx.reset(ResetDirective::SessionOnly).is_ok()
        {
            return Ok(ctx);
        }
        let mut ctx = zstd_safe::CCtx::try_create()
            .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
        ctx.set_parameter(CParameter::CompressionLevel(self.level))
            .map_err(zstd_err)?;
        Ok(ctx)
    }

    fn put(&self, ctx: zstd_safe::CCtx<'static>) {
        let bytes = ctx.sizeof();
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.entries.len() < self.max_idle
            && (idle.entries.is_empty() || idle.bytes.saturating_add(bytes) <= ZSTD_POOL_MAX_BYTES)
        {
            idle.bytes += bytes;
            idle.entries.push(IdleZstd { ctx, bytes });
        }
    }
}

/// Compresses eligible HTTP responses with `zstd` or `gzip`.
pub struct Compress {
    settings: Settings,
    zstd_pool: Arc<ZstdPool>,
}

impl Compress {
    pub fn new(settings: Settings) -> Self {
        let zstd_pool = Arc::new(ZstdPool::new(settings.zstd_level));
        Self {
            settings,
            zstd_pool,
        }
    }
}

impl Middleware for Compress {
    fn phases(&self) -> Phases {
        Phases::REQUEST.union(Phases::RESPONSE_HEAD)
    }

    fn on_request<'a>(&'a self, req: &'a mut RequestCtx) -> RequestStep<'a> {
        if let Some(enc) = negotiate_encoding(
            req.headers
                .get_all(ACCEPT_ENCODING)
                .iter()
                .map(HeaderValue::as_bytes),
        ) {
            req.extensions.insert(NegotiatedEncoding {
                encoding: enc,
                min_size: self.settings.min_size,
            });
        }
        RequestStep::Next
    }

    fn on_response_head(
        &self,
        is_head: bool,
        extensions: &Extensions,
        head: &mut ResponseHead,
    ) -> Option<Box<dyn BodyEncoder>> {
        // A byte range uses the identity bytes and Vary from the full response.
        // https://www.rfc-editor.org/rfc/rfc9110#section-15.3.7
        if head.status == 206 {
            if let Some(full) = extensions.get::<RepresentationMeta>()
                && compressible(
                    full.content_type.as_bytes(),
                    Some(full.len),
                    self.settings.min_size,
                )
            {
                ensure_vary_accept_encoding(head);
            }
            return None;
        }
        let is_not_modified = head.status == 304;
        if !is_not_modified
            && (!(200..300).contains(&head.status) || matches!(head.status, 204 | 205))
        {
            return None;
        }
        if head.no_transform
            || head.headers.contains_key(&CONTENT_ENCODING)
            || head.headers.contains_key(&CONTENT_RANGE)
            || head.headers.contains_key("content-digest")
            || head.headers.contains_key("repr-digest")
        {
            return None;
        }
        if has_no_transform(head.headers.get_all(&CACHE_CONTROL).iter()) {
            return None;
        }
        let rep_meta = is_not_modified
            .then(|| extensions.get::<RepresentationMeta>())
            .flatten();
        let ct = head
            .headers
            .get(&CONTENT_TYPE)
            .or_else(|| rep_meta.map(|m| &m.content_type))?;
        let known_len = head
            .known_len
            .or_else(|| head.omitted_len.filter(|_| !is_not_modified))
            .or_else(|| rep_meta.map(|m| m.len));
        if !compressible(ct.as_bytes(), known_len, self.settings.min_size) {
            return None;
        }

        // RFC 9110 §12.5.5 and §15.4.5: caches key negotiated responses (including 304) on Accept-Encoding.
        // https://www.rfc-editor.org/rfc/rfc9110#section-15.4.5
        ensure_vary_accept_encoding(head);

        let enc = extensions.get::<NegotiatedEncoding>()?.encoding;
        // PHP can discard a HEAD body before it reaches the host. Without a size,
        // the host cannot select the coding that GET would use.
        // https://www.rfc-editor.org/rfc/rfc9110#section-9.3.2
        if is_not_modified || (is_head && known_len.is_none()) {
            weaken_etag(head);
            return None;
        }
        let encoder: Option<Box<dyn BodyEncoder>> = if is_head {
            None
        } else {
            let enc = match enc {
                Encoding::Gzip => CompressEncoder::gzip(self.settings.gzip_level),
                Encoding::Zstd => CompressEncoder::zstd(&self.zstd_pool).ok()?,
            };
            Some(Box::new(enc))
        };
        apply_encoded_headers(head, enc);
        encoder
    }
}

fn apply_encoded_headers(head: &mut ResponseHead, enc: Encoding) {
    let val = match enc {
        Encoding::Gzip => HeaderValue::from_static("gzip"),
        Encoding::Zstd => HeaderValue::from_static("zstd"),
    };
    head.headers.insert(CONTENT_ENCODING, val);
    head.headers.remove(&CONTENT_LENGTH);
    head.headers.remove(&ACCEPT_RANGES);
    head.known_len = None;
    weaken_etag(head);
}

/// RFC 9110 §8.8.3: encoding changes the representation bytes, so a strong ETag becomes weak.
/// https://www.rfc-editor.org/rfc/rfc9110#section-8.8.3
fn weaken_etag(head: &mut ResponseHead) {
    let Some(val) = head.headers.get(&ETAG) else {
        return;
    };
    let bytes = val.as_bytes();
    if bytes.starts_with(b"\"") {
        let mut weak = Vec::with_capacity(bytes.len() + 2);
        weak.extend_from_slice(b"W/");
        weak.extend_from_slice(bytes);
        if let Ok(hv) = HeaderValue::from_bytes(&weak) {
            head.headers.insert(ETAG, hv);
        }
    }
}

fn ensure_vary_accept_encoding(head: &mut ResponseHead) {
    for val in head.headers.get_all(&VARY) {
        for token in val.as_bytes().split(|&b| b == b',') {
            let trimmed = token.trim_ascii();
            if trimmed == b"*" || trimmed.eq_ignore_ascii_case(b"accept-encoding") {
                return;
            }
        }
    }
    head.headers
        .append(VARY, HeaderValue::from_static("Accept-Encoding"));
}

/// RFC 9111 §5.2.2.6: `no-transform` forbids intermediate content-coding changes.
/// https://www.rfc-editor.org/rfc/rfc9111#section-5.2.2.6
fn has_no_transform<'a>(values: impl Iterator<Item = &'a HeaderValue>) -> bool {
    for val in values {
        for directive in val.as_bytes().split(|&b| b == b',') {
            if directive.trim_ascii().eq_ignore_ascii_case(b"no-transform") {
                return true;
            }
        }
    }
    false
}

/// Parses RFC 9110 §12.5.3 `Accept-Encoding` quality weights (`0..=1000`).
/// Prefers `zstd` over `gzip` when weights are equal.
/// https://www.rfc-editor.org/rfc/rfc9110#section-12.5.3
fn negotiate_encoding<'a>(values: impl Iterator<Item = &'a [u8]>) -> Option<Encoding> {
    let mut gzip_q: Option<u16> = None;
    let mut zstd_q: Option<u16> = None;
    let mut star_q: Option<u16> = None;

    for header in values {
        for item in header.split(|&b| b == b',') {
            let item = item.trim_ascii();
            if item.is_empty() {
                continue;
            }
            let mut parts = item.split(|&b| b == b';');
            let coding = parts.next().unwrap_or_default().trim_ascii();
            if coding.is_empty() {
                continue;
            }
            let mut q: u16 = 1000;
            let mut valid = true;
            for param in parts {
                let param = param.trim_ascii();
                if let Some((key, value)) = param.split_once(|&b| b == b'=')
                    && key.trim_ascii().eq_ignore_ascii_case(b"q")
                {
                    match parse_qvalue(value.trim_ascii()) {
                        Some(parsed) => q = parsed,
                        None => valid = false,
                    }
                }
            }
            if !valid {
                continue;
            }
            match coding {
                b"*" => star_q = Some(q),
                c if c.eq_ignore_ascii_case(b"zstd") => zstd_q = Some(q),
                c if c.eq_ignore_ascii_case(b"gzip") || c.eq_ignore_ascii_case(b"x-gzip") => {
                    gzip_q = Some(q);
                }
                _ => {}
            }
        }
    }

    let zstd = zstd_q.or(star_q).unwrap_or(0);
    let gzip = gzip_q.or(star_q).unwrap_or(0);

    if zstd == 0 && gzip == 0 {
        None
    } else if zstd >= gzip {
        Some(Encoding::Zstd)
    } else {
        Some(Encoding::Gzip)
    }
}

/// Parses RFC 9110 §12.4.2 `qvalue` (`0`..`1` with up to 3 decimal digits) as `0..=1000`.
/// https://www.rfc-editor.org/rfc/rfc9110#section-12.4.2
fn parse_qvalue(raw: &[u8]) -> Option<u16> {
    match raw {
        b"1" | b"1." | b"1.0" | b"1.00" | b"1.000" => Some(1000),
        b"0" | b"0." => Some(0),
        _ if raw.starts_with(b"0.") && raw.len() <= 5 => {
            let frac = &raw[2..];
            if !frac.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let mut val: u16 = 0;
            let mut scale: u16 = 100;
            for &b in frac {
                val += u16::from(b - b'0') * scale;
                scale /= 10;
            }
            Some(val)
        }
        _ => None,
    }
}

struct ZstdEncoder {
    ctx: Option<zstd_safe::CCtx<'static>>,
    pool: Arc<ZstdPool>,
}

impl ZstdEncoder {
    fn encode_into(&mut self, chunk: &[u8], mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()> {
        let Some(ctx) = self.ctx.as_mut() else {
            return Ok(());
        };
        if !chunk.is_empty() {
            let mut input = InBuffer::around(chunk);
            while input.pos() < chunk.len() {
                let remaining_in = chunk.len() - input.pos();
                if out.capacity() - out.len() < ZSTD_OUT_STEP {
                    out.reserve(remaining_in.clamp(ZSTD_OUT_STEP, 64 << 10));
                }
                let before_in = input.pos();
                let before_out = out.len();
                let mut output = OutBuffer::around_pos(out, before_out);
                ctx.compress_stream(&mut output, &mut input)
                    .map_err(zstd_err)?;
                if input.pos() == before_in && out.len() == before_out {
                    out.reserve(out.capacity().max(ZSTD_OUT_STEP));
                }
            }
        }
        if mode == FlushMode::None {
            return Ok(());
        }
        let mut need = ZSTD_OUT_STEP;
        loop {
            if out.capacity() - out.len() < need {
                out.reserve(need);
            }
            let pos = out.len();
            let mut output = OutBuffer::around_pos(out, pos);
            let remaining = match mode {
                FlushMode::Sync => ctx.flush_stream(&mut output),
                FlushMode::Finish => ctx.end_stream(&mut output),
                FlushMode::None => unreachable!(),
            }
            .map_err(zstd_err)?;
            if remaining == 0 {
                return Ok(());
            }
            need = remaining.max(ZSTD_OUT_STEP);
        }
    }
}

impl Drop for ZstdEncoder {
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            self.pool.put(ctx);
        }
    }
}

enum CompressEncoder {
    Gzip(GzEncoder<Vec<u8>>),
    Zstd(ZstdEncoder),
    Finished,
}

impl CompressEncoder {
    fn gzip(level: u32) -> Self {
        Self::Gzip(GzEncoder::new(
            Vec::with_capacity(4096),
            Compression::new(level),
        ))
    }

    fn zstd(pool: &Arc<ZstdPool>) -> io::Result<Self> {
        Ok(Self::Zstd(ZstdEncoder {
            ctx: Some(pool.take()?),
            pool: Arc::clone(pool),
        }))
    }
}

impl BodyEncoder for CompressEncoder {
    fn encode(&mut self, chunk: &[u8], mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()> {
        match self {
            Self::Gzip(_) if mode == FlushMode::Finish => {
                let Self::Gzip(mut enc) = std::mem::replace(self, Self::Finished) else {
                    unreachable!();
                };
                if !chunk.is_empty() {
                    enc.write_all(chunk)?;
                }
                let tail = enc.finish()?;
                if !tail.is_empty() {
                    if out.is_empty() {
                        *out = tail;
                    } else {
                        out.extend_from_slice(&tail);
                    }
                }
                Ok(())
            }
            Self::Gzip(enc) => {
                if !chunk.is_empty() {
                    enc.write_all(chunk)?;
                }
                if mode == FlushMode::Sync {
                    enc.flush()?;
                }
                let buf = enc.get_mut();
                if !buf.is_empty() {
                    out.extend_from_slice(buf);
                    buf.clear();
                }
                Ok(())
            }
            Self::Zstd(zstd) => {
                let res = zstd.encode_into(chunk, mode, out);
                if mode == FlushMode::Finish {
                    *self = Self::Finished;
                }
                res
            }
            Self::Finished => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiate_encoding_follows_rfc9110_quality_weights() {
        struct Case {
            name: &'static str,
            headers: &'static [&'static [u8]],
            want: Option<Encoding>,
        }
        let cases = [
            Case {
                name: "empty accept-encoding selects none",
                headers: &[],
                want: None,
            },
            Case {
                name: "gzip only",
                headers: &[b"gzip"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "x-gzip alias",
                headers: &[b"x-gzip"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "zstd preferred over gzip on equal quality",
                headers: &[b"gzip, deflate, zstd"],
                want: Some(Encoding::Zstd),
            },
            Case {
                name: "higher quality gzip wins over zstd",
                headers: &[b"zstd;q=0.5, gzip;q=0.9"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "q=0 disables explicit coding",
                headers: &[b"zstd;q=0, gzip;q=1.0"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "wildcard enables zstd",
                headers: &[b"*"],
                want: Some(Encoding::Zstd),
            },
            Case {
                name: "explicit zstd;q=0 overrides wildcard",
                headers: &[b"zstd;q=0, *;q=0.5"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "all codings rejected by q=0",
                headers: &[b"gzip;q=0, zstd;q=0, *;q=0"],
                want: None,
            },
            Case {
                name: "uppercase Q parameter is case-insensitive",
                headers: &[b"zstd;Q=0.4, gzip;Q=0.8"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "spaces around equals sign in q parameter",
                headers: &[b"zstd; q = 0.2 , gzip; q = 0.9"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "invalid q value drops item",
                headers: &[b"zstd;q=abc, gzip;q=0.5"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "invalid q value does not override wildcard weight",
                headers: &[b"*;q=0.8, zstd;q=abc, gzip;q=0.5"],
                want: Some(Encoding::Zstd),
            },
            Case {
                name: "ignore non-q parameter",
                headers: &[b"gzip;foo=bar;q=0.7, zstd;level=3;q=0.3"],
                want: Some(Encoding::Gzip),
            },
            Case {
                name: "multiple accept-encoding headers combine",
                headers: &[b"gzip;q=0.5, zstd;q=0.5", b"zstd;q=0"],
                want: Some(Encoding::Gzip),
            },
        ];
        for case in cases {
            let got = negotiate_encoding(case.headers.iter().copied());
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn compressible_mime_matches_text_and_structured_types() {
        struct Case {
            name: &'static str,
            mime: &'static [u8],
            want: bool,
        }
        let cases = [
            Case {
                name: "text plain with charset",
                mime: b"text/plain; charset=utf-8",
                want: true,
            },
            Case {
                name: "text html uppercase",
                mime: b"TEXT/HTML",
                want: true,
            },
            Case {
                name: "application json",
                mime: b"application/json",
                want: true,
            },
            Case {
                name: "structured +json suffix",
                mime: b"application/problem+json; charset=utf-8",
                want: true,
            },
            Case {
                name: "svg xml",
                mime: b"image/svg+xml",
                want: true,
            },
            Case {
                name: "png binary",
                mime: b"image/png",
                want: false,
            },
            Case {
                name: "octet stream",
                mime: b"application/octet-stream",
                want: false,
            },
        ];
        for case in cases {
            assert_eq!(compressible(case.mime, None, 0), case.want, "{}", case.name);
        }
    }

    #[test]
    fn config_rejects_out_of_range_levels() {
        struct Case {
            name: &'static str,
            section: Section,
            want_err: bool,
        }
        let cases = [
            Case {
                name: "defaults resolve",
                section: Section::default(),
                want_err: false,
            },
            Case {
                name: "gzip level 0 rejected",
                section: Section {
                    gzip_level: Some(0),
                    ..Default::default()
                },
                want_err: true,
            },
            Case {
                name: "gzip level 10 rejected",
                section: Section {
                    gzip_level: Some(10),
                    ..Default::default()
                },
                want_err: true,
            },
            Case {
                name: "zstd level 0 rejected",
                section: Section {
                    zstd_level: Some(0),
                    ..Default::default()
                },
                want_err: true,
            },
            Case {
                name: "zstd level 20 rejected",
                section: Section {
                    zstd_level: Some(20),
                    ..Default::default()
                },
                want_err: true,
            },
        ];
        for case in cases {
            assert_eq!(
                resolve(case.section).is_err(),
                case.want_err,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn on_response_head_status_and_conditional_rules() {
        struct Case {
            name: &'static str,
            is_head: bool,
            status: u16,
            min_size: u64,
            known_len: Option<u64>,
            omitted_len: Option<u64>,
            content_type: Option<&'static str>,
            etag: Option<&'static str>,
            accept: Option<Encoding>,
            want_encoder: bool,
            want_ce: Option<&'static str>,
            want_vary: bool,
            want_etag: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "205 with min_size 0 does not compress",
                is_head: false,
                status: 205,
                min_size: 0,
                known_len: Some(0),
                omitted_len: None,
                content_type: Some("text/plain"),
                etag: None,
                accept: Some(Encoding::Gzip),
                want_encoder: false,
                want_ce: None,
                want_vary: false,
                want_etag: None,
            },
            Case {
                name: "205 streamed without known_len does not compress",
                is_head: false,
                status: 205,
                min_size: 64,
                known_len: None,
                omitted_len: None,
                content_type: Some("text/plain"),
                etag: None,
                accept: Some(Encoding::Gzip),
                want_encoder: false,
                want_ce: None,
                want_vary: false,
                want_etag: None,
            },
            Case {
                name: "200 empty body with min_size 0 does not compress",
                is_head: false,
                status: 200,
                min_size: 0,
                known_len: Some(0),
                omitted_len: None,
                content_type: Some("text/plain"),
                etag: Some("\"empty\""),
                accept: Some(Encoding::Gzip),
                want_encoder: false,
                want_ce: None,
                want_vary: false,
                want_etag: Some("\"empty\""),
            },
            Case {
                name: "304 compressible with gzip adds vary and weakens etag",
                is_head: false,
                status: 304,
                min_size: 64,
                known_len: Some(2000),
                omitted_len: None,
                content_type: Some("text/plain"),
                etag: Some("\"v1\""),
                accept: Some(Encoding::Gzip),
                want_encoder: false,
                want_ce: None,
                want_vary: true,
                want_etag: Some("W/\"v1\""),
            },
            Case {
                name: "304 on HEAD ignores omitted zero write length",
                is_head: true,
                status: 304,
                min_size: 64,
                known_len: None,
                omitted_len: Some(0),
                content_type: Some("text/plain"),
                etag: Some("\"v1\""),
                accept: Some(Encoding::Gzip),
                want_encoder: false,
                want_ce: None,
                want_vary: true,
                want_etag: Some("W/\"v1\""),
            },
            Case {
                name: "304 compressible without accept-encoding adds vary and keeps strong etag",
                is_head: false,
                status: 304,
                min_size: 64,
                known_len: Some(2000),
                omitted_len: None,
                content_type: Some("text/plain"),
                etag: Some("\"v1\""),
                accept: None,
                want_encoder: false,
                want_ce: None,
                want_vary: true,
                want_etag: Some("\"v1\""),
            },
            Case {
                name: "304 incompressible keeps strong etag without vary",
                is_head: false,
                status: 304,
                min_size: 64,
                known_len: Some(2000),
                omitted_len: None,
                content_type: Some("image/png"),
                etag: Some("\"v1\""),
                accept: Some(Encoding::Gzip),
                want_encoder: false,
                want_ce: None,
                want_vary: false,
                want_etag: Some("\"v1\""),
            },
            Case {
                name: "304 below min_size keeps strong etag without vary",
                is_head: false,
                status: 304,
                min_size: 64,
                known_len: Some(16),
                omitted_len: None,
                content_type: Some("text/plain"),
                etag: Some("\"v1\""),
                accept: Some(Encoding::Gzip),
                want_encoder: false,
                want_ce: None,
                want_vary: false,
                want_etag: Some("\"v1\""),
            },
        ];

        for case in cases {
            let mw = Compress::new(
                resolve(Section {
                    min_size: Some(case.min_size),
                    ..Default::default()
                })
                .unwrap(),
            );
            let mut ext = Extensions::new();
            if let Some(encoding) = case.accept {
                ext.insert(NegotiatedEncoding {
                    encoding,
                    min_size: case.min_size,
                });
            }
            let mut head = ResponseHead::new(case.status);
            head.known_len = case.known_len;
            head.omitted_len = case.omitted_len;
            if let Some(ct) = case.content_type {
                head.headers
                    .insert(CONTENT_TYPE, HeaderValue::from_static(ct));
            }
            if let Some(etag) = case.etag {
                head.headers.insert(ETAG, HeaderValue::from_static(etag));
            }
            let enc = mw.on_response_head(case.is_head, &ext, &mut head);
            assert_eq!(enc.is_some(), case.want_encoder, "{}", case.name);
            assert_eq!(
                head.headers
                    .get(&CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok()),
                case.want_ce,
                "{}",
                case.name
            );
            let has_vary = head
                .headers
                .get_all(&VARY)
                .iter()
                .any(|v| v.as_bytes().eq_ignore_ascii_case(b"accept-encoding"));
            assert_eq!(has_vary, case.want_vary, "{}", case.name);
            assert_eq!(
                head.headers.get(&ETAG).and_then(|v| v.to_str().ok()),
                case.want_etag,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn on_response_head_206_sets_vary_from_representation_meta() {
        struct Case {
            name: &'static str,
            rep_meta: Option<(&'static str, u64)>,
            accept: Option<Encoding>,
            want_vary: bool,
        }
        let cases = [
            Case {
                name: "206 compressible with gzip adds Vary and keeps strong etag",
                rep_meta: Some(("text/plain", 2000)),
                accept: Some(Encoding::Gzip),
                want_vary: true,
            },
            Case {
                name: "206 compressible without Accept-Encoding adds Vary",
                rep_meta: Some(("text/plain", 2000)),
                accept: None,
                want_vary: true,
            },
            Case {
                name: "206 incompressible omits Vary",
                rep_meta: Some(("image/png", 2000)),
                accept: Some(Encoding::Gzip),
                want_vary: false,
            },
            Case {
                name: "206 below min_size omits Vary",
                rep_meta: Some(("text/plain", 16)),
                accept: Some(Encoding::Gzip),
                want_vary: false,
            },
            Case {
                name: "206 without RepresentationMeta omits Vary",
                rep_meta: None,
                accept: Some(Encoding::Gzip),
                want_vary: false,
            },
        ];

        let mw = Compress::new(
            resolve(Section {
                min_size: Some(64),
                ..Default::default()
            })
            .unwrap(),
        );
        for case in cases {
            let mut ext = Extensions::new();
            if let Some(encoding) = case.accept {
                ext.insert(NegotiatedEncoding {
                    encoding,
                    min_size: 64,
                });
            }
            if let Some((ct, len)) = case.rep_meta {
                ext.insert(RepresentationMeta {
                    content_type: HeaderValue::from_static(ct),
                    len,
                });
            }
            let mut head = ResponseHead::new(206);
            head.known_len = Some(4);
            head.headers
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
            head.headers
                .insert(ETAG, HeaderValue::from_static("\"v1\""));
            assert!(
                mw.on_response_head(false, &ext, &mut head).is_none(),
                "{}",
                case.name
            );
            assert!(
                !head.headers.contains_key(&CONTENT_ENCODING),
                "{}",
                case.name
            );
            assert_eq!(
                head.headers.get(&ETAG).and_then(|v| v.to_str().ok()),
                Some("\"v1\""),
                "{}",
                case.name
            );
            let has_vary = head
                .headers
                .get_all(&VARY)
                .iter()
                .any(|v| v.as_bytes().eq_ignore_ascii_case(b"accept-encoding"));
            assert_eq!(has_vary, case.want_vary, "{}", case.name);
        }
    }

    #[test]
    fn gzip_encoder_retains_buffer_capacity_and_round_trips_modes() {
        use std::io::Read as _;

        let mut enc = CompressEncoder::gzip(4);
        let mut wire = Vec::new();
        let part1 = b"alpha-gzip-chunk-".repeat(16);
        let part2 = b"beta-gzip-chunk-".repeat(16);
        let part3 = b"gamma-gzip-chunk-".repeat(16);

        // Drain the gzip header before FlushMode::Sync so the assertion checks compressed payload bytes.
        let mut out = Vec::new();
        enc.encode(&part1, FlushMode::None, &mut out).unwrap();
        wire.extend_from_slice(&out);

        out.clear();
        enc.encode(&part2, FlushMode::Sync, &mut out).unwrap();
        assert!(!out.is_empty(), "sync flush must emit bytes immediately");
        wire.extend_from_slice(&out);
        let cap_after_sync = match &enc {
            CompressEncoder::Gzip(gz) => gz.get_ref().capacity(),
            _ => unreachable!(),
        };
        assert!(
            cap_after_sync >= 4096,
            "encoder must keep internal buffer capacity, got {cap_after_sync}"
        );

        let mut synced = vec![0; part1.len() + part2.len()];
        flate2::read::GzDecoder::new(wire.as_slice())
            .read_exact(&mut synced)
            .unwrap();
        let mut expected = part1;
        expected.extend_from_slice(&part2);
        assert_eq!(synced, expected);

        out.clear();
        enc.encode(&part3, FlushMode::None, &mut out).unwrap();
        wire.extend_from_slice(&out);

        out.clear();
        enc.encode(&[], FlushMode::Finish, &mut out).unwrap();
        wire.extend_from_slice(&out);

        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(wire.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        expected.extend_from_slice(&part3);
        assert_eq!(decoded, expected);
    }

    #[cfg(not(miri))]
    #[test]
    fn zstd_encoder_reuses_pooled_contexts_and_round_trips() {
        let pool = Arc::new(ZstdPool::new(3));
        assert_eq!(pool.idle.lock().unwrap().entries.len(), 0);
        assert_eq!(pool.idle.lock().unwrap().bytes, 0);

        // One-shot finish returns the context to the pool.
        let payload = b"hello zstd pooled compression ".repeat(64);
        let mut enc = CompressEncoder::zstd(&pool).unwrap();
        let mut one_shot = Vec::new();
        enc.encode(&payload, FlushMode::Finish, &mut one_shot)
            .unwrap();
        assert_eq!(
            zstd::stream::decode_all(one_shot.as_slice()).unwrap(),
            payload
        );
        {
            let idle = pool.idle.lock().unwrap();
            assert_eq!(idle.entries.len(), 1);
            assert_eq!(idle.bytes, idle.entries[0].bytes);
            assert!(idle.bytes > 0);
        }

        // Multi-chunk streaming reuses the pooled context and supports FlushMode::None and Sync.
        let mut enc = CompressEncoder::zstd(&pool).unwrap();
        {
            let idle = pool.idle.lock().unwrap();
            assert_eq!(idle.entries.len(), 0);
            assert_eq!(idle.bytes, 0);
        }
        let mut streamed = Vec::new();
        let chunk_a = b"chunk-a-".repeat(64);
        let chunk_b = b"chunk-b-".repeat(64);
        let mut out = Vec::new();
        enc.encode(&chunk_a, FlushMode::Sync, &mut out).unwrap();
        assert!(!out.is_empty(), "sync flush must emit bytes immediately");
        streamed.extend_from_slice(&out);
        out.clear();
        enc.encode(&chunk_b, FlushMode::None, &mut out).unwrap();
        streamed.extend_from_slice(&out);
        out.clear();
        enc.encode(&[], FlushMode::Finish, &mut out).unwrap();
        streamed.extend_from_slice(&out);
        assert_eq!(pool.idle.lock().unwrap().entries.len(), 1);
        let mut expected = chunk_a;
        expected.extend_from_slice(&chunk_b);
        assert_eq!(
            zstd::stream::decode_all(streamed.as_slice()).unwrap(),
            expected
        );

        // Dropping an unfinished encoder returns the context and reset clears session state.
        {
            let mut aborted = CompressEncoder::zstd(&pool).unwrap();
            let mut scratch = Vec::new();
            aborted
                .encode(b"aborted prefix", FlushMode::None, &mut scratch)
                .unwrap();
        }
        assert_eq!(pool.idle.lock().unwrap().entries.len(), 1);

        let mut reused = CompressEncoder::zstd(&pool).unwrap();
        let mut clean = Vec::new();
        reused
            .encode(b"fresh frame after abort", FlushMode::Finish, &mut clean)
            .unwrap();
        assert_eq!(
            zstd::stream::decode_all(clean.as_slice()).unwrap(),
            b"fresh frame after abort"
        );
        assert_eq!(pool.idle.lock().unwrap().entries.len(), 1);
    }

    #[cfg(not(miri))]
    #[test]
    fn zstd_pool_caps_high_level_contexts_by_memory_budget() {
        let high = Arc::new(ZstdPool {
            level: 19,
            max_idle: 4,
            idle: Mutex::default(),
        });
        let mut encoders = Vec::new();
        for _ in 0..3 {
            let mut enc = CompressEncoder::zstd(&high).unwrap();
            let mut out = Vec::new();
            enc.encode(b"high-level zstd payload", FlushMode::None, &mut out)
                .unwrap();
            encoders.push(enc);
        }
        drop(encoders);
        {
            let idle = high.idle.lock().unwrap();
            assert_eq!(
                idle.entries.len(),
                1,
                "high zstd_level must keep at most one idle context"
            );
            assert!(
                idle.bytes > ZSTD_POOL_MAX_BYTES,
                "level 19 context must cross the memory budget, got {} bytes",
                idle.bytes
            );
        }

        let default_pool = Arc::new(ZstdPool {
            level: 3,
            max_idle: 4,
            idle: Mutex::default(),
        });
        let mut default_encoders = Vec::new();
        for _ in 0..2 {
            let mut enc = CompressEncoder::zstd(&default_pool).unwrap();
            let mut out = Vec::new();
            enc.encode(b"default-level zstd payload", FlushMode::None, &mut out)
                .unwrap();
            default_encoders.push(enc);
        }
        drop(default_encoders);
        let idle = default_pool.idle.lock().unwrap();
        assert_eq!(idle.entries.len(), 2);
        assert!(idle.bytes <= ZSTD_POOL_MAX_BYTES);
    }
}
