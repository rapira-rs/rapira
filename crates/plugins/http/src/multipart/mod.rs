//! The multipart/form-data parser for dispatcher mode and the process spool directory. https://www.rfc-editor.org/rfc/rfc2046#section-5.1.1

mod params;
mod spool;
#[cfg(test)]
mod tests;

use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use http::StatusCode;
use memchr::{memchr3, memmem};

use params::{Parameters, parameters, without_comments};
use spool::OpenSpool;

pub use params::{boundary, is_multipart};
pub use spool::{Limits, SpooledFile, Uploads};

/// One grouped header entry inside `MultipartBody`.
struct HeaderGroup {
    name: Range<usize>,
    values: Range<usize>,
}

/// Flat contiguous storage for all field names, field values, header names, header values and upload metadata in one multipart body.
struct Arena {
    bytes: Vec<u8>,
    header_values: Vec<Range<usize>>,
    headers: Vec<HeaderGroup>,
}

impl Arena {
    fn push_bytes(&mut self, data: &[u8]) -> Range<usize> {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(data);
        start..self.bytes.len()
    }

    fn slice(&self, range: &Range<usize>) -> &[u8] {
        &self.bytes[range.clone()]
    }
}

/// Borrowed view of one grouped part header in `MultipartBody`.
#[derive(Clone, Copy)]
pub struct HeaderRef<'a> {
    body: &'a MultipartBody,
    group: &'a HeaderGroup,
}

impl<'a> HeaderRef<'a> {
    pub fn name(&self) -> &'a str {
        // SAFETY: httparse validates field names as RFC 9110 ASCII tokens before open_part copies them into the arena.
        unsafe { std::str::from_utf8_unchecked(self.body.arena.slice(&self.group.name)) }
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + 'a {
        let body = self.body;
        body.arena.header_values[self.group.values.clone()]
            .iter()
            .map(move |range| body.arena.slice(range))
    }
}

pub struct FormField {
    name: Range<usize>,
    value: Range<usize>,
    /// One entry per name in first-seen order.
    headers: Range<usize>,
}

pub struct UploadedFile {
    name: Range<usize>,
    client_filename: Range<usize>,
    /// The content-type value, verbatim. The parser maps an empty or OWS-only value to None.
    client_media_type: Option<Range<usize>>,
    /// One entry per name in first-seen order.
    headers: Range<usize>,
    pub file: SpooledFile,
    /// The number of bytes written to disk. The FFI edge assumes a 64-bit zend_long.
    pub size: u64,
}

pub struct MultipartBody {
    arena: Arena,
    pub fields: Vec<FormField>,
    pub files: Vec<UploadedFile>,
}

impl MultipartBody {
    pub fn field_name<'a>(&'a self, field: &FormField) -> &'a [u8] {
        self.arena.slice(&field.name)
    }

    pub fn field_value<'a>(&'a self, field: &FormField) -> &'a [u8] {
        self.arena.slice(&field.value)
    }

    pub fn field_headers<'a>(
        &'a self,
        field: &FormField,
    ) -> impl ExactSizeIterator<Item = HeaderRef<'a>> + 'a {
        self.headers(field.headers.clone())
    }

    pub fn file_name<'a>(&'a self, file: &UploadedFile) -> &'a [u8] {
        self.arena.slice(&file.name)
    }

    pub fn file_client_filename<'a>(&'a self, file: &UploadedFile) -> &'a [u8] {
        self.arena.slice(&file.client_filename)
    }

    pub fn file_client_media_type<'a>(&'a self, file: &UploadedFile) -> Option<&'a [u8]> {
        file.client_media_type.as_ref().map(|r| self.arena.slice(r))
    }

    pub fn file_headers<'a>(
        &'a self,
        file: &UploadedFile,
    ) -> impl ExactSizeIterator<Item = HeaderRef<'a>> + 'a {
        self.headers(file.headers.clone())
    }

    fn headers(&self, range: Range<usize>) -> impl ExactSizeIterator<Item = HeaderRef<'_>> {
        self.arena.headers[range]
            .iter()
            .map(move |group| HeaderRef { body: self, group })
    }

    /// Returns total uploaded bytes written to disk spool files so far.
    pub(crate) fn spooled_bytes(&self) -> usize {
        self.files
            .iter()
            .map(|f| usize::try_from(f.size).unwrap_or(usize::MAX))
            .fold(0usize, usize::saturating_add)
    }

    /// Drops parsed field bytes and metadata, returning only the spooled upload files to keep alive until finalize or drop.
    pub(crate) fn into_spools(self) -> Vec<SpooledFile> {
        self.files.into_iter().map(|f| f.file).collect()
    }
}

/// Maximum transport padding bytes (spaces or tabs) accepted on one delimiter line.
/// Excess padding releases the held bytes as content so a delimiter look-alike cannot buffer megabytes in memory.
const MAX_TAIL_PADDING: u16 = 256;

/// Maximum byte size of one multipart part's header section (including the terminating blank line).
const MAX_PART_HEADER_BYTES: usize = 64 << 10;

/// Buffer capacity for spooled file writes so small frames do not trigger per-slice write syscalls.
const SPOOL_BUF_BYTES: usize = 64 << 10;

/// The tail of a delimiter line after the delimiter bytes: the two dashes of a close-delimiter, transport padding and the line ending (RFC 2046 §5.1.1).
#[derive(Clone, Copy, Default)]
struct Tail {
    dashes: u8,
    padding: u16,
    cr: bool,
}

/// The result of one tail byte.
enum Step {
    More,
    /// The byte ends a delimiter line.
    Delimiter,
    /// The line is content.
    Content,
}

impl Tail {
    fn step(&mut self, byte: u8) -> Step {
        if self.cr {
            return if byte == b'\n' {
                Step::Delimiter
            } else {
                Step::Content
            };
        }
        match byte {
            b'-' if self.padding == 0 && self.dashes < 2 => self.dashes += 1,
            // One dash is not a close-delimiter.
            _ if self.dashes == 1 => return Step::Content,
            b' ' | b'\t' => {
                if self.padding == MAX_TAIL_PADDING {
                    return Step::Content;
                }
                self.padding += 1;
            }
            b'\r' => self.cr = true,
            b'\n' => return Step::Delimiter,
            _ => return Step::Content,
        }
        Step::More
    }

    fn is_close(self) -> bool {
        self.dashes == 2
    }
}

struct DelimiterTail {
    close: bool,
    consumed: usize,
}

fn match_delimiter_tail(after: &[u8]) -> Option<DelimiterTail> {
    match after {
        [b'\r', b'\n', ..] => Some(DelimiterTail {
            close: false,
            consumed: 2,
        }),
        [b'\n', ..] => Some(DelimiterTail {
            close: false,
            consumed: 1,
        }),
        [b'-', b'-', b'\r', b'\n', ..] => Some(DelimiterTail {
            close: true,
            consumed: 4,
        }),
        [b'-', b'-', b'\n', ..] => Some(DelimiterTail {
            close: true,
            consumed: 3,
        }),
        _ => None,
    }
}

struct PendingKeep {
    start: usize,
    state: State,
}

#[derive(Clone, Copy)]
enum State {
    /// In the header section of a part.
    Headers,
    /// Inside a line of the preamble or of a part content.
    Content,
    /// After a CR that can start the line ending before a delimiter line.
    Cr,
    /// At a line start, after this number of delimiter bytes.
    LineStart(usize),
    /// After the delimiter bytes of a line.
    Tail(Tail),
    /// After the close-delimiter. The parser ignores the epilogue.
    Done,
}

/// Buffered spool writer that discards unwritten bytes on drop unless flushed explicitly.
struct SpoolWriter(Option<io::BufWriter<File>>);

impl SpoolWriter {
    fn new(file: File) -> Self {
        Self(Some(io::BufWriter::with_capacity(SPOOL_BUF_BYTES, file)))
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.as_mut().expect("open spool writer").write_all(bytes)
    }

    fn flush(mut self) -> io::Result<()> {
        let mut out = self.0.take().expect("open spool writer");
        let res = out.flush();
        let _ = out.into_parts();
        res
    }
}

impl Drop for SpoolWriter {
    fn drop(&mut self) {
        if let Some(out) = self.0.take() {
            let _ = out.into_parts();
        }
    }
}

/// The target of the content bytes.
enum Sink {
    /// The preamble, or no open part.
    None,
    /// Append to the last field in the body.
    Field,
    /// Buffered writer for the last upload in the body.
    File(SpoolWriter),
}

/// Parses a body while the transport delivers it. `feed` takes the body bytes in order, in pieces of any size, and `finish` ends the body. A file part goes to its spool file piece by piece, so the parser never holds the body.
/// https://www.rfc-editor.org/rfc/rfc7578
pub struct Parser {
    uploads: Arc<Uploads>,
    /// Finds `--boundary`.
    finder: memmem::Finder<'static>,
    state: State,
    sink: Sink,
    /// The bytes of a possible delimiter line so far: the line ending before it, the delimiter bytes and the tail. They are content when the line is not a delimiter line.
    held: Vec<u8>,
    /// The header section of the current part so far when a header section spans chunks.
    head: Vec<u8>,
    /// The start of the current line in `head`.
    line: usize,
    body: MultipartBody,
}

impl Parser {
    pub fn new(boundary: &[u8], uploads: Arc<Uploads>, size_hint: Option<usize>) -> Self {
        let delimiter = [b"--".as_slice(), boundary].concat();
        // Pre-reserve only for medium form bodies (<= 64 KiB); larger bodies are often spooled files where arena.bytes stays tiny.
        let (bytes_cap, part_cap) = match size_hint {
            Some(n) if n <= (64 << 10) => (n, (n / 64).min(uploads.limits.max_parts).min(256)),
            _ => (0, 0),
        };
        Self {
            uploads,
            finder: memmem::FinderBuilder::new().build_forward_owned(delimiter),
            // The body starts at a line start.
            state: State::LineStart(0),
            sink: Sink::None,
            held: Vec::new(),
            head: Vec::new(),
            line: 0,
            body: MultipartBody {
                arena: Arena {
                    bytes: Vec::with_capacity(bytes_cap),
                    headers: Vec::with_capacity(part_cap),
                    header_values: Vec::with_capacity(part_cap),
                },
                fields: Vec::with_capacity(part_cap),
                files: Vec::new(),
            },
        }
    }

    /// Keep a transport error after all preceding data. The parser can reject that data first.
    pub fn feed_batch(
        &mut self,
        first: &[u8],
        frames: Vec<Result<Bytes, StatusCode>>,
    ) -> Result<(), StatusCode> {
        self.feed(first)?;
        for frame in frames {
            self.feed(&frame?)?;
        }
        Ok(())
    }

    /// Takes the next bytes of the body. After an error the parser takes no more bytes.
    pub fn feed(&mut self, mut bytes: &[u8]) -> Result<(), StatusCode> {
        while !bytes.is_empty() {
            bytes = match self.state {
                State::Headers => self.headers(bytes)?,
                State::Content => self.content(bytes)?,
                State::Cr => self.after_cr(bytes)?,
                State::LineStart(matched) => self.line_start(bytes, matched)?,
                State::Tail(tail) => self.tail(bytes, tail)?,
                State::Done => return Ok(()),
            };
        }
        Ok(())
    }

    /// Ends the body. A close-delimiter can end the body without a line ending.
    pub fn finish(mut self) -> Result<MultipartBody, StatusCode> {
        match self.state {
            State::Done => {}
            State::Tail(tail) if tail.is_close() && !tail.cr => {
                let bare = self.held.first() == Some(&b'-');
                self.end_part(true, bare)?;
            }
            _ => return Err(StatusCode::BAD_REQUEST),
        }
        Ok(self.body)
    }

    /// Returns total uploaded bytes written to disk spool files so far.
    pub(crate) fn spooled_bytes(&self) -> usize {
        self.body.spooled_bytes()
    }

    /// Takes header lines up to the empty line, CRLF or bare LF. A line starts at the part start or after a LF, as in httparse. A delimiter line before the empty line ends a part that has no header/body separator.
    fn headers<'b>(&mut self, bytes: &'b [u8]) -> Result<&'b [u8], StatusCode> {
        let remaining = MAX_PART_HEADER_BYTES - self.head.len();
        let mut copied = 0;
        for lf in memchr::memchr_iter(b'\n', bytes) {
            let end = lf + 1;
            if end > remaining {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            // Borrow a complete header section. Copy only if it spans frames.
            let head = if self.head.is_empty() {
                &bytes[..end]
            } else {
                self.head.extend_from_slice(&bytes[copied..end]);
                copied = end;
                &self.head[..]
            };
            let line = &head[self.line..];
            if matches!(line, b"\n" | b"\r\n") {
                self.sink = open_part(&mut self.body, &self.uploads, head)?;
                self.state = State::LineStart(0);
                return Ok(&bytes[end..]);
            }
            if self.is_delimiter_line(line) {
                return Err(StatusCode::BAD_REQUEST);
            }
            self.line = head.len();
        }
        if bytes.len() > remaining {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        self.head.extend_from_slice(&bytes[copied..]);
        Ok(&[])
    }

    fn is_delimiter_line(&self, line: &[u8]) -> bool {
        let Some(rest) = line.strip_prefix(self.finder.needle()) else {
            return false;
        };
        let mut tail = Tail::default();
        for &byte in rest {
            match tail.step(byte) {
                Step::More => {}
                Step::Delimiter => return true,
                Step::Content => return false,
            }
        }
        false
    }

    /// Scans bytes that start inside a line. A delimiter must start a line. A line that only begins with the delimiter bytes is content, so the scan continues at the next line. The scan is linear in the body, because it skips a run of delimiter bytes inside a line in one step.
    fn content<'b>(&mut self, bytes: &'b [u8]) -> Result<&'b [u8], StatusCode> {
        let delimiter = self.finder.needle().len();
        let mut from = 0;
        while let Some(found) = self.finder.find(&bytes[from..]) {
            let at = from + found;
            if at > 0 && bytes[at - 1] == b'\n' {
                // The line terminator before a delimiter line belongs to the delimiter, not to the part (RFC 2046 §5.1.1).
                let mut end = at - 1;
                if end > 0 && bytes[end - 1] == b'\r' {
                    end -= 1;
                }
                let after = &bytes[at + delimiter..];
                if let Some(m) = match_delimiter_tail(after) {
                    self.emit(&bytes[..end])?;
                    self.end_part(m.close, false)?;
                    return Ok(&after[m.consumed..]);
                }
                self.emit(&bytes[..end])?;
                self.held.extend_from_slice(&bytes[end..at + delimiter]);
                self.state = State::Tail(Tail::default());
                return Ok(after);
            }
            match memchr::memchr(b'\n', &bytes[at..]) {
                Some(lf) => from = at + lf,
                None => break,
            }
        }
        // The last bytes can start a delimiter line: a line ending with delimiter bytes after it, or a CR.
        let window = bytes.len().saturating_sub(delimiter);
        let keep = match memchr::memrchr(b'\n', &bytes[window..]) {
            Some(lf) if self.finder.needle().starts_with(&bytes[window + lf + 1..]) => {
                let lf = window + lf;
                let start = if lf > 0 && bytes[lf - 1] == b'\r' {
                    lf - 1
                } else {
                    lf
                };
                Some(PendingKeep {
                    start,
                    state: State::LineStart(bytes.len() - lf - 1),
                })
            }
            _ if bytes.last() == Some(&b'\r') => Some(PendingKeep {
                start: bytes.len() - 1,
                state: State::Cr,
            }),
            _ => None,
        };
        match keep {
            Some(PendingKeep { start, state }) => {
                self.emit(&bytes[..start])?;
                self.held.extend_from_slice(&bytes[start..]);
                self.state = state;
            }
            None => self.emit(bytes)?,
        }
        Ok(&[])
    }

    fn after_cr<'b>(&mut self, bytes: &'b [u8]) -> Result<&'b [u8], StatusCode> {
        if bytes[0] != b'\n' {
            self.release()?;
            return Ok(bytes);
        }
        self.held.push(b'\n');
        self.state = State::LineStart(0);
        Ok(&bytes[1..])
    }

    fn line_start<'b>(&mut self, bytes: &'b [u8], matched: usize) -> Result<&'b [u8], StatusCode> {
        let want = &self.finder.needle()[matched..];
        if bytes[0] != want[0] {
            if self.held.is_empty() {
                self.state = State::Content;
            } else {
                self.release()?;
            }
            return Ok(bytes);
        }
        let len = want.len().min(bytes.len());
        if bytes[..len] != want[..len] {
            if self.held.is_empty() {
                self.state = State::Content;
            } else {
                self.release()?;
            }
            return Ok(bytes);
        }
        if len == want.len() {
            let after = &bytes[len..];
            let bare = self.held.is_empty() || self.held[0] == b'-';
            if let Some(m) = match_delimiter_tail(after) {
                self.end_part(m.close, bare)?;
                return Ok(&after[m.consumed..]);
            }
            self.state = State::Tail(Tail::default());
        } else {
            self.state = State::LineStart(matched + len);
        }
        self.held.extend_from_slice(&bytes[..len]);
        Ok(&bytes[len..])
    }

    fn tail<'b>(&mut self, bytes: &'b [u8], mut tail: Tail) -> Result<&'b [u8], StatusCode> {
        for (i, &byte) in bytes.iter().enumerate() {
            match tail.step(byte) {
                Step::More => {}
                Step::Delimiter => {
                    let bare = self.held.first() == Some(&b'-');
                    self.end_part(tail.is_close(), bare)?;
                    return Ok(&bytes[i + 1..]);
                }
                Step::Content => {
                    self.release()?;
                    self.emit(&bytes[..i])?;
                    return Ok(&bytes[i..]);
                }
            }
        }
        self.held.extend_from_slice(bytes);
        self.state = State::Tail(tail);
        Ok(&[])
    }

    /// The held bytes are content, and the next byte is inside a line.
    fn release(&mut self) -> Result<(), StatusCode> {
        let held = std::mem::take(&mut self.held);
        let res = self.emit(&held);
        self.held = held;
        self.held.clear();
        self.state = State::Content;
        res
    }

    /// Gives content bytes to the current part and fails immediately on limit or write errors.
    fn emit(&mut self, bytes: &[u8]) -> Result<(), StatusCode> {
        if bytes.is_empty() {
            return Ok(());
        }
        match &mut self.sink {
            Sink::None => Ok(()),
            Sink::Field => {
                let field = self.body.fields.last_mut().expect("open field");
                let data = &mut self.body.arena.bytes;
                if bytes.len() > self.uploads.limits.max_field_size - field.value.len() {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                data.extend_from_slice(bytes);
                field.value.end = data.len();
                Ok(())
            }
            Sink::File(out) => {
                let file = self.body.files.last_mut().expect("open file part");
                let err = if bytes.len() as u64 > self.uploads.limits.max_file_size - file.size {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else if out.write_all(bytes).is_err() {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    file.size += bytes.len() as u64;
                    return Ok(());
                };
                self.sink = Sink::None;
                self.body.files.pop();
                Err(err)
            }
        }
    }

    /// Ends the preamble or the current part at a delimiter line.
    /// `bare` is true when no line ending separated the header section from the delimiter line.
    fn end_part(&mut self, close: bool, bare: bool) -> Result<(), StatusCode> {
        self.held.clear();
        match std::mem::replace(&mut self.sink, Sink::None) {
            Sink::None => {}
            _ if bare => return Err(StatusCode::BAD_REQUEST),
            Sink::Field => {}
            Sink::File(out) => {
                if out.flush().is_err() {
                    self.body.files.pop();
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
        }
        if close {
            self.state = State::Done;
            return Ok(());
        }
        if self.body.fields.len() + self.body.files.len() >= self.uploads.limits.max_parts {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        self.head.clear();
        self.line = 0;
        self.state = State::Headers;
        Ok(())
    }
}

/// Add a part to the body and select the target for its content.
/// A filename parameter, even an empty one, makes the part a file part.
fn open_part(
    body: &mut MultipartBody,
    uploads: &Arc<Uploads>,
    head: &[u8],
) -> Result<Sink, StatusCode> {
    const STACK_HEADERS: usize = 8;
    let MultipartBody {
        arena,
        fields,
        files,
    } = body;
    let limits = &uploads.limits;
    let mut stack_buf = [httparse::EMPTY_HEADER; STACK_HEADERS];
    let mut heap_buf;
    let stack_cap = limits.max_part_headers.min(STACK_HEADERS);
    let parsed = match httparse::parse_headers(head, &mut stack_buf[..stack_cap]) {
        Ok(httparse::Status::Complete((_, headers))) => headers,
        Ok(httparse::Status::Partial) => {
            return Err(StatusCode::BAD_REQUEST);
        }
        Err(httparse::Error::TooManyHeaders) if limits.max_part_headers > STACK_HEADERS => {
            heap_buf = vec![httparse::EMPTY_HEADER; limits.max_part_headers];
            match httparse::parse_headers(head, &mut heap_buf) {
                Ok(httparse::Status::Complete((_, headers))) => headers,
                Ok(httparse::Status::Partial) => {
                    return Err(StatusCode::BAD_REQUEST);
                }
                Err(httparse::Error::TooManyHeaders) => {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                Err(_) => return Err(StatusCode::BAD_REQUEST),
            }
        }
        Err(httparse::Error::TooManyHeaders) => {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        // httparse accepts only RFC 9110 token field names. This is stricter than rfc1867.c.
        Err(_) => return Err(StatusCode::BAD_REQUEST),
    };

    let mut disposition: Option<&[u8]> = None;
    let mut media_type: Option<&[u8]> = None;
    for h in parsed.iter() {
        match h.name {
            name if name.eq_ignore_ascii_case("content-disposition") => {
                if disposition.replace(h.value).is_some() {
                    return Err(StatusCode::BAD_REQUEST);
                }
            }
            name if name.eq_ignore_ascii_case("content-type") => {
                // Validate each line, but keep the original bytes for PHP.
                if memchr3(b';', b'(', b')', h.value).is_some() {
                    parameters(&without_comments(h.value)?)?;
                }
                media_type.get_or_insert(h.value);
            }
            _ => {}
        }
    }
    let Some(disposition) = disposition else {
        return Err(StatusCode::BAD_REQUEST);
    };

    let disposition = without_comments(disposition)?;
    let Parameters { name, filename, .. } = parameters(&disposition)?;
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Err(StatusCode::BAD_REQUEST);
    };

    let headers_start = arena.headers.len();
    for i in 0..parsed.len() {
        let hname = parsed[i].name;
        if parsed[..i].iter().any(|prev| prev.name == hname) {
            continue;
        }
        let name_span = arena.push_bytes(hname.as_bytes());
        let values_start = arena.header_values.len();
        for h in &parsed[i..] {
            if h.name == hname {
                let vspan = arena.push_bytes(h.value);
                arena.header_values.push(vspan);
            }
        }
        arena.headers.push(HeaderGroup {
            name: name_span,
            values: values_start..arena.header_values.len(),
        });
    }
    let headers = headers_start..arena.headers.len();

    let name_span = arena.push_bytes(&name);
    let Some(client_filename) = filename else {
        let value_start = arena.bytes.len();
        fields.push(FormField {
            name: name_span,
            value: value_start..value_start,
            headers,
        });
        return Ok(Sink::Field);
    };
    if files.len() >= limits.max_files {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let filename_span = arena.push_bytes(&client_filename);
    // httparse trims the value already.
    let media_span = media_type
        .filter(|v| !v.is_empty())
        .map(|v| arena.push_bytes(v));
    let OpenSpool { file, out } = uploads.open_spool().map_err(|e| {
        tracing::error!(target: "rapira", "creating spool file in {}: {e}", limits.dir.display());
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    files.push(UploadedFile {
        name: name_span,
        client_filename: filename_span,
        client_media_type: media_span,
        headers,
        file,
        size: 0,
    });
    Ok(Sink::File(SpoolWriter::new(out)))
}
