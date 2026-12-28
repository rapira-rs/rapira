use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;

use crate::archive::{Bundle, EntryKind};

const MOUNT_ROOT: &str = "/app";
const MAX_SYMLINK_DEPTH: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VfsMeta {
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mode: u32,
    pub mtime: u64,
    pub ino: u64,
}

/// Directory child entry laid out for direct C indexing from an immutable `Vfs`.
#[repr(C)]
pub struct DirEntry {
    name_ptr: *const u8,
    name_len: usize,
    pub is_dir: bool,
    pub is_symlink: bool,
}

impl DirEntry {
    /// Returns the entry name borrowed from the owning `Vfs`.
    pub fn name(&self) -> &str {
        // SAFETY: `Vfs::from_bundle` initializes `name_ptr` and `name_len` from valid UTF-8
        // slices inside `Vfs::dir_names`, which remains live and immutable while `&self` is held.
        let bytes = unsafe { std::slice::from_raw_parts(self.name_ptr, self.name_len) };
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }
}

impl fmt::Debug for DirEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirEntry")
            .field("name", &self.name())
            .field("is_dir", &self.is_dir)
            .field("is_symlink", &self.is_symlink)
            .finish()
    }
}

impl PartialEq for DirEntry {
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name()
            && self.is_dir == other.is_dir
            && self.is_symlink == other.is_symlink
    }
}

impl Eq for DirEntry {}

#[derive(Debug)]
pub enum VfsNode {
    File {
        data: Bytes,
        meta: VfsMeta,
    },
    Dir {
        meta: VfsMeta,
        entries: Box<[DirEntry]>,
    },
    Symlink {
        target: String,
        meta: VfsMeta,
    },
}

impl VfsNode {
    pub fn meta(&self) -> VfsMeta {
        match self {
            Self::File { meta, .. } | Self::Dir { meta, .. } | Self::Symlink { meta, .. } => *meta,
        }
    }
}

#[derive(Debug)]
pub enum VfsLookup<'a> {
    /// Path lies outside `/app`; the caller falls back to the host filesystem.
    Outside,
    /// Path lies inside `/app`, but no entry exists.
    NotFound,
    /// Path inside `/app` hit a symlink cycle (`ELOOP`).
    Loop,
    /// Path resolved to a virtual entry.
    Found {
        /// Canonical POSIX path starting with `/app`.
        canonical: &'a str,
        node: &'a VfsNode,
    },
}

/// Detailed lookup outcome for the SAPI bridge, reporting where a path exited `/app`.
#[derive(Debug)]
pub enum VfsResolve<'a> {
    /// Path lies outside `/app`. When `host_exit_offset` is `Some(off)`, `raw[off..]` is the
    /// suffix at the host root `/` right after the `..` segment that left `/app`.
    Outside { host_exit_offset: Option<usize> },
    /// Path lies inside `/app`, but no entry exists.
    NotFound,
    /// Path inside `/app` hit a symlink cycle (`ELOOP`).
    Loop,
    /// Path resolved to a virtual entry.
    Found {
        canonical: &'a str,
        node: &'a VfsNode,
    },
}

/// Read-only in-memory virtual filesystem for a verified `Bundle`.
#[derive(Debug)]
pub struct Vfs {
    bundle_id: String,
    config_path: String,
    php_ini_path: Option<String>,
    nodes: HashMap<String, VfsNode>,
    // Backing buffer for all `DirEntry::name_ptr` pointers.
    _dir_names: Arc<[u8]>,
    has_symlinks: bool,
}

// SAFETY: `Vfs` is immutable after construction. Every `DirEntry::name_ptr` points into the
// read-only `_dir_names: Arc<[u8]>` owned by `Vfs`, and `DirEntry` cannot be moved or cloned out
// of `&Vfs`.
unsafe impl Send for Vfs {}
unsafe impl Sync for Vfs {}

fn dir_node(mode: u32, mtime: u64, ino: u64) -> VfsNode {
    VfsNode::Dir {
        meta: VfsMeta {
            is_dir: true,
            is_symlink: false,
            size: 0,
            mode,
            mtime,
            ino,
        },
        entries: Box::new([]),
    }
}

enum WalkMode {
    Strict(ResolveOpts),
    LexicalOpenBasedir,
}

enum WalkResult<'a> {
    Found {
        canonical: &'a str,
        node: &'a VfsNode,
    },
    Outside {
        host_exit_offset: Option<usize>,
    },
    NotFound,
    Loop,
    Lexical(Vec<u8>),
}

#[derive(Clone, Copy)]
struct ResolveOpts {
    must_be_dir: bool,
    follow_last: bool,
    stop_on_mount_exit: bool,
    raw_offset: usize,
    base_prefix_len: usize,
}

impl Vfs {
    /// Builds an indexed in-memory VFS from a decoded `Bundle`.
    pub fn from_bundle(bundle: Bundle) -> Self {
        let Bundle {
            manifest,
            manifest_sha256: bundle_id,
            payload,
        } = bundle;
        let config_path = format!("{MOUNT_ROOT}/{}", manifest.config);
        let php_ini_path = manifest
            .php_ini
            .as_ref()
            .map(|p| format!("{MOUNT_ROOT}/{p}"));

        #[derive(Clone, Copy)]
        struct ChildKind {
            is_dir: bool,
            is_symlink: bool,
        }

        let mut nodes = HashMap::with_capacity(manifest.entries.len() + 1);
        let mut child_maps: HashMap<String, BTreeMap<String, ChildKind>> = HashMap::new();
        let mut has_symlinks = false;

        let root_mtime = manifest.created_at.max(1);
        nodes.insert(MOUNT_ROOT.to_string(), dir_node(0o755, root_mtime, 1));
        child_maps.entry(MOUNT_ROOT.to_string()).or_default();

        let mut next_ino = 2u64;
        let mut alloc_ino = || {
            let ino = next_ino;
            next_ino += 1;
            ino
        };
        for entry in manifest.entries {
            let mtime = entry.mtime.max(1);
            let ino = alloc_ino();
            let is_dir = matches!(entry.kind, EntryKind::Dir);
            let is_symlink = matches!(entry.kind, EntryKind::Symlink { .. });
            has_symlinks |= is_symlink;
            let node = match entry.kind {
                EntryKind::Dir => dir_node(entry.mode, mtime, ino),
                EntryKind::File { offset, size } => {
                    let start =
                        usize::try_from(offset).expect("bundle file offset overflows usize");
                    let len = usize::try_from(size).expect("bundle file size overflows usize");
                    let end = start
                        .checked_add(len)
                        .expect("bundle file slice overflows usize");
                    assert!(
                        end <= payload.len(),
                        "bundle file {:?} slice {start}..{end} exceeds payload length {}",
                        entry.path,
                        payload.len()
                    );
                    VfsNode::File {
                        data: payload.slice(start..end),
                        meta: VfsMeta {
                            is_dir: false,
                            is_symlink: false,
                            size,
                            mode: entry.mode,
                            mtime,
                            ino,
                        },
                    }
                }
                EntryKind::Symlink { target } => {
                    assert!(
                        !target.starts_with('/'),
                        "bundle symlink {:?} target must be relative: {target:?}",
                        entry.path
                    );
                    let size = target.len() as u64;
                    VfsNode::Symlink {
                        target,
                        meta: VfsMeta {
                            is_dir: false,
                            is_symlink: true,
                            size,
                            mode: 0o777,
                            mtime,
                            ino,
                        },
                    }
                }
            };

            let full_path = format!("{MOUNT_ROOT}/{}", entry.path);
            // Register the entry and create any missing parent directories.
            let mut cur = full_path.as_str();
            let mut kind = ChildKind { is_dir, is_symlink };
            while let Some((parent, name)) = cur.rsplit_once('/') {
                child_maps
                    .entry(parent.to_string())
                    .or_default()
                    .insert(name.to_string(), kind);
                if parent == MOUNT_ROOT {
                    break;
                }
                nodes
                    .entry(parent.to_string())
                    .or_insert_with(|| dir_node(0o755, root_mtime, alloc_ino()));
                cur = parent;
                kind = ChildKind {
                    is_dir: true,
                    is_symlink: false,
                };
            }

            if is_dir {
                child_maps.entry(full_path.clone()).or_default();
            }
            nodes.insert(full_path, node);
        }

        // Pack all child names into one immutable Arc<[u8]> so DirEntry pointers stay valid across moves.
        struct PendingEntry {
            offset: usize,
            len: usize,
            kind: ChildKind,
        }
        let total_name_bytes: usize = child_maps
            .values()
            .flat_map(|map| map.keys())
            .map(String::len)
            .sum();
        let mut name_buf = Vec::with_capacity(total_name_bytes);
        let mut pending: Vec<(String, Vec<PendingEntry>)> = Vec::with_capacity(child_maps.len());
        for (dir, map) in child_maps {
            let mut list = Vec::with_capacity(map.len());
            for (name, kind) in map {
                let offset = name_buf.len();
                name_buf.extend_from_slice(name.as_bytes());
                list.push(PendingEntry {
                    offset,
                    len: name.len(),
                    kind,
                });
            }
            pending.push((dir, list));
        }
        let dir_names: Arc<[u8]> = Arc::from(name_buf);
        let base_ptr = dir_names.as_ptr();
        for (dir, list) in pending {
            let entries: Box<[DirEntry]> = list
                .into_iter()
                .map(|item| {
                    // SAFETY: `item.offset + item.len <= dir_names.len()` by construction above.
                    let name_ptr = unsafe { base_ptr.add(item.offset) };
                    DirEntry {
                        name_ptr,
                        name_len: item.len,
                        is_dir: item.kind.is_dir,
                        is_symlink: item.kind.is_symlink,
                    }
                })
                .collect();
            if let Some(VfsNode::Dir { entries: slot, .. }) = nodes.get_mut(&dir) {
                *slot = entries;
            }
        }

        Self {
            bundle_id,
            config_path,
            php_ini_path,
            nodes,
            _dir_names: dir_names,
            has_symlinks,
        }
    }

    pub fn bundle_id(&self) -> &str {
        &self.bundle_id
    }

    pub fn config_path(&self) -> &str {
        &self.config_path
    }

    pub fn php_ini_path(&self) -> Option<&str> {
        self.php_ini_path.as_deref()
    }

    /// Returns `true` when `(raw, cwd)` resolves inside `/app`, even if no entry exists.
    pub fn is_under_mount(&self, raw: &str, cwd: Option<&str>) -> bool {
        !matches!(
            self.lookup_bytes(raw.as_bytes(), cwd.map(str::as_bytes), false),
            VfsLookup::Outside
        )
    }

    /// Checks whether PHP's `open_basedir` list allows `path` inside the virtual namespace,
    /// handling non-UTF-8 paths and skipping non-UTF-8 host entries without failing the whole list.
    pub fn check_open_basedir_bytes(
        &self,
        path: &[u8],
        open_basedir: &[u8],
        cwd: Option<&[u8]>,
    ) -> bool {
        if open_basedir.is_empty() {
            return true;
        }
        match self.lookup_bytes(path, cwd, true) {
            VfsLookup::Found { canonical, .. } => {
                self.check_open_basedir_resolved(canonical.as_bytes(), open_basedir, cwd)
            }
            VfsLookup::Loop => false,
            VfsLookup::NotFound | VfsLookup::Outside => {
                self.check_open_basedir_missing_bytes(path, open_basedir, cwd)
            }
        }
    }

    /// Checks a path that does not resolve to a VFS entry or loop against `open_basedir`.
    pub fn check_open_basedir_missing_bytes(
        &self,
        path: &[u8],
        open_basedir: &[u8],
        cwd: Option<&[u8]>,
    ) -> bool {
        if open_basedir.is_empty() {
            return true;
        }
        let Some(target) = self.resolve_open_basedir_lexical(path, cwd) else {
            return false;
        };
        self.check_open_basedir_resolved(&target, open_basedir, cwd)
    }

    /// Checks an already-resolved target path against PHP's `open_basedir` list without re-resolving the target.
    pub fn check_open_basedir_resolved(
        &self,
        resolved_target: &[u8],
        open_basedir: &[u8],
        cwd: Option<&[u8]>,
    ) -> bool {
        if open_basedir.is_empty() {
            return true;
        }
        for entry in open_basedir.split(|&b| b == b':').filter(|s| !s.is_empty()) {
            let (base, allow_subpath): (Cow<'_, [u8]>, bool) = match self
                .lookup_bytes(entry, cwd, true)
            {
                VfsLookup::Found { canonical, node } => (
                    Cow::Borrowed(canonical.as_bytes()),
                    matches!(node, VfsNode::Dir { .. }) || entry.ends_with(b"/"),
                ),
                VfsLookup::Loop => continue,
                status @ (VfsLookup::NotFound | VfsLookup::Outside) => {
                    if matches!(status, VfsLookup::NotFound) && entry.ends_with(b"/") {
                        let trimmed = trim_trailing_slashes_bytes(entry);
                        if matches!(
                            self.lookup_bytes(trimmed, cwd, true),
                            VfsLookup::Found { node, .. } if !matches!(node, VfsNode::Dir { .. })
                        ) {
                            continue;
                        }
                    }
                    let Some(resolved) = self.resolve_open_basedir_lexical(entry, cwd) else {
                        continue;
                    };
                    (resolved, true)
                }
            };
            if base.as_ref() == b"/" && resolved_target.starts_with(b"/") {
                return true;
            }
            if resolved_target == base.as_ref()
                || (allow_subpath
                    && resolved_target
                        .strip_prefix(base.as_ref())
                        .is_some_and(|rest| rest.starts_with(b"/")))
            {
                return true;
            }
        }
        false
    }

    /// Resolves symlinks (including dangling targets) lexically without repeating `lookup_bytes`.
    fn resolve_open_basedir_lexical<'a>(
        &self,
        path: &'a [u8],
        cwd: Option<&[u8]>,
    ) -> Option<Cow<'a, [u8]>> {
        let stripped = strip_file_scheme_bytes(path)?;
        if stripped.is_empty() {
            return None;
        }
        let trimmed = trim_trailing_slashes_bytes(stripped);
        let candidate = if trimmed.is_empty() && stripped.starts_with(b"/") {
            b"/".as_slice()
        } else {
            trimmed
        };
        if candidate == b"/"
            || (candidate.starts_with(b"/")
                && !is_mount_path_bytes(candidate)
                && !candidate.windows(2).any(|w| w == b"//" || w == b"/."))
        {
            return Some(Cow::Borrowed(candidate));
        }
        let joined = join_path_bytes(stripped, cwd)?;
        match self.walk_bytes(&joined, WalkMode::LexicalOpenBasedir) {
            WalkResult::Lexical(cur) => Some(Cow::Owned(cur)),
            _ => None,
        }
    }

    /// Resolves `raw` component-by-component and follows symlinks before applying `..`.
    pub fn lookup(&self, raw: &str, cwd: Option<&str>, follow_last: bool) -> VfsLookup<'_> {
        self.lookup_bytes(raw.as_bytes(), cwd.map(str::as_bytes), follow_last)
    }

    /// Byte-slice equivalent of `lookup`. Any non-UTF-8 path that enters `/app` returns `VfsLookup::NotFound` instead of escaping to `VfsLookup::Outside`.
    pub fn lookup_bytes(&self, raw: &[u8], cwd: Option<&[u8]>, follow_last: bool) -> VfsLookup<'_> {
        match self.resolve_inner(raw, cwd, follow_last, false) {
            VfsResolve::Outside { .. } => VfsLookup::Outside,
            VfsResolve::NotFound => VfsLookup::NotFound,
            VfsResolve::Loop => VfsLookup::Loop,
            VfsResolve::Found { canonical, node } => VfsLookup::Found { canonical, node },
        }
    }

    /// Resolves `raw` for the SAPI bridge, stopping at the first `..` that exits `/app` to host `/`
    /// so C can resolve host `..` prefixes or forward the host path without re-walking `/app`.
    pub fn resolve_bytes(
        &self,
        raw: &[u8],
        cwd: Option<&[u8]>,
        follow_last: bool,
    ) -> VfsResolve<'_> {
        self.resolve_inner(raw, cwd, follow_last, true)
    }

    /// Resolves `path` in the VFS and maps errors to `io::Error`, returning `None` outside `/app`.
    pub fn lookup_io(&self, path: &Path) -> Option<io::Result<(&str, &VfsNode)>> {
        use std::os::unix::ffi::OsStrExt;
        match self.lookup_bytes(path.as_os_str().as_bytes(), None, true) {
            VfsLookup::Outside => None,
            VfsLookup::NotFound => Some(Err(io::Error::from(io::ErrorKind::NotFound))),
            VfsLookup::Loop => Some(Err(io::Error::other("symlink loop"))),
            VfsLookup::Found { canonical, node } => Some(Ok((canonical, node))),
        }
    }

    fn resolve_inner(
        &self,
        raw: &[u8],
        cwd: Option<&[u8]>,
        follow_last: bool,
        stop_on_mount_exit: bool,
    ) -> VfsResolve<'_> {
        let stripped = if raw.starts_with(b"/") {
            raw
        } else if let Some(path) = strip_file_scheme_bytes(raw) {
            path
        } else {
            return VfsResolve::Outside {
                host_exit_offset: None,
            };
        };
        if stripped.is_empty() {
            return VfsResolve::Outside {
                host_exit_offset: None,
            };
        }
        let raw_offset = raw.len() - stripped.len();
        let must_be_dir = stripped.ends_with(b"/");
        let candidate = if must_be_dir {
            trim_trailing_slashes_bytes(stripped)
        } else {
            stripped
        };
        let mut opts = ResolveOpts {
            must_be_dir,
            follow_last,
            stop_on_mount_exit,
            raw_offset,
            base_prefix_len: 0,
        };

        if stripped.starts_with(b"/") {
            return self.resolve_joined(candidate, opts);
        }

        // A relative name can reach the mount from a host directory through its parents.
        let Some(base) = cwd.filter(|b| b.starts_with(b"/")) else {
            return VfsResolve::Outside {
                host_exit_offset: None,
            };
        };
        if base != b"/"
            && !is_mount_path_bytes(base)
            && !base.starts_with(b"//")
            && !base.windows(2).any(|w| w == b"/.")
            && !stripped.windows(3).any(|w| w == b"../")
        {
            return VfsResolve::Outside {
                host_exit_offset: None,
            };
        }
        let trimmed_base = trim_trailing_slashes_bytes(base);
        opts.base_prefix_len = trimmed_base.len() + 1;
        let total = opts.base_prefix_len + candidate.len();
        if total <= 512 {
            let mut buf = [0u8; 512];
            buf[..trimmed_base.len()].copy_from_slice(trimmed_base);
            buf[trimmed_base.len()] = b'/';
            buf[opts.base_prefix_len..total].copy_from_slice(candidate);
            return self.resolve_joined(&buf[..total], opts);
        }

        let mut joined = Vec::with_capacity(total);
        joined.extend_from_slice(trimmed_base);
        joined.push(b'/');
        joined.extend_from_slice(candidate);
        self.resolve_joined(&joined, opts)
    }

    fn resolve_joined(&self, bytes: &[u8], opts: ResolveOpts) -> VfsResolve<'_> {
        if let Ok(candidate_str) = std::str::from_utf8(bytes) {
            return self.lookup_absolute(candidate_str, opts);
        }
        self.strict_walk(bytes, opts)
    }

    /// The manifest requires directory parents. A matching key is canonical.
    fn lookup_absolute(&self, candidate: &str, opts: ResolveOpts) -> VfsResolve<'_> {
        let walk = || self.strict_walk(candidate.as_bytes(), opts);
        let Some(rest) = strip_mount_prefix(candidate) else {
            // A leading extra slash or a dot component can lead to /app.
            if candidate.starts_with("//") || candidate.as_bytes().windows(2).any(|p| p == b"/.") {
                return walk();
            }
            return VfsResolve::Outside {
                host_exit_offset: None,
            };
        };
        if let Some((canonical, node)) = self.nodes.get_key_value(candidate) {
            return match node {
                VfsNode::File { .. } if opts.must_be_dir => VfsResolve::NotFound,
                VfsNode::Symlink { .. } if opts.follow_last || opts.must_be_dir => walk(),
                _ => VfsResolve::Found { canonical, node },
            };
        }
        // Only a dot, an empty component or a symlink can change a missing key.
        let needs_walk = candidate.as_bytes()[MOUNT_ROOT.len()..]
            .iter()
            .zip(rest.as_bytes())
            .fold(false, |found, (&byte, &next)| {
                found | ((byte == b'/') & matches!(next, b'/' | b'.'))
            });
        if needs_walk {
            return walk();
        }
        if self.has_symlinks {
            for (i, &byte) in rest.as_bytes().iter().enumerate() {
                if byte != b'/' {
                    continue;
                }
                match self.nodes.get(&candidate[..MOUNT_ROOT.len() + 1 + i]) {
                    Some(VfsNode::Dir { .. }) => {}
                    Some(VfsNode::Symlink { .. }) => return walk(),
                    Some(VfsNode::File { .. }) | None => return VfsResolve::NotFound,
                }
            }
        }
        VfsResolve::NotFound
    }

    fn strict_walk(&self, full: &[u8], opts: ResolveOpts) -> VfsResolve<'_> {
        match self.walk_bytes(full, WalkMode::Strict(opts)) {
            WalkResult::Found { canonical, node } => VfsResolve::Found { canonical, node },
            WalkResult::Outside { host_exit_offset } => VfsResolve::Outside { host_exit_offset },
            WalkResult::NotFound => VfsResolve::NotFound,
            WalkResult::Loop => VfsResolve::Loop,
            WalkResult::Lexical(_) => unreachable!("strict walk never returns lexical path"),
        }
    }

    fn walk_bytes(&self, full: &[u8], mode: WalkMode) -> WalkResult<'_> {
        let mut cursor = 0usize;
        let mut target_parts: Vec<&[u8]> = Vec::new();
        let mut cur: Vec<u8> = Vec::with_capacity(full.len());
        let mut hops = 0usize;
        let mut last_exit_offset: Option<usize> = None;

        struct FullSegment<'a> {
            bytes: &'a [u8],
            end: usize,
        }

        let next_full_segment = |pos: &mut usize| -> Option<FullSegment<'_>> {
            while *pos < full.len() && full[*pos] == b'/' {
                *pos += 1;
            }
            if *pos >= full.len() {
                return None;
            }
            let start = *pos;
            while *pos < full.len() && full[*pos] != b'/' {
                *pos += 1;
            }
            Some(FullSegment {
                bytes: &full[start..*pos],
                end: *pos,
            })
        };

        let has_more_full = |pos: usize| full[pos..].iter().any(|&b| b != b'/');

        let mut strict_must_be_dir = match mode {
            WalkMode::Strict(opts) => opts.must_be_dir,
            WalkMode::LexicalOpenBasedir => false,
        };

        loop {
            let (segment, from_symlink, end_pos) = if let Some(part) = target_parts.pop() {
                (part, true, cursor)
            } else if let Some(seg) = next_full_segment(&mut cursor) {
                (seg.bytes, false, seg.end)
            } else {
                break;
            };

            match segment {
                b"." => continue,
                b".." => {
                    let at_mount_root = cur.as_slice() == MOUNT_ROOT.as_bytes();
                    if from_symlink && at_mount_root {
                        return WalkResult::NotFound;
                    }
                    if let Some(slash) = cur.iter().rposition(|&b| b == b'/') {
                        cur.truncate(slash);
                    }
                    if !from_symlink
                        && at_mount_root
                        && let WalkMode::Strict(opts) = mode
                    {
                        let exit_offset = end_pos
                            .checked_sub(opts.base_prefix_len)
                            .map(|rel| opts.raw_offset + rel);
                        last_exit_offset = exit_offset;
                        if opts.stop_on_mount_exit {
                            return WalkResult::Outside {
                                host_exit_offset: exit_offset,
                            };
                        }
                    }
                    continue;
                }
                _ => {}
            }

            let prev_len = cur.len();
            cur.push(b'/');
            cur.extend_from_slice(segment);
            if cur.len() <= MOUNT_ROOT.len() || !is_mount_path_bytes(&cur) {
                continue;
            }

            let is_last = target_parts.is_empty() && !has_more_full(cursor);
            let found = std::str::from_utf8(&cur)
                .ok()
                .and_then(|s| self.nodes.get_key_value(s));

            match mode {
                WalkMode::Strict(opts) => {
                    let Some((canonical, node)) = found else {
                        return WalkResult::NotFound;
                    };
                    match node {
                        VfsNode::Symlink { target, .. }
                            if !is_last || opts.follow_last || strict_must_be_dir =>
                        {
                            hops += 1;
                            if hops > MAX_SYMLINK_DEPTH {
                                return WalkResult::Loop;
                            }
                            if is_last && target.ends_with('/') {
                                strict_must_be_dir = true;
                            }
                            cur.truncate(prev_len);
                            target_parts.extend(
                                target
                                    .as_bytes()
                                    .rsplit(|&b| b == b'/')
                                    .filter(|s| !s.is_empty()),
                            );
                        }
                        VfsNode::File { .. } if !is_last || strict_must_be_dir => {
                            return WalkResult::NotFound;
                        }
                        _ if is_last => return WalkResult::Found { canonical, node },
                        _ => {}
                    }
                }
                WalkMode::LexicalOpenBasedir => {
                    if let Some((_, node)) = found {
                        match node {
                            VfsNode::Symlink { target, .. } => {
                                hops += 1;
                                if hops > MAX_SYMLINK_DEPTH {
                                    return WalkResult::Loop;
                                }
                                cur.truncate(prev_len);
                                target_parts.extend(
                                    target
                                        .as_bytes()
                                        .rsplit(|&b| b == b'/')
                                        .filter(|s| !s.is_empty()),
                                );
                            }
                            VfsNode::File { .. } if !is_last => return WalkResult::NotFound,
                            _ => {}
                        }
                    }
                }
            }
        }

        match mode {
            WalkMode::LexicalOpenBasedir => {
                if cur.is_empty() {
                    cur.push(b'/');
                }
                WalkResult::Lexical(cur)
            }
            WalkMode::Strict(_) => {
                if !is_mount_path_bytes(&cur) {
                    return WalkResult::Outside {
                        host_exit_offset: last_exit_offset,
                    };
                }
                let Ok(cur_str) = std::str::from_utf8(&cur) else {
                    return WalkResult::NotFound;
                };
                match self.nodes.get_key_value(cur_str) {
                    Some((key, node)) => WalkResult::Found {
                        canonical: key.as_str(),
                        node,
                    },
                    None => WalkResult::NotFound,
                }
            }
        }
    }
}

fn is_mount_path_bytes(path: &[u8]) -> bool {
    let root = MOUNT_ROOT.as_bytes();
    path == root || (path.len() > root.len() && path.starts_with(root) && path[root.len()] == b'/')
}

fn trim_trailing_slashes_bytes(mut raw: &[u8]) -> &[u8] {
    while let Some(rest) = raw.strip_suffix(b"/") {
        raw = rest;
    }
    raw
}

fn join_path_bytes<'a>(raw: &'a [u8], cwd: Option<&[u8]>) -> Option<Cow<'a, [u8]>> {
    if raw.starts_with(b"/") {
        return Some(Cow::Borrowed(raw));
    }
    let base = cwd.filter(|c| c.starts_with(b"/"))?;
    let base = trim_trailing_slashes_bytes(base);
    let mut joined = Vec::with_capacity(base.len() + 1 + raw.len());
    joined.extend_from_slice(base);
    joined.push(b'/');
    joined.extend_from_slice(raw);
    Some(Cow::Owned(joined))
}

// PHP accepts an empty authority or localhost for a local file.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/streams/streams.c#L1982-L2010
fn strip_file_scheme_bytes(raw: &[u8]) -> Option<&[u8]> {
    let Some(scheme) = split_scheme_bytes(raw) else {
        return Some(raw);
    };
    if !scheme.eq_ignore_ascii_case(b"file") {
        return None;
    }
    let rest = &raw[scheme.len() + 3..];
    let slash = rest.iter().position(|&b| b == b'/')?;
    (slash == 0 || rest[..slash].eq_ignore_ascii_case(b"localhost")).then_some(&rest[slash..])
}

fn strip_mount_prefix(path: &str) -> Option<&str> {
    path.strip_prefix(MOUNT_ROOT).and_then(|rest| {
        if rest.is_empty() {
            Some("")
        } else {
            rest.strip_prefix('/')
        }
    })
}

/// Extracts a PHP stream wrapper scheme (`scheme://...`) matching `php_stream_locate_url_wrapper`.
/// Scheme must have at least 2 characters in `[A-Za-z0-9+.-]` and must not be `..`.
fn split_scheme_bytes(raw: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while i < raw.len() && (raw[i].is_ascii_alphanumeric() || matches!(raw[i], b'+' | b'-' | b'.'))
    {
        i += 1;
    }
    if i > 1 && raw[i..].starts_with(b"://") && &raw[..i] != b".." {
        Some(&raw[..i])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{Entry, EntryKind, Manifest};

    enum Spec {
        File(&'static str, &'static [u8]),
        Dir(&'static str),
        Link(&'static str, &'static str),
    }

    fn mem_vfs(specs: &[Spec]) -> Vfs {
        let mut payload = Vec::new();
        let mut entries = Vec::with_capacity(specs.len());
        for spec in specs {
            match *spec {
                Spec::File(path, data) => {
                    let offset = payload.len() as u64;
                    payload.extend_from_slice(data);
                    entries.push(Entry {
                        path: path.to_string(),
                        kind: EntryKind::File {
                            offset,
                            size: data.len() as u64,
                        },
                        mode: 0o644,
                        mtime: 1_700_000_000,
                    });
                }
                Spec::Dir(path) => entries.push(Entry {
                    path: path.to_string(),
                    kind: EntryKind::Dir,
                    mode: 0o755,
                    mtime: 1_700_000_000,
                }),
                Spec::Link(path, target) => entries.push(Entry {
                    path: path.to_string(),
                    kind: EntryKind::Symlink {
                        target: target.to_string(),
                    },
                    mode: 0o777,
                    mtime: 1_700_000_000,
                }),
            }
        }
        let bundle = Bundle {
            manifest: Manifest {
                config: "rapira.toml".to_string(),
                php_ini: None,
                created_at: 1_700_000_000,
                payload_sha256: String::new(),
                payload_size: payload.len() as u64,
                entries,
            },
            manifest_sha256: String::new(),
            payload: Bytes::from(payload),
        };
        Vfs::from_bundle(bundle)
    }

    #[test]
    fn vfs_lookup_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
            Spec::File("target/a/file.php", b"ok"),
            Spec::File("target/sibling.php", b"sib"),
            Spec::Dir("sub"),
            Spec::Link("sub/link", "../target/a"),
            Spec::Link("loop_a", "loop_b"),
            Spec::Link("loop_b", "loop_a"),
        ]);

        struct Case {
            name: &'static str,
            raw: &'static str,
            cwd: Option<&'static str>,
            follow: bool,
            want: Result<&'static str, &'static str>,
        }

        let cases = [
            Case {
                name: "direct file lookup",
                raw: "/app/worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "file scheme strips prefix and resolves inside mount",
                raw: "file:///app/worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "the local file authority does not depend on the working directory",
                raw: "file://LOCALHOST/app/worker.php",
                cwd: Some("/app/sub"),
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "non-file stream scheme stays outside even with virtual cwd",
                raw: "php://memory",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "phar scheme stays outside",
                raw: "phar:///app/test.phar",
                cwd: Some("/app"),
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "sibling mount prefix stays outside",
                raw: "/app2/worker.php",
                cwd: None,
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "relative path resolves against virtual cwd",
                raw: "worker.php",
                cwd: Some("/app"),
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "symlink resolves before parent traversal",
                raw: "/app/sub/link/../sibling.php",
                cwd: None,
                follow: true,
                want: Ok("/app/target/sibling.php"),
            },
            Case {
                name: "lstat returns symlink without following",
                raw: "/app/sub/link",
                cwd: None,
                follow: false,
                want: Ok("/app/sub/link"),
            },
            Case {
                name: "trailing slash on regular file returns not found",
                raw: "/app/worker.php/",
                cwd: None,
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "symlink cycle returns loop",
                raw: "/app/loop_a",
                cwd: None,
                follow: true,
                want: Err("loop"),
            },
            Case {
                name: "mount root lookup succeeds",
                raw: "/app",
                cwd: None,
                follow: true,
                want: Ok("/app"),
            },
            Case {
                name: "mount root with trailing slash succeeds",
                raw: "/app/",
                cwd: None,
                follow: true,
                want: Ok("/app"),
            },
            Case {
                name: "clean absolute miss returns not found",
                raw: "/app/target/missing.php",
                cwd: None,
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "clean relative miss returns not found",
                raw: "target/missing.php",
                cwd: Some("/app"),
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "clean outside path returns outside",
                raw: "/etc/passwd",
                cwd: None,
                follow: true,
                want: Err("outside"),
            },
            Case {
                name: "parent traversal from outside into mount resolves file",
                raw: "/tmp/../app/worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "dot and double slash normalize into mount",
                raw: "/./app//worker.php",
                cwd: None,
                follow: true,
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "intermediate directory symlink resolves target file",
                raw: "/app/sub/link/file.php",
                cwd: None,
                follow: true,
                want: Ok("/app/target/a/file.php"),
            },
            Case {
                name: "relative path under symlink cwd resolves through symlink",
                raw: "file.php",
                cwd: Some("/app/sub/link"),
                follow: true,
                want: Ok("/app/target/a/file.php"),
            },
            Case {
                name: "lstat with trailing slash follows directory symlink",
                raw: "/app/sub/link/",
                cwd: None,
                follow: false,
                want: Ok("/app/target/a"),
            },
            Case {
                name: "file used as parent directory returns not found",
                raw: "/app/worker.php/child",
                cwd: None,
                follow: true,
                want: Err("not_found"),
            },
            Case {
                name: "symlink cycle as intermediate directory returns loop",
                raw: "/app/loop_a/child",
                cwd: None,
                follow: true,
                want: Err("loop"),
            },
            Case {
                name: "parent escape above mount root leaves mount",
                raw: "/app/..",
                cwd: None,
                follow: true,
                want: Err("outside"),
            },
        ];

        for case in cases {
            let got = match vfs.lookup(case.raw, case.cwd, case.follow) {
                VfsLookup::Found { canonical, .. } => Ok(canonical),
                VfsLookup::Outside => Err("outside"),
                VfsLookup::NotFound => Err("not_found"),
                VfsLookup::Loop => Err("loop"),
            };
            match (got, case.want) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (Err(actual), Err(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn vfs_open_basedir_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
            Spec::Dir("src"),
            Spec::File("src/a.php", b"<?php"),
            Spec::Link("alias", "src"),
            Spec::Dir("secret"),
            Spec::Link("src/escape", "../secret/key.txt"),
            Spec::Link("src/dangling_out", "../secret/missing.txt"),
            Spec::Link("src/dangling_in", "missing.txt"),
            Spec::Link("src/dangling_chain", "dangling_out"),
            Spec::Link("src/loop_a", "loop_b"),
            Spec::Link("src/loop_b", "loop_a"),
            Spec::File("secret/key.txt", b"secret"),
        ]);

        struct Case {
            name: &'static str,
            raw: &'static str,
            open_basedir: &'static str,
            want: bool,
        }

        let cases = [
            Case {
                name: "empty open_basedir allows all",
                raw: "/app/secret/key.txt",
                open_basedir: "",
                want: true,
            },
            Case {
                name: "exact mount allows nested file",
                raw: "/app/src/a.php",
                open_basedir: "/app",
                want: true,
            },
            Case {
                name: "subdir allows file inside subdir",
                raw: "/app/src/a.php",
                open_basedir: "/app/src",
                want: true,
            },
            Case {
                name: "file scheme path inside subdir is allowed",
                raw: "file:///app/src/a.php",
                open_basedir: "/app/src",
                want: true,
            },
            Case {
                name: "symlinked parent directory resolves inside subdir",
                raw: "/app/alias/a.php",
                open_basedir: "/app/src",
                want: true,
            },
            Case {
                name: "subdir blocks sibling directory",
                raw: "/app/secret/key.txt",
                open_basedir: "/app/src",
                want: false,
            },
            Case {
                name: "subdir blocks symlink target resolved outside subdir",
                raw: "/app/src/escape",
                open_basedir: "/app/src",
                want: false,
            },
            Case {
                name: "trailing slash on regular file entry does not match file",
                raw: "/app/worker.php",
                open_basedir: "/app/worker.php/",
                want: false,
            },
            Case {
                name: "partial directory prefix does not match",
                raw: "/app/src2/a.php",
                open_basedir: "/app/src",
                want: false,
            },
            Case {
                name: "multiple colon-separated prefixes match second entry",
                raw: "/app/secret/key.txt",
                open_basedir: "/tmp:/app/secret",
                want: true,
            },
            Case {
                name: "dangling symlink targeting outside open_basedir is rejected",
                raw: "/app/src/dangling_out",
                open_basedir: "/app/src",
                want: false,
            },
            Case {
                name: "chained dangling symlink targeting outside open_basedir is rejected",
                raw: "/app/src/dangling_chain",
                open_basedir: "/app/src",
                want: false,
            },
            Case {
                name: "dangling symlink targeting inside open_basedir is allowed",
                raw: "/app/src/dangling_in",
                open_basedir: "/app/src",
                want: true,
            },
            Case {
                name: "symlink cycle fails open_basedir",
                raw: "/app/src/loop_a",
                open_basedir: "/app/src",
                want: false,
            },
        ];

        for case in cases {
            let got = vfs.check_open_basedir_bytes(
                case.raw.as_bytes(),
                case.open_basedir.as_bytes(),
                None,
            );
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn long_relative_path_and_file_as_dir_walk_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
        ]);
        let long_rel = format!("{}worker.php", "./".repeat(300));
        struct Case<'a> {
            name: &'static str,
            raw: &'a str,
            cwd: Option<&'static str>,
            want: Result<&'static str, &'static str>,
        }
        let cases = [
            Case {
                name: "long relative path resolves through heap fallback",
                raw: &long_rel,
                cwd: Some("/app"),
                want: Ok("/app/worker.php"),
            },
            Case {
                name: "trailing slash on normalized file path returns not found",
                raw: "/./app/worker.php/",
                cwd: None,
                want: Err("not_found"),
            },
            Case {
                name: "relative path without virtual cwd stays outside",
                raw: "worker.php",
                cwd: None,
                want: Err("outside"),
            },
        ];
        for case in cases {
            let got = match vfs.lookup(case.raw, case.cwd, true) {
                VfsLookup::Found { canonical, .. } => Ok(canonical),
                VfsLookup::NotFound => Err("not_found"),
                VfsLookup::Loop => Err("loop"),
                VfsLookup::Outside => Err("outside"),
            };
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn non_utf8_paths_stay_confined_to_vfs_mount() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
            Spec::Dir("sub"),
            Spec::Link("sub/link", ".."),
        ]);

        struct LookupCase {
            name: &'static str,
            raw: &'static [u8],
            cwd: Option<&'static [u8]>,
            want: Result<&'static str, &'static str>,
            under_mount: bool,
        }
        let cases = [
            LookupCase {
                name: "direct non-UTF-8 path under /app stays in mount",
                raw: b"/app/\xff",
                cwd: None,
                want: Err("not_found"),
                under_mount: true,
            },
            LookupCase {
                name: "file URL with non-UTF-8 byte under /app stays in mount",
                raw: b"file:///app/\xff",
                cwd: None,
                want: Err("not_found"),
                under_mount: true,
            },
            LookupCase {
                name: "file localhost URL with non-UTF-8 byte under /app stays in mount",
                raw: b"FILE://LOCALHOST/app/\xff",
                cwd: None,
                want: Err("not_found"),
                under_mount: true,
            },
            LookupCase {
                name: "relative non-UTF-8 path inside /app cwd stays in mount",
                raw: b"\xff",
                cwd: Some(b"/app"),
                want: Err("not_found"),
                under_mount: true,
            },
            LookupCase {
                name: "missing non-UTF-8 segment under /app followed by .. stays in mount",
                raw: b"/app/\xff/../../tmp/out",
                cwd: None,
                want: Err("not_found"),
                under_mount: true,
            },
            LookupCase {
                name: "explicit exit from /app to host non-UTF-8 stays outside",
                raw: b"/app/../tmp/\xff",
                cwd: None,
                want: Err("outside"),
                under_mount: false,
            },
            LookupCase {
                name: "host non-UTF-8 path stays outside",
                raw: b"/tmp/\xff",
                cwd: None,
                want: Err("outside"),
                under_mount: false,
            },
            LookupCase {
                name: "relative UTF-8 path escaping non-UTF-8 host cwd into /app resolves",
                raw: b"../../app/worker.php",
                cwd: Some(b"/tmp/\xff"),
                want: Ok("/app/worker.php"),
                under_mount: true,
            },
            LookupCase {
                name: "non-file scheme with non-UTF-8 suffix stays outside",
                raw: b"nosuch://\xff",
                cwd: None,
                want: Err("outside"),
                under_mount: false,
            },
        ];
        for case in cases {
            let got = match vfs.lookup_bytes(case.raw, case.cwd, true) {
                VfsLookup::Found { canonical, .. } => Ok(canonical),
                VfsLookup::NotFound => Err("not_found"),
                VfsLookup::Loop => Err("loop"),
                VfsLookup::Outside => Err("outside"),
            };
            assert_eq!(got, case.want, "{}", case.name);
            assert_eq!(
                !matches!(
                    vfs.lookup_bytes(case.raw, case.cwd, false),
                    VfsLookup::Outside
                ),
                case.under_mount,
                "{}: under_mount via lookup_bytes",
                case.name
            );
        }

        assert!(vfs.check_open_basedir_bytes(b"/app/worker.php", b"/tmp/\xff:/app", None));
        assert!(vfs.check_open_basedir_bytes(b"/app/\xff", b"/tmp/\xff:/app", None));
        assert!(!vfs.check_open_basedir_bytes(b"/app/\xff", b"/tmp/\xff:/app/sub", None));

        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let non_utf8_app = Path::new(OsStr::from_bytes(b"/app/\xff"));
        assert_eq!(
            vfs.lookup_io(non_utf8_app).unwrap().unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "lookup_io must confine non-UTF-8 /app paths inside VFS"
        );
        let non_utf8_host = Path::new(OsStr::from_bytes(b"/tmp/\xff"));
        assert!(
            vfs.lookup_io(non_utf8_host).is_none(),
            "lookup_io must leave non-UTF-8 host paths outside VFS"
        );
    }

    #[test]
    fn resolve_bytes_reports_host_exit_offsets() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
            Spec::Dir("sub"),
            Spec::Dir("target"),
            Spec::Link("sub/link", "../target"),
            Spec::Link("sub/up", ".."),
        ]);

        struct Case {
            name: &'static str,
            raw: &'static [u8],
            cwd: Option<&'static [u8]>,
            want_tail: Option<&'static [u8]>,
        }
        let cases = [
            Case {
                name: "direct exit from /app to host path",
                raw: b"/app/../tmp/foo",
                cwd: None,
                want_tail: Some(b"/tmp/foo"),
            },
            Case {
                name: "exact /app/.. yields empty tail",
                raw: b"/app/..",
                cwd: None,
                want_tail: Some(b""),
            },
            Case {
                name: "file URL exit points to host path",
                raw: b"file:///app/../tmp/foo",
                cwd: None,
                want_tail: Some(b"/tmp/foo"),
            },
            Case {
                name: "relative exit from /app cwd",
                raw: b"../tmp/foo",
                cwd: Some(b"/app"),
                want_tail: Some(b"/tmp/foo"),
            },
            Case {
                name: "relative exit from /app/sub cwd",
                raw: b"../../tmp/foo",
                cwd: Some(b"/app/sub"),
                want_tail: Some(b"/tmp/foo"),
            },
            Case {
                name: "exit after symlink resolution",
                raw: b"/app/sub/link/../../tmp/foo",
                cwd: None,
                want_tail: Some(b"/tmp/foo"),
            },
            Case {
                name: "exit after symlink targeting /app",
                raw: b"/app/sub/up/../tmp/foo",
                cwd: None,
                want_tail: Some(b"/tmp/foo"),
            },
            Case {
                name: "exit stops before host .. so C can realpath host prefix",
                raw: b"/app/../no-such-dir/../app/worker.php",
                cwd: None,
                want_tail: Some(b"/no-such-dir/../app/worker.php"),
            },
            Case {
                name: "plain host path has no mount exit offset",
                raw: b"/tmp/foo",
                cwd: None,
                want_tail: None,
            },
        ];

        for case in cases {
            match vfs.resolve_bytes(case.raw, case.cwd, true) {
                VfsResolve::Outside { host_exit_offset } => {
                    let got = host_exit_offset.map(|off| &case.raw[off..]);
                    assert_eq!(got, case.want_tail, "{}", case.name);
                }
                other => panic!("{}: expected Outside, got {other:?}", case.name),
            }
        }

        // Verify DirEntry slices stay valid after moving Vfs.
        let moved_vfs = vfs;
        let VfsLookup::Found {
            node: VfsNode::Dir { entries, .. },
            ..
        } = moved_vfs.lookup("/app", None, false)
        else {
            panic!("expected /app directory");
        };
        let names: Vec<&str> = entries.iter().map(DirEntry::name).collect();
        assert_eq!(names, vec!["rapira.toml", "sub", "target", "worker.php"]);
    }

    #[test]
    fn non_canonical_host_cwd_and_open_basedir_symlink_entries() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("worker.php", b"<?php"),
            Spec::Dir("src"),
            Spec::Dir("secret"),
            Spec::Link("src/dangling_out", "../secret/missing.txt"),
            Spec::Link("src/loop_a", "loop_b"),
            Spec::Link("src/loop_b", "loop_a"),
        ]);

        assert!(matches!(
            vfs.lookup("app/worker.php", Some("/tmp/.."), true),
            VfsLookup::Found {
                canonical: "/app/worker.php",
                ..
            }
        ));
        assert!(matches!(
            vfs.lookup("app/worker.php", Some("//"), true),
            VfsLookup::Found {
                canonical: "/app/worker.php",
                ..
            }
        ));

        // A symlink loop in open_basedir must be rejected, not kept lexically.
        assert!(!vfs.check_open_basedir_bytes(b"/app/src/loop_a/x", b"/app/src/loop_a", None));
        assert!(!vfs.check_open_basedir_bytes(b"/app/src/a.php", b"/app/src/loop_a", None));

        // A dangling symlink in open_basedir resolves to its target path, not its link path.
        assert!(vfs.check_open_basedir_bytes(
            b"/app/secret/missing.txt",
            b"/app/src/dangling_out",
            None
        ));
        assert!(!vfs.check_open_basedir_bytes(b"/app/src/other", b"/app/src/dangling_out", None));
    }

    #[test]
    fn open_basedir_fast_path_and_missing_entry_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::Dir("src"),
            Spec::Dir("secret"),
            Spec::Link("src/dangling_out", "../secret/missing.txt"),
            Spec::Link("src/dangling_in", "missing.txt"),
        ]);

        struct Case {
            name: &'static str,
            raw: &'static [u8],
            open_basedir: &'static [u8],
            cwd: Option<&'static [u8]>,
            want: bool,
        }
        let cases = [
            Case {
                name: "root open_basedir allows missing /app target",
                raw: b"/app/missing.php",
                open_basedir: b"/",
                cwd: None,
                want: true,
            },
            Case {
                name: "canonical host entry does not match missing /app target",
                raw: b"/app/missing.php",
                open_basedir: b"/tmp",
                cwd: None,
                want: false,
            },
            Case {
                name: "file url missing /app path allowed under matching subdir",
                raw: b"file:///app/src/missing.php",
                open_basedir: b"/app/src",
                cwd: None,
                want: true,
            },
            Case {
                name: "file url missing /app path blocked by host entry",
                raw: b"file:///app/src/missing.php",
                open_basedir: b"/tmp",
                cwd: None,
                want: false,
            },
            Case {
                name: "non-mount /app2 entry matches exact host target only",
                raw: b"/app2/a.php",
                open_basedir: b"/app2",
                cwd: None,
                want: true,
            },
            Case {
                name: "missing /app path allowed under matching subdir",
                raw: b"/app/src/missing.php",
                open_basedir: b"/tmp:/app/src",
                cwd: None,
                want: true,
            },
            Case {
                name: "missing /app path blocked outside subdir",
                raw: b"/app/secret/missing.php",
                open_basedir: b"/tmp:/app/src",
                cwd: None,
                want: false,
            },
            Case {
                name: "relative missing path allowed under matching cwd subdir",
                raw: b"missing.php",
                open_basedir: b"/app/src",
                cwd: Some(b"/app/src"),
                want: true,
            },
            Case {
                name: "relative missing path blocked outside cwd subdir",
                raw: b"../secret/missing.php",
                open_basedir: b"/app/src",
                cwd: Some(b"/app/src"),
                want: false,
            },
            Case {
                name: "relative open_basedir entry allows missing /app target under cwd",
                raw: b"/app/src/missing.php",
                open_basedir: b"src",
                cwd: Some(b"/app"),
                want: true,
            },
            Case {
                name: "relative open_basedir entry blocks missing /app target outside cwd subdir",
                raw: b"/app/secret/missing.php",
                open_basedir: b"src",
                cwd: Some(b"/app"),
                want: false,
            },
            Case {
                name: "non-absolute cwd rejects relative missing path even under root",
                raw: b"missing.php",
                open_basedir: b"/",
                cwd: Some(b"relative/cwd"),
                want: false,
            },
            Case {
                name: "non-absolute cwd rejects relative open_basedir entry",
                raw: b"/app/src/missing.php",
                open_basedir: b"src",
                cwd: Some(b"app"),
                want: false,
            },
            Case {
                name: "non-absolute cwd rejects relative open_basedir entry that reaches root",
                raw: b"/app/src/missing.php",
                open_basedir: b"../..",
                cwd: Some(b"relative/cwd"),
                want: false,
            },
            Case {
                name: "host entry with trailing slash allows host subpath",
                raw: b"/tmp/a.php",
                open_basedir: b"/tmp/",
                cwd: None,
                want: true,
            },
            Case {
                name: "host entry with double slash normalizes",
                raw: b"/tmp/a.php",
                open_basedir: b"/tmp//",
                cwd: None,
                want: true,
            },
            Case {
                name: "host entry with dot segment normalizes",
                raw: b"/tmp/a.php",
                open_basedir: b"/var/../tmp",
                cwd: None,
                want: true,
            },
        ];
        for case in cases {
            assert_eq!(
                vfs.check_open_basedir_missing_bytes(case.raw, case.open_basedir, case.cwd),
                case.want,
                "{}",
                case.name
            );
        }
        assert!(vfs.check_open_basedir_missing_bytes(b"/app/src/dangling_in", b"/app/src", None));
        assert!(!vfs.check_open_basedir_missing_bytes(b"/app/src/dangling_out", b"/app/src", None));
    }

    #[test]
    fn resolve_open_basedir_lexical_fast_path_and_fallback() {
        let vfs = mem_vfs(&[Spec::File("rapira.toml", b""), Spec::Dir("public")]);
        struct Case {
            name: &'static str,
            raw: &'static [u8],
            cwd: Option<&'static [u8]>,
            want: Option<&'static [u8]>,
            borrowed: bool,
        }
        let cases = [
            Case {
                name: "root stays borrowed",
                raw: b"/",
                cwd: None,
                want: Some(b"/"),
                borrowed: true,
            },
            Case {
                name: "repeated root slashes stay borrowed as single slash",
                raw: b"///",
                cwd: None,
                want: Some(b"/"),
                borrowed: true,
            },
            Case {
                name: "clean host path stays borrowed",
                raw: b"/tmp",
                cwd: None,
                want: Some(b"/tmp"),
                borrowed: true,
            },
            Case {
                name: "trailing slash host path stays borrowed",
                raw: b"/tmp/",
                cwd: None,
                want: Some(b"/tmp"),
                borrowed: true,
            },
            Case {
                name: "repeated trailing slashes host path stay borrowed",
                raw: b"/tmp//",
                cwd: None,
                want: Some(b"/tmp"),
                borrowed: true,
            },
            Case {
                name: "file scheme trailing slash host path stays borrowed",
                raw: b"file:///tmp/",
                cwd: None,
                want: Some(b"/tmp"),
                borrowed: true,
            },
            Case {
                name: "interior double slash falls back to owned walk",
                raw: b"/tmp/a//b/",
                cwd: None,
                want: Some(b"/tmp/a/b"),
                borrowed: false,
            },
            Case {
                name: "parent segment falls back to owned walk",
                raw: b"/tmp/../var",
                cwd: None,
                want: Some(b"/var"),
                borrowed: false,
            },
            Case {
                name: "mount root falls back to owned walk",
                raw: b"/app/",
                cwd: None,
                want: Some(b"/app"),
                borrowed: false,
            },
            Case {
                name: "mount subpath falls back to owned walk",
                raw: b"/app/public/",
                cwd: None,
                want: Some(b"/app/public"),
                borrowed: false,
            },
            Case {
                name: "relative path with absolute cwd falls back to owned walk",
                raw: b"sub",
                cwd: Some(b"/tmp"),
                want: Some(b"/tmp/sub"),
                borrowed: false,
            },
            Case {
                name: "relative path with non-absolute cwd returns none",
                raw: b"sub",
                cwd: Some(b"rel"),
                want: None,
                borrowed: false,
            },
        ];
        for case in cases {
            let got = vfs.resolve_open_basedir_lexical(case.raw, case.cwd);
            match (&got, case.want) {
                (Some(Cow::Borrowed(b)), Some(w)) => {
                    assert!(case.borrowed, "{}: expected owned", case.name);
                    assert_eq!(*b, w, "{}", case.name);
                }
                (Some(Cow::Owned(b)), Some(w)) => {
                    assert!(!case.borrowed, "{}: expected borrowed", case.name);
                    assert_eq!(b.as_slice(), w, "{}", case.name);
                }
                (None, None) => {}
                (other, want) => panic!("{}: got {other:?}, want {want:?}", case.name),
            }
            if let Some(stripped) = strip_file_scheme_bytes(case.raw)
                && let Some(joined) = join_path_bytes(stripped, case.cwd)
                && let WalkResult::Lexical(walked) =
                    vfs.walk_bytes(&joined, WalkMode::LexicalOpenBasedir)
            {
                assert_eq!(
                    got.as_deref(),
                    Some(walked.as_slice()),
                    "{}: fast path must match walk_bytes",
                    case.name
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "payload")]
    fn from_bundle_panics_on_out_of_bounds_file_slice() {
        let bundle = Bundle {
            manifest: Manifest {
                config: "rapira.toml".to_string(),
                php_ini: None,
                created_at: 1,
                payload_sha256: String::new(),
                payload_size: 10,
                entries: vec![Entry {
                    path: "rapira.toml".to_string(),
                    kind: EntryKind::File {
                        offset: 0,
                        size: 10,
                    },
                    mode: 0o644,
                    mtime: 1,
                }],
            },
            manifest_sha256: String::new(),
            payload: Bytes::from_static(b"short"),
        };
        let _ = Vfs::from_bundle(bundle);
    }

    #[test]
    #[should_panic(expected = "relative")]
    fn from_bundle_panics_on_absolute_symlink_target() {
        let bundle = Bundle {
            manifest: Manifest {
                config: "rapira.toml".to_string(),
                php_ini: None,
                created_at: 1,
                payload_sha256: String::new(),
                payload_size: 0,
                entries: vec![Entry {
                    path: "bad".to_string(),
                    kind: EntryKind::Symlink {
                        target: "/etc/passwd".to_string(),
                    },
                    mode: 0o777,
                    mtime: 1,
                }],
            },
            manifest_sha256: String::new(),
            payload: Bytes::new(),
        };
        let _ = Vfs::from_bundle(bundle);
    }
}
