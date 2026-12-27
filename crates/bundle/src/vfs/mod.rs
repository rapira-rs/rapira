mod glob;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::Path;

use bytes::Bytes;

use crate::archive::{Bundle, EntryKind};

pub use glob::{
    GLOB_BRACE, GLOB_MARK, GLOB_NOCHECK, GLOB_NOESCAPE, GLOB_NOSORT, GLOB_ONLYDIR, GlobItem,
    GlobLimits, GlobLookup,
};

pub(super) const MOUNT_ROOT: &str = "/app";
pub(super) const MOUNT_SEG: &str = "app";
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
}

#[derive(Debug, Clone)]
pub enum VfsNode {
    File { data: Bytes, meta: VfsMeta },
    Dir { meta: VfsMeta },
    Symlink { target: String, meta: VfsMeta },
}

impl VfsNode {
    pub fn meta(&self) -> VfsMeta {
        match self {
            Self::File { meta, .. } | Self::Dir { meta } | Self::Symlink { meta, .. } => *meta,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsDirError {
    NotFound,
    NotDir,
    Loop,
}

/// Read-only in-memory virtual filesystem for a verified `Bundle`.
#[derive(Debug)]
pub struct Vfs {
    bundle_id: String,
    config_path: String,
    php_ini_path: Option<String>,
    nodes: HashMap<String, VfsNode>,
    pub(super) children: HashMap<String, Vec<DirEntry>>,
    has_symlinks: bool,
}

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
    }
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
                    let start = offset as usize;
                    let end = start + size as usize;
                    let data = if end <= payload.len() {
                        payload.slice(start..end)
                    } else {
                        Bytes::new()
                    };
                    VfsNode::File {
                        data,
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

        let children = child_maps
            .into_iter()
            .map(|(dir, map)| {
                let list = map
                    .into_iter()
                    .map(|(name, kind)| DirEntry {
                        name,
                        is_dir: kind.is_dir,
                        is_symlink: kind.is_symlink,
                    })
                    .collect();
                (dir, list)
            })
            .collect();

        Self {
            bundle_id,
            config_path,
            php_ini_path,
            nodes,
            children,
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
        self.is_under_mount_bytes(raw.as_bytes(), cwd.map(str::as_bytes))
    }

    /// Byte-slice equivalent of `is_under_mount`, confining non-UTF-8 paths under `/app` to the VFS mount.
    pub fn is_under_mount_bytes(&self, raw: &[u8], cwd: Option<&[u8]>) -> bool {
        !matches!(self.lookup_bytes(raw, cwd, false), VfsLookup::Outside)
    }

    /// Checks whether PHP's `open_basedir` list allows `path` inside the virtual namespace.
    pub fn check_open_basedir(&self, path: &str, open_basedir: &str, cwd: Option<&str>) -> bool {
        self.check_open_basedir_bytes(
            path.as_bytes(),
            open_basedir.as_bytes(),
            cwd.map(str::as_bytes),
        )
    }

    /// Byte-slice equivalent of `check_open_basedir`, handling non-UTF-8 paths and skipping non-UTF-8 host entries without failing the whole list.
    pub fn check_open_basedir_bytes(
        &self,
        path: &[u8],
        open_basedir: &[u8],
        cwd: Option<&[u8]>,
    ) -> bool {
        if open_basedir.is_empty() {
            return true;
        }
        let Some(target) = self.resolve_for_open_basedir_bytes(path, cwd) else {
            return false;
        };
        for entry in open_basedir.split(|&b| b == b':').filter(|s| !s.is_empty()) {
            let (base, allow_subpath): (Cow<'_, [u8]>, bool) = match self
                .lookup_bytes(entry, cwd, true)
            {
                VfsLookup::Found { canonical, node } => (
                    Cow::Borrowed(canonical.as_bytes()),
                    matches!(node, VfsNode::Dir { .. }) || entry.ends_with(b"/"),
                ),
                _ => {
                    if entry.ends_with(b"/") {
                        let trimmed = trim_trailing_slashes_bytes(entry);
                        if matches!(
                            self.lookup_bytes(trimmed, cwd, true),
                            VfsLookup::Found { node, .. } if !matches!(node, VfsNode::Dir { .. })
                        ) {
                            continue;
                        }
                    }
                    let Some(stripped) = strip_file_scheme_bytes(entry) else {
                        continue;
                    };
                    let Some(norm) = normalize_lexical_bytes(stripped, cwd) else {
                        continue;
                    };
                    (Cow::Owned(norm), true)
                }
            };
            if base.as_ref() == b"/" && target.starts_with(b"/") {
                return true;
            }
            if target.as_slice() == base.as_ref()
                || (allow_subpath
                    && target
                        .strip_prefix(base.as_ref())
                        .is_some_and(|rest| rest.starts_with(b"/")))
            {
                return true;
            }
        }
        false
    }

    /// Resolves symlinks (including dangling targets) lexically before checking `open_basedir`.
    fn resolve_for_open_basedir_bytes(&self, path: &[u8], cwd: Option<&[u8]>) -> Option<Vec<u8>> {
        match self.lookup_bytes(path, cwd, true) {
            VfsLookup::Found { canonical, .. } => return Some(canonical.as_bytes().to_vec()),
            VfsLookup::Loop => return None,
            VfsLookup::NotFound | VfsLookup::Outside => {}
        }
        let stripped = strip_file_scheme_bytes(path)?;
        if stripped.is_empty() {
            return None;
        }
        let full = join_path_bytes(stripped, cwd, true)?;
        let mut pending: VecDeque<Vec<u8>> = full
            .split(|&b| b == b'/')
            .filter(|s| !s.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        let mut cur = Vec::with_capacity(full.len());
        let mut symlinks_followed = 0usize;

        while let Some(segment) = pending.pop_front() {
            match segment.as_slice() {
                b"." => continue,
                b".." => {
                    if let Some(slash) = cur.iter().rposition(|&b| b == b'/') {
                        cur.truncate(slash);
                    }
                    continue;
                }
                _ => {}
            }
            let prev_len = cur.len();
            cur.push(b'/');
            cur.extend_from_slice(&segment);
            if cur.len() > MOUNT_ROOT.len()
                && is_mount_path_bytes(&cur)
                && let Ok(cur_str) = std::str::from_utf8(&cur)
                && let Some(node) = self.nodes.get(cur_str)
            {
                match node {
                    VfsNode::Symlink { target, .. } => {
                        symlinks_followed += 1;
                        if symlinks_followed > MAX_SYMLINK_DEPTH {
                            return None;
                        }
                        if target.starts_with('/') {
                            cur.clear();
                        } else {
                            cur.truncate(prev_len);
                        }
                        for part in target.rsplit('/').filter(|s| !s.is_empty()) {
                            pending.push_front(part.as_bytes().to_vec());
                        }
                    }
                    VfsNode::File { .. } if !pending.is_empty() => return None,
                    _ => {}
                }
            }
        }
        if cur.is_empty() {
            cur.push(b'/');
        }
        Some(cur)
    }

    /// Resolves `raw` component-by-component and follows symlinks before applying `..`.
    pub fn lookup(&self, raw: &str, cwd: Option<&str>, follow_last: bool) -> VfsLookup<'_> {
        let mut hops = 0;
        self.lookup_with_hops(raw, cwd, follow_last, &mut hops)
    }

    /// Byte-slice equivalent of `lookup`. Any non-UTF-8 path that enters `/app` returns `VfsLookup::NotFound` instead of escaping to `VfsLookup::Outside`.
    pub fn lookup_bytes(&self, raw: &[u8], cwd: Option<&[u8]>, follow_last: bool) -> VfsLookup<'_> {
        if let Ok(raw_str) = std::str::from_utf8(raw) {
            match cwd {
                None => return self.lookup(raw_str, None, follow_last),
                Some(c) if std::str::from_utf8(c).is_ok() => {
                    return self.lookup(raw_str, std::str::from_utf8(c).ok(), follow_last);
                }
                Some(_) if raw_str.starts_with('/') || split_scheme_bytes(raw).is_some() => {
                    return self.lookup(raw_str, None, follow_last);
                }
                Some(_) => {}
            }
        }
        self.walk_path_bytes(raw, cwd, follow_last)
    }

    fn walk_path_bytes(&self, raw: &[u8], cwd: Option<&[u8]>, follow_last: bool) -> VfsLookup<'_> {
        let stripped = if raw.starts_with(b"/") {
            raw
        } else if let Some(path) = strip_file_scheme_bytes(raw) {
            path
        } else {
            return VfsLookup::Outside;
        };
        if stripped.is_empty() {
            return VfsLookup::Outside;
        }
        let must_be_dir = stripped.ends_with(b"/");
        let candidate = if must_be_dir {
            trim_trailing_slashes_bytes(stripped)
        } else {
            stripped
        };
        let Some(full) = join_path_bytes(candidate, cwd, true) else {
            return VfsLookup::Outside;
        };
        let mut hops = 0;
        self.walk_components_bytes(&full, must_be_dir, follow_last, &mut hops)
    }

    fn walk_components_bytes(
        &self,
        full: &[u8],
        mut must_be_dir: bool,
        follow_last: bool,
        hops: &mut usize,
    ) -> VfsLookup<'_> {
        let mut path = full
            .split(|&b| b == b'/')
            .filter(|s| !s.is_empty())
            .peekable();
        let mut target_parts: Vec<&[u8]> = Vec::new();
        let mut cur: Vec<u8> = Vec::with_capacity(full.len());

        loop {
            let from_symlink = !target_parts.is_empty();
            let Some(segment) = target_parts.pop().or_else(|| path.next()) else {
                break;
            };
            match segment {
                b"." => continue,
                b".." => {
                    if from_symlink && cur.as_slice() == MOUNT_ROOT.as_bytes() {
                        return VfsLookup::NotFound;
                    }
                    if let Some(slash) = cur.iter().rposition(|&b| b == b'/') {
                        cur.truncate(slash);
                    }
                    continue;
                }
                _ => {}
            }

            let prev_len = cur.len();
            cur.push(b'/');
            cur.extend_from_slice(segment);
            if cur.len() > MOUNT_ROOT.len() && is_mount_path_bytes(&cur) {
                let Ok(cur_str) = std::str::from_utf8(&cur) else {
                    return VfsLookup::NotFound;
                };
                let Some((canonical, node)) = self.nodes.get_key_value(cur_str) else {
                    return VfsLookup::NotFound;
                };
                let is_last = target_parts.is_empty() && path.peek().is_none();
                match node {
                    VfsNode::Symlink { target, .. } if !is_last || follow_last || must_be_dir => {
                        *hops += 1;
                        if *hops > MAX_SYMLINK_DEPTH {
                            return VfsLookup::Loop;
                        }
                        if target.starts_with('/') {
                            return VfsLookup::NotFound;
                        }
                        if is_last && target.ends_with('/') {
                            must_be_dir = true;
                        }
                        cur.truncate(prev_len);
                        target_parts.extend(
                            target
                                .as_bytes()
                                .rsplit(|&b| b == b'/')
                                .filter(|s| !s.is_empty()),
                        );
                    }
                    VfsNode::File { .. } if !is_last || must_be_dir => {
                        return VfsLookup::NotFound;
                    }
                    _ if is_last => return VfsLookup::Found { canonical, node },
                    _ => {}
                }
            }
        }

        if !is_mount_path_bytes(&cur) {
            return VfsLookup::Outside;
        }
        let Ok(cur_str) = std::str::from_utf8(&cur) else {
            return VfsLookup::NotFound;
        };
        match self.nodes.get_key_value(cur_str) {
            Some((key, node)) => VfsLookup::Found {
                canonical: key.as_str(),
                node,
            },
            None => VfsLookup::NotFound,
        }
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

    /// Opens a regular file from the VFS, returning `None` when `path` lies outside `/app`.
    pub fn open_file_io(&self, path: &Path) -> Option<io::Result<(Bytes, VfsMeta)>> {
        let res = self.lookup_io(path)?;
        Some(res.and_then(|(_, node)| match node {
            VfsNode::File { data, meta } => Ok((data.clone(), *meta)),
            VfsNode::Dir { .. } => Err(io::Error::from(io::ErrorKind::IsADirectory)),
            VfsNode::Symlink { .. } => Err(io::Error::other("symlink loop")),
        }))
    }

    /// The manifest requires directory parents. A matching key is canonical.
    fn lookup_absolute(
        &self,
        candidate: &str,
        must_be_dir: bool,
        follow_last: bool,
        hops: &mut usize,
    ) -> VfsLookup<'_> {
        let mut walk =
            || self.walk_components_bytes(candidate.as_bytes(), must_be_dir, follow_last, hops);
        let Some(rest) = strip_mount_prefix(candidate) else {
            // A leading extra slash or a dot component can lead to /app.
            if candidate.starts_with("//") || candidate.as_bytes().windows(2).any(|p| p == b"/.") {
                return walk();
            }
            return VfsLookup::Outside;
        };
        if let Some((canonical, node)) = self.nodes.get_key_value(candidate) {
            return match node {
                VfsNode::File { .. } if must_be_dir => VfsLookup::NotFound,
                VfsNode::Symlink { .. } if follow_last || must_be_dir => walk(),
                _ => VfsLookup::Found { canonical, node },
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
                    Some(VfsNode::File { .. }) | None => return VfsLookup::NotFound,
                }
            }
        }
        VfsLookup::NotFound
    }

    fn lookup_with_hops(
        &self,
        raw: &str,
        cwd: Option<&str>,
        follow_last: bool,
        hops: &mut usize,
    ) -> VfsLookup<'_> {
        let stripped = if raw.starts_with('/') {
            raw
        } else if let Some(path) = strip_file_scheme(raw) {
            path
        } else {
            return VfsLookup::Outside;
        };
        if stripped.is_empty() {
            return VfsLookup::Outside;
        }
        let must_be_dir = stripped.ends_with('/');
        let candidate = if must_be_dir {
            stripped.trim_end_matches('/')
        } else {
            stripped
        };
        if stripped.starts_with('/') {
            return self.lookup_absolute(candidate, must_be_dir, follow_last, hops);
        }

        // A relative name can reach the mount from a host directory through its parents.
        let Some(base) = cwd.filter(|b| b.starts_with('/')) else {
            return VfsLookup::Outside;
        };
        if base != "/" && !is_mount_path(base) && !stripped.contains("../") {
            return VfsLookup::Outside;
        }
        let base = base.trim_end_matches('/');
        let total = base.len() + 1 + candidate.len();
        if total <= 512 {
            let mut buf = [0u8; 512];
            buf[..base.len()].copy_from_slice(base.as_bytes());
            buf[base.len()] = b'/';
            buf[base.len() + 1..total].copy_from_slice(candidate.as_bytes());
            if let Ok(joined) = std::str::from_utf8(&buf[..total]) {
                return self.lookup_absolute(joined, must_be_dir, follow_last, hops);
            }
        }
        self.lookup_absolute(
            &format!("{base}/{candidate}"),
            must_be_dir,
            follow_last,
            hops,
        )
    }

    /// Lists directory children after following symlinks and returns the canonical path.
    pub fn list_dir_with_canonical(
        &self,
        raw: &str,
        cwd: Option<&str>,
    ) -> Result<Option<(&str, &[DirEntry])>, VfsDirError> {
        self.list_dir_from_lookup(self.lookup(raw, cwd, true))
    }

    /// Byte-slice equivalent of `list_dir_with_canonical`.
    pub fn list_dir_with_canonical_bytes(
        &self,
        raw: &[u8],
        cwd: Option<&[u8]>,
    ) -> Result<Option<(&str, &[DirEntry])>, VfsDirError> {
        self.list_dir_from_lookup(self.lookup_bytes(raw, cwd, true))
    }

    fn list_dir_from_lookup<'a>(
        &'a self,
        lookup: VfsLookup<'a>,
    ) -> Result<Option<(&'a str, &'a [DirEntry])>, VfsDirError> {
        match lookup {
            VfsLookup::Outside => Ok(None),
            VfsLookup::NotFound => Err(VfsDirError::NotFound),
            VfsLookup::Loop => Err(VfsDirError::Loop),
            VfsLookup::Found {
                canonical,
                node: VfsNode::Dir { .. },
            } => {
                let entries = self
                    .children
                    .get(canonical)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                Ok(Some((canonical, entries)))
            }
            VfsLookup::Found { .. } => Err(VfsDirError::NotDir),
        }
    }
}

/// Returns `true` when `raw` starts with a PHP stream wrapper scheme other than `file://`.
pub fn has_non_file_scheme(raw: &str) -> bool {
    has_non_file_scheme_bytes(raw.as_bytes())
}

/// Byte-slice equivalent of `has_non_file_scheme`.
pub fn has_non_file_scheme_bytes(raw: &[u8]) -> bool {
    matches!(split_scheme_bytes(raw), Some(scheme) if !scheme.eq_ignore_ascii_case(b"file"))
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

fn join_path_bytes<'a>(
    raw: &'a [u8],
    cwd: Option<&[u8]>,
    require_abs_cwd: bool,
) -> Option<Cow<'a, [u8]>> {
    if raw.starts_with(b"/") {
        return Some(Cow::Borrowed(raw));
    }
    let base = cwd.filter(|c| {
        if require_abs_cwd {
            c.starts_with(b"/")
        } else {
            !c.is_empty()
        }
    })?;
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

fn normalize_lexical_bytes(raw: &[u8], cwd: Option<&[u8]>) -> Option<Vec<u8>> {
    if raw.is_empty() {
        return None;
    }
    let full = join_path_bytes(raw, cwd, false)?;
    let mut stack: Vec<&[u8]> = Vec::new();
    for seg in full.split(|&b| b == b'/') {
        match seg {
            b"" | b"." => {}
            b".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    if stack.is_empty() {
        return Some(vec![b'/']);
    }
    let mut out = Vec::with_capacity(full.len());
    for seg in stack {
        out.push(b'/');
        out.extend_from_slice(seg);
    }
    Some(out)
}

pub(super) fn is_mount_path(path: &str) -> bool {
    is_mount_path_bytes(path.as_bytes())
}

pub(super) fn strip_mount_prefix(path: &str) -> Option<&str> {
    path.strip_prefix(MOUNT_ROOT).and_then(|rest| {
        if rest.is_empty() {
            Some("")
        } else {
            rest.strip_prefix('/')
        }
    })
}

fn strip_file_scheme(raw: &str) -> Option<&str> {
    strip_file_scheme_bytes(raw.as_bytes()).and_then(|b| std::str::from_utf8(b).ok())
}

/// Extracts a PHP stream wrapper scheme (`scheme://...`) matching `php_stream_locate_url_wrapper`.
/// Scheme must have at least 2 characters in `[A-Za-z0-9+.-]` and must not be `..`.
pub(super) fn split_scheme_bytes(raw: &[u8]) -> Option<&[u8]> {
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
pub(super) mod tests {
    use super::*;
    use crate::archive::{Entry, EntryKind, Manifest};

    pub(super) enum Spec {
        File(&'static str, &'static [u8]),
        Dir(&'static str),
        Link(&'static str, &'static str),
    }

    pub(super) fn mem_vfs(specs: &[Spec]) -> Vfs {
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
            let got = vfs.check_open_basedir(case.raw, case.open_basedir, None);
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn has_non_file_scheme_cases() {
        struct Case {
            name: &'static str,
            raw: &'static str,
            want: bool,
        }
        let cases = [
            Case {
                name: "file scheme is not non-file",
                raw: "file:///app/worker.php",
                want: false,
            },
            Case {
                name: "uppercase file scheme is not non-file",
                raw: "FILE:///app/worker.php",
                want: false,
            },
            Case {
                name: "php stream scheme is non-file",
                raw: "php://memory",
                want: true,
            },
            Case {
                name: "phar scheme is non-file",
                raw: "phar:///app/a.phar",
                want: true,
            },
            Case {
                name: "double dot prefix is not a scheme",
                raw: "..://foo",
                want: false,
            },
            Case {
                name: "plain absolute path is not a scheme",
                raw: "/app/worker.php",
                want: false,
            },
        ];
        for case in cases {
            assert_eq!(has_non_file_scheme(case.raw), case.want, "{}", case.name);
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
                vfs.is_under_mount_bytes(case.raw, case.cwd),
                case.under_mount,
                "{}: is_under_mount_bytes",
                case.name
            );
        }

        assert!(has_non_file_scheme_bytes(b"nosuch://\xff"));
        assert!(!has_non_file_scheme_bytes(b"file:///app/\xff"));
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
}
