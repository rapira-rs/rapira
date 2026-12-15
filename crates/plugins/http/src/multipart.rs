//! The multipart/form-data parser for dispatcher mode and the process spool directory. https://www.rfc-editor.org/rfc/rfc2046#section-5.1.1

use anyhow::Context as _;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use bytes::Bytes;
use http::StatusCode;
use memchr::{memchr, memchr2, memchr3, memmem};

/// The exchange removes the upload at finalization. Drop also covers a PHP bailout.
pub struct SpooledFile {
    path: CString,
    /// The upload can outlive the listener. Release the directory after unlink.
    uploads: Option<Arc<Uploads>>,
}

impl SpooledFile {
    pub fn path(&self) -> &Path {
        Path::new(OsStr::from_bytes(self.path.as_bytes()))
    }

    /// Removes the file once; a later call and the Drop do nothing.
    pub fn unlink(&mut self) {
        let Some(uploads) = self.uploads.take() else {
            return;
        };
        let Some(dir) = uploads.lock.upgrade() else {
            return;
        };
        let name = dir.relative_name(&self.path);
        // SAFETY: The locked directory and the generated relative name stay live for unlinkat.
        if unsafe { libc::unlinkat(dir.file.as_raw_fd(), name.as_ptr(), 0) } == -1 {
            let e = io::Error::last_os_error();
            if e.kind() != ErrorKind::NotFound {
                tracing::warn!(target: "rapira", "removing spool file {}: {e}", self.path().display());
            }
        }
    }
}

impl Drop for SpooledFile {
    fn drop(&mut self) {
        self.unlink();
    }
}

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

    /// Drops parsed field bytes and metadata, returning only the spooled upload files to keep alive until finalize or drop.
    pub(crate) fn into_spools(self) -> Vec<SpooledFile> {
        self.files.into_iter().map(|f| f.file).collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub dir: PathBuf,
    pub max_file_size: u64,
    pub max_field_size: usize,
    pub max_files: usize,
    pub max_parts: usize,
    pub max_part_headers: usize,
}

/// The parser and each upload keep the process directory until the last unlink.
pub struct Uploads {
    limits: Limits,
    lock: Weak<LockedDir>,
    _cleanup: rapira_sapi::exit::CleanupGuard,
}

impl Uploads {
    pub fn prepare(limits: Limits) -> anyhow::Result<Arc<Self>> {
        let base = &limits.dir;
        fs::create_dir_all(base)
            .with_context(|| format!("creating http.uploads.dir {}", base.display()))?;
        sweep_spool_dirs(base);
        // Containers can share this directory and have the same PID.
        let name = format!("rapira-spool-{}", std::process::id());
        for suffix in 0..=u32::MAX {
            let dir = if suffix == 0 {
                base.join(&name)
            } else {
                base.join(format!("{name}-{suffix}"))
            };
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("creating spool dir {}", dir.display()));
                }
            }
            // A peer can sweep this name between mkdir and open.
            let Some(lock) = lock_directory(&dir)
                .with_context(|| format!("locking spool dir {}", dir.display()))?
            else {
                continue;
            };
            let spool = Arc::new(lock);
            let lock = Arc::downgrade(&spool);
            // Both paths remove the directory under the exit lock. A forced
            // exit waits for removal if normal cleanup has started.
            return Ok(Arc::new(Self {
                limits,
                lock,
                _cleanup: rapira_sapi::exit::register(move || {
                    if let Err(e) = spool.remove() {
                        tracing::warn!(
                            target: "rapira",
                            "removing spool dir {}: {e}",
                            spool.path.display()
                        );
                    }
                }),
            }));
        }
        anyhow::bail!("no free spool directory under {}", base.display())
    }
}

/// Stop issuing names when cleanup starts.
const CLOSED: u64 = 1 << 63;

struct LockedDir {
    path: PathBuf,
    file: File,
    dev: u64,
    ino: u64,
    next: AtomicU64,
}

impl LockedDir {
    fn relative_name<'a>(&self, path: &'a CStr) -> &'a CStr {
        &path[self.path.as_os_str().len() + 1..]
    }

    fn reserve(&self) -> io::Result<u64> {
        // Publish the parser's directory reference before cleanup counts it.
        let n = self.next.fetch_add(1, Ordering::Release);
        if n >= CLOSED || !self.matches()? {
            return Err(io::Error::other("spool directory changed"));
        }
        Ok(n)
    }

    fn remove(self: &Arc<Self>) -> io::Result<()> {
        self.next.fetch_or(CLOSED, Ordering::Acquire);
        // Each parser with a reservation can still add one directory and one file.
        let retries = 2 * (Arc::strong_count(self) - 1);
        self.remove_with_retries(retries)
    }

    fn remove_with_retries(&self, mut retries: usize) -> io::Result<()> {
        loop {
            match clear_dir(&self.file) {
                Ok(()) => {}
                Err(e) if is_dir_not_empty(&e) && retries > 0 => {
                    retries -= 1;
                    continue;
                }
                Err(e) => return Err(e),
            }
            if !self.matches()? {
                return Ok(());
            }
            match fs::remove_dir(&self.path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => {
                    if matches!(self.matches(), Ok(false)) {
                        return Ok(());
                    }
                    if is_dir_not_empty(&e) && retries > 0 {
                        retries -= 1;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    fn matches(&self) -> io::Result<bool> {
        let entry = match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        Ok(entry.is_dir() && self.ino == entry.ino() && self.dev == entry.dev())
    }
}

struct DirStream {
    raw: NonNull<libc::DIR>,
    fd: RawFd,
}

impl DirStream {
    fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        let raw_fd = fd.as_raw_fd();
        // SAFETY: raw_fd is an open directory descriptor; fdopendir takes ownership on non-null return.
        let raw = unsafe { libc::fdopendir(raw_fd) };
        let Some(raw) = NonNull::new(raw) else {
            return Err(io::Error::last_os_error());
        };
        // Transfer descriptor ownership to libc::closedir.
        let _ = fd.into_raw_fd();
        Ok(Self { raw, fd: raw_fd })
    }

    fn open_dup(file: &File) -> io::Result<Self> {
        let dup: OwnedFd = file.try_clone()?.into();
        let stream = Self::from_fd(dup)?;
        // Reset the shared directory offset so retries read every entry.
        // SAFETY: stream.raw is an open DIR stream owned by stream.
        unsafe { libc::rewinddir(stream.raw.as_ptr()) };
        Ok(stream)
    }

    fn open_child(parent_fd: RawFd, name: &CStr) -> io::Result<Self> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        loop {
            // SAFETY: parent_fd is open and name is a NUL-terminated entry name.
            let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
            if fd != -1 {
                // SAFETY: A successful openat returns a new owned descriptor.
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                return Self::from_fd(owned);
            }
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: self.raw is a live DIR stream owned by this guard.
        unsafe {
            libc::closedir(self.raw.as_ptr());
        }
    }
}

fn is_dir_not_empty(err: &io::Error) -> bool {
    // POSIX allows either ENOTEMPTY or EEXIST when removing a non-empty directory.
    matches!(
        err.kind(),
        ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists
    )
}

fn clear_errno() {
    #[cfg(target_os = "linux")]
    // SAFETY: __errno_location returns the calling thread's errno pointer.
    unsafe {
        *libc::__errno_location() = 0;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: __error returns the calling thread's errno pointer.
    unsafe {
        *libc::__error() = 0;
    }
}

fn clear_dir(file: &File) -> io::Result<()> {
    let mut stream = DirStream::open_dup(file)?;
    clear_dir_stream(&mut stream)
}

fn clear_dir_stream(stream: &mut DirStream) -> io::Result<()> {
    loop {
        clear_errno();
        // SAFETY: stream.raw is a live DIR stream accessed exclusively through &mut self.
        let entry = unsafe { libc::readdir(stream.raw.as_ptr()) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(0) | None => Ok(()),
                Some(_) => Err(err),
            };
        }
        // SAFETY: readdir returned a valid dirent whose d_name is NUL-terminated.
        // Project through raw pointers because the kernel allocation can be shorter than size_of::<libc::dirent>().
        let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast()) };
        // SAFETY: entry is a valid dirent returned by readdir.
        let d_type = unsafe { (*entry).d_type };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        remove_child(stream.fd, name, d_type)?;
    }
}

fn remove_child(parent_fd: RawFd, name: &CStr, d_type: u8) -> io::Result<()> {
    if d_type == libc::DT_DIR || d_type == libc::DT_UNKNOWN {
        return remove_child_dir(parent_fd, name);
    }
    match unlinkat_entry(parent_fd, name, 0) {
        Ok(()) => Ok(()),
        // Linux returns EISDIR and macOS returns EPERM when unlinking a directory without AT_REMOVEDIR.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) => {
            remove_child_dir(parent_fd, name)
        }
        Err(e) => Err(e),
    }
}

fn remove_child_dir(parent_fd: RawFd, name: &CStr) -> io::Result<()> {
    let mut child = match DirStream::open_child(parent_fd, name) {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotADirectory || e.raw_os_error() == Some(libc::ELOOP) => {
            return unlinkat_entry(parent_fd, name, 0);
        }
        Err(e) => return Err(e),
    };
    clear_dir_stream(&mut child)?;
    drop(child);
    unlinkat_entry(parent_fd, name, libc::AT_REMOVEDIR)
}

fn unlinkat_entry(parent_fd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: parent_fd is open and name is a NUL-terminated entry name.
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), flags) } == -1 {
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::NotFound {
            return Err(err);
        }
    }
    Ok(())
}

fn lock_directory(path: &Path) -> io::Result<Option<LockedDir>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
    {
        Err(e)
            if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(None);
        }
        result => result?,
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    let metadata = file.metadata()?;
    let lock = LockedDir {
        path: path.to_owned(),
        file,
        dev: metadata.dev(),
        ino: metadata.ino(),
        next: AtomicU64::new(0),
    };
    Ok(lock.matches()?.then_some(lock))
}

fn spool_dir_reclaimable(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("rapira-spool-") else {
        return false;
    };
    let pid = match rest.split_once('-') {
        Some((pid, suffix)) if suffix.parse::<u32>().is_ok_and(|n| n > 0) => pid,
        Some(_) => return false,
        None => rest,
    };
    let Ok(pid) = pid.parse::<i32>() else {
        return false;
    };
    // A restart in a container can reuse the previous PID. The lock still protects a live owner.
    if pid as u32 == std::process::id() {
        return true;
    }
    // SAFETY: Signal zero only checks whether this PID exists.
    pid > 0
        && unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn sweep_spool_dirs(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        if !spool_dir_reclaimable(&entry.file_name().to_string_lossy())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = entry.path();
        let result = match lock_directory(&path) {
            Ok(Some(lock)) => lock.remove_with_retries(0),
            Ok(None) => continue,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(target: "rapira", "sweeping spool dir {}: {e}", path.display());
        }
    }
}

pub fn is_multipart(content_type: &[u8]) -> bool {
    let media = content_type.split(|&b| b == b';').next().unwrap_or(b"");
    media
        .trim_ascii()
        .eq_ignore_ascii_case(b"multipart/form-data")
}

/// Read all parameters before accepting a boundary. A second boundary is an error.
pub fn boundary(content_type: &[u8]) -> Result<Cow<'_, [u8]>, StatusCode> {
    parameters(content_type)?
        .boundary
        .filter(|value| !value.is_empty())
        .ok_or(StatusCode::BAD_REQUEST)
}

/// Maximum transport padding bytes (spaces or tabs) accepted on one delimiter line.
/// Excess padding releases the held bytes as content so a delimiter look-alike cannot buffer megabytes in memory.
const MAX_TAIL_PADDING: u16 = 256;

/// Maximum byte size of one multipart part's header section (including the terminating blank line).
const MAX_PART_HEADER_BYTES: usize = 64 << 10;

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

/// The target of the content bytes.
enum Sink {
    /// The preamble, or no open part.
    None,
    /// The part has this error. The parser reports it at the delimiter line that ends the part.
    Skip(StatusCode),
    /// Append to the last field in the body.
    Field,
    /// The last upload in the body owns the path.
    File(File),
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
                State::Cr => self.after_cr(bytes),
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
                self.sink =
                    open_part(&mut self.body, &self.uploads, head).unwrap_or_else(Sink::Skip);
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
                if after.starts_with(b"\r\n") {
                    self.emit(&bytes[..end]);
                    self.end_part(false, false)?;
                    return Ok(&after[2..]);
                }
                if after.starts_with(b"\n") {
                    self.emit(&bytes[..end]);
                    self.end_part(false, false)?;
                    return Ok(&after[1..]);
                }
                if after.starts_with(b"--\r\n") {
                    self.emit(&bytes[..end]);
                    self.end_part(true, false)?;
                    return Ok(&after[4..]);
                }
                if after.starts_with(b"--\n") {
                    self.emit(&bytes[..end]);
                    self.end_part(true, false)?;
                    return Ok(&after[3..]);
                }
                self.emit(&bytes[..end]);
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
                Some((start, State::LineStart(bytes.len() - lf - 1)))
            }
            _ if bytes.last() == Some(&b'\r') => Some((bytes.len() - 1, State::Cr)),
            _ => None,
        };
        match keep {
            Some((start, state)) => {
                self.emit(&bytes[..start]);
                self.held.extend_from_slice(&bytes[start..]);
                self.state = state;
            }
            None => self.emit(bytes),
        }
        Ok(&[])
    }

    fn after_cr<'b>(&mut self, bytes: &'b [u8]) -> &'b [u8] {
        if bytes[0] != b'\n' {
            self.release();
            return bytes;
        }
        self.held.push(b'\n');
        self.state = State::LineStart(0);
        &bytes[1..]
    }

    fn line_start<'b>(&mut self, bytes: &'b [u8], matched: usize) -> Result<&'b [u8], StatusCode> {
        let want = &self.finder.needle()[matched..];
        if bytes[0] != want[0] {
            if self.held.is_empty() {
                self.state = State::Content;
            } else {
                self.release();
            }
            return Ok(bytes);
        }
        let len = want.len().min(bytes.len());
        if bytes[..len] != want[..len] {
            if self.held.is_empty() {
                self.state = State::Content;
            } else {
                self.release();
            }
            return Ok(bytes);
        }
        if len == want.len() {
            let after = &bytes[len..];
            let bare = self.held.is_empty() || self.held[0] == b'-';
            if after.starts_with(b"\r\n") {
                self.end_part(false, bare)?;
                return Ok(&after[2..]);
            }
            if after.starts_with(b"\n") {
                self.end_part(false, bare)?;
                return Ok(&after[1..]);
            }
            if after.starts_with(b"--\r\n") {
                self.end_part(true, bare)?;
                return Ok(&after[4..]);
            }
            if after.starts_with(b"--\n") {
                self.end_part(true, bare)?;
                return Ok(&after[3..]);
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
                    self.release();
                    self.emit(&bytes[..i]);
                    return Ok(&bytes[i..]);
                }
            }
        }
        self.held.extend_from_slice(bytes);
        self.state = State::Tail(tail);
        Ok(&[])
    }

    /// The held bytes are content, and the next byte is inside a line.
    fn release(&mut self) {
        let held = std::mem::take(&mut self.held);
        self.emit(&held);
        self.held = held;
        self.held.clear();
        self.state = State::Content;
    }

    /// Gives content bytes to the current part.
    fn emit(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let error = match &mut self.sink {
            Sink::None | Sink::Skip(_) => return,
            Sink::Field => {
                let field = self.body.fields.last_mut().expect("open field");
                let data = &mut self.body.arena.bytes;
                if bytes.len() <= self.uploads.limits.max_field_size - field.value.len() {
                    data.extend_from_slice(bytes);
                    field.value.end = data.len();
                    return;
                }
                StatusCode::PAYLOAD_TOO_LARGE
            }
            Sink::File(out) => {
                let file = self.body.files.last_mut().expect("open file part");
                let status = if bytes.len() as u64 > self.uploads.limits.max_file_size - file.size {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else if out.write_all(bytes).is_err() {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    file.size += bytes.len() as u64;
                    return;
                };
                self.body.files.pop();
                status
            }
        };
        self.sink = Sink::Skip(error);
    }

    /// Ends the preamble or the current part at a delimiter line.
    /// `bare` is true when no line ending separated the header section from the delimiter line.
    fn end_part(&mut self, close: bool, bare: bool) -> Result<(), StatusCode> {
        self.held.clear();
        match std::mem::replace(&mut self.sink, Sink::None) {
            Sink::None => {}
            _ if bare => return Err(StatusCode::BAD_REQUEST),
            Sink::Skip(status) => return Err(status),
            Sink::Field | Sink::File(_) => {}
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
        if h.name.eq_ignore_ascii_case("content-disposition") {
            if disposition.replace(h.value).is_some() {
                return Err(StatusCode::BAD_REQUEST);
            }
        } else if h.name.eq_ignore_ascii_case("content-type") {
            // Validate each line, but keep the original bytes for PHP.
            if memchr3(b';', b'(', b')', h.value).is_some() {
                parameters(&without_comments(h.value)?)?;
            }
            media_type.get_or_insert(h.value);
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
    Ok(Sink::File(out))
}

/// A MIME comment separates tokens. Parentheses inside a quoted value are data.
/// https://www.rfc-editor.org/rfc/rfc2045#section-5.1
fn without_comments(header: &[u8]) -> Result<Cow<'_, [u8]>, StatusCode> {
    if memchr2(b'(', b')', header).is_none() {
        return Ok(Cow::Borrowed(header));
    }
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quoted = false;
    let mut bytes = header.iter().enumerate();
    while let Some((i, byte)) = bytes.next() {
        match byte {
            b'\\' if quoted || depth > 0 => {
                bytes.next();
            }
            b'"' if depth == 0 => quoted = !quoted,
            b'(' if !quoted => {
                if depth == 0 {
                    out.extend_from_slice(&header[start..i]);
                    out.push(b' ');
                }
                depth += 1;
            }
            b')' if !quoted => {
                let Some(next_depth) = depth.checked_sub(1) else {
                    return Err(StatusCode::BAD_REQUEST);
                };
                depth = next_depth;
                if depth == 0 {
                    start = i + 1;
                }
            }
            _ => {}
        }
    }
    if depth != 0 || quoted {
        return Err(StatusCode::BAD_REQUEST);
    }
    if start == 0 {
        return Ok(Cow::Borrowed(header));
    }
    out.extend_from_slice(&header[start..]);
    Ok(Cow::Owned(out))
}

/// Character classes for parameter names (`1`) and unquoted values (`1` or `2`).
/// RFC 9110 section 5.6.2 `tchar` (`1`) plus `obs-text` (`2`) for non-UTF-8 boundaries.
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.6.2
const PARAM_CHAR: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let ch = b as u8;
        if ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
        {
            table[b] = 1;
        } else if ch >= 0x80 {
            table[b] = 2;
        }
        b += 1;
    }
    table
};

/// Tracks extension parameter names on the stack for common headers before moving to a set.
enum SeenExtensions<'a> {
    Empty,
    One(&'a [u8]),
    Inline { buf: [&'a [u8]; 8], len: usize },
    Spilled(BTreeSet<Vec<u8>>),
}

impl<'a> SeenExtensions<'a> {
    fn insert(&mut self, key: &'a [u8]) -> bool {
        match self {
            Self::Empty => {
                *self = Self::One(key);
                true
            }
            Self::One(first) => {
                if first.eq_ignore_ascii_case(key) {
                    return false;
                }
                let mut buf = [&[][..]; 8];
                buf[0] = *first;
                buf[1] = key;
                *self = Self::Inline { buf, len: 2 };
                true
            }
            Self::Inline { buf, len } => {
                if buf[..*len]
                    .iter()
                    .any(|prev| prev.eq_ignore_ascii_case(key))
                {
                    return false;
                }
                if *len < buf.len() {
                    buf[*len] = key;
                    *len += 1;
                    return true;
                }
                let mut set: BTreeSet<Vec<u8>> = buf[..*len]
                    .iter()
                    .map(|prev| prev.to_ascii_lowercase())
                    .collect();
                set.insert(key.to_ascii_lowercase());
                *self = Self::Spilled(set);
                true
            }
            Self::Spilled(set) => set.insert(key.to_ascii_lowercase()),
        }
    }
}

#[derive(Default)]
struct Parameters<'a> {
    boundary: Option<Cow<'a, [u8]>>,
    name: Option<Cow<'a, [u8]>>,
    filename: Option<Cow<'a, [u8]>>,
}

/// Parameter names ignore case. A semicolon inside quotes belongs to the value.
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.6.6
fn parameters(header: &[u8]) -> Result<Parameters<'_>, StatusCode> {
    let mut params = Parameters::default();
    let Some(start) = memchr(b';', header) else {
        return Ok(params);
    };
    let mut rest = &header[start..];
    let mut extensions = SeenExtensions::Empty;
    while let Some(next) = rest.strip_prefix(b";") {
        rest = next.trim_ascii_start();
        if rest.is_empty() || rest.starts_with(b";") {
            continue;
        }
        let eq = memchr2(b'=', b';', rest).ok_or(StatusCode::BAD_REQUEST)?;
        let key = rest[..eq].trim_ascii_end();
        if rest[eq] != b'=' || key.is_empty() || !key.iter().all(|&b| PARAM_CHAR[b as usize] == 1) {
            return Err(StatusCode::BAD_REQUEST);
        }
        rest = rest[eq + 1..].trim_ascii_start();
        let value = if let Some(quoted) = rest.strip_prefix(b"\"") {
            rest = quoted;
            let value = quoted_value(&mut rest)?;
            rest = rest.trim_ascii_start();
            if !rest.is_empty() && !rest.starts_with(b";") {
                return Err(StatusCode::BAD_REQUEST);
            }
            value
        } else {
            let end = memchr(b';', rest).unwrap_or(rest.len());
            let value = rest[..end].trim_ascii_end();
            rest = &rest[end..];
            if value.is_empty() || !value.iter().all(|&b| PARAM_CHAR[b as usize] != 0) {
                return Err(StatusCode::BAD_REQUEST);
            }
            Cow::Borrowed(value)
        };
        let repeated = if key.eq_ignore_ascii_case(b"name") {
            params.name.replace(value).is_some()
        } else if key.eq_ignore_ascii_case(b"filename") {
            params.filename.replace(value).is_some()
        } else if key.eq_ignore_ascii_case(b"boundary") {
            params.boundary.replace(value).is_some()
        } else {
            !extensions.insert(key)
        };
        if repeated {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(params)
}

/// php-src decodes only an escaped quote or backslash. Keep other backslashes.
/// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/rfc1867.c#L519-L534
fn quoted_value<'a>(rest: &mut &'a [u8]) -> Result<Cow<'a, [u8]>, StatusCode> {
    let bytes = *rest;
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while let Some(pos) = memchr2(b'"', b'\\', &bytes[i..]) {
        i += pos;
        if bytes[i] == b'"' {
            *rest = &bytes[i + 1..];
            if start == 0 {
                return Ok(Cow::Borrowed(&bytes[..i]));
            }
            out.extend_from_slice(&bytes[start..i]);
            return Ok(Cow::Owned(out));
        }
        if matches!(bytes.get(i + 1), Some(b'\\' | b'"')) {
            out.extend_from_slice(&bytes[start..i]);
            i += 1;
            start = i;
        }
        i += 1;
    }
    Err(StatusCode::BAD_REQUEST)
}

/// The number of subdirectories of the spool directory. A file create and an unlink take the lock of their directory. With one directory, all IO threads and PHP threads wait for the same lock.
const SPOOL_SUBDIRS: u64 = 64;

struct OpenSpool {
    file: SpooledFile,
    out: File,
}

fn spool_path(dir: &Path, sub: &str, seq: &str) -> io::Result<CString> {
    let base = dir.as_os_str().as_bytes();
    // PHP requires a path shorter than MAXPATHLEN - 1 bytes.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/Zend/zend_virtual_cwd.c#L1017
    if base.len() + sub.len() + seq.len() + 2 >= libc::PATH_MAX as usize - 1 {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    Ok(CString::from_vec_with_nul(
        [base, b"/", sub.as_bytes(), b"/", seq.as_bytes(), b"\0"].concat(),
    )
    .expect("the directory and decimal names have no NUL"))
}

impl Uploads {
    fn open_spool(self: &Arc<Self>) -> io::Result<OpenSpool> {
        use std::fmt::NumBuffer;

        let dir = self.lock.upgrade().ok_or(ErrorKind::NotFound)?;
        let n = dir.reserve()?;
        let mut sub_buf = NumBuffer::new();
        let mut seq_buf = NumBuffer::new();
        let sub = (n % SPOOL_SUBDIRS).format_into(&mut sub_buf);
        let seq = n.format_into(&mut seq_buf);
        let path = spool_path(&dir.path, sub, seq)?;
        let name = dir.relative_name(&path);
        let open = || {
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
            // SAFETY: The directory is open. The name contains only two decimal numbers and a slash.
            let fd = unsafe {
                libc::openat(
                    dir.file.as_raw_fd(),
                    name.as_ptr(),
                    flags,
                    0o600 as libc::c_int,
                )
            };
            if fd == -1 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: A successful openat returns a new descriptor that this File owns.
            Ok(unsafe { File::from_raw_fd(fd) })
        };
        let out = match open() {
            // The first file of a subdirectory creates it. Another thread can create it at the same time.
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let sub = CString::new(sub).expect("decimal subdirectory");
                // SAFETY: The directory and the decimal name stay live for mkdirat.
                if unsafe { libc::mkdirat(dir.file.as_raw_fd(), sub.as_ptr(), 0o700) } == -1 {
                    let e = io::Error::last_os_error();
                    if e.kind() != ErrorKind::AlreadyExists {
                        return Err(e);
                    }
                }
                open()
            }
            out => out,
        }?;
        Ok(OpenSpool {
            file: SpooledFile {
                path,
                uploads: Some(Arc::clone(self)),
            },
            out,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_longer_sequence_number_can_exceed_the_php_path_limit() {
        let max = libc::PATH_MAX as usize - 2;
        let dir = PathBuf::from("a".repeat(max - "/1/1".len()));
        assert_eq!(spool_path(&dir, "1", "1").unwrap().as_bytes().len(), max);
        assert_eq!(
            spool_path(&dir, "1", "65").unwrap_err().raw_os_error(),
            Some(libc::ENAMETOOLONG)
        );
    }

    fn field_uploads(limits: Limits) -> Arc<Uploads> {
        Arc::new(Uploads {
            limits,
            lock: Weak::new(),
            _cleanup: rapira_sapi::exit::register(|| {}),
        })
    }

    #[test]
    fn a_restart_can_reclaim_the_same_pid_under_lock() {
        let name = format!("rapira-spool-{}", std::process::id());
        assert!(spool_dir_reclaimable(&name));
        assert!(spool_dir_reclaimable(&format!("{name}-1")));
        assert!(!spool_dir_reclaimable(&format!("{name}-other")));
    }

    #[derive(Debug, PartialEq)]
    struct HeaderValues {
        name: String,
        values: Vec<Vec<u8>>,
    }

    fn owned_headers(h: HeaderRef<'_>) -> HeaderValues {
        HeaderValues {
            name: h.name().to_owned(),
            values: h.values().map(<[u8]>::to_vec).collect(),
        }
    }

    fn limits() -> Limits {
        Limits {
            dir: PathBuf::new(),
            max_file_size: 2 * 1024 * 1024,
            max_field_size: 256 * 1024,
            max_files: 20,
            max_parts: 1024,
            max_part_headers: 32,
        }
    }

    /// Feeds the pieces in order and ends the body.
    fn parse(
        pieces: &[&[u8]],
        boundary: &[u8],
        limits: &Limits,
    ) -> Result<MultipartBody, StatusCode> {
        let mut parser = Parser::new(boundary, field_uploads(limits.clone()), None);
        for piece in pieces {
            parser.feed(piece)?;
        }
        parser.finish()
    }

    fn ok(body: &[u8]) -> MultipartBody {
        parse(&[body], b"B", &limits()).unwrap_or_else(|_| panic!("expected a parse"))
    }

    /// The status of the rejection.
    fn rejected(body: &[u8], l: &Limits) -> u16 {
        match parse(&[body], b"B", l) {
            Err(status) => status.as_u16(),
            Ok(_) => panic!("expected a rejection"),
        }
    }

    #[test]
    fn lf_only_lines_preamble_and_padding_are_tolerated() {
        let body = b"preamble to ignore\n--B \t\ncontent-disposition: form-data; name=x\n\nv\n--B--\nepilogue";
        let mb = ok(body);
        assert_eq!(mb.fields.len(), 1);
        assert_eq!(mb.field_value(&mb.fields[0]), b"v");
    }

    #[test]
    fn quoted_boundary_and_charset_field_parse() {
        let ct = br#"multipart/form-data; note="a\"; boundary=other"; boundary="B""#;
        assert_eq!(boundary(ct).unwrap().as_ref(), b"B");
        let body = b"--B\r\ncontent-disposition: form-data; note=\"; name=x\"; name=\"_charset_\"\r\n\r\nutf-8\r\n--B--";
        let mb = ok(body);
        assert_eq!(mb.field_name(&mb.fields[0]), b"_charset_");
    }

    #[test]
    fn zero_part_body_is_a_valid_empty_multipart() {
        let mb = ok(b"--B--");
        assert!(mb.fields.is_empty() && mb.files.is_empty());
    }

    /// A close-delimiter is `--boundary--`, then padding and a line ending or the end of the body (RFC 2046 §5.1.1).
    #[test]
    fn close_dashes_with_trailing_junk_are_content_not_close() {
        let body = b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nbefore\r\n--B--junk\r\nafter\r\n--B--";
        let mb = ok(body);
        assert_eq!(mb.fields.len(), 1);
        assert_eq!(
            mb.field_value(&mb.fields[0]),
            b"before\r\n--B--junk\r\nafter"
        );
    }

    /// A delimiter line is the line ending, `--boundary`, optional `--`, padding and a line ending (RFC 2046 §5.1.1). Every other byte sequence is content.
    #[test]
    fn content_keeps_the_bytes_that_are_not_a_delimiter_line() {
        struct Case {
            name: &'static str,
            content: &'static [u8],
            want: &'static [u8],
        }
        let cases = [
            Case {
                name: "a CR before the line ending",
                content: b"v\r\r\n--B--",
                want: b"v\r",
            },
            Case {
                name: "one dash after the delimiter bytes",
                content: b"a\r\n--B-\r\nb\r\n--B--",
                want: b"a\r\n--B-\r\nb",
            },
            Case {
                name: "a CR without a LF after the delimiter bytes",
                content: b"a\r\n--B\rb\r\n--B--",
                want: b"a\r\n--B\rb",
            },
            Case {
                name: "junk after the padding of a close-delimiter",
                content: b"a\r\n--B-- x\r\n--B--",
                want: b"a\r\n--B-- x",
            },
            Case {
                name: "delimiter bytes inside a line",
                content: b"a--B--\r\n--B--",
                want: b"a--B--",
            },
            Case {
                name: "a part of the delimiter bytes at a line start",
                content: b"a\r\n--\r\n-\r\n--B--",
                want: b"a\r\n--\r\n-",
            },
            Case {
                name: "an empty content",
                content: b"\r\n--B--",
                want: b"",
            },
            Case {
                name: "a content that ends with a line ending",
                content: b"a\r\n\r\n--B--",
                want: b"a\r\n",
            },
            Case {
                name: "a bare LF before the delimiter line",
                content: b"a\r\n\n--B--",
                want: b"a\r\n",
            },
        ];
        let head = b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\n";
        for case in cases {
            let body = [head.as_slice(), case.content].concat();
            let mb = ok(&body);
            assert_eq!(mb.field_value(&mb.fields[0]), case.want, "{}", case.name);
        }
    }

    #[test]
    fn close_delimiter_padding_and_epilogue_forms_stay_accepted() {
        struct Case {
            name: &'static str,
            close: &'static [u8],
        }
        let cases = [
            Case {
                name: "padding at the end of the body",
                close: b"--B-- \t",
            },
            Case {
                name: "line ending and epilogue",
                close: b"--B--\r\nepilogue",
            },
            Case {
                name: "padding, line ending and epilogue",
                close: b"--B-- \t\r\nepilogue",
            },
        ];
        let field = b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n";
        for case in cases {
            let body = [field.as_slice(), case.close].concat();
            let mb = ok(&body);
            assert_eq!(mb.field_value(&mb.fields[0]), b"v", "{}", case.name);
        }
    }

    /// The contract shape of FormField and UploadedFile `$headers`: one entry per name in first-seen order, the values in field line order, names compared byte for byte.
    #[test]
    fn part_headers_group_by_name() {
        struct Case {
            name: &'static str,
            body: &'static [u8],
            want: &'static [(&'static str, &'static [&'static [u8]])],
        }
        let cases = [
            Case {
                name: "a repeated name gives one entry with the values in line order",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\nx-a: 2\r\nx-a: 1\r\n\r\nv\r\n--B--",
                want: &[
                    ("content-disposition", &[b"form-data; name=x"]),
                    ("x-a", &[b"2", b"1"]),
                ],
            },
            Case {
                name: "two names keep first-seen order",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\nx-b: 1\r\nx-a: 2\r\nx-b: 3\r\n\r\nv\r\n--B--",
                want: &[
                    ("content-disposition", &[b"form-data; name=x"]),
                    ("x-b", &[b"1", b"3"]),
                    ("x-a", &[b"2"]),
                ],
            },
            Case {
                name: "two names that differ only in case stay two entries",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\nX-A: 1\r\nx-a: 2\r\n\r\nv\r\n--B--",
                want: &[
                    ("content-disposition", &[b"form-data; name=x"]),
                    ("X-A", &[b"1"]),
                    ("x-a", &[b"2"]),
                ],
            },
            Case {
                name: "part headers keep comments and quoted parentheses",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain (a; b); charset=\"utf-8\" (hint (a\\)b)); note=\"(a;b)\"\r\n\r\nv\r\n--B--",
                want: &[
                    ("content-disposition", &[b"form-data; name=x"]),
                    ("content-type", &[b"text/plain (a; b); charset=\"utf-8\" (hint (a\\)b)); note=\"(a;b)\""]),
                ],
            },
            Case {
                name: "part headers allow quoted parentheses, empty segments, and many extensions",
                body: b"--B\r\ncontent-disposition: form-data; name=\"a(b)\"; ; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; p10=10;\r\n\r\nv\r\n--B--",
                want: &[(
                    "content-disposition",
                    &[b"form-data; name=\"a(b)\"; ; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; p10=10;"],
                )],
            },
        ];
        for case in cases {
            let mut want = Vec::new();
            for (name, values) in case.want {
                want.push(HeaderValues {
                    name: (*name).to_owned(),
                    values: values.iter().map(|v| v.to_vec()).collect(),
                });
            }
            let mb = ok(case.body);
            let got: Vec<HeaderValues> =
                mb.field_headers(&mb.fields[0]).map(owned_headers).collect();
            assert_eq!(got, want, "{}", case.name);
        }
    }

    #[test]
    fn malformed_bodies_reject_with_400() {
        struct Case {
            name: &'static str,
            body: &'static [u8],
        }
        let cases = [
            Case {
                name: "no opening boundary line",
                body: b"no boundary anywhere",
            },
            Case {
                name: "no closing boundary line",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nunclosed",
            },
            Case {
                name: "part without content-disposition",
                body: b"--B\r\nno-disposition: here\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "duplicated content-disposition",
                body: b"--B\r\ncontent-disposition: form-data; name=a\r\ncontent-disposition: form-data; name=b\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "duplicated name parameter",
                body: b"--B\r\ncontent-disposition: form-data; name=a; name=b\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "filename without an equals sign",
                body: b"--B\r\ncontent-disposition: form-data; filename; name=a\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "parameter without a value at the end",
                body: b"--B\r\ncontent-disposition: form-data; name=a; filename\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "repeated extension parameter after a quoted value",
                body: b"--B\r\ncontent-disposition: form-data; note=\"a; b\"; name=x; NOTE=c\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "a comment before a repeated media parameter",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; charset=utf-8; (copy) CHARSET=ascii\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "an open comment in the part media type",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; charset=utf-8 (a\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "unquoted quote before commented duplicate name",
                body: b"--B\r\ncontent-disposition: form-data; foo=a\"b; name=x; (c)NAME=y\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "unquoted quote before commented duplicate media parameter",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; foo=a\"b; charset=utf-8; (c)CHARSET=ascii\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "unquoted quote before unclosed comment",
                body: b"--B\r\ncontent-disposition: form-data; foo=a\"b; name=x; (unclosed=1\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "unmatched closing parenthesis in part media type",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain )\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "unmatched closing parenthesis after media parameter",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\ncontent-type: text/plain; charset=utf-8)\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "comment splitting a parameter name",
                body: b"--B\r\ncontent-disposition: form-data; name=x; na(c)me=y\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "unclosed quote in part disposition",
                body: b"--B\r\ncontent-disposition: form-data; name=\"a\\\"\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "repeated extension parameter in inline buffer",
                body: b"--B\r\ncontent-disposition: form-data; name=x; p1=1; p2=2; P2=0\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "repeated extension parameter beyond inline capacity",
                body: b"--B\r\ncontent-disposition: form-data; name=x; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; P1=0\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "repeated tenth extension parameter beyond inline capacity",
                body: b"--B\r\ncontent-disposition: form-data; name=x; p1=1; p2=2; p3=3; p4=4; p5=5; p6=6; p7=7; p8=8; p9=9; P9=0\r\n\r\nv\r\n--B--",
            },
            Case {
                name: "part without a header/body separator",
                body: b"--B\r\nheaderwithoutseparator",
            },
            Case {
                name: "close-delimiter inside the header section",
                body: b"--B\r\nx: y\r\n--B--",
            },
            Case {
                name: "delimiter line directly after the empty line",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\n--B--",
            },
            Case {
                name: "CR without a LF after the close-delimiter",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B--\r",
            },
        ];
        let l = limits();
        for case in cases {
            assert_eq!(rejected(case.body, &l), 400, "{}", case.name);
        }
    }

    #[test]
    fn invalid_multipart_parameters_reject_with_400() {
        struct Case {
            name: &'static str,
            content_type: &'static [u8],
        }
        let cases = [
            Case {
                name: "no boundary parameter",
                content_type: b"multipart/form-data",
            },
            Case {
                name: "empty boundary parameter",
                content_type: b"multipart/form-data; boundary=",
            },
            Case {
                name: "a second boundary with the same value",
                content_type: br#"multipart/form-data; boundary=B; BOUNDARY="B""#,
            },
            Case {
                name: "repeated extension parameter around the boundary",
                content_type: b"multipart/form-data; x=A; boundary=B; X=C",
            },
            Case {
                name: "commented duplicate boundary",
                content_type: b"multipart/form-data; boundary=B; (copy) BOUNDARY=C",
            },
            Case {
                name: "comment after unquoted boundary",
                content_type: b"multipart/form-data; boundary=B (comment)",
            },
            Case {
                name: "comma-separated second boundary",
                content_type: b"multipart/form-data; boundary=B, Boundary=C",
            },
            Case {
                name: "comma-folded media type after boundary",
                content_type: b"multipart/form-data; boundary=EVIL, text/plain",
            },
            Case {
                name: "trailing bytes after quoted boundary",
                content_type: br#"multipart/form-data; boundary="B"x"#,
            },
            Case {
                name: "unclosed quoted boundary",
                content_type: br#"multipart/form-data; boundary="B"#,
            },
            Case {
                name: "missing equals sign after boundary",
                content_type: b"multipart/form-data; boundary=B; filename",
            },
            Case {
                name: "empty parameter name after boundary",
                content_type: b"multipart/form-data; boundary=B; =x",
            },
        ];
        for case in cases {
            let status = boundary(case.content_type)
                .map(|_| ())
                .map_err(|s| s.as_u16());
            assert_eq!(status, Err(400), "{}", case.name);
        }
    }

    #[test]
    fn limits_reject_with_413() {
        struct Case {
            name: &'static str,
            limits: Limits,
            body: &'static [u8],
        }
        let cases = [
            Case {
                name: "field part over max_field_size",
                limits: Limits {
                    max_field_size: 2,
                    ..limits()
                },
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\ntoolong\r\n--B--",
            },
            Case {
                name: "part count over max_parts",
                limits: Limits {
                    max_parts: 1,
                    ..limits()
                },
                body: b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\n1\r\n--B\r\ncontent-disposition: form-data; name=b\r\n\r\n2\r\n--B--",
            },
        ];
        for case in cases {
            assert_eq!(rejected(case.body, &case.limits), 413, "{}", case.name);
        }
    }

    #[test]
    fn the_multipart_trigger_is_exact() {
        struct Case {
            name: &'static str,
            content_type: &'static [u8],
            multipart: bool,
        }
        let cases = [
            Case {
                name: "exact media type",
                content_type: b"multipart/form-data",
                multipart: true,
            },
            Case {
                name: "upper case",
                content_type: b"MULTIPART/FORM-DATA",
                multipart: true,
            },
            Case {
                name: "space before the parameters",
                content_type: b"multipart/form-data ; boundary=x",
                multipart: true,
            },
            Case {
                name: "longer subtype",
                content_type: b"multipart/form-data-foo",
                multipart: false,
            },
            Case {
                name: "other multipart subtype",
                content_type: b"multipart/mixed; boundary=x",
                multipart: false,
            },
            Case {
                name: "other media type",
                content_type: b"text/plain",
                multipart: false,
            },
        ];
        for case in cases {
            assert_eq!(
                is_multipart(case.content_type),
                case.multipart,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn non_utf8_boundary_bytes_round_trip() {
        let b = boundary(b"multipart/form-data; boundary=RAP\xff\xfeIRA").unwrap();
        assert_eq!(b.as_ref(), b"RAP\xff\xfeIRA");
        let mut body = Vec::new();
        body.extend_from_slice(b"--RAP\xff\xfeIRA\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--RAP\xff\xfeIRA--");
        let mb = parse(&[&body], &b, &limits())
            .map_err(|_| ())
            .expect("parses");
        assert_eq!(mb.field_value(&mb.fields[0]), b"v");
    }

    /// Compares two parse results field by field, with the bytes of each spooled file.
    fn assert_same(
        case: &str,
        want: &Result<MultipartBody, StatusCode>,
        got: &Result<MultipartBody, StatusCode>,
    ) {
        match (want, got) {
            (Ok(want), Ok(got)) => {
                assert_eq!(want.fields.len(), got.fields.len(), "{case}: field count");
                for (w, g) in want.fields.iter().zip(&got.fields) {
                    let wh: Vec<HeaderValues> = want.field_headers(w).map(owned_headers).collect();
                    let gh: Vec<HeaderValues> = got.field_headers(g).map(owned_headers).collect();
                    assert_eq!(
                        (want.field_name(w), want.field_value(w), wh),
                        (got.field_name(g), got.field_value(g), gh),
                        "{case}: field"
                    );
                }
                assert_eq!(
                    want.files.len(),
                    0,
                    "{case}: unit tests cover in-memory fields"
                );
                assert_eq!(
                    got.files.len(),
                    0,
                    "{case}: unit tests cover in-memory fields"
                );
            }
            (Err(w), Err(g)) => assert_eq!(w, g, "{case}: rejection"),
            _ => panic!("{case}: one parse is Ok and the other is a rejection"),
        }
    }

    /// Each split of a body gives the result of the one-part body. The test splits at every position and into single-byte parts.
    #[test]
    fn split_bodies_parse_the_same() {
        struct Case {
            name: &'static str,
            body: &'static [u8],
        }
        let cases = [
            Case {
                name: "two fields",
                body: b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\none\r\n--B\r\ncontent-disposition: form-data; name=b\r\n\r\ntwo\r\n--B--",
            },
            Case {
                name: "LF-only lines, preamble and padding",
                body: b"preamble to ignore\n--B \t\ncontent-disposition: form-data; name=x\n\nv\n--B--\nepilogue",
            },
            Case {
                name: "close padding at the end of the body",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B-- \t",
            },
            Case {
                name: "close line ending and epilogue",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B--\r\nepilogue",
            },
            Case {
                name: "close padding, line ending and epilogue",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B-- \t\r\nepilogue",
            },
            Case {
                name: "boundary-like line inside a value",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nbefore\r\n--B--junk\r\nafter\r\n--B--",
            },
            Case {
                name: "part without a header/body separator",
                body: b"--B\r\nheaderwithoutseparator\r\n--B--",
            },
            Case {
                name: "delimiter line directly after the empty line",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\n--B--",
            },
            Case {
                name: "CR, dash and delimiter look-alike lines inside a value",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\r\n--B-\r\n--B\rb\r\n--\r\n-\r\n--B-- x\r\n\n--B--",
            },
            Case {
                name: "CR without a LF after the close-delimiter",
                body: b"--B\r\ncontent-disposition: form-data; name=x\r\n\r\nv\r\n--B--\r",
            },
        ];
        let l = limits();
        for case in cases {
            let whole = parse(&[case.body], b"B", &l);
            for at in 1..case.body.len() {
                let (head, tail) = case.body.split_at(at);
                let name = format!("{} split at {at}", case.name);
                assert_same(&name, &whole, &parse(&[head, tail], b"B", &l));
            }
            let single: Vec<&[u8]> = case.body.chunks(1).collect();
            let name = format!("{} in single bytes", case.name);
            assert_same(&name, &whole, &parse(&single, b"B", &l));
        }
    }

    #[test]
    fn bounded_tail_padding_and_part_header_section() {
        struct Case {
            name: &'static str,
            body: Vec<u8>,
            chunk_size: usize,
            max_field_size: usize,
            want_status: Option<u16>,
            want_field: Option<Vec<u8>>,
        }
        let pad_256 = [
            b"--B".as_slice(),
            &vec![b' '; 256],
            b"\r\ncontent-disposition: form-data; name=a\r\n\r\nok\r\n--B--",
        ]
        .concat();
        let pad_257_in_field = [
            b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\nstart\r\n--B".as_slice(),
            &vec![b' '; 257],
            b"\r\n--B--",
        ]
        .concat();
        let mut want_pad_257 = b"start\r\n--B".to_vec();
        want_pad_257.extend(std::iter::repeat_n(b' ', 257));
        let pad_over_field_limit = [
            b"--B\r\ncontent-disposition: form-data; name=a\r\n\r\n--B".as_slice(),
            &vec![b' '; 4096],
            b"\r\n--B--",
        ]
        .concat();
        let huge_header = [
            b"--B\r\ncontent-disposition: form-data; name=a\r\nx-pad: ".as_slice(),
            &vec![b'h'; 65 << 10],
            b"\r\n\r\nval\r\n--B--",
        ]
        .concat();
        let unterminated_huge_header =
            [b"--B\r\nx-pad: ".as_slice(), &vec![b'h'; 65 << 10]].concat();

        let cases = [
            Case {
                name: "256-byte tail padding still matches delimiter",
                body: pad_256,
                chunk_size: 1024,
                max_field_size: 1024,
                want_status: None,
                want_field: Some(b"ok".to_vec()),
            },
            Case {
                name: "257-byte tail padding releases held bytes as content",
                body: pad_257_in_field,
                chunk_size: 64,
                max_field_size: 1024,
                want_status: None,
                want_field: Some(want_pad_257),
            },
            Case {
                name: "excess tail padding triggers max_field_size instead of buffering in held",
                body: pad_over_field_limit,
                chunk_size: 128,
                max_field_size: 512,
                want_status: Some(413),
                want_field: None,
            },
            Case {
                name: "single-chunk part header section over 64 KiB rejected with 413",
                body: huge_header.clone(),
                chunk_size: 128 << 10,
                max_field_size: 1024,
                want_status: Some(413),
                want_field: None,
            },
            Case {
                name: "split part header section over 64 KiB rejected with 413",
                body: huge_header,
                chunk_size: 4096,
                max_field_size: 1024,
                want_status: Some(413),
                want_field: None,
            },
            Case {
                name: "unterminated part header section over 64 KiB rejected during feed",
                body: unterminated_huge_header,
                chunk_size: 4096,
                max_field_size: 1024,
                want_status: Some(413),
                want_field: None,
            },
        ];

        for case in cases {
            let mut l = limits();
            l.max_field_size = case.max_field_size;
            let pieces: Vec<&[u8]> = case.body.chunks(case.chunk_size).collect();
            let res = parse(&pieces, b"B", &l);
            match case.want_status {
                Some(code) => {
                    let Err(status) = res else {
                        panic!("{}: expected rejection {code}", case.name);
                    };
                    assert_eq!(status.as_u16(), code, "{}", case.name);
                }
                None => {
                    let mp = res.expect(case.name);
                    assert_eq!(mp.fields.len(), 1, "{}", case.name);
                    assert_eq!(
                        mp.field_value(&mp.fields[0]),
                        case.want_field.as_deref().unwrap(),
                        "{}",
                        case.name
                    );
                }
            }
        }
    }
}
