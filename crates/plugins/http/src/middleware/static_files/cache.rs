//! The cache holds the bytes and validators of each small file for one second.
//! Disk streams have no strong ETag. The server would have to read them twice.
//! Blocking filesystem checks run on the blocking thread pool.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use bytes::Bytes;
use http::HeaderValue;
use httpdate::HttpDate;
use sha2::{Digest, Sha256};

/// The server streams larger files from disk.
pub(super) const MAX_FILE: u64 = 256 * 1024;
/// The memory limit of the shared cache.
const MAX_TOTAL: usize = 16 * 1024 * 1024;
/// The first request after this interval checks the file metadata again.
const TTL: Duration = Duration::from_secs(1);
/// The cache adds this value to the size of each entry. It covers the entry and the map slot.
/// The bodies alone understate the memory of a root that holds many small files.
const ENTRY_OVERHEAD: usize = 256;

pub(super) fn mime_for(path: &Path) -> HeaderValue {
    let raw = mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream");
    HeaderValue::from_static(raw)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ChangeTime {
    secs: i64,
    nsec: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CachedMeta {
    changed: ChangeTime,
    modified: Option<SystemTime>,
    pub len: u64,
    dev: u64,
    ino: u64,
}

impl CachedMeta {
    fn new(meta: &std::fs::Metadata) -> Self {
        Self {
            changed: ChangeTime {
                secs: meta.ctime(),
                nsec: meta.ctime_nsec(),
            },
            modified: meta.modified().ok(),
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    fn from_vfs(meta: rapira_bundle::VfsMeta) -> Self {
        Self {
            changed: ChangeTime { secs: 0, nsec: 0 },
            modified: UNIX_EPOCH.checked_add(Duration::from_secs(meta.mtime)),
            len: meta.size,
            dev: 0,
            ino: meta.ino,
        }
    }

    /// httpdate accepts years 1970 through 9999.
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified.filter(|t| {
            t.duration_since(UNIX_EPOCH)
                .is_ok_and(|d| d.as_secs() < 253_402_300_800)
        })
    }

    fn last_modified_header(&self) -> Option<HeaderValue> {
        self.modified().map(|time| {
            HeaderValue::from_str(&HttpDate::from(time).to_string()).expect("HTTP date")
        })
    }
}

pub(super) enum FileBody {
    Memory(Bytes),
    Disk(Box<tokio::fs::File>),
}

pub(super) struct CachedFile {
    pub meta: CachedMeta,
    pub mime: HeaderValue,
    pub etag: Option<HeaderValue>,
    pub last_modified: Option<HeaderValue>,
    pub body: FileBody,
}

struct Entry {
    body: Bytes,
    meta: CachedMeta,
    mime: HeaderValue,
    etag: Option<HeaderValue>,
    last_modified: Option<HeaderValue>,
    checked: Instant,
    referenced: AtomicBool,
    slot: usize,
}

impl Entry {
    fn mark_referenced(&self) {
        if !self.referenced.load(Ordering::Relaxed) {
            self.referenced.store(true, Ordering::Relaxed);
        }
    }

    fn file(&self) -> CachedFile {
        CachedFile {
            meta: self.meta,
            mime: self.mime.clone(),
            etag: self.etag.clone(),
            last_modified: self.last_modified.clone(),
            body: FileBody::Memory(self.body.clone()),
        }
    }
}

struct CachedRoot {
    path: Arc<Path>,
    dev: u64,
    ino: u64,
    checked: Instant,
}

#[derive(Default)]
struct Store {
    map: HashMap<Arc<Path>, Entry>,
    slots: Vec<Option<Arc<Path>>>,
    free: Vec<usize>,
    hand: usize,
    bytes: usize,
    /// No resident entry can expire before this time.
    next_expiry: Option<Instant>,
    /// Last canonical path and inode identity of the static root.
    canon_root: Option<CachedRoot>,
}

enum Lookup<'a> {
    Fresh(&'a Entry),
    Stale(&'a Entry),
    Absent,
}

impl Store {
    fn lookup(&self, path: &Path, now: Instant) -> Lookup<'_> {
        match self.map.get(path) {
            Some(entry) if now.duration_since(entry.checked) < TTL => Lookup::Fresh(entry),
            Some(entry) => Lookup::Stale(entry),
            None => Lookup::Absent,
        }
    }

    fn fresh_root(&self, dev: u64, ino: u64, now: Instant) -> Option<Arc<Path>> {
        self.canon_root
            .as_ref()
            .filter(|r| r.dev == dev && r.ino == ino && now.duration_since(r.checked) < TTL)
            .map(|r| Arc::clone(&r.path))
    }

    fn remove_slot(&mut self, slot: usize) {
        if let Some(key) = self.slots[slot].take() {
            self.free.push(slot);
            if let Some(entry) = self.map.remove(&key) {
                self.bytes -= Self::footprint(&key, entry.body.len());
            }
        }
    }

    fn compact_slots(&mut self) {
        if self.slots.len() <= 64 || self.map.len() * 4 >= self.slots.len() {
            return;
        }
        self.slots.retain(Option::is_some);
        for (idx, key) in self.slots.iter().enumerate() {
            let key = key.as_ref().expect("retained Some slot");
            self.map.get_mut(key).expect("slot and map match").slot = idx;
        }
        self.free.clear();
        if self.hand >= self.slots.len() {
            self.hand = 0;
        }
    }

    fn take(&mut self, path: &Path) {
        if let Some(slot) = self.map.get(path).map(|e| e.slot) {
            self.remove_slot(slot);
        }
    }

    fn footprint(path: &Path, body: usize) -> usize {
        body + path.as_os_str().len() + ENTRY_OVERHEAD
    }

    /// Equal paths can have different lengths, for example `a/b` and `a//b`.
    fn fits(&self, path: &Path, body: u64) -> bool {
        let reclaimed = self
            .map
            .get_key_value(path)
            .map_or(0, |(stored, e)| Self::footprint(stored, e.body.len()));
        self.bytes - reclaimed + Self::footprint(path, body as usize) <= MAX_TOTAL
    }

    /// Removes every entry that no stat or fill confirmed in the last second.
    fn drop_expired(&mut self, now: Instant) {
        let mut oldest: Option<Instant> = None;
        for slot in 0..self.slots.len() {
            let Some(key) = self.slots[slot].as_ref() else {
                continue;
            };
            let checked = self.map[key].checked;
            if now.duration_since(checked) >= TTL {
                self.remove_slot(slot);
            } else {
                oldest = Some(oldest.map_or(checked, |o| o.min(checked)));
            }
        }
        self.next_expiry = oldest.map(|o| o + TTL);
        self.compact_slots();
    }

    /// Evicts one entry using CLOCK replacement, preferring expired entries over referenced ones.
    fn evict_one(&mut self, now: Instant) -> bool {
        if self.map.is_empty() {
            return false;
        }
        let len = self.slots.len();
        loop {
            if self.hand >= len {
                self.hand = 0;
            }
            let slot = self.hand;
            self.hand = (slot + 1) % len;
            let Some(key) = self.slots[slot].as_ref() else {
                continue;
            };
            let entry = self.map.get_mut(key).expect("slot and map match");
            let expired = now.duration_since(entry.checked) >= TTL;
            let referenced = entry.referenced.get_mut();
            if expired || !*referenced {
                self.remove_slot(slot);
                return true;
            }
            *referenced = false;
        }
    }

    /// Clears expired entries first, then runs bounded CLOCK eviction until the new entry fits.
    fn make_room(&mut self, path: &Path, body: u64, now: Instant) -> bool {
        if Self::footprint(path, body as usize) > MAX_TOTAL {
            return false;
        }
        if self.fits(path, body) {
            return true;
        }
        if self.next_expiry.is_none_or(|expiry| now >= expiry) {
            self.drop_expired(now);
            if self.fits(path, body) {
                return true;
            }
        }
        while !self.fits(path, body) {
            if !self.evict_one(now) {
                self.compact_slots();
                return false;
            }
        }
        self.compact_slots();
        true
    }

    /// Refreshes an entry that still matches the file. Removes an entry that does not match.
    /// A path with no entry stays out of the map until a load fills it.
    fn revalidate(&mut self, path: &Path, meta: &CachedMeta, now: Instant) -> Option<CachedFile> {
        match self.map.get_mut(path) {
            Some(entry) if &entry.meta == meta => {
                entry.checked = now;
                *entry.referenced.get_mut() = true;
                self.next_expiry = Some(self.next_expiry.map_or(now + TTL, |e| e.min(now + TTL)));
                Some(entry.file())
            }
            Some(_) => {
                self.take(path);
                None
            }
            None => None,
        }
    }

    /// Inserts or replaces an entry after making room with expiry sweep and CLOCK eviction.
    fn put(&mut self, path: PathBuf, file: &CachedFile, body: Bytes, now: Instant) {
        if !self.make_room(&path, body.len() as u64, now) {
            return;
        }
        self.take(&path);
        let key: Arc<Path> = Arc::from(path.as_path());
        let slot = match self.free.pop() {
            Some(idx) => {
                self.slots[idx] = Some(Arc::clone(&key));
                idx
            }
            None => {
                let idx = self.slots.len();
                self.slots.push(Some(Arc::clone(&key)));
                idx
            }
        };
        self.bytes += Self::footprint(&key, body.len());
        self.next_expiry = Some(self.next_expiry.map_or(now + TTL, |e| e.min(now + TTL)));
        self.map.insert(
            key,
            Entry {
                body,
                meta: file.meta,
                mime: file.mime.clone(),
                etag: file.etag.clone(),
                last_modified: file.last_modified.clone(),
                checked: now,
                referenced: AtomicBool::new(false),
                slot,
            },
        );
    }
}

/// Apply the same checks to the decoded URL and the canonical target.
pub(super) fn is_allowed_target(rel: &Path, forbid: &[String]) -> bool {
    let Some(file) = rel.file_name().map(OsStr::as_bytes) else {
        return false;
    };
    if rel
        .as_os_str()
        .as_bytes()
        .split(|&b| b == b'/')
        .any(|s| s.starts_with(b"."))
    {
        return false;
    }
    !forbid.iter().any(|ext| {
        let start = file.len().saturating_sub(ext.len());
        file[start..].eq_ignore_ascii_case(ext.as_bytes())
    })
}

enum DiskOutcome {
    Unchanged(CachedMeta),
    Loaded(CachedFile),
    Stream(CachedFile),
}

struct DiskProbe {
    rel: PathBuf,
    result: io::Result<DiskOutcome>,
}

/// The critical section contains only map operations and integer arithmetic. A poisoned
/// lock therefore cannot mean that the store is in a bad state.
fn read_store(store: &RwLock<Store>) -> RwLockReadGuard<'_, Store> {
    store.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_store(store: &RwLock<Store>) -> RwLockWriteGuard<'_, Store> {
    store.write().unwrap_or_else(PoisonError::into_inner)
}

/// Resolves `path` canonically and checks that it stays inside the canonical static root
/// without dot-segments or forbidden suffixes. Reuses the cached canonical root when the
/// root `(dev, ino)` still matches within `TTL` and refreshes it on identity or prefix
/// mismatch so atomic symlink deploys and rollbacks take effect immediately.
fn resolve_allowed(
    store: &RwLock<Store>,
    root_dir: &Path,
    forbid: &[String],
    path: &Path,
    now: Instant,
) -> io::Result<PathBuf> {
    let canon_target = std::fs::canonicalize(path)?;
    let Ok(root_meta) = std::fs::metadata(root_dir) else {
        if read_store(store).canon_root.is_some() {
            write_store(store).canon_root = None;
        }
        return Err(io::Error::from(io::ErrorKind::NotFound));
    };
    let cached = read_store(store).fresh_root(root_meta.dev(), root_meta.ino(), now);
    let root = match cached {
        Some(root) if canon_target.starts_with(root.as_ref()) => root,
        old => {
            let Ok(fresh) = std::fs::canonicalize(root_dir) else {
                write_store(store).canon_root = None;
                return Err(io::Error::from(io::ErrorKind::NotFound));
            };
            let Ok(fresh_meta) = std::fs::metadata(&fresh) else {
                write_store(store).canon_root = None;
                return Err(io::Error::from(io::ErrorKind::NotFound));
            };
            let fresh: Arc<Path> = Arc::from(fresh.as_path());
            if old.as_deref() != Some(fresh.as_ref()) {
                write_store(store).canon_root = Some(CachedRoot {
                    path: Arc::clone(&fresh),
                    dev: fresh_meta.dev(),
                    ino: fresh_meta.ino(),
                    checked: now,
                });
            }
            fresh
        }
    };
    let Ok(rel) = canon_target.strip_prefix(root.as_ref()) else {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    };
    if !is_allowed_target(rel, forbid) {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    Ok(canon_target)
}

fn stream_file(file: std::fs::File, meta: CachedMeta, mime: HeaderValue) -> CachedFile {
    CachedFile {
        body: FileBody::Disk(Box::new(tokio::fs::File::from_std(file))),
        last_modified: meta.last_modified_header(),
        meta,
        mime,
        etag: None,
    }
}

/// Checks metadata before opening a file on stale revalidation, and loads small files on the same blocking task.
fn probe_disk(
    store: &RwLock<Store>,
    root_dir: &Path,
    forbid: &[String],
    rel: &Path,
    stale_meta: Option<CachedMeta>,
    now: Instant,
) -> io::Result<DiskOutcome> {
    let full_path = root_dir.join(rel);
    if !std::fs::metadata(&full_path)?.is_file() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let canon = resolve_allowed(store, root_dir, forbid, &full_path, now)?;
    if let Some(prev) = stale_meta {
        let stat = std::fs::metadata(&canon)?;
        if !stat.is_file() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let current = CachedMeta::new(&stat);
        if current == prev {
            return Ok(DiskOutcome::Unchanged(current));
        }
    }
    let mut file = std::fs::File::open(&canon)?;
    let meta_raw = file.metadata()?;
    if !meta_raw.is_file() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let meta = CachedMeta::new(&meta_raw);
    let mime = mime_for(rel);
    if meta.len > MAX_FILE {
        return Ok(DiskOutcome::Stream(stream_file(file, meta, mime)));
    }
    let mut buf = Vec::with_capacity(meta.len as usize + 1);
    // Bound the read if the file grows. Stream a file that changed during the read.
    (&file).take(meta.len + 1).read_to_end(&mut buf)?;
    let reread = CachedMeta::new(&file.metadata()?);
    if reread != meta || buf.len() as u64 != meta.len {
        file.rewind()?;
        return Ok(DiskOutcome::Stream(stream_file(file, reread, mime)));
    }
    let last_modified = meta.last_modified_header();
    let etag = last_modified.as_ref().map(|_| {
        let hash = STANDARD_NO_PAD.encode(Sha256::digest(&buf));
        HeaderValue::from_str(&format!(r#""{hash}""#)).expect("base64 ETag")
    });
    Ok(DiskOutcome::Loaded(CachedFile {
        body: FileBody::Memory(Bytes::from(buf)),
        meta,
        mime,
        etag,
        last_modified,
    }))
}

pub(super) enum SyncLookup {
    Fresh(CachedFile),
    Miss(Option<CachedMeta>),
}

pub(crate) struct CachingBackend {
    store: Arc<RwLock<Store>>,
    root: Arc<Path>,
    forbid: Arc<[String]>,
}

impl CachingBackend {
    pub(crate) fn new(root: Arc<Path>, forbid: Arc<[String]>) -> Self {
        Self {
            store: Arc::new(RwLock::new(Store::default())),
            root,
            forbid,
        }
    }

    pub(super) fn lookup(&self, rel: &Path) -> SyncLookup {
        let now = Instant::now();
        let store = read_store(&self.store);
        match store.lookup(rel, now) {
            Lookup::Fresh(entry) => {
                entry.mark_referenced();
                SyncLookup::Fresh(entry.file())
            }
            Lookup::Stale(entry) => SyncLookup::Miss(Some(entry.meta)),
            Lookup::Absent => SyncLookup::Miss(None),
        }
    }

    pub(super) async fn open(
        &self,
        mut rel: PathBuf,
        mut stale_meta: Option<CachedMeta>,
    ) -> io::Result<CachedFile> {
        loop {
            let store = Arc::clone(&self.store);
            let root = Arc::clone(&self.root);
            let forbid = Arc::clone(&self.forbid);
            let now = Instant::now();
            let DiskProbe {
                rel: returned_rel,
                result,
            } = tokio::task::spawn_blocking(move || {
                let result = probe_disk(&store, &root, &forbid, &rel, stale_meta, now);
                DiskProbe { rel, result }
            })
            .await
            .map_err(io::Error::other)?;
            rel = returned_rel;

            match result {
                Ok(DiskOutcome::Unchanged(meta)) => {
                    if let Some(file) = write_store(&self.store).revalidate(&rel, &meta, now) {
                        return Ok(file);
                    }
                    stale_meta = None;
                }
                Ok(DiskOutcome::Loaded(file)) => {
                    if let FileBody::Memory(body) = &file.body {
                        write_store(&self.store).put(rel, &file, body.clone(), Instant::now());
                    }
                    return Ok(file);
                }
                Ok(DiskOutcome::Stream(file)) => {
                    if stale_meta.is_some() {
                        write_store(&self.store).take(&rel);
                    }
                    return Ok(file);
                }
                Err(err) => {
                    if stale_meta.is_some() {
                        write_store(&self.store).take(&rel);
                    }
                    return Err(err);
                }
            }
        }
    }
}

pub(crate) struct VfsBackend {
    vfs: &'static rapira_bundle::Vfs,
    canon_root: Option<&'static str>,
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
                Some(canonical)
            }
            _ => None,
        });
        Self {
            vfs,
            canon_root,
            forbid,
        }
    }

    fn lookup_allowed(&self, rel: &str) -> io::Result<&'static rapira_bundle::VfsNode> {
        let Some(canon_root) = self.canon_root else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let mut stack = [0u8; 512];
        let mut heap = String::new();
        let total = canon_root.len() + 1 + rel.len();
        let full = if total <= stack.len() {
            stack[..canon_root.len()].copy_from_slice(canon_root.as_bytes());
            stack[canon_root.len()] = b'/';
            stack[canon_root.len() + 1..total].copy_from_slice(rel.as_bytes());
            std::str::from_utf8(&stack[..total]).expect("utf8 path")
        } else {
            heap.reserve(total);
            heap.push_str(canon_root);
            heap.push('/');
            heap.push_str(rel);
            heap.as_str()
        };
        let (canonical, node) = match self.vfs.lookup(full, None, true) {
            rapira_bundle::VfsLookup::Found { canonical, node } => (canonical, node),
            rapira_bundle::VfsLookup::Loop => return Err(io::Error::other("symlink loop")),
            rapira_bundle::VfsLookup::Outside | rapira_bundle::VfsLookup::NotFound => {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
        };
        let Ok(canon_rel) = Path::new(canonical).strip_prefix(Path::new(canon_root)) else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        if !is_allowed_target(canon_rel, &self.forbid) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(node)
    }

    pub(super) fn open(&self, rel: &str) -> io::Result<CachedFile> {
        let rapira_bundle::VfsNode::File { data, meta } = self.lookup_allowed(rel)? else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let meta = CachedMeta::from_vfs(*meta);
        let last_modified = meta.last_modified_header();
        // A bundle identifies the immutable payload. Each file has a unique inode in it.
        let etag = last_modified.as_ref().map(|_| {
            let tag = format!(r#""{}-{:x}""#, self.vfs.bundle_id(), meta.ino);
            HeaderValue::from_str(&tag).expect("bundle digest and inode")
        });
        Ok(CachedFile {
            body: FileBody::Memory(data.clone()),
            meta,
            mime: mime_for(Path::new(rel)),
            etag,
            last_modified,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_file(body: Bytes, meta: CachedMeta) -> CachedFile {
        CachedFile {
            meta,
            mime: HeaderValue::from_static("text/css"),
            etag: None,
            last_modified: None,
            body: FileBody::Memory(body),
        }
    }

    fn assert_store_invariants(store: &Store, label: &str) {
        assert!(store.bytes <= MAX_TOTAL, "{label}: bytes exceeded cap");
        let sum: usize = store
            .map
            .iter()
            .map(|(path, entry)| Store::footprint(path, entry.body.len()))
            .sum();
        assert_eq!(store.bytes, sum, "{label}: byte sum mismatch");
        let mut occupied = 0usize;
        for (idx, slot) in store.slots.iter().enumerate() {
            if let Some(key) = slot {
                occupied += 1;
                let entry = store.map.get(key).expect("slot key exists in map");
                assert_eq!(entry.slot, idx, "{label}: slot index mismatch");
            }
        }
        assert_eq!(occupied, store.map.len(), "{label}: slot count mismatch");
    }

    #[test]
    fn equivalent_paths_release_the_space_of_the_stored_name() {
        let short = Path::new("css/app.css");
        let long = Path::new("css//app.css");
        let now = Instant::now();
        let mut store = Store::default();
        // Fill each slot with the same number of bytes, including its name.
        let len = MAX_FILE - (ENTRY_OVERHEAD + short.as_os_str().len()) as u64;
        let meta = CachedMeta {
            changed: ChangeTime { secs: 0, nsec: 0 },
            modified: Some(UNIX_EPOCH),
            len,
            dev: 0,
            ino: 1,
        };
        let body = Bytes::from(vec![b'x'; len as usize]);
        let file = test_file(body.clone(), meta);
        for i in 1..MAX_TOTAL / MAX_FILE as usize {
            let path = PathBuf::from(format!("css/f{i:02}.css"));
            store.put(path, &file, body.clone(), now);
        }
        store.put(short.into(), &file, body.clone(), now);
        assert!(!store.fits(long, len));
        assert!(store.fits(long, len - 1));
        let smaller = CachedMeta {
            len: len - 1,
            ..meta
        };
        let smaller_file = test_file(body.slice(1..), smaller);
        store.put(long.into(), &smaller_file, body.slice(1..), now);
        assert!(store.fits(short, len));
        store.put(short.into(), &file, body, now);
        let changed = CachedMeta { ino: 2, ..meta };
        assert!(store.revalidate(long, &changed, now + TTL).is_none());
        let next = Path::new("css/new.css");
        assert!(store.fits(next, len));
        assert!(!store.fits(next, len + 1));
        assert_store_invariants(&store, "equivalent paths");
    }

    #[test]
    fn clock_eviction_prefers_expired_then_unreferenced_entries() {
        enum RefPattern {
            None,
            FirstOnly,
            All,
        }
        struct Case {
            name: &'static str,
            refs: RefPattern,
            attempt_ms: u64,
            want_first_present: bool,
            want_second_present: bool,
        }
        let cases = [
            Case {
                name: "full cache of fresh unreferenced entries evicts oldest slot to admit new entry",
                refs: RefPattern::None,
                attempt_ms: 700,
                want_first_present: false,
                want_second_present: true,
            },
            Case {
                name: "referenced hot entry survives CLOCK eviction over unreferenced cold entry",
                refs: RefPattern::FirstOnly,
                attempt_ms: 700,
                want_first_present: true,
                want_second_present: false,
            },
            Case {
                name: "expired entry is evicted before fresh entries even if previously referenced",
                refs: RefPattern::FirstOnly,
                attempt_ms: 1000,
                want_first_present: false,
                want_second_present: true,
            },
            Case {
                name: "all referenced entries clear their reference bits and evict the first slot on the second pass",
                refs: RefPattern::All,
                attempt_ms: 700,
                want_first_present: false,
                want_second_present: true,
            },
        ];

        let anchor = Instant::now() + TTL;
        let body = Bytes::from(vec![b'a'; MAX_FILE as usize]);
        let meta = CachedMeta {
            changed: ChangeTime { secs: 0, nsec: 0 },
            modified: Some(UNIX_EPOCH),
            len: MAX_FILE,
            dev: 0,
            ino: 0,
        };
        let file = test_file(body.clone(), meta);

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
                    &file,
                    body.clone(),
                    checked,
                );
            }
            let first = Path::new("f00.bin");
            let second = Path::new("f01.bin");
            let incoming = Path::new("next.bin");

            match case.refs {
                RefPattern::None => {}
                RefPattern::FirstOnly => {
                    if let Lookup::Fresh(entry) =
                        store.lookup(first, anchor + Duration::from_millis(200))
                    {
                        entry.mark_referenced();
                    }
                }
                RefPattern::All => {
                    for entry in store.map.values() {
                        entry.mark_referenced();
                    }
                }
            }

            let now = anchor + Duration::from_millis(case.attempt_ms);
            store.put(incoming.to_path_buf(), &file, body.clone(), now);

            assert!(
                store.map.contains_key(incoming),
                "{}: incoming entry must be admitted",
                case.name
            );
            assert_eq!(
                store.map.contains_key(first),
                case.want_first_present,
                "{}: first entry presence",
                case.name
            );
            assert_eq!(
                store.map.contains_key(second),
                case.want_second_present,
                "{}: second entry presence",
                case.name
            );
            if case.want_first_present {
                assert!(
                    !*store
                        .map
                        .get_mut(first)
                        .expect("first present")
                        .referenced
                        .get_mut(),
                    "{}: surviving referenced entry clears reference bit",
                    case.name
                );
            }
            assert_store_invariants(&store, case.name);
        }
    }

    #[test]
    fn slot_compaction_preserves_remaining_entries_after_mass_expiry() {
        let anchor = Instant::now();
        let body = Bytes::from_static(b"x");
        let meta = CachedMeta {
            changed: ChangeTime { secs: 0, nsec: 0 },
            modified: Some(UNIX_EPOCH),
            len: 1,
            dev: 0,
            ino: 1,
        };
        let file = test_file(body.clone(), meta);
        let mut store = Store::default();
        for i in 0..80 {
            let checked = if i < 75 {
                anchor
            } else {
                anchor + Duration::from_millis(800)
            };
            store.put(
                PathBuf::from(format!("f{i:02}.css")),
                &file,
                body.clone(),
                checked,
            );
        }
        store.drop_expired(anchor + TTL);
        assert_eq!(store.map.len(), 5);
        assert_eq!(store.slots.len(), 5);
        assert!(store.free.is_empty());
        assert_store_invariants(&store, "post compaction");
    }

    #[test]
    fn clock_eviction_compacts_sparse_slots_before_expiry() {
        let anchor = Instant::now();
        let small_len = 32 * 1024;
        let small_body = Bytes::from(vec![b's'; small_len]);
        let small_meta = CachedMeta {
            changed: ChangeTime { secs: 0, nsec: 0 },
            modified: Some(UNIX_EPOCH),
            len: small_len as u64,
            dev: 0,
            ino: 1,
        };
        let small_file = test_file(small_body.clone(), small_meta);
        let mut store = Store::default();
        for i in 0..500 {
            store.put(
                PathBuf::from(format!("s{i:03}.bin")),
                &small_file,
                small_body.clone(),
                anchor,
            );
        }
        assert_eq!(store.map.len(), 500);
        assert_eq!(store.slots.len(), 500);

        let large_body = Bytes::from(vec![b'l'; MAX_FILE as usize]);
        let large_meta = CachedMeta {
            len: MAX_FILE,
            ino: 2,
            ..small_meta
        };
        let large_file = test_file(large_body.clone(), large_meta);
        let now = anchor + Duration::from_millis(100);
        for i in 0..63 {
            store.put(
                PathBuf::from(format!("l{i:02}.bin")),
                &large_file,
                large_body.clone(),
                now,
            );
        }
        assert!(
            store.slots.len() <= store.map.len() * 4,
            "slots stayed sparse after CLOCK eviction: {} slots for {} entries",
            store.slots.len(),
            store.map.len()
        );
        assert_store_invariants(&store, "post clock eviction compaction");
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
                changed: ChangeTime { secs: 0, nsec: 0 },
                modified: case.modified,
                len: 1,
                dev: 0,
                ino: 0,
            };
            assert_eq!(meta.modified(), case.served, "{}", case.name);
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
        let body = Bytes::from_static(b"body{}");
        let file = test_file(
            body.clone(),
            CachedMeta {
                changed: ChangeTime { secs: 0, nsec: 0 },
                modified: Some(UNIX_EPOCH),
                len: 6,
                dev: 0,
                ino: 1,
            },
        );
        store.put(PathBuf::from("app.css"), &file, body, anchor);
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
                Lookup::Stale(_) => State::Stale,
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
