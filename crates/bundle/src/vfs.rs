use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;

use crate::archive::{Bundle, EntryKind, resolve_relative_link};

const MAX_SYMLINK_DEPTH: usize = 40;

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
        canonical: String,
        node: &'a VfsNode,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum GlobLookup {
    /// Pattern targets paths outside `/app`; caller should delegate to PHP's native `glob()`.
    Outside,
    /// Pattern targets `/app`; returns matched virtual paths.
    Matches(Vec<String>),
}

/// Read-only in-memory virtual filesystem built from a verified `Bundle`.
#[derive(Debug)]
pub struct Vfs {
    root: String,
    config_path: String,
    php_ini_path: Option<String>,
    nodes: HashMap<String, VfsNode>,
    children: HashMap<String, Vec<DirEntry>>,
    all_paths: Vec<String>,
}

impl Vfs {
    /// Builds an indexed in-memory VFS from a decoded `Bundle`.
    pub fn from_bundle(bundle: &Bundle) -> Self {
        let root = bundle.manifest.root.clone();
        let mut nodes: HashMap<String, VfsNode> =
            HashMap::with_capacity(bundle.manifest.entries.len() + 1);
        let mut child_maps: HashMap<String, BTreeMap<String, (bool, bool)>> = HashMap::new();

        let root_mtime = bundle.manifest.created_at.max(1);
        nodes.insert(
            String::new(),
            VfsNode::Dir {
                meta: VfsMeta {
                    is_dir: true,
                    is_symlink: false,
                    size: 0,
                    mode: 0o755,
                    mtime: root_mtime,
                    ino: 1,
                },
            },
        );
        child_maps.entry(String::new()).or_default();

        let mut next_ino = 2u64;
        for entry in &bundle.manifest.entries {
            let mtime = entry.mtime.max(1);
            let node = match &entry.kind {
                EntryKind::Dir => VfsNode::Dir {
                    meta: VfsMeta {
                        is_dir: true,
                        is_symlink: false,
                        size: 0,
                        mode: entry.mode,
                        mtime,
                        ino: next_ino,
                    },
                },
                EntryKind::File { offset, size, .. } => {
                    let start = *offset as usize;
                    let end = start + *size as usize;
                    VfsNode::File {
                        data: bundle.payload.slice(start..end),
                        meta: VfsMeta {
                            is_dir: false,
                            is_symlink: false,
                            size: *size,
                            mode: entry.mode,
                            mtime,
                            ino: next_ino,
                        },
                    }
                }
                EntryKind::Symlink { target } => VfsNode::Symlink {
                    target: target.clone(),
                    meta: VfsMeta {
                        is_dir: false,
                        is_symlink: true,
                        size: target.len() as u64,
                        mode: 0o777,
                        mtime,
                        ino: next_ino,
                    },
                },
            };
            next_ino += 1;

            // Ensure implicit parent directories exist.
            let mut cur = entry.path.as_str();
            while let Some((parent, child_name)) = cur.rsplit_once('/') {
                let (is_dir, is_symlink) = if cur == entry.path {
                    (
                        matches!(entry.kind, EntryKind::Dir),
                        matches!(entry.kind, EntryKind::Symlink { .. }),
                    )
                } else {
                    (true, false)
                };
                child_maps
                    .entry(parent.to_string())
                    .or_default()
                    .insert(child_name.to_string(), (is_dir, is_symlink));

                if !nodes.contains_key(parent) {
                    nodes.insert(
                        parent.to_string(),
                        VfsNode::Dir {
                            meta: VfsMeta {
                                is_dir: true,
                                is_symlink: false,
                                size: 0,
                                mode: 0o755,
                                mtime: root_mtime,
                                ino: next_ino,
                            },
                        },
                    );
                    next_ino += 1;
                }
                cur = parent;
            }
            if !cur.is_empty() {
                let (is_dir, is_symlink) = if cur == entry.path {
                    (
                        matches!(entry.kind, EntryKind::Dir),
                        matches!(entry.kind, EntryKind::Symlink { .. }),
                    )
                } else {
                    (true, false)
                };
                child_maps
                    .entry(String::new())
                    .or_default()
                    .insert(cur.to_string(), (is_dir, is_symlink));
            }

            if matches!(entry.kind, EntryKind::Dir) {
                child_maps.entry(entry.path.clone()).or_default();
            }
            nodes.insert(entry.path.clone(), node);
        }

        let children: HashMap<String, Vec<DirEntry>> = child_maps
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

        let mut all_paths: Vec<String> = nodes.keys().cloned().collect();
        all_paths.sort();

        let config_path = format!("{root}/{}", bundle.manifest.config);
        let php_ini_path = bundle
            .manifest
            .php_ini
            .as_ref()
            .map(|p| format!("{root}/{p}"));

        Self {
            root,
            config_path,
            php_ini_path,
            nodes,
            children,
            all_paths,
        }
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn config_path(&self) -> &str {
        &self.config_path
    }

    pub fn php_ini_path(&self) -> Option<&str> {
        self.php_ini_path.as_deref()
    }

    /// Normalizes a path against `cwd` (when relative) and strips `file://`.
    /// Returns `Some(rel)` if inside `self.root`, or `None` if outside (including non-`file://` stream wrappers).
    pub fn normalize_rel(&self, raw: &str, cwd: Option<&str>) -> Option<String> {
        let stripped = match split_scheme(raw) {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => rest,
            Some(_) => return None,
            None => raw,
        };
        if stripped.is_empty() {
            return None;
        }
        let full = if stripped.starts_with('/') {
            stripped.to_string()
        } else {
            let base = cwd?;
            if !is_under_root(base, &self.root) {
                return None;
            }
            format!("{}/{stripped}", base.trim_end_matches('/'))
        };

        let mut stack: Vec<&str> = Vec::new();
        for part in full.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                seg => stack.push(seg),
            }
        }
        let normalized = format!("/{}", stack.join("/"));
        let root = self.root.trim_end_matches('/');
        if normalized == root {
            return Some(String::new());
        }
        normalized
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(ToOwned::to_owned)
    }

    fn canonical_from_rel(&self, rel: &str) -> String {
        if rel.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{rel}", self.root)
        }
    }

    /// Resolves `raw` (following symlinks on intermediate directories, and optionally the final entry).
    pub fn lookup(&self, raw: &str, cwd: Option<&str>, follow_last: bool) -> VfsLookup<'_> {
        let Some(rel) = self.normalize_rel(raw, cwd) else {
            return VfsLookup::Outside;
        };
        if rel.is_empty() {
            return match self.nodes.get("") {
                Some(node) => VfsLookup::Found {
                    canonical: self.root.clone(),
                    node,
                },
                None => VfsLookup::NotFound,
            };
        }

        let mut pending: Vec<String> = rel.split('/').map(ToOwned::to_owned).collect();
        let mut resolved: Vec<String> = Vec::new();
        let mut symlinks_followed = 0usize;

        while !pending.is_empty() {
            let segment = pending.remove(0);
            match segment.as_str() {
                "" | "." => continue,
                ".." => {
                    if resolved.pop().is_none() {
                        return VfsLookup::Outside;
                    }
                    continue;
                }
                _ => {}
            }

            let is_last = pending.is_empty();
            resolved.push(segment);
            let cur_rel = resolved.join("/");
            let Some(node) = self.nodes.get(&cur_rel) else {
                return VfsLookup::NotFound;
            };

            match node {
                VfsNode::Symlink { target, .. } if !is_last || follow_last => {
                    symlinks_followed += 1;
                    if symlinks_followed > MAX_SYMLINK_DEPTH {
                        return VfsLookup::Loop;
                    }
                    let Ok(next_rel) = resolve_relative_link(&cur_rel, target) else {
                        return VfsLookup::NotFound;
                    };
                    resolved.clear();
                    if !next_rel.is_empty() {
                        let mut target_parts: Vec<String> =
                            next_rel.split('/').map(ToOwned::to_owned).collect();
                        target_parts.extend(pending);
                        pending = target_parts;
                    }
                }
                VfsNode::File { .. } if !is_last => {
                    return VfsLookup::NotFound;
                }
                _ => {}
            }
        }

        let final_rel = resolved.join("/");
        match self.nodes.get(&final_rel) {
            Some(node) => VfsLookup::Found {
                canonical: self.canonical_from_rel(&final_rel),
                node,
            },
            None => VfsLookup::NotFound,
        }
    }

    /// Lists children of a directory (following symlinks).
    pub fn list_dir(
        &self,
        raw: &str,
        cwd: Option<&str>,
    ) -> Result<Option<&[DirEntry]>, VfsDirError> {
        match self.lookup(raw, cwd, true) {
            VfsLookup::Outside => Ok(None),
            VfsLookup::NotFound => Err(VfsDirError::NotFound),
            VfsLookup::Loop => Err(VfsDirError::Loop),
            VfsLookup::Found {
                canonical,
                node: VfsNode::Dir { .. },
            } => {
                let rel = canonical
                    .strip_prefix(&self.root)
                    .unwrap_or("")
                    .trim_start_matches('/');
                let entries = self.children.get(rel).map(Vec::as_slice).unwrap_or(&[]);
                Ok(Some(entries))
            }
            VfsLookup::Found { .. } => Err(VfsDirError::NotDir),
        }
    }

    /// Evaluates a POSIX-style `glob()` pattern against the VFS when it targets `/app`.
    pub fn glob(&self, pattern: &str, cwd: Option<&str>, flags: u32) -> GlobLookup {
        let stripped = match split_scheme(pattern) {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("glob") => rest,
            Some(_) => return GlobLookup::Outside,
            None => pattern,
        };
        let is_relative = !stripped.starts_with('/');
        let base_cwd = if is_relative {
            match cwd {
                Some(c) if is_under_root(c, &self.root) => Some(c),
                _ => return GlobLookup::Outside,
            }
        } else {
            if !pattern_targets_root(stripped, &self.root) {
                return GlobLookup::Outside;
            }
            None
        };

        let expanded = if flags & GLOB_BRACE != 0 {
            expand_braces(stripped)
        } else {
            vec![stripped.to_string()]
        };

        let noescape = flags & GLOB_NOESCAPE != 0;
        let only_dir = flags & GLOB_ONLYDIR != 0;
        let mark = flags & GLOB_MARK != 0;

        let mut matches = Vec::new();
        for pat in &expanded {
            let full_pat = match base_cwd {
                Some(c) => format!("{}/{pat}", c.trim_end_matches('/')),
                None => pat.clone(),
            };
            let normalized_pat = normalize_pattern_dots(&full_pat);
            let Some(rel_pat) = normalized_pat
                .strip_prefix(&self.root)
                .map(|s| s.trim_start_matches('/'))
            else {
                continue;
            };
            let pat_segs: Vec<&str> = if rel_pat.is_empty() {
                Vec::new()
            } else {
                rel_pat.split('/').collect()
            };

            for rel in &self.all_paths {
                let node = &self.nodes[rel];
                let effective_dir = match node {
                    VfsNode::Dir { .. } => true,
                    VfsNode::File { .. } => false,
                    VfsNode::Symlink { .. } => matches!(
                        self.lookup(&self.canonical_from_rel(rel), None, true),
                        VfsLookup::Found {
                            node: VfsNode::Dir { .. },
                            ..
                        }
                    ),
                };
                if only_dir && !effective_dir {
                    continue;
                }
                let path_segs: Vec<&str> = if rel.is_empty() {
                    Vec::new()
                } else {
                    rel.split('/').collect()
                };
                if path_segs.len() != pat_segs.len() {
                    continue;
                }
                if path_segs
                    .iter()
                    .zip(pat_segs.iter())
                    .all(|(seg, p)| match_segment(p, seg, noescape))
                {
                    let mut out_path = if is_relative {
                        let cwd_rel = base_cwd
                            .unwrap_or(&self.root)
                            .strip_prefix(&self.root)
                            .unwrap_or("")
                            .trim_start_matches('/');
                        if cwd_rel.is_empty() {
                            rel.clone()
                        } else if let Some(sub) =
                            rel.strip_prefix(cwd_rel).and_then(|s| s.strip_prefix('/'))
                        {
                            sub.to_string()
                        } else {
                            self.canonical_from_rel(rel)
                        }
                    } else {
                        self.canonical_from_rel(rel)
                    };
                    if mark && effective_dir && !out_path.ends_with('/') {
                        out_path.push('/');
                    }
                    matches.push(out_path);
                }
            }
        }

        if flags & GLOB_NOSORT == 0 {
            matches.sort();
        }
        // Preserve unique matches when brace expansion overlaps.
        let mut deduped = Vec::with_capacity(matches.len());
        let mut seen = std::collections::HashSet::with_capacity(matches.len());
        for m in matches {
            if seen.insert(m.clone()) {
                deduped.push(m);
            }
        }

        if deduped.is_empty() && flags & GLOB_NOCHECK != 0 {
            deduped.push(stripped.to_string());
        }
        GlobLookup::Matches(deduped)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsDirError {
    NotFound,
    NotDir,
    Loop,
}

fn is_under_root(path: &str, root: &str) -> bool {
    let clean = path.trim_end_matches('/');
    clean == root || clean.starts_with(&format!("{root}/"))
}

fn pattern_targets_root(pattern: &str, root: &str) -> bool {
    pattern == root || pattern.starts_with(&format!("{root}/"))
}

fn normalize_pattern_dots(pat: &str) -> String {
    let mut stack = Vec::new();
    for seg in pat.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    format!("/{}", stack.join("/"))
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let bytes = pattern.as_bytes();
    let mut depth = 0usize;
    let mut open = None;
    let mut parts = Vec::new();
    let mut part_start = 0usize;
    let mut close = None;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => {
                if depth == 0 {
                    open = Some(i);
                    part_start = i + 1;
                }
                depth += 1;
            }
            b',' if depth == 1 => {
                parts.push(&pattern[part_start..i]);
                part_start = i + 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    parts.push(&pattern[part_start..i]);
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }

    let (Some(open_idx), Some(close_idx)) = (open, close) else {
        return vec![pattern.to_string()];
    };
    let prefix = &pattern[..open_idx];
    let suffix = &pattern[close_idx + 1..];
    let mut out = Vec::new();
    for part in parts {
        let combined = format!("{prefix}{part}{suffix}");
        out.extend(expand_braces(&combined));
    }
    out
}

fn match_segment(pattern: &str, text: &str, noescape: bool) -> bool {
    // POSIX glob: a leading '.' in text must be matched explicitly by a leading '.' in pattern.
    if text.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    fn inner(p: &[char], t: &[char], noescape: bool) -> bool {
        let mut pi = 0;
        let mut ti = 0;
        while pi < p.len() {
            match p[pi] {
                '*' => {
                    while pi < p.len() && p[pi] == '*' {
                        pi += 1;
                    }
                    if pi == p.len() {
                        return true;
                    }
                    for next_ti in ti..=t.len() {
                        if inner(&p[pi..], &t[next_ti..], noescape) {
                            return true;
                        }
                    }
                    return false;
                }
                '?' => {
                    if ti >= t.len() {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                }
                '[' => {
                    if ti >= t.len() {
                        return false;
                    }
                    let mut j = pi + 1;
                    let negate = j < p.len() && (p[j] == '!' || p[j] == '^');
                    if negate {
                        j += 1;
                    }
                    let mut matched = false;
                    let start = j;
                    while j < p.len() && (p[j] != ']' || j == start) {
                        if j + 2 < p.len() && p[j + 1] == '-' && p[j + 2] != ']' {
                            if t[ti] >= p[j] && t[ti] <= p[j + 2] {
                                matched = true;
                            }
                            j += 3;
                        } else {
                            if t[ti] == p[j] {
                                matched = true;
                            }
                            j += 1;
                        }
                    }
                    if j >= p.len() || p[j] != ']' {
                        // Unclosed '[' matches literally.
                        if t[ti] != '[' {
                            return false;
                        }
                        pi += 1;
                        ti += 1;
                    } else {
                        if matched == negate {
                            return false;
                        }
                        pi = j + 1;
                        ti += 1;
                    }
                }
                '\\' if !noescape && pi + 1 < p.len() => {
                    pi += 1;
                    if ti >= t.len() || t[ti] != p[pi] {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                }
                c => {
                    if ti >= t.len() || t[ti] != c {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                }
            }
        }
        ti == t.len()
    }

    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    inner(&p, &t, noescape)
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
