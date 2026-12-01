use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::Path;

use bytes::Bytes;

use crate::archive::{Bundle, EntryKind, bundle_identity_hash};

pub const DEFAULT_MOUNT: &str = "/app";

const MAX_SYMLINK_DEPTH: usize = 40;
const MAX_GLOB_SEGMENTS: usize = 256;
const MAX_GLOB_VISITS: usize = 65_536;
const MAX_BRACE_EXPANSIONS: usize = 4096;
const MAX_BRACE_STEPS: usize = 8192;

// POSIX glob flag bitmask constants matching PHP's GLOB_* constants.
pub const GLOB_MARK: u32 = 1 << 0;
pub const GLOB_NOSORT: u32 = 1 << 1;
pub const GLOB_NOCHECK: u32 = 1 << 2;
pub const GLOB_NOESCAPE: u32 = 1 << 3;
pub const GLOB_BRACE: u32 = 1 << 4;
pub const GLOB_ONLYDIR: u32 = 1 << 5;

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
    /// Path lies outside the virtual root (`/app`); caller should fall back to the host OS.
    Outside,
    /// Path lies inside the virtual root (`/app`), but no entry exists.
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

#[derive(Debug, PartialEq, Eq)]
pub enum GlobLookup {
    /// Pattern targets paths outside `/app`; caller should delegate to PHP's native `glob()`.
    Outside,
    /// Pattern targets `/app`; returns matched virtual paths.
    Matches(Vec<String>),
    /// Pattern exceeded a glob complexity limit.
    TooComplex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsDirError {
    NotFound,
    NotDir,
    Loop,
}

/// Read-only in-memory virtual filesystem built from a verified `Bundle`.
#[derive(Debug)]
pub struct Vfs {
    root: String,
    bundle_id: String,
    config_path: String,
    php_ini_path: Option<String>,
    nodes: HashMap<String, VfsNode>,
    children: HashMap<String, Vec<DirEntry>>,
    has_symlinks: bool,
    fast_lookup_safe: bool,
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
        let Bundle { manifest, payload } = bundle;
        let root = DEFAULT_MOUNT.to_string();
        let config_path = format!("{root}/{}", manifest.config);
        let php_ini_path = manifest.php_ini.as_ref().map(|p| format!("{root}/{p}"));
        let bundle_id =
            bundle_identity_hash(&manifest).unwrap_or_else(|_| manifest.payload_sha256.clone());

        let mut nodes = HashMap::with_capacity(manifest.entries.len() + 1);
        let mut child_maps: HashMap<String, BTreeMap<String, (bool, bool)>> = HashMap::new();
        let mut has_symlinks = false;

        let root_mtime = manifest.created_at.max(1);
        nodes.insert(root.clone(), dir_node(0o755, root_mtime, 1));
        child_maps.entry(root.clone()).or_default();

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

            let full_path = format!("{root}/{}", entry.path);
            // Register entry and synthesize any implicit parent directories.
            let mut cur = full_path.as_str();
            let mut flags = (is_dir, is_symlink);
            while let Some((parent, name)) = cur.rsplit_once('/') {
                child_maps
                    .entry(parent.to_string())
                    .or_default()
                    .insert(name.to_string(), flags);
                if parent == root {
                    break;
                }
                nodes
                    .entry(parent.to_string())
                    .or_insert_with(|| dir_node(0o755, root_mtime, alloc_ino()));
                cur = parent;
                flags = (true, false);
            }

            if is_dir {
                child_maps.entry(full_path.clone()).or_default();
            }
            nodes.insert(full_path, node);
        }

        let fast_lookup_safe = !has_symlinks
            || !nodes.iter().any(|(path, node)| {
                matches!(node, VfsNode::Symlink { .. }) && child_maps.contains_key(path)
            });

        let children = child_maps
            .into_iter()
            .map(|(dir, map)| {
                let list = map
                    .into_iter()
                    .map(|(name, (is_dir, is_symlink))| DirEntry {
                        name,
                        is_dir,
                        is_symlink,
                    })
                    .collect();
                (dir, list)
            })
            .collect();

        Self {
            root,
            bundle_id,
            config_path,
            php_ini_path,
            nodes,
            children,
            has_symlinks,
            fast_lookup_safe,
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

    /// Returns `true` when `(raw, cwd)` resolves inside the virtual mount `/app`,
    /// regardless of whether the target entry exists (used to reject writes with `EROFS`).
    pub fn is_under_mount(&self, raw: &str, cwd: Option<&str>) -> bool {
        !matches!(self.lookup(raw, cwd, false), VfsLookup::Outside)
    }

    fn root_seg(&self) -> &str {
        self.root.trim_matches('/')
    }

    fn is_mount_path(&self, path: &str) -> bool {
        path == self.root
            || (path.len() > self.root.len()
                && path.starts_with(&self.root)
                && path.as_bytes()[self.root.len()] == b'/')
    }

    /// Checks whether `path` is allowed by PHP's `open_basedir` list purely inside
    /// the virtual namespace (never consulting host disk paths such as `WORKDIR /app`).
    pub fn check_open_basedir(&self, path: &str, open_basedir: &str, cwd: Option<&str>) -> bool {
        if open_basedir.is_empty() {
            return true;
        }
        let Some(target) = normalize_lexical(path, cwd) else {
            return false;
        };
        for entry in open_basedir.split(':').filter(|s| !s.is_empty()) {
            let (base, allow_subpath): (Cow<'_, str>, bool) = match self.lookup(entry, cwd, true) {
                VfsLookup::Found { canonical, node } => (
                    Cow::Borrowed(canonical),
                    matches!(node, VfsNode::Dir { .. }) || entry.ends_with('/'),
                ),
                _ => {
                    let Some(norm) = normalize_lexical(entry, cwd) else {
                        continue;
                    };
                    (Cow::Owned(norm), true)
                }
            };
            if base == "/" && target.starts_with('/') {
                return true;
            }
            if target == base.as_ref()
                || (allow_subpath
                    && target
                        .strip_prefix(base.as_ref())
                        .is_some_and(|rest| rest.starts_with('/')))
            {
                return true;
            }
        }
        false
    }

    /// Resolves `raw` component-by-component and follows symlinks before applying `..`.
    pub fn lookup(&self, raw: &str, cwd: Option<&str>, follow_last: bool) -> VfsLookup<'_> {
        self.lookup_with_hops(raw, cwd, follow_last, 0).0
    }

    /// Resolves `path` in the VFS and maps errors to `io::Error`, returning `None` when outside `/app`.
    pub fn lookup_io(&self, path: &Path) -> Option<io::Result<(&str, &VfsNode)>> {
        let raw = path.to_str()?;
        match self.lookup(raw, None, true) {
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

    /// Fast lookup for a normalized absolute path (`candidate`) with no `.`, `..`, or `//`.
    /// Returns `None` only when symlink traversal must run on the slow path.
    fn lookup_clean_path<'a>(
        &'a self,
        candidate: &str,
        must_be_dir: bool,
        follow_last: bool,
        initial_hops: usize,
    ) -> Option<(VfsLookup<'a>, usize)> {
        if !self.is_mount_path(candidate) {
            return Some((VfsLookup::Outside, initial_hops));
        }
        if !self.fast_lookup_safe {
            return None;
        }
        if let Some((key, node)) = self.nodes.get_key_value(candidate) {
            return match node {
                VfsNode::Dir { .. } => Some((
                    VfsLookup::Found {
                        canonical: key.as_str(),
                        node,
                    },
                    initial_hops,
                )),
                VfsNode::File { .. } => {
                    if must_be_dir {
                        Some((VfsLookup::NotFound, initial_hops))
                    } else {
                        Some((
                            VfsLookup::Found {
                                canonical: key.as_str(),
                                node,
                            },
                            initial_hops,
                        ))
                    }
                }
                VfsNode::Symlink { .. } if !follow_last && !must_be_dir => Some((
                    VfsLookup::Found {
                        canonical: key.as_str(),
                        node,
                    },
                    initial_hops,
                )),
                VfsNode::Symlink { .. } => None,
            };
        }
        if !self.has_symlinks {
            return Some((VfsLookup::NotFound, initial_hops));
        }
        // Scan intermediate prefixes without allocating; fall back only if an ancestor is a symlink.
        if candidate.len() > self.root.len() + 1 {
            let bytes = candidate.as_bytes();
            let mut i = self.root.len() + 1;
            while i < bytes.len() {
                if bytes[i] == b'/' {
                    match self.nodes.get(&candidate[..i]) {
                        Some(VfsNode::Dir { .. }) => {}
                        Some(VfsNode::Symlink { .. }) => return None,
                        Some(VfsNode::File { .. }) | None => {
                            return Some((VfsLookup::NotFound, initial_hops));
                        }
                    }
                }
                i += 1;
            }
        }
        Some((VfsLookup::NotFound, initial_hops))
    }

    fn lookup_with_hops(
        &self,
        raw: &str,
        cwd: Option<&str>,
        follow_last: bool,
        initial_hops: usize,
    ) -> (VfsLookup<'_>, usize) {
        let stripped = if raw.starts_with('/') {
            raw
        } else {
            match split_scheme(raw) {
                Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => rest,
                Some(_) => return (VfsLookup::Outside, initial_hops),
                None => raw,
            }
        };
        if stripped.is_empty() {
            return (VfsLookup::Outside, initial_hops);
        }
        let mut must_be_dir = stripped.ends_with('/');

        if stripped.starts_with('/') {
            let candidate = if must_be_dir {
                &stripped[..stripped.len() - 1]
            } else {
                stripped
            };
            if candidate.len() >= 2
                && is_clean_rel(&candidate[1..])
                && let Some(res) =
                    self.lookup_clean_path(candidate, must_be_dir, follow_last, initial_hops)
            {
                return res;
            }
        } else {
            let Some(base) = cwd.filter(|b| strip_mount_prefix(b, &self.root).is_some()) else {
                return (VfsLookup::Outside, initial_hops);
            };
            let base_trimmed = base.trim_end_matches('/');
            let cand_rel = if must_be_dir {
                &stripped[..stripped.len() - 1]
            } else {
                stripped
            };
            if is_clean_rel(cand_rel) && base_trimmed.len() >= 2 && is_clean_rel(&base_trimmed[1..])
            {
                let total = base_trimmed.len() + 1 + cand_rel.len();
                if total <= 512 {
                    let mut stack_buf = [0u8; 512];
                    stack_buf[..base_trimmed.len()].copy_from_slice(base_trimmed.as_bytes());
                    stack_buf[base_trimmed.len()] = b'/';
                    stack_buf[base_trimmed.len() + 1..total].copy_from_slice(cand_rel.as_bytes());
                    if let Ok(joined) = std::str::from_utf8(&stack_buf[..total])
                        && let Some(res) =
                            self.lookup_clean_path(joined, must_be_dir, follow_last, initial_hops)
                    {
                        return res;
                    }
                }
            }
        }

        let full: Cow<'_, str> = if stripped.starts_with('/') {
            Cow::Borrowed(stripped)
        } else {
            let Some(base) = cwd.filter(|b| strip_mount_prefix(b, &self.root).is_some()) else {
                return (VfsLookup::Outside, initial_hops);
            };
            Cow::Owned(format!("{}/{stripped}", base.trim_end_matches('/')))
        };

        let mut pending: VecDeque<(&str, bool)> = full
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| (s, false))
            .collect();
        let mut cur = String::with_capacity(full.len());
        let mut symlinks_followed = initial_hops;

        while let Some((segment, from_symlink)) = pending.pop_front() {
            match segment {
                "." => continue,
                ".." => {
                    if from_symlink && cur == self.root {
                        return (VfsLookup::NotFound, symlinks_followed);
                    }
                    if let Some(slash) = cur.rfind('/') {
                        cur.truncate(slash);
                    }
                    continue;
                }
                _ => {}
            }

            let prev_len = cur.len();
            cur.push('/');
            cur.push_str(segment);
            if cur.len() > self.root.len() && self.is_mount_path(&cur) {
                let Some(node) = self.nodes.get(cur.as_str()) else {
                    return (VfsLookup::NotFound, symlinks_followed);
                };
                let is_last = pending.is_empty();
                match node {
                    VfsNode::Symlink { target, .. } if !is_last || follow_last || must_be_dir => {
                        symlinks_followed += 1;
                        if symlinks_followed > MAX_SYMLINK_DEPTH {
                            return (VfsLookup::Loop, symlinks_followed);
                        }
                        if target.starts_with('/') {
                            return (VfsLookup::NotFound, symlinks_followed);
                        }
                        if is_last && target.ends_with('/') {
                            must_be_dir = true;
                        }
                        cur.truncate(prev_len);
                        for part in target.rsplit('/').filter(|s| !s.is_empty()) {
                            pending.push_front((part, true));
                        }
                    }
                    VfsNode::File { .. } if !is_last || must_be_dir => {
                        return (VfsLookup::NotFound, symlinks_followed);
                    }
                    _ => {}
                }
            }
        }

        if !self.is_mount_path(&cur) {
            return (VfsLookup::Outside, symlinks_followed);
        }
        let res = match self.nodes.get_key_value(cur.as_str()) {
            Some((key, node)) => VfsLookup::Found {
                canonical: key.as_str(),
                node,
            },
            None => VfsLookup::NotFound,
        };
        (res, symlinks_followed)
    }

    /// Lists children of a directory (following symlinks) and returns its canonical path.
    pub fn list_dir_with_canonical(
        &self,
        raw: &str,
        cwd: Option<&str>,
    ) -> Result<Option<(&str, &[DirEntry])>, VfsDirError> {
        match self.lookup(raw, cwd, true) {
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

    /// Evaluates a POSIX-style `glob()` pattern against the VFS when it targets `/app`.
    pub fn glob(&self, pattern: &str, cwd: Option<&str>, flags: u32) -> GlobLookup {
        let stripped = if pattern.starts_with('/') {
            pattern
        } else {
            match split_scheme(pattern) {
                Some((scheme, rest)) if scheme.eq_ignore_ascii_case("glob") => rest,
                Some(_) => return GlobLookup::Outside,
                None => pattern,
            }
        };
        if stripped.is_empty() {
            return GlobLookup::Outside;
        }
        let is_relative = !stripped.starts_with('/');
        let base_cwd = if is_relative {
            match cwd.filter(|c| strip_mount_prefix(c, &self.root).is_some()) {
                Some(c) => Some(c),
                None => return GlobLookup::Outside,
            }
        } else {
            None
        };

        if !is_relative && !pattern_may_target_mount(stripped, self.root_seg()) {
            return GlobLookup::Outside;
        }

        let expanded_owned: Vec<String>;
        let single = [stripped];
        let expanded_refs: Vec<&str>;
        let patterns: &[&str] = if flags & GLOB_BRACE != 0 && stripped.contains('{') {
            let Some(out) = expand_braces(stripped, MAX_BRACE_EXPANSIONS, MAX_BRACE_STEPS) else {
                return GlobLookup::TooComplex;
            };
            expanded_owned = out;
            expanded_refs = expanded_owned.iter().map(String::as_str).collect();
            &expanded_refs
        } else {
            &single
        };

        let mut walker = GlobWalker {
            vfs: self,
            noescape: flags & GLOB_NOESCAPE != 0,
            require_dir: false,
            append_slash: false,
            stayed_in_mount: false,
            remaining_visits: MAX_GLOB_VISITS,
            budget_exceeded: false,
            canon_buf: String::with_capacity(stripped.len().max(self.root.len()) + 32),
            display_buf: String::with_capacity(stripped.len() + 32),
            out: Vec::new(),
        };
        let only_dir = flags & GLOB_ONLYDIR != 0;
        let mark = flags & GLOB_MARK != 0;
        let mut raw_segs: Vec<&str> = Vec::new();

        for &pat in patterns {
            let trailing_slash = pat.ends_with('/');
            raw_segs.clear();
            raw_segs.extend(pat.split('/').filter(|s| !s.is_empty()));

            walker.canon_buf.clear();
            walker.display_buf.clear();
            let pat_segs: &[&str] = if let Some(c) = base_cwd {
                let VfsLookup::Found {
                    canonical,
                    node: VfsNode::Dir { .. },
                } = self.lookup(c, None, true)
                else {
                    continue;
                };
                walker.canon_buf.push_str(canonical);
                &raw_segs
            } else {
                let Some(consumed) =
                    write_mount_prefix(&raw_segs, self.root_seg(), &mut walker.display_buf)
                else {
                    continue;
                };
                walker.canon_buf.push_str(&self.root);
                &raw_segs[consumed..]
            };

            if pat_segs.len() > MAX_GLOB_SEGMENTS {
                return GlobLookup::TooComplex;
            }

            walker.require_dir = only_dir || trailing_slash;
            walker.append_slash = mark || trailing_slash;
            walker.walk(pat_segs, 0);
            if walker.budget_exceeded {
                return GlobLookup::TooComplex;
            }
        }

        if !walker.stayed_in_mount {
            return GlobLookup::Outside;
        }

        let mut matches = walker.out;
        if flags & GLOB_NOSORT == 0 {
            matches.sort();
        }

        if matches.is_empty()
            && flags & GLOB_NOCHECK != 0
            && (!only_dir
                || matches!(
                    self.lookup(stripped, base_cwd, true),
                    VfsLookup::Found {
                        node: VfsNode::Dir { .. },
                        ..
                    }
                ))
        {
            matches.push(stripped.to_string());
        }
        GlobLookup::Matches(matches)
    }
}

struct GlobWalker<'a> {
    vfs: &'a Vfs,
    noescape: bool,
    require_dir: bool,
    append_slash: bool,
    stayed_in_mount: bool,
    remaining_visits: usize,
    budget_exceeded: bool,
    canon_buf: String,
    display_buf: String,
    out: Vec<String>,
}

impl<'a> GlobWalker<'a> {
    fn consume_visit(&mut self) -> bool {
        if self.remaining_visits == 0 {
            self.budget_exceeded = true;
            return false;
        }
        self.remaining_visits -= 1;
        true
    }

    fn walk(&mut self, pat_segs: &[&str], hops: usize) {
        if !self.consume_visit() {
            return;
        }
        let Some((&seg, rest)) = pat_segs.split_first() else {
            self.stayed_in_mount = true;
            let extra = usize::from(self.append_slash && !self.display_buf.ends_with('/'));
            let mut result = String::with_capacity(self.display_buf.len() + extra);
            result.push_str(&self.display_buf);
            if extra > 0 {
                result.push('/');
            }
            self.out.push(result);
            return;
        };

        match seg {
            "." => {
                let saved_display = self.display_buf.len();
                push_display(&mut self.display_buf, ".");
                self.walk(rest, hops);
                self.display_buf.truncate(saved_display);
            }
            ".." => {
                if self.canon_buf == self.vfs.root || !self.vfs.is_mount_path(&self.canon_buf) {
                    return;
                }
                let parent_len = self.canon_buf.rfind('/').unwrap_or(self.vfs.root.len());
                let parent = self.canon_buf[..parent_len].to_string();
                let prev_canon = std::mem::replace(&mut self.canon_buf, parent);
                let saved_display = self.display_buf.len();
                push_display(&mut self.display_buf, "..");
                self.walk(rest, hops);
                self.display_buf.truncate(saved_display);
                self.canon_buf = prev_canon;
            }
            _ => {
                if !self.vfs.is_mount_path(&self.canon_buf) {
                    return;
                }
                let Some(children): Option<&'a [DirEntry]> =
                    self.vfs.children.get(&self.canon_buf).map(Vec::as_slice)
                else {
                    self.stayed_in_mount = true;
                    return;
                };
                if is_literal_segment(seg, self.noescape) {
                    if let Ok(idx) = children.binary_search_by(|c| c.name.as_str().cmp(seg)) {
                        self.visit_child(&children[idx], rest, hops);
                    } else {
                        self.stayed_in_mount = true;
                    }
                    return;
                }
                let mut matched_any = false;
                for child in children {
                    if !match_segment(seg, &child.name, self.noescape) {
                        continue;
                    }
                    matched_any = true;
                    self.visit_child(child, rest, hops);
                    if self.budget_exceeded {
                        return;
                    }
                }
                if !matched_any {
                    self.stayed_in_mount = true;
                }
            }
        }
    }

    fn visit_child(&mut self, child: &'a DirEntry, rest: &[&str], hops: usize) {
        if !self.consume_visit() {
            return;
        }
        if rest.is_empty() {
            self.stayed_in_mount = true;
            let effective_dir = if child.is_symlink {
                let saved_canon = self.canon_buf.len();
                self.canon_buf.push('/');
                self.canon_buf.push_str(&child.name);
                let lookup = self
                    .vfs
                    .lookup_with_hops(&self.canon_buf, None, true, hops)
                    .0;
                self.canon_buf.truncate(saved_canon);
                match lookup {
                    VfsLookup::Found {
                        node: VfsNode::Dir { .. },
                        ..
                    } => true,
                    VfsLookup::Loop => return,
                    _ => false,
                }
            } else {
                child.is_dir
            };
            if self.require_dir && !effective_dir {
                return;
            }
            let sep = usize::from(!self.display_buf.is_empty());
            let slash =
                usize::from(self.append_slash && effective_dir && !child.name.ends_with('/'));
            let mut result =
                String::with_capacity(self.display_buf.len() + sep + child.name.len() + slash);
            if sep > 0 {
                result.push_str(&self.display_buf);
                result.push('/');
            }
            result.push_str(&child.name);
            if slash > 0 {
                result.push('/');
            }
            self.out.push(result);
        } else if child.is_dir {
            let saved_canon = self.canon_buf.len();
            let saved_display = self.display_buf.len();
            self.canon_buf.push('/');
            self.canon_buf.push_str(&child.name);
            push_display(&mut self.display_buf, &child.name);
            self.walk(rest, hops);
            self.display_buf.truncate(saved_display);
            self.canon_buf.truncate(saved_canon);
        } else if child.is_symlink {
            let saved_canon = self.canon_buf.len();
            self.canon_buf.push('/');
            self.canon_buf.push_str(&child.name);
            let lookup = self.vfs.lookup_with_hops(&self.canon_buf, None, true, hops);
            self.canon_buf.truncate(saved_canon);
            match lookup {
                (
                    VfsLookup::Found {
                        canonical: target_canon,
                        node: VfsNode::Dir { .. },
                    },
                    next_hops,
                ) => {
                    let prev_canon =
                        std::mem::replace(&mut self.canon_buf, target_canon.to_string());
                    let saved_display = self.display_buf.len();
                    push_display(&mut self.display_buf, &child.name);
                    self.walk(rest, next_hops);
                    self.display_buf.truncate(saved_display);
                    self.canon_buf = prev_canon;
                }
                _ => self.stayed_in_mount = true,
            }
        } else {
            self.stayed_in_mount = true;
        }
    }
}

fn push_display(buf: &mut String, part: &str) {
    if !buf.is_empty() {
        buf.push('/');
    }
    buf.push_str(part);
}

fn is_literal_segment(seg: &str, noescape: bool) -> bool {
    !seg.bytes()
        .any(|b| matches!(b, b'*' | b'?' | b'[') || (!noescape && b == b'\\'))
}

fn is_clean_rel(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    for seg in s.as_bytes().split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." || seg == b".." {
            return false;
        }
    }
    true
}

fn strip_mount_prefix<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let root = root.trim_end_matches('/');
    path.strip_prefix(root).and_then(|rest| {
        if rest.is_empty() {
            Some("")
        } else {
            rest.strip_prefix('/')
        }
    })
}

fn normalize_lexical(raw: &str, cwd: Option<&str>) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let full: Cow<'_, str> = if raw.starts_with('/') {
        Cow::Borrowed(raw)
    } else {
        let base = cwd.filter(|c| !c.is_empty())?;
        Cow::Owned(format!("{}/{raw}", base.trim_end_matches('/')))
    };
    let mut stack = Vec::new();
    for seg in full.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    Some(if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    })
}

/// Writes the virtual mount display prefix from `raw_segs` into `out` while skipping `.`
/// components (so `/./app/*.php` writes `/./app` while `/app2/*.php` returns `None`).
fn write_mount_prefix(raw_segs: &[&str], root_seg: &str, out: &mut String) -> Option<usize> {
    for (idx, &seg) in raw_segs.iter().enumerate() {
        if seg == "." {
            continue;
        }
        if seg != root_seg {
            return None;
        }
        for &part in &raw_segs[..=idx] {
            out.push('/');
            out.push_str(part);
        }
        return Some(idx + 1);
    }
    None
}

/// Quickly rejects absolute patterns whose literal prefix before any `{` cannot match `root_seg`
/// (so host patterns like `/tmp/{a,b}...` delegate as `Outside` before VFS brace limits run).
fn pattern_may_target_mount(pattern: &str, root_seg: &str) -> bool {
    for seg in pattern.split('/').filter(|s| !s.is_empty()) {
        if seg == "." {
            continue;
        }
        return seg == root_seg || seg.contains('{') || seg.contains('}');
    }
    false
}

fn expand_braces(pattern: &str, max_outputs: usize, max_steps: usize) -> Option<Vec<String>> {
    let mut work = VecDeque::from([pattern.to_string()]);
    let mut out = Vec::new();
    let mut steps = 0usize;

    while let Some(cur) = work.pop_front() {
        steps += 1;
        if steps > max_steps {
            return None;
        }
        let mut depth = 0usize;
        let mut open = None;
        let mut parts = Vec::new();
        let mut part_start = 0usize;
        let mut close = None;

        for (i, b) in cur.bytes().enumerate() {
            match b {
                b'{' => {
                    if depth == 0 {
                        open = Some(i);
                        part_start = i + 1;
                    }
                    depth += 1;
                }
                b',' if depth == 1 => {
                    parts.push(&cur[part_start..i]);
                    part_start = i + 1;
                }
                b'}' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        parts.push(&cur[part_start..i]);
                        close = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }

        let (Some(open_idx), Some(close_idx)) = (open, close) else {
            if out.len() >= max_outputs {
                return None;
            }
            out.push(cur);
            continue;
        };

        let prefix = &cur[..open_idx];
        let suffix = &cur[close_idx + 1..];
        if out.len() + work.len() + parts.len() > max_outputs {
            return None;
        }
        for part in parts {
            work.push_back(format!("{prefix}{part}{suffix}"));
        }
    }
    Some(out)
}

fn match_segment(pattern: &str, text: &str, noescape: bool) -> bool {
    // POSIX glob: a leading '.' in text must be matched explicitly by a leading '.' in pattern.
    if text.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    if pattern.is_ascii() && text.is_ascii() {
        match_segment_bytes(pattern.as_bytes(), text.as_bytes(), noescape)
    } else {
        match_segment_utf8(pattern, text, noescape)
    }
}

fn match_segment_bytes(p: &[u8], t: &[u8], noescape: bool) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            while pi < p.len() && p[pi] == b'*' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
            continue;
        }
        if let Some(next_pi) = match_single_byte(p, pi, t[ti], noescape) {
            pi = next_pi;
            ti += 1;
            continue;
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
            continue;
        }
        return false;
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_single_byte(p: &[u8], pi: usize, ch: u8, noescape: bool) -> Option<usize> {
    match *p.get(pi)? {
        b'?' => Some(pi + 1),
        b'[' => {
            let mut j = pi + 1;
            let negate = j < p.len() && (p[j] == b'!' || p[j] == b'^');
            if negate {
                j += 1;
            }
            let mut matched = false;
            let start = j;
            while j < p.len() {
                if p[j] == b']' && j != start {
                    break;
                }
                let (lo, next_j) = if !noescape && p[j] == b'\\' {
                    let Some(&ec) = p.get(j + 1) else {
                        j = p.len();
                        break;
                    };
                    (ec, j + 2)
                } else {
                    (p[j], j + 1)
                };
                if next_j + 1 < p.len() && p[next_j] == b'-' && p[next_j + 1] != b']' {
                    let (hi, after_hi) = if !noescape && p[next_j + 1] == b'\\' {
                        let Some(&ec) = p.get(next_j + 2) else {
                            j = p.len();
                            break;
                        };
                        (ec, next_j + 3)
                    } else {
                        (p[next_j + 1], next_j + 2)
                    };
                    matched |= ch >= lo && ch <= hi;
                    j = after_hi;
                } else {
                    matched |= ch == lo;
                    j = next_j;
                }
            }
            if j >= p.len() || p[j] != b']' {
                (ch == b'[').then_some(pi + 1)
            } else {
                (matched != negate).then_some(j + 1)
            }
        }
        b'\\' if !noescape && pi + 1 < p.len() => (ch == p[pi + 1]).then_some(pi + 2),
        c => (ch == c).then_some(pi + 1),
    }
}

fn match_segment_utf8(p: &str, t: &str, noescape: bool) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while let Some(tch) = t[ti..].chars().next() {
        if p[pi..].starts_with('*') {
            while p[pi..].starts_with('*') {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
            continue;
        }
        if let Some(next_pi) = match_single_utf8(p, pi, tch, noescape) {
            pi = next_pi;
            ti += tch.len_utf8();
            continue;
        }
        if let Some(sp) = star_pi {
            let skipped = t[star_ti..].chars().next().expect("star_ti < t.len()");
            star_ti += skipped.len_utf8();
            ti = star_ti;
            pi = sp;
            continue;
        }
        return false;
    }
    while p[pi..].starts_with('*') {
        pi += 1;
    }
    pi == p.len()
}

fn match_single_utf8(p: &str, pi: usize, ch: char, noescape: bool) -> Option<usize> {
    let first = p[pi..].chars().next()?;
    match first {
        '?' => Some(pi + 1),
        '[' => {
            let mut j = pi + 1;
            let negate = matches!(p.as_bytes().get(j), Some(b'!' | b'^'));
            if negate {
                j += 1;
            }
            let mut matched = false;
            let start = j;
            while let Some(c) = p[j..].chars().next() {
                if c == ']' && j != start {
                    break;
                }
                let (lo, next_j) = if !noescape && c == '\\' {
                    let Some(ec) = p[j + 1..].chars().next() else {
                        j = p.len();
                        break;
                    };
                    (ec, j + 1 + ec.len_utf8())
                } else {
                    (c, j + c.len_utf8())
                };
                if p[next_j..].starts_with('-')
                    && let Some(raw_hi) = p[next_j + 1..].chars().next()
                    && raw_hi != ']'
                {
                    let (hi, after_hi) = if !noescape && raw_hi == '\\' {
                        let Some(ec) = p[next_j + 2..].chars().next() else {
                            j = p.len();
                            break;
                        };
                        (ec, next_j + 2 + ec.len_utf8())
                    } else {
                        (raw_hi, next_j + 1 + raw_hi.len_utf8())
                    };
                    matched |= ch >= lo && ch <= hi;
                    j = after_hi;
                } else {
                    matched |= ch == lo;
                    j = next_j;
                }
            }
            if !p[j..].starts_with(']') {
                (ch == '[').then_some(pi + 1)
            } else {
                (matched != negate).then_some(j + 1)
            }
        }
        '\\' if !noescape => match p[pi + 1..].chars().next() {
            Some(ec) => (ch == ec).then_some(pi + 1 + ec.len_utf8()),
            None => (ch == '\\').then_some(pi + 1),
        },
        c => (ch == c).then_some(pi + c.len_utf8()),
    }
}

/// Splits a PHP stream wrapper prefix (`scheme://rest`) matching `php_stream_locate_url_wrapper`.
/// Scheme must be >= 2 characters of `[A-Za-z0-9+.-]` and not `..` (so `..://` is not treated as a scheme).
fn split_scheme(raw: &str) -> Option<(&str, &str)> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'+' | b'-' | b'.'))
    {
        i += 1;
    }
    if i > 1 && raw[i..].starts_with("://") && &raw[..i] != ".." {
        Some((&raw[..i], &raw[i + 3..]))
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
            Spec::Dir("src"),
            Spec::Dir("secret"),
            Spec::Link("src/escape", "../secret/key.txt"),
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
        ];

        for case in cases {
            let target = match vfs.lookup(case.raw, None, true) {
                VfsLookup::Found { canonical, .. } => canonical,
                _ => case.raw,
            };
            let got = vfs.check_open_basedir(target, case.open_basedir, None);
            assert_eq!(got, case.want, "{}", case.name);
        }
    }

    #[test]
    fn vfs_glob_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("a.php", b""),
            Spec::File("b.txt", b""),
            Spec::File(".hidden", b""),
            Spec::File("café.php", b""),
            Spec::File("α.txt", b""),
            Spec::File("].txt", b""),
            Spec::File("[raw.txt", b""),
            Spec::Dir("sub"),
            Spec::File("sub/c.php", b""),
            Spec::Link("dirlink", "sub"),
        ]);

        struct Case {
            name: &'static str,
            pattern: &'static str,
            cwd: Option<&'static str>,
            flags: u32,
            want: GlobLookup,
        }

        let cases = [
            Case {
                name: "outside pattern returns Outside",
                pattern: "/etc/*.conf",
                cwd: None,
                flags: 0,
                want: GlobLookup::Outside,
            },
            Case {
                name: "wildcard skips dotfiles",
                pattern: "/app/*",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec![
                    "/app/[raw.txt".into(),
                    "/app/].txt".into(),
                    "/app/a.php".into(),
                    "/app/b.txt".into(),
                    "/app/café.php".into(),
                    "/app/dirlink".into(),
                    "/app/rapira.toml".into(),
                    "/app/sub".into(),
                    "/app/α.txt".into(),
                ]),
            },
            Case {
                name: "leading dot pattern matches dotfiles",
                pattern: "/app/.*",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/.hidden".into()]),
            },
            Case {
                name: "brace expansion matches multiple suffixes",
                pattern: "/app/*.{php,txt}",
                cwd: None,
                flags: GLOB_BRACE,
                want: GlobLookup::Matches(vec![
                    "/app/[raw.txt".into(),
                    "/app/].txt".into(),
                    "/app/a.php".into(),
                    "/app/b.txt".into(),
                    "/app/café.php".into(),
                    "/app/α.txt".into(),
                ]),
            },
            Case {
                name: "overlapping brace expansion keeps repeated matches when sorted",
                pattern: "/app/{a,a,b}.{php,txt}",
                cwd: None,
                flags: GLOB_BRACE,
                want: GlobLookup::Matches(vec![
                    "/app/a.php".into(),
                    "/app/a.php".into(),
                    "/app/b.txt".into(),
                ]),
            },
            Case {
                name: "overlapping brace expansion keeps repeated matches in order with nosort",
                pattern: "/app/{b.txt,a.php,b.txt}",
                cwd: None,
                flags: GLOB_BRACE | GLOB_NOSORT,
                want: GlobLookup::Matches(vec![
                    "/app/b.txt".into(),
                    "/app/a.php".into(),
                    "/app/b.txt".into(),
                ]),
            },
            Case {
                name: "onlydir with mark matches dirs and dir symlinks with slash",
                pattern: "/app/*",
                cwd: None,
                flags: GLOB_ONLYDIR | GLOB_MARK,
                want: GlobLookup::Matches(vec!["/app/dirlink/".into(), "/app/sub/".into()]),
            },
            Case {
                name: "nocheck returns pattern when nothing matches",
                pattern: "/app/*.none",
                cwd: None,
                flags: GLOB_NOCHECK,
                want: GlobLookup::Matches(vec!["/app/*.none".into()]),
            },
            Case {
                name: "onlydir with nocheck returns empty for missing path",
                pattern: "/app/no-such-dir",
                cwd: None,
                flags: GLOB_ONLYDIR | GLOB_NOCHECK,
                want: GlobLookup::Matches(vec![]),
            },
            Case {
                name: "onlydir with nocheck returns empty for regular file",
                pattern: "/app/a.php",
                cwd: None,
                flags: GLOB_ONLYDIR | GLOB_NOCHECK,
                want: GlobLookup::Matches(vec![]),
            },
            Case {
                name: "relative pattern uses virtual cwd",
                pattern: "*.php",
                cwd: Some("/app/sub"),
                flags: 0,
                want: GlobLookup::Matches(vec!["c.php".into()]),
            },
            Case {
                name: "literal segment and symlink directory recursion preserve display path",
                pattern: "/app/dirlink/*.php",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/dirlink/c.php".into()]),
            },
            Case {
                name: "dot and parent segments preserve display path",
                pattern: "/./app/sub/../*.php",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec![
                    "/./app/sub/../a.php".into(),
                    "/./app/sub/../café.php".into(),
                ]),
            },
            Case {
                name: "utf8 question mark matches single multibyte codepoint",
                pattern: "/app/caf?.php",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/café.php".into()]),
            },
            Case {
                name: "utf8 character class range matches multibyte codepoint",
                pattern: "/app/[α-ω].txt",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/α.txt".into()]),
            },
            Case {
                name: "closing bracket first in class matches literal bracket",
                pattern: "/app/[]a].txt",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/].txt".into()]),
            },
            Case {
                name: "unclosed character class matches literal opening bracket",
                pattern: "/app/[raw.txt",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/[raw.txt".into()]),
            },
            Case {
                name: "escaped opening bracket matches literal bracket",
                pattern: r"/app/\[raw.txt",
                cwd: None,
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/[raw.txt".into()]),
            },
        ];

        for case in cases {
            let got = vfs.glob(case.pattern, case.cwd, case.flags);
            assert_eq!(got, case.want, "{}", case.name);
        }

        let deep_dots = format!("/app/{}a.php", "./".repeat(MAX_GLOB_SEGMENTS + 1));
        assert_eq!(
            vfs.glob(&deep_dots, None, 0),
            GlobLookup::TooComplex,
            "excessive path segments return TooComplex"
        );
    }

    #[test]
    fn vfs_glob_escape_onlydir_and_budget_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("-.txt", b""),
            Spec::File("\\.txt", b""),
            Spec::File("].txt", b""),
            Spec::File("b.txt", b""),
            Spec::File("c.txt", b""),
            Spec::File("é.txt", b""),
            Spec::Dir("[a]"),
            Spec::Dir("dir1"),
            Spec::Dir("dir2"),
        ]);

        struct Case {
            name: &'static str,
            pattern: &'static str,
            flags: u32,
            want: GlobLookup,
        }

        let cases = [
            Case {
                name: "onlydir with nocheck returns existing directory with metacharacters",
                pattern: "/app/[a]",
                flags: GLOB_ONLYDIR | GLOB_NOCHECK,
                want: GlobLookup::Matches(vec!["/app/[a]".into()]),
            },
            Case {
                name: "escaped closing bracket inside class matches literal bracket",
                pattern: r"/app/[\]].txt",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/].txt".into()]),
            },
            Case {
                name: "escaped closing bracket inside class is literal with noescape",
                pattern: r"/app/[\]].txt",
                flags: GLOB_NOESCAPE,
                want: GlobLookup::Matches(vec![]),
            },
            Case {
                name: "escaped dash inside class does not form a range",
                pattern: r"/app/[a\-c].txt",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/-.txt".into(), "/app/c.txt".into()]),
            },
            Case {
                name: "escaped backslash inside class matches literal backslash",
                pattern: r"/app/[\\].txt",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/\\.txt".into()]),
            },
            Case {
                name: "escaped range endpoints match character range",
                pattern: r"/app/[\a-\c].txt",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/b.txt".into(), "/app/c.txt".into()]),
            },
            Case {
                name: "unclosed escaped closing bracket falls back to literal bracket",
                pattern: r"/app/[\].txt",
                flags: 0,
                want: GlobLookup::Matches(vec![]),
            },
            Case {
                name: "negated class with escaped closing bracket excludes closing bracket",
                pattern: r"/app/[!\]].txt",
                flags: 0,
                want: GlobLookup::Matches(vec![
                    "/app/-.txt".into(),
                    "/app/\\.txt".into(),
                    "/app/b.txt".into(),
                    "/app/c.txt".into(),
                    "/app/é.txt".into(),
                ]),
            },
            Case {
                name: "utf8 escaped closing bracket inside class matches literal bracket",
                pattern: r"/app/[\]é].txt",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/].txt".into(), "/app/é.txt".into()]),
            },
            Case {
                name: "utf8 escaped closing bracket inside class is literal with noescape",
                pattern: r"/app/[\]é].txt",
                flags: GLOB_NOESCAPE,
                want: GlobLookup::Matches(vec![]),
            },
            Case {
                name: "utf8 escaped range endpoints match character range",
                pattern: r"/app/[\à-\ü].txt",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/é.txt".into()]),
            },
        ];

        for case in cases {
            assert_eq!(
                vfs.glob(case.pattern, None, case.flags),
                case.want,
                "{}",
                case.name
            );
        }

        let branch_bomb = format!("/app/{}missing", "dir*/../".repeat(17));
        assert_eq!(
            vfs.glob(&branch_bomb, None, 0),
            GlobLookup::TooComplex,
            "exponential parent backtracking returns TooComplex"
        );

        let shared_budget_bomb = format!("/app/{{dir1,dir2}}/../{}missing", "dir*/../".repeat(13));
        assert_eq!(
            vfs.glob(&shared_budget_bomb, None, GLOB_BRACE),
            GlobLookup::TooComplex,
            "brace alternatives share the glob visit budget"
        );
    }
}
