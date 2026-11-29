use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use bytes::Bytes;

use crate::archive::{Bundle, EntryKind, bundle_identity_hash};

const MAX_SYMLINK_DEPTH: usize = 40;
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
    /// Brace expansion exceeded the safety limit.
    TooComplex,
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

        let config_path = format!("{root}/{}", bundle.manifest.config);
        let php_ini_path = bundle
            .manifest
            .php_ini
            .as_ref()
            .map(|p| format!("{root}/{p}"));
        let bundle_id = bundle_identity_hash(&bundle.manifest)
            .unwrap_or_else(|_| bundle.manifest.payload_sha256.clone());

        Self {
            root,
            bundle_id,
            config_path,
            php_ini_path,
            nodes,
            children,
        }
    }

    pub fn root(&self) -> &str {
        &self.root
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

    fn canonical_from_rel(&self, rel: &str) -> String {
        if rel.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{rel}", self.root)
        }
    }

    fn root_segments(&self) -> Vec<&str> {
        self.root
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Resolves `raw` component-by-component, following symlinks before applying `..`
    /// (both in the caller's path and inside symlink targets).
    pub fn lookup(&self, raw: &str, cwd: Option<&str>, follow_last: bool) -> VfsLookup<'_> {
        self.lookup_with_hops(raw, cwd, follow_last, 0).0
    }

    fn lookup_with_hops(
        &self,
        raw: &str,
        cwd: Option<&str>,
        follow_last: bool,
        initial_hops: usize,
    ) -> (VfsLookup<'_>, usize) {
        let stripped = match split_scheme(raw) {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => rest,
            Some(_) => return (VfsLookup::Outside, initial_hops),
            None => raw,
        };
        if stripped.is_empty() {
            return (VfsLookup::Outside, initial_hops);
        }
        let mut must_be_dir = stripped.ends_with('/');
        let full = if stripped.starts_with('/') {
            stripped.to_string()
        } else {
            let Some(base) = cwd else {
                return (VfsLookup::Outside, initial_hops);
            };
            if !is_under_root(base, &self.root) {
                return (VfsLookup::Outside, initial_hops);
            }
            format!("{}/{stripped}", base.trim_end_matches('/'))
        };

        let root_segs = self.root_segments();
        let mut pending: VecDeque<(String, bool)> = full
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| (s.to_string(), false))
            .collect();
        let mut stack: Vec<String> = Vec::new();
        let mut symlinks_followed = initial_hops;

        while let Some((segment, from_symlink)) = pending.pop_front() {
            match segment.as_str() {
                "." => continue,
                ".." => {
                    if from_symlink
                        && stack.len() == root_segs.len()
                        && stack_in_mount(&stack, &root_segs)
                    {
                        return (VfsLookup::NotFound, symlinks_followed);
                    }
                    stack.pop();
                    continue;
                }
                _ => {}
            }

            stack.push(segment);
            if stack.len() > root_segs.len() && stack_in_mount(&stack, &root_segs) {
                let cur_rel = stack[root_segs.len()..].join("/");
                let Some(node) = self.nodes.get(&cur_rel) else {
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
                        stack.pop();
                        let target_parts: Vec<String> = target
                            .split('/')
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .collect();
                        for part in target_parts.into_iter().rev() {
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

        if !stack_in_mount(&stack, &root_segs) {
            return (VfsLookup::Outside, symlinks_followed);
        }
        let final_rel = stack[root_segs.len()..].join("/");
        let res = match self.nodes.get(&final_rel) {
            Some(node) => VfsLookup::Found {
                canonical: self.canonical_from_rel(&final_rel),
                node,
            },
            None => VfsLookup::NotFound,
        };
        (res, symlinks_followed)
    }

    /// Lists children of a directory (following symlinks).
    pub fn list_dir(
        &self,
        raw: &str,
        cwd: Option<&str>,
    ) -> Result<Option<&[DirEntry]>, VfsDirError> {
        self.list_dir_with_canonical(raw, cwd)
            .map(|opt| opt.map(|(_, entries)| entries))
    }

    /// Lists children of a directory (following symlinks) and returns its canonical path.
    pub fn list_dir_with_canonical(
        &self,
        raw: &str,
        cwd: Option<&str>,
    ) -> Result<Option<(String, &[DirEntry])>, VfsDirError> {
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
                Ok(Some((canonical, entries)))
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
        if stripped.is_empty() {
            return GlobLookup::Outside;
        }
        let is_relative = !stripped.starts_with('/');
        let base_cwd = if is_relative {
            match cwd {
                Some(c) if is_under_root(c, &self.root) => Some(c),
                _ => return GlobLookup::Outside,
            }
        } else {
            None
        };

        let root_segs = self.root_segments();
        if !is_relative && !pattern_may_target_mount(stripped, &root_segs) {
            return GlobLookup::Outside;
        }

        let expanded = if flags & GLOB_BRACE != 0 {
            let Some(out) = expand_braces(stripped, MAX_BRACE_EXPANSIONS, MAX_BRACE_STEPS) else {
                return GlobLookup::TooComplex;
            };
            out
        } else {
            vec![stripped.to_string()]
        };

        let noescape = flags & GLOB_NOESCAPE != 0;
        let only_dir = flags & GLOB_ONLYDIR != 0;
        let mark = flags & GLOB_MARK != 0;

        let mut matches = Vec::new();
        let mut any_targeted_mount = false;

        for pat in &expanded {
            let trailing_slash = pat.ends_with('/');
            let (start_canon, start_display, pat_segs): (String, String, Vec<&str>) =
                if let Some(c) = base_cwd {
                    let VfsLookup::Found {
                        canonical,
                        node: VfsNode::Dir { .. },
                    } = self.lookup(c, None, true)
                    else {
                        continue;
                    };
                    let segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
                    (canonical, String::new(), segs)
                } else {
                    let raw_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
                    let Some((consumed, display_prefix)) =
                        match_mount_prefix(&raw_segs, &root_segs)
                    else {
                        continue;
                    };
                    (
                        self.root.clone(),
                        display_prefix,
                        raw_segs[consumed..].to_vec(),
                    )
                };

            let mut stayed_in_mount = false;
            self.walk_glob(
                &start_canon,
                &start_display,
                &pat_segs,
                0,
                noescape,
                only_dir || trailing_slash,
                mark || trailing_slash,
                &mut stayed_in_mount,
                &mut matches,
            );
            if stayed_in_mount {
                any_targeted_mount = true;
            }
        }

        if !any_targeted_mount {
            return GlobLookup::Outside;
        }

        if flags & GLOB_NOSORT == 0 {
            matches.sort();
        }
        // Preserve unique matches when brace expansion overlaps.
        let mut deduped = Vec::with_capacity(matches.len());
        let mut seen = HashSet::with_capacity(matches.len());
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

    #[allow(clippy::too_many_arguments)]
    fn walk_glob(
        &self,
        cur_canon: &str,
        cur_display: &str,
        pat_segs: &[&str],
        hops: usize,
        noescape: bool,
        require_dir: bool,
        append_slash: bool,
        stayed_in_mount: &mut bool,
        out: &mut Vec<String>,
    ) {
        let Some((&seg, rest)) = pat_segs.split_first() else {
            *stayed_in_mount = true;
            let mut result = cur_display.to_string();
            if append_slash && !result.ends_with('/') {
                result.push('/');
            }
            out.push(result);
            return;
        };

        let join_display = |base: &str, part: &str| -> String {
            if base.is_empty() {
                part.to_string()
            } else {
                format!("{base}/{part}")
            }
        };

        match seg {
            "." => {
                let next_display = join_display(cur_display, ".");
                self.walk_glob(
                    cur_canon,
                    &next_display,
                    rest,
                    hops,
                    noescape,
                    require_dir,
                    append_slash,
                    stayed_in_mount,
                    out,
                );
            }
            ".." => {
                let Some(rel) = strip_mount_prefix(cur_canon, &self.root) else {
                    return;
                };
                if rel.is_empty() {
                    return;
                }
                let parent_rel = match rel.rsplit_once('/') {
                    Some((p, _)) => p,
                    None => "",
                };
                let parent_canon = self.canonical_from_rel(parent_rel);
                let next_display = join_display(cur_display, "..");
                self.walk_glob(
                    &parent_canon,
                    &next_display,
                    rest,
                    hops,
                    noescape,
                    require_dir,
                    append_slash,
                    stayed_in_mount,
                    out,
                );
            }
            _ => {
                let Some(rel) = strip_mount_prefix(cur_canon, &self.root) else {
                    return;
                };
                let Some(children) = self.children.get(rel) else {
                    *stayed_in_mount = true;
                    return;
                };
                let mut matched_any = false;
                for child in children {
                    if !match_segment(seg, &child.name, noescape) {
                        continue;
                    }
                    matched_any = true;
                    let child_canon = if cur_canon == self.root {
                        format!("{}/{}", self.root, child.name)
                    } else {
                        format!("{cur_canon}/{}", child.name)
                    };
                    let child_display = join_display(cur_display, &child.name);

                    if rest.is_empty() {
                        *stayed_in_mount = true;
                        let effective_dir = if child.is_symlink {
                            match self.lookup_with_hops(&child_canon, None, true, hops).0 {
                                VfsLookup::Found {
                                    node: VfsNode::Dir { .. },
                                    ..
                                } => true,
                                VfsLookup::Loop => continue,
                                _ => false,
                            }
                        } else {
                            child.is_dir
                        };
                        if require_dir && !effective_dir {
                            continue;
                        }
                        let mut result = child_display;
                        if append_slash && effective_dir && !result.ends_with('/') {
                            result.push('/');
                        }
                        out.push(result);
                    } else if child.is_dir {
                        self.walk_glob(
                            &child_canon,
                            &child_display,
                            rest,
                            hops,
                            noescape,
                            require_dir,
                            append_slash,
                            stayed_in_mount,
                            out,
                        );
                    } else if child.is_symlink {
                        match self.lookup_with_hops(&child_canon, None, true, hops) {
                            (
                                VfsLookup::Found {
                                    canonical: target_canon,
                                    node: VfsNode::Dir { .. },
                                },
                                next_hops,
                            ) => {
                                self.walk_glob(
                                    &target_canon,
                                    &child_display,
                                    rest,
                                    next_hops,
                                    noescape,
                                    require_dir,
                                    append_slash,
                                    stayed_in_mount,
                                    out,
                                );
                            }
                            _ => {
                                *stayed_in_mount = true;
                            }
                        }
                    } else {
                        *stayed_in_mount = true;
                    }
                }
                if !matched_any {
                    *stayed_in_mount = true;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsDirError {
    NotFound,
    NotDir,
    Loop,
}

fn stack_in_mount(stack: &[String], root_segs: &[&str]) -> bool {
    stack.len() >= root_segs.len() && stack.iter().zip(root_segs.iter()).all(|(a, b)| a == b)
}

/// Recognizes the virtual mount prefix in `raw_segs` while skipping `.` components
/// (so `/./app/*.php` matches `/app` while `/app2/*.php` returns `None`).
fn match_mount_prefix(raw_segs: &[&str], root_segs: &[&str]) -> Option<(usize, String)> {
    let mut matched = 0usize;
    let mut display_parts = Vec::new();
    for (idx, &seg) in raw_segs.iter().enumerate() {
        if seg == "." {
            display_parts.push(seg);
            continue;
        }
        if seg == root_segs[matched] {
            display_parts.push(seg);
            matched += 1;
            if matched == root_segs.len() {
                return Some((idx + 1, format!("/{}", display_parts.join("/"))));
            }
        } else {
            return None;
        }
    }
    None
}

fn strip_mount_prefix<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let root = root.trim_end_matches('/');
    if path == root {
        Some("")
    } else {
        path.strip_prefix(root)?.strip_prefix('/')
    }
}

fn is_under_root(path: &str, root: &str) -> bool {
    let clean = path.trim_end_matches('/');
    clean == root || clean.starts_with(&format!("{root}/"))
}

/// Quickly rejects absolute patterns whose literal prefix before any `{` cannot match `root_segs`
/// (so host patterns like `/tmp/{a,b}...` delegate as `Outside` before VFS brace limits run).
fn pattern_may_target_mount(pattern: &str, root_segs: &[&str]) -> bool {
    let mut matched = 0usize;
    for seg in pattern.split('/').filter(|s| !s.is_empty()) {
        if seg.contains('{') || seg.contains('}') {
            return true;
        }
        if seg == "." {
            continue;
        }
        if matched < root_segs.len() {
            if seg == root_segs[matched] {
                matched += 1;
                if matched == root_segs.len() {
                    return true;
                }
            } else {
                return false;
            }
        }
    }
    matched == root_segs.len()
}

fn expand_braces(pattern: &str, max_outputs: usize, max_steps: usize) -> Option<Vec<String>> {
    let mut work: VecDeque<String> = VecDeque::new();
    work.push_back(pattern.to_string());
    let mut out = Vec::new();
    let mut steps = 0usize;

    while let Some(cur) = work.pop_front() {
        steps += 1;
        if steps > max_steps {
            return None;
        }
        let bytes = cur.as_bytes();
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
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            while pi < p.len() && p[pi] == '*' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
            continue;
        }
        if let Some(next_pi) = match_single_token(&p, pi, t[ti], noescape) {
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
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_single_token(p: &[char], pi: usize, ch: char, noescape: bool) -> Option<usize> {
    let &tok = p.get(pi)?;
    match tok {
        '?' => Some(pi + 1),
        '[' => {
            let mut j = pi + 1;
            let negate = j < p.len() && (p[j] == '!' || p[j] == '^');
            if negate {
                j += 1;
            }
            let mut matched = false;
            let start = j;
            while j < p.len() && (p[j] != ']' || j == start) {
                if j + 2 < p.len() && p[j + 1] == '-' && p[j + 2] != ']' {
                    if ch >= p[j] && ch <= p[j + 2] {
                        matched = true;
                    }
                    j += 3;
                } else {
                    if ch == p[j] {
                        matched = true;
                    }
                    j += 1;
                }
            }
            if j >= p.len() || p[j] != ']' {
                // Unclosed '[' matches literally.
                (ch == '[').then_some(pi + 1)
            } else {
                (matched != negate).then_some(j + 1)
            }
        }
        '\\' if !noescape && pi + 1 < p.len() => (ch == p[pi + 1]).then_some(pi + 2),
        c => (ch == c).then_some(pi + 1),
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
