//! The file cache of the HTTP plugin.
//!
//! `ServeDir` sends every filesystem operation through the `Backend` trait. This module
//! implements that trait. `ServeDir` builds the ETag, evaluates the preconditions, applies
//! Range, and sets the headers. This module supplies only the bytes and the metadata.
//! https://docs.rs/tower-http/0.7.1/tower_http/services/fs/trait.Backend.html
//!
//! An entry is a snapshot of one file at one instant. It holds the bytes and the metadata
//! together. The cache therefore holds no entry for a miss, for a directory, or for a file
//! above the size cap. `ServeDir` reads the validators of a `HEAD` and of a `GET` from the
//! same entry, so the two methods always agree.
//!
//! All HTTP connections share the cache. An entry stays fresh for one second.
//!
//! The cache treats a file as changed when the device, the inode, the mtime or the length is
//! different. The ETag encodes only the mtime and the length.
//!
//! A change of permissions does not stop the cache from serving a file. `stat` needs search
//! permission on the parent directory, not read permission on the file. To stop the cache
//! from serving a file, delete the file or replace it.
//! https://pubs.opengroup.org/onlinepubs/9799919799/functions/stat.html
//!
//! The backend runs `stat` and `open` on a runtime thread. A slow filesystem therefore
//! blocks the runtime. The root must be on local storage.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::future::{Ready, ready};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tower_http::services::fs::{Backend, File, Metadata};

/// The cache does not store a larger file. `ServeDir` streams it from disk.
const MAX_FILE: u64 = 256 * 1024;
/// The memory limit of the shared cache.
const MAX_TOTAL: usize = 16 * 1024 * 1024;
/// An entry stays fresh for this time. A stat then revalidates it, so a change to a cached
/// file reaches the client after one second.
const TTL: Duration = Duration::from_secs(1);
/// The cache adds this value to the size of each entry. It covers the entry and the map slot.
/// The bodies alone understate the memory of a root that holds many small files.
const ENTRY_OVERHEAD: usize = 256;

#[derive(Clone, Copy)]
pub(crate) struct CachedMeta {
    is_dir: bool,
    modified: Option<SystemTime>,
    len: u64,
    dev: u64,
    ino: u64,
}

impl CachedMeta {
    fn new(meta: &std::fs::Metadata) -> Self {
        Self {
            is_dir: meta.is_dir(),
            modified: meta.modified().ok(),
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    fn from_vfs(meta: rapira_bundle::VfsMeta) -> Self {
        Self {
            is_dir: meta.is_dir,
            modified: UNIX_EPOCH.checked_add(Duration::from_secs(meta.mtime)),
            len: meta.size,
            dev: 0,
            ino: meta.ino,
        }
    }

    /// A rename or a symlink switch puts another inode at the path, so the device and the
    /// inode detect a replacement that keeps the mtime and the length.
    fn same_file(&self, other: &Self) -> bool {
        self.modified == other.modified
            && self.len == other.len
            && self.dev == other.dev
            && self.ino == other.ino
    }
}

impl Metadata for CachedMeta {
    fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// `ServeDir` calls `.ok()` on this result. An absent mtime gives no ETag and no
    /// `Last-Modified`. httpdate panics on a time outside the years 1970 to 9999, so such an
    /// mtime is also absent here.
    /// https://docs.rs/httpdate/1.0.3/src/httpdate/date.rs.html#47-57
    fn modified(&self) -> io::Result<SystemTime> {
        self.modified
            .filter(|t| {
                t.duration_since(UNIX_EPOCH)
                    .is_ok_and(|d| d.as_secs() < 253_402_300_800)
            })
            .ok_or_else(|| io::Error::other("modification time is not available"))
    }

    fn len(&self) -> u64 {
        self.len
    }
}

/// Each variant keeps its own metadata, so `File::metadata` does no syscall. The bytes and
/// the metadata of one value always come from the same open file.
pub(crate) enum CachedFile {
    Memory {
        cursor: Cursor<Bytes>,
        meta: CachedMeta,
    },
    Disk {
        file: tokio::fs::File,
        meta: CachedMeta,
    },
}

impl AsyncRead for CachedFile {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            CachedFile::Memory { cursor, .. } => Pin::new(cursor).poll_read(cx, buf),
            CachedFile::Disk { file, .. } => Pin::new(file).poll_read(cx, buf),
        }
    }
}

impl AsyncSeek for CachedFile {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        match self.get_mut() {
            CachedFile::Memory { cursor, .. } => Pin::new(cursor).start_seek(position),
            CachedFile::Disk { file, .. } => Pin::new(file).start_seek(position),
        }
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        match self.get_mut() {
            CachedFile::Memory { cursor, .. } => Pin::new(cursor).poll_complete(cx),
            CachedFile::Disk { file, .. } => Pin::new(file).poll_complete(cx),
        }
    }
}

impl File for CachedFile {
    type Metadata = CachedMeta;
    type MetadataFuture<'a> = Ready<io::Result<CachedMeta>>;

    fn metadata(&self) -> Self::MetadataFuture<'_> {
        let meta = match self {
            CachedFile::Memory { meta, .. } | CachedFile::Disk { meta, .. } => *meta,
        };
        ready(Ok(meta))
    }
}

struct Entry {
    body: Bytes,
    meta: CachedMeta,
    checked: Instant,
}

struct CachedRoot {
    path: Arc<Path>,
    dev: u64,
    ino: u64,
    checked: Instant,
}

#[derive(Default)]
struct Store {
    map: HashMap<PathBuf, Entry>,
    bytes: usize,
    /// No resident entry can expire before this time.
    next_expiry: Option<Instant>,
    /// Last canonical path and inode identity of the static root.
    canon_root: Option<CachedRoot>,
}

enum Lookup<'a> {
    Fresh(&'a Entry),
    Stale,
    Absent,
}

impl Store {
    fn lookup(&self, path: &Path, now: Instant) -> Lookup<'_> {
        match self.map.get(path) {
            Some(entry) if now.duration_since(entry.checked) < TTL => Lookup::Fresh(entry),
            Some(_) => Lookup::Stale,
            None => Lookup::Absent,
        }
    }

    fn fresh_root(&self, dev: u64, ino: u64, now: Instant) -> Option<Arc<Path>> {
        self.canon_root
            .as_ref()
            .filter(|r| r.dev == dev && r.ino == ino && now.duration_since(r.checked) < TTL)
            .map(|r| Arc::clone(&r.path))
    }

    fn take(&mut self, path: &Path) {
        if let Some(entry) = self.map.remove(path) {
            self.bytes -= Self::footprint(path, entry.body.len());
        }
    }

    fn footprint(path: &Path, body: usize) -> usize {
        body + path.as_os_str().len() + ENTRY_OVERHEAD
    }

    /// A replacement first releases the size of the old entry. A reload of the same size
    /// therefore always fits.
    fn fits(&self, path: &Path, body: u64) -> bool {
        let reclaimed = self
            .map
            .get(path)
            .map_or(0, |e| Self::footprint(path, e.body.len()));
        self.bytes - reclaimed + Self::footprint(path, body as usize) <= MAX_TOTAL
    }

    /// Removes every entry that no stat or fill confirmed in the last second.
    fn drop_expired(&mut self, now: Instant) {
        let mut freed = 0;
        let mut oldest = now;
        self.map.retain(|path, entry| {
            if now.duration_since(entry.checked) < TTL {
                oldest = oldest.min(entry.checked);
                return true;
            }
            freed += Self::footprint(path, entry.body.len());
            false
        });
        self.bytes -= freed;
        self.next_expiry = Some(oldest + TTL);
    }

    /// A full cache still serves its entries. It removes the stale entries before it refuses
    /// a new file. A cache that holds only fresh entries refuses every new file until the load
    /// decreases.
    fn make_room(&mut self, path: &Path, body: u64, now: Instant) -> bool {
        if self.fits(path, body) {
            return true;
        }
        if self.next_expiry.is_some_and(|expiry| now < expiry) {
            return false;
        }
        self.drop_expired(now);
        self.fits(path, body)
    }

    /// Refreshes an entry that still matches the file. Removes an entry that does not match.
    /// A path with no entry stays out of the map until `fill` has a body for it.
    fn revalidate(&mut self, path: &Path, meta: &CachedMeta, now: Instant) {
        match self.map.get_mut(path) {
            Some(entry) if entry.meta.same_file(meta) => {
                entry.checked = now;
                self.next_expiry = self.next_expiry.map(|expiry| expiry.min(now + TTL));
            }
            Some(_) => self.take(path),
            None => {}
        }
    }

    /// The capacity check runs before the removal, so a refused entry leaves the resident one
    /// in place.
    fn put(&mut self, path: PathBuf, body: Bytes, meta: CachedMeta, now: Instant) {
        if !self.make_room(&path, body.len() as u64, now) {
            return;
        }
        self.take(&path);
        self.bytes += Self::footprint(&path, body.len());
        self.map.insert(
            path,
            Entry {
                body,
                meta,
                checked: now,
            },
        );
    }
}

/// Returns true when a canonical target path relative to the static root has no dot-segment and no forbidden suffix.
pub(crate) fn is_allowed_target(rel: &Path, forbid: &[String]) -> bool {
    for comp in rel.components() {
        if comp.as_os_str().as_bytes().starts_with(b".") {
            return false;
        }
    }
    let Some(file) = rel.file_name().map(OsStr::as_bytes) else {
        return true;
    };
    !forbid.iter().any(|ext| {
        let start = file.len().saturating_sub(ext.len());
        file[start..].eq_ignore_ascii_case(ext.as_bytes())
    })
}

#[derive(Clone)]
pub(crate) struct CachingBackend {
    store: Arc<RwLock<Store>>,
    root: Arc<PathBuf>,
    forbid: Arc<[String]>,
}

impl CachingBackend {
    pub(crate) fn new(root: PathBuf, forbid: Arc<[String]>) -> Self {
        Self {
            store: Arc::new(RwLock::new(Store::default())),
            root: Arc::new(root),
            forbid,
        }
    }

    /// The critical section contains only map operations and integer arithmetic. A poisoned
    /// lock therefore cannot mean that the store is in a bad state.
    fn read(&self) -> RwLockReadGuard<'_, Store> {
        self.store.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Store> {
        self.store.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Resolves `path` canonically and checks that it stays inside the canonical static root
    /// without dot-segments or forbidden suffixes. Reuses the cached canonical root when the
    /// root `(dev, ino)` still matches within `TTL` and refreshes it on identity or prefix
    /// mismatch so atomic symlink deploys and rollbacks take effect immediately.
    fn resolve_allowed(&self, path: &Path, now: Instant) -> io::Result<PathBuf> {
        let canon_target = std::fs::canonicalize(path)?;
        let Ok(root_meta) = std::fs::metadata(self.root.as_ref()) else {
            if self.read().canon_root.is_some() {
                self.write().canon_root = None;
            }
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let cached = self
            .read()
            .fresh_root(root_meta.dev(), root_meta.ino(), now);
        let root = match cached {
            Some(root) if canon_target.starts_with(root.as_ref()) => root,
            _ => {
                let Ok(fresh) = std::fs::canonicalize(self.root.as_ref()) else {
                    self.write().canon_root = None;
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                };
                let Ok(fresh_meta) = std::fs::metadata(&fresh) else {
                    self.write().canon_root = None;
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                };
                let fresh: Arc<Path> = Arc::from(fresh.as_path());
                self.write().canon_root = Some(CachedRoot {
                    path: Arc::clone(&fresh),
                    dev: fresh_meta.dev(),
                    ino: fresh_meta.ino(),
                    checked: now,
                });
                fresh
            }
        };
        let Ok(rel) = canon_target.strip_prefix(root.as_ref()) else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        if !is_allowed_target(rel, &self.forbid) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(canon_target)
    }

    fn evict_if_present(&self, path: &Path, present: bool) {
        if present {
            self.write().take(path);
        }
    }

    fn stat_disk(&self, path: &Path, now: Instant) -> io::Result<CachedMeta> {
        let probe = std::fs::metadata(path)?;
        // ServeDir sets append_index_html_on_directories(false) and returns 404 for every
        // directory without calling open, so directories skip canonicalization.
        if probe.is_dir() {
            return Ok(CachedMeta::new(&probe));
        }
        if !probe.is_file() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let canon = self.resolve_allowed(path, now)?;
        let meta = std::fs::metadata(&canon)?;
        Ok(CachedMeta::new(&meta))
    }

    fn stat(&self, path: &Path) -> io::Result<CachedMeta> {
        let now = Instant::now();
        let present = match self.read().lookup(path, now) {
            Lookup::Fresh(entry) => return Ok(entry.meta),
            Lookup::Stale => true,
            Lookup::Absent => false,
        };
        let meta = match self.stat_disk(path, now) {
            Ok(meta) => meta,
            Err(err) => {
                self.evict_if_present(path, present);
                return Err(err);
            }
        };
        if present {
            if meta.is_dir {
                self.write().take(path);
            } else {
                self.write().revalidate(path, &meta, now);
            }
        }
        Ok(meta)
    }

    fn open_disk(&self, path: &Path, now: Instant) -> io::Result<(std::fs::File, CachedMeta)> {
        // ServeDir calls open() even after metadata() returns NotFound, so this stat probe
        // rejects missing paths and non-regular entries before canonicalize() runs readlink()
        // syscalls or open() follows symlinks outside the static root.
        let probe = std::fs::metadata(path)?;
        if probe.is_dir() {
            return Err(io::Error::from(io::ErrorKind::IsADirectory));
        }
        if !probe.is_file() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let canon = self.resolve_allowed(path, now)?;
        let file = std::fs::File::open(&canon)?;
        let meta = CachedMeta::new(&file.metadata()?);

        // The path became a directory between the stat and the open. On Unix, open succeeds
        // on a directory, and the read then fails. The backend must therefore report an error
        // before ServeDir writes a head.
        // https://man7.org/linux/man-pages/man2/open.2.html
        if meta.is_dir {
            return Err(io::Error::from(io::ErrorKind::IsADirectory));
        }
        Ok((file, meta))
    }

    fn stream(file: std::fs::File, meta: CachedMeta) -> CachedFile {
        CachedFile::Disk {
            file: tokio::fs::File::from_std(file),
            meta,
        }
    }

    async fn fill(
        self,
        path: PathBuf,
        file: std::fs::File,
        meta: CachedMeta,
    ) -> io::Result<CachedFile> {
        let (mut file, buf, reread) = tokio::task::spawn_blocking(move || {
            let mut buf = Vec::with_capacity(meta.len as usize);
            // The size check above used the stat from before the read. A bounded read stops
            // a file that grows during the read from filling the heap. The length check below
            // then discards that file.
            (&file).take(meta.len + 1).read_to_end(&mut buf)?;
            let reread = file.metadata()?;
            io::Result::Ok((file, buf, CachedMeta::new(&reread)))
        })
        .await
        .map_err(io::Error::other)??;

        // The second stat detects a write during the read. The cache must not keep the new
        // metadata with the old bytes. A revalidation would compare the new metadata with
        // itself and find no change. The cache would serve the old bytes until the next write.
        if !reread.same_file(&meta) || buf.len() as u64 != meta.len {
            self.write().take(&path);
            file.seek(SeekFrom::Start(0))?;
            return Ok(Self::stream(file, reread));
        }

        let body = Bytes::from(buf);
        self.write().put(path, body.clone(), meta, Instant::now());
        Ok(CachedFile::Memory {
            cursor: Cursor::new(body),
            meta,
        })
    }
}

/// Inline ready future for cache hits, misses, and disk streams; boxed future for cache fills.
pub(crate) enum CachingOpenFuture {
    Ready(Option<io::Result<CachedFile>>),
    Fill(Pin<Box<dyn Future<Output = io::Result<CachedFile>> + Send>>),
}

impl Future for CachingOpenFuture {
    type Output = io::Result<CachedFile>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            Self::Ready(res) => {
                Poll::Ready(res.take().expect("CachingOpenFuture polled after ready"))
            }
            Self::Fill(fut) => fut.as_mut().poll(cx),
        }
    }
}

impl Backend for CachingBackend {
    type File = CachedFile;
    type Metadata = CachedMeta;
    type OpenFuture = CachingOpenFuture;
    type MetadataFuture = Ready<io::Result<CachedMeta>>;

    /// A stat is short. The blocking pool would cost more than the syscall, so a miss does
    /// the stat inline.
    fn metadata(&self, path: PathBuf) -> Self::MetadataFuture {
        ready(self.stat(&path))
    }

    fn open(&self, path: PathBuf) -> Self::OpenFuture {
        let now = Instant::now();
        let present = match self.read().lookup(&path, now) {
            Lookup::Fresh(entry) => {
                return CachingOpenFuture::Ready(Some(Ok(CachedFile::Memory {
                    cursor: Cursor::new(entry.body.clone()),
                    meta: entry.meta,
                })));
            }
            Lookup::Stale => true,
            Lookup::Absent => false,
        };
        let (file, meta) = match self.open_disk(&path, now) {
            Ok(pair) => pair,
            Err(err) => {
                self.evict_if_present(&path, present);
                return CachingOpenFuture::Ready(Some(Err(err)));
            }
        };
        // ServeDir streams a file that the cache cannot store.
        if meta.len > MAX_FILE || !self.write().make_room(&path, meta.len, now) {
            return CachingOpenFuture::Ready(Some(Ok(Self::stream(file, meta))));
        }
        CachingOpenFuture::Fill(Box::pin(self.clone().fill(path, file, meta)))
    }
}

/// Read-only in-memory file served directly from the active `rapira_bundle::Vfs`.
pub(crate) struct VfsFile {
    cursor: Cursor<Bytes>,
    meta: CachedMeta,
}

impl AsyncRead for VfsFile {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().cursor).poll_read(cx, buf)
    }
}

impl AsyncSeek for VfsFile {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        Pin::new(&mut self.get_mut().cursor).start_seek(position)
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.get_mut().cursor).poll_complete(cx)
    }
}

impl File for VfsFile {
    type Metadata = CachedMeta;
    type MetadataFuture<'a> = Ready<io::Result<CachedMeta>>;

    fn metadata(&self) -> Self::MetadataFuture<'_> {
        ready(Ok(self.meta))
    }
}

/// Lock-free `ServeDir` backend for static roots inside the active in-memory VFS.
#[derive(Clone)]
pub(crate) struct VfsBackend {
    vfs: &'static rapira_bundle::Vfs,
    canon_root: Option<Arc<PathBuf>>,
    forbid: Arc<[String]>,
}

impl VfsBackend {
    pub(crate) fn new(
        vfs: &'static rapira_bundle::Vfs,
        root: &Path,
        forbid: Arc<[String]>,
    ) -> Self {
        let canon_root = root.to_str().and_then(|s| match vfs.lookup(s, None, true) {
            rapira_bundle::VfsLookup::Found { canonical, node } if node.meta().is_dir => {
                Some(Arc::new(PathBuf::from(canonical)))
            }
            _ => None,
        });
        Self {
            vfs,
            canon_root,
            forbid,
        }
    }

    fn lookup_allowed(&self, path: &Path) -> io::Result<&'static rapira_bundle::VfsNode> {
        let Some(canon_root) = &self.canon_root else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let (canonical, node) = self
            .vfs
            .lookup_io(path)
            .unwrap_or_else(|| Err(io::Error::from(io::ErrorKind::NotFound)))?;
        let Ok(rel) = Path::new(canonical).strip_prefix(canon_root.as_ref()) else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        if !is_allowed_target(rel, &self.forbid) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(node)
    }
}

impl Backend for VfsBackend {
    type File = VfsFile;
    type Metadata = CachedMeta;
    type OpenFuture = Ready<io::Result<VfsFile>>;
    type MetadataFuture = Ready<io::Result<CachedMeta>>;

    fn metadata(&self, path: PathBuf) -> Self::MetadataFuture {
        ready(
            self.lookup_allowed(&path)
                .map(|node| CachedMeta::from_vfs(node.meta())),
        )
    }

    fn open(&self, path: PathBuf) -> Self::OpenFuture {
        let res = self.lookup_allowed(&path).and_then(|node| match node {
            rapira_bundle::VfsNode::File { data, meta } => Ok(VfsFile {
                cursor: Cursor::new(data.clone()),
                meta: CachedMeta::from_vfs(*meta),
            }),
            rapira_bundle::VfsNode::Dir { .. } => Err(io::Error::from(io::ErrorKind::IsADirectory)),
            rapira_bundle::VfsNode::Symlink { .. } => Err(io::Error::other("symlink loop")),
        });
        ready(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_cache_uses_the_first_possible_expiry() {
        struct Case {
            name: &'static str,
            revalidate_ms: Option<i64>,
            replace: bool,
            attempt_ms: u64,
            fits: bool,
            first_present: bool,
            next_expiry_ms: u64,
        }
        let cases = [
            Case {
                name: "full cache before first expiry",
                revalidate_ms: None,
                replace: false,
                attempt_ms: 999,
                fits: false,
                first_present: true,
                next_expiry_ms: 1000,
            },
            Case {
                name: "first expiry permits admission and keeps later entries",
                revalidate_ms: None,
                replace: false,
                attempt_ms: 1000,
                fits: true,
                first_present: false,
                next_expiry_ms: 1500,
            },
            Case {
                name: "revalidation extends the first entry freshness",
                revalidate_ms: Some(900),
                replace: false,
                attempt_ms: 1000,
                fits: false,
                first_present: true,
                next_expiry_ms: 1500,
            },
            Case {
                name: "a delayed stat can lower the first expiry",
                revalidate_ms: Some(-200),
                replace: false,
                attempt_ms: 800,
                fits: true,
                first_present: false,
                next_expiry_ms: 1500,
            },
            Case {
                name: "same size replacement keeps the capacity accounting",
                revalidate_ms: None,
                replace: true,
                attempt_ms: 1000,
                fits: false,
                first_present: true,
                next_expiry_ms: 1500,
            },
        ];
        let anchor = Instant::now() + TTL;
        let body = Bytes::from(vec![b'a'; MAX_FILE as usize]);
        let replacement = Bytes::from(vec![b'b'; MAX_FILE as usize]);
        let meta = CachedMeta {
            is_dir: false,
            modified: Some(UNIX_EPOCH),
            len: MAX_FILE,
            dev: 0,
            ino: 0,
        };
        for case in cases {
            let mut store = Store::default();
            for index in 0..63 {
                let checked = if index == 0 {
                    anchor
                } else {
                    anchor + Duration::from_millis(500)
                };
                store.put(
                    PathBuf::from(format!("f{index:02}.bin")),
                    body.clone(),
                    meta,
                    checked,
                );
            }
            let first = Path::new("f00.bin");
            let other = Path::new("f01.bin");
            let incoming = Path::new("next.bin");
            assert!(
                !store.make_room(incoming, MAX_FILE, anchor + Duration::from_millis(700)),
                "{}",
                case.name
            );
            assert_eq!(store.next_expiry, Some(anchor + TTL), "{}", case.name);
            if let Some(offset) = case.revalidate_ms {
                let checked = if offset < 0 {
                    anchor - Duration::from_millis(offset.unsigned_abs())
                } else {
                    anchor + Duration::from_millis(offset as u64)
                };
                store.revalidate(first, &meta, checked);
            }
            if case.replace {
                store.put(
                    first.to_path_buf(),
                    replacement.clone(),
                    meta,
                    anchor + Duration::from_millis(800),
                );
            }
            let now = anchor + Duration::from_millis(case.attempt_ms);
            assert_eq!(
                store.make_room(incoming, MAX_FILE, now),
                case.fits,
                "{}",
                case.name
            );
            assert_eq!(
                store.map.contains_key(first),
                case.first_present,
                "{}",
                case.name
            );
            assert_eq!(store.map[other].body, body, "{}", case.name);
            assert_eq!(
                store.next_expiry,
                Some(anchor + Duration::from_millis(case.next_expiry_ms)),
                "{}",
                case.name
            );
            if case.first_present {
                assert_eq!(
                    &store.map[first].body,
                    if case.replace { &replacement } else { &body },
                    "{}",
                    case.name
                );
            }
            if case.fits {
                store.put(incoming.to_path_buf(), body.clone(), meta, now);
                assert_eq!(store.map[incoming].body, body, "{}", case.name);
            }
            assert!(store.bytes <= MAX_TOTAL, "{}", case.name);
            assert_eq!(
                store.bytes,
                store
                    .map
                    .iter()
                    .map(|(path, entry)| Store::footprint(path, entry.body.len()))
                    .sum::<usize>(),
                "{}",
                case.name
            );
        }
    }

    /// httpdate formats a time from the epoch up to the end of year 9999 and panics outside
    /// that range. https://docs.rs/httpdate/1.0.3/src/httpdate/date.rs.html#47-57
    #[test]
    fn modified_gives_only_a_time_that_an_http_date_holds() {
        struct Case {
            name: &'static str,
            modified: Option<SystemTime>,
            served: Option<SystemTime>,
        }
        let last_second_of_9999 = UNIX_EPOCH + Duration::from_secs(253_402_300_799);
        let cases = [
            Case {
                name: "epoch",
                modified: Some(UNIX_EPOCH),
                served: Some(UNIX_EPOCH),
            },
            Case {
                name: "last second of 9999",
                modified: Some(last_second_of_9999),
                served: Some(last_second_of_9999),
            },
            Case {
                name: "year 10000",
                modified: Some(UNIX_EPOCH + Duration::from_secs(253_402_300_800)),
                served: None,
            },
            Case {
                name: "one second before epoch",
                modified: Some(UNIX_EPOCH - Duration::from_secs(1)),
                served: None,
            },
            Case {
                name: "absent",
                modified: None,
                served: None,
            },
        ];
        for case in cases {
            let meta = CachedMeta {
                is_dir: false,
                modified: case.modified,
                len: 1,
                dev: 0,
                ino: 0,
            };
            assert_eq!(meta.modified().ok(), case.served, "{}", case.name);
        }
    }

    #[test]
    fn from_vfs_handles_out_of_range_mtime() {
        struct Case {
            name: &'static str,
            mtime: u64,
            want: Option<SystemTime>,
        }
        let cases = [
            Case {
                name: "valid epoch timestamp",
                mtime: 1_700_000_000,
                want: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            },
            Case {
                name: "u64 max overflows SystemTime cleanly",
                mtime: u64::MAX,
                want: None,
            },
        ];
        for case in cases {
            let meta = CachedMeta::from_vfs(rapira_bundle::VfsMeta {
                is_dir: false,
                is_symlink: false,
                size: 10,
                mode: 0o644,
                mtime: case.mtime,
                ino: 2,
            });
            assert_eq!(meta.modified, case.want, "{}", case.name);
        }
    }

    #[test]
    fn lookup_distinguishes_fresh_stale_and_absent() {
        #[derive(Debug, PartialEq, Eq)]
        enum State {
            Fresh,
            Stale,
            Absent,
        }
        struct Case {
            name: &'static str,
            path: &'static str,
            elapsed_ms: u64,
            want: State,
        }
        let anchor = Instant::now();
        let mut store = Store::default();
        store.put(
            PathBuf::from("app.css"),
            Bytes::from_static(b"body{}"),
            CachedMeta {
                is_dir: false,
                modified: Some(UNIX_EPOCH),
                len: 6,
                dev: 0,
                ino: 1,
            },
            anchor,
        );
        let cases = [
            Case {
                name: "resident entry within ttl is fresh",
                path: "app.css",
                elapsed_ms: 999,
                want: State::Fresh,
            },
            Case {
                name: "resident entry at ttl boundary is stale",
                path: "app.css",
                elapsed_ms: 1000,
                want: State::Stale,
            },
            Case {
                name: "missing path is absent",
                path: "missing.css",
                elapsed_ms: 0,
                want: State::Absent,
            },
        ];
        for case in cases {
            let got = match store.lookup(
                Path::new(case.path),
                anchor + Duration::from_millis(case.elapsed_ms),
            ) {
                Lookup::Fresh(_) => State::Fresh,
                Lookup::Stale => State::Stale,
                Lookup::Absent => State::Absent,
            };
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn fresh_root_requires_matching_identity_and_ttl() {
        struct Case {
            name: &'static str,
            cached: Option<&'static str>,
            dev: u64,
            ino: u64,
            elapsed_ms: u64,
            want: Option<&'static str>,
        }
        let anchor = Instant::now();
        let cases = [
            Case {
                name: "empty root cache returns none",
                cached: None,
                dev: 1,
                ino: 100,
                elapsed_ms: 0,
                want: None,
            },
            Case {
                name: "matching identity within ttl is fresh",
                cached: Some("/srv/releases/r1"),
                dev: 1,
                ino: 100,
                elapsed_ms: 999,
                want: Some("/srv/releases/r1"),
            },
            Case {
                name: "different device invalidates cached root",
                cached: Some("/srv/releases/r1"),
                dev: 2,
                ino: 100,
                elapsed_ms: 0,
                want: None,
            },
            Case {
                name: "different inode invalidates cached root",
                cached: Some("/srv/releases/r1"),
                dev: 1,
                ino: 200,
                elapsed_ms: 0,
                want: None,
            },
            Case {
                name: "matching identity at ttl boundary is expired",
                cached: Some("/srv/releases/r1"),
                dev: 1,
                ino: 100,
                elapsed_ms: 1000,
                want: None,
            },
        ];
        for case in cases {
            let store = Store {
                canon_root: case.cached.map(|p| CachedRoot {
                    path: Arc::from(Path::new(p)),
                    dev: 1,
                    ino: 100,
                    checked: anchor,
                }),
                ..Store::default()
            };
            let got = store.fresh_root(
                case.dev,
                case.ino,
                anchor + Duration::from_millis(case.elapsed_ms),
            );
            assert_eq!(got.as_deref(), case.want.map(Path::new), "{}", case.name);
        }
    }
}
