use std::borrow::Cow;

use super::{
    DirEntry, MOUNT_ROOT, MOUNT_SEG, Vfs, VfsLookup, VfsNode, split_scheme_bytes,
    strip_mount_prefix,
};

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

#[derive(Debug, PartialEq, Eq)]
pub enum GlobLookup {
    /// Pattern targets paths outside `/app`; the caller delegates to PHP's native `glob()`.
    Outside,
    /// Return virtual paths and host alternatives in expansion order.
    Matches {
        paths: Vec<GlobItem>,
        /// PHP returns false if access checks removed a path and no result remains.
        blocked: bool,
    },
    /// Pattern exceeded a glob complexity limit.
    TooComplex,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GlobItem {
    Path(String),
    /// PHP expands this alternative with the virtual directory callbacks.
    NativePattern(Vec<u8>),
}

/// All alternatives share the same visit limit, including those that PHP expands.
pub struct GlobLimits {
    path_max: usize,
    pub remaining_visits: usize,
}

impl GlobLimits {
    pub fn new(path_max: usize) -> Self {
        Self {
            path_max,
            remaining_visits: MAX_GLOB_VISITS,
        }
    }

    fn vcwd_limit(&self, path: &str, cwd: Option<&str>) -> usize {
        let base = cwd.filter(|_| !path.starts_with('/'));
        self.path_max
            .saturating_sub(1 + base.map_or(0, |s| s.len() + 1))
    }
}

impl From<&str> for GlobItem {
    fn from(path: &str) -> Self {
        Self::Path(path.to_owned())
    }
}

impl Vfs {
    /// Evaluates a POSIX-style `glob()` pattern against the VFS when it targets `/app`.
    pub fn glob(
        &self,
        pattern: &[u8],
        cwd: Option<&str>,
        flags: u32,
        open_basedir: &[u8],
        limits: &mut GlobLimits,
    ) -> GlobLookup {
        let pattern = if pattern
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"glob://"))
        {
            &pattern[7..]
        } else if !pattern.starts_with(b"/")
            && pattern.contains(&b':')
            && split_scheme_bytes(pattern).is_some()
        {
            return GlobLookup::Outside;
        } else {
            pattern
        };
        if pattern.is_empty() {
            return GlobLookup::Outside;
        }
        let noescape = flags & GLOB_NOESCAPE != 0;
        let is_relative = !pattern.starts_with(b"/");
        let normalized = unquote_separators(pattern, noescape);
        let stripped = normalized.as_ref();
        let base_cwd = cwd.filter(|c| strip_mount_prefix(c).is_some());

        let expanded = if flags & GLOB_BRACE != 0 && stripped.contains(&b'{') {
            if (base_cwd.is_none() || stripped.starts_with(b"/")) && host_only(stripped, flags) {
                return GlobLookup::Outside;
            }
            let Some(out) = expand_braces(stripped, noescape) else {
                return GlobLookup::TooComplex;
            };
            out
        } else {
            Vec::new()
        };

        let mut walker = GlobWalker {
            vfs: self,
            flags,
            needs_native: false,
            budget_exceeded: false,
            lookup_limit: limits.path_max,
            limits,
            canon_buf: String::new(),
            display_buf: String::new(),
            out: Vec::new(),
        };
        let mut in_mount = false;
        let single = expanded.is_empty().then_some(stripped);
        for bytes in single.into_iter().chain(expanded.iter().map(Vec::as_slice)) {
            // A host-only pattern uses PHP's limits. A mixed pattern shares
            // the VFS limits across all alternatives.
            walker.budget_exceeded |= too_deep(bytes);
            // A wildcard can replace part of a UTF-8 character. PHP matches
            // these patterns byte by byte with the same directory callbacks.
            let Ok(pat) = str::from_utf8(bytes) else {
                in_mount = true;
                walker.out.push(GlobItem::NativePattern(bytes.to_vec()));
                continue;
            };
            if pat.is_empty() {
                if base_cwd.is_some() {
                    in_mount = true;
                    if flags & GLOB_NOCHECK != 0 {
                        walker.out.push(pat.into());
                    }
                } else {
                    walker.out.push(GlobItem::NativePattern(Vec::new()));
                }
                continue;
            }
            let Some(pattern) = php_pattern(pat, flags) else {
                in_mount = true;
                continue;
            };
            walker.canon_buf.clear();
            walker.display_buf.clear();
            let mounted = super::is_mount_path(pattern);
            let rest = if mounted {
                &pattern[MOUNT_ROOT.len()..]
            } else if let Some(base) = base_cwd.filter(|_| !pat.starts_with('/')) {
                let VfsLookup::Found {
                    canonical,
                    node: VfsNode::Dir { .. },
                } = self.lookup(base, None, true)
                else {
                    continue;
                };
                walker.canon_buf.push_str(canonical);
                pattern
            } else {
                let mount_name = peek_mount_segment(pattern, noescape);
                if !pat.starts_with('/') || unescape(mount_name, noescape) != MOUNT_SEG {
                    // A host component such as ".?" can match the parent directory.
                    let at_root = pat.starts_with('/') || cwd.is_none_or(|dir| dir == "/");
                    in_mount |= (at_root && match_segment(mount_name, MOUNT_SEG, flags))
                        || (pattern.contains('.') && !host_only(bytes, flags));
                    if !in_mount && expanded.is_empty() {
                        return GlobLookup::Outside;
                    }
                    walker.out.push(GlobItem::NativePattern(bytes.to_vec()));
                    continue;
                }
                let mount = mount_segment(pattern, noescape, &mut walker.display_buf);
                walker.display_buf.push_str(MOUNT_SEG);
                walker.canon_buf.push_str(MOUNT_ROOT);
                mount.rest
            };

            in_mount = true;
            if walker.budget_exceeded {
                break;
            }
            if is_relative {
                // ZTS PHP checks the working directory and the separator before
                // it expands dot components for lstat.
                walker.lookup_limit = walker.limits.vcwd_limit(pat, base_cwd);
                if pat.len() >= walker.lookup_limit || needs_vcwd(pat, noescape) {
                    // PHP removes parents before lstat. Charge the walk before
                    // this step. The callback charges the final lookup.
                    let mut cost = 0usize;
                    for part in rest.split('/').filter(|s| !s.is_empty()) {
                        cost += if matches!(part, "." | "..") { 1 } else { 2 };
                    }
                    let Some(left) = walker
                        .limits
                        .remaining_visits
                        .checked_sub(cost.saturating_sub(1))
                    else {
                        return GlobLookup::TooComplex;
                    };
                    walker.limits.remaining_visits = left;
                    walker.out.push(GlobItem::NativePattern(bytes.to_vec()));
                    continue;
                }
            }
            walker.needs_native = false;
            let start = walker.out.len();
            // Count each component when brace alternatives share the visit limit.
            if mounted
                && expanded.is_empty()
                && !rest.contains(['*', '?', '[', '\\'])
                && !rest.contains("..")
            {
                walker.literal(pat);
            } else {
                if mounted {
                    walker.canon_buf.reserve(pattern.len());
                    walker.display_buf.reserve(pattern.len());
                    walker.canon_buf.push_str(MOUNT_ROOT);
                    walker.display_buf.push_str(MOUNT_ROOT);
                }
                walker.walk(rest, 0);
            }
            if walker.budget_exceeded {
                return GlobLookup::TooComplex;
            }
            if walker.needs_native {
                // PHP must sort all matches for this alternative together.
                walker.out.truncate(start);
                walker.out.push(GlobItem::NativePattern(bytes.to_vec()));
                continue;
            }
            if walker.out.len() == start && flags & GLOB_NOCHECK != 0 {
                walker
                    .out
                    .push(GlobItem::Path(unescape(pat, noescape).into_owned()));
            } else if flags & GLOB_NOSORT == 0 {
                walker.out[start..].sort_unstable();
            }
        }

        if !in_mount {
            return GlobLookup::Outside;
        }
        if walker.budget_exceeded {
            return GlobLookup::TooComplex;
        }
        // PHP checks access after fallback and before GLOB_ONLYDIR.
        // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/standard/dir.c#L519-L551
        let mut paths = walker.out;
        let mut blocked = false;
        let only_dirs = flags & GLOB_ONLYDIR != 0;
        if !open_basedir.is_empty() || only_dirs {
            let cwd_bytes = cwd.map(str::as_bytes);
            paths.retain(|item| {
                let GlobItem::Path(path) = item else {
                    return true; // PHP checks the host matches.
                };
                if !self.check_open_basedir_bytes(path.as_bytes(), open_basedir, cwd_bytes) {
                    blocked = true;
                    return false;
                }
                !only_dirs || (path.len() < limits.vcwd_limit(path, cwd) && self.is_dir(path, cwd))
            });
        }
        GlobLookup::Matches { paths, blocked }
    }

    fn is_dir(&self, path: &str, cwd: Option<&str>) -> bool {
        matches!(
            self.lookup(path, cwd, true),
            VfsLookup::Found {
                node: VfsNode::Dir { .. },
                ..
            }
        )
    }
}

struct GlobWalker<'a> {
    vfs: &'a Vfs,
    flags: u32,
    needs_native: bool,
    budget_exceeded: bool,
    lookup_limit: usize,
    limits: &'a mut GlobLimits,
    canon_buf: String,
    display_buf: String,
    out: Vec<GlobItem>,
}

impl<'a> GlobWalker<'a> {
    // A literal needs no directory scan. A dangling final link still matches.
    fn literal(&mut self, path: &str) {
        if !self.consume_visit() {
            return;
        }
        let VfsLookup::Found { node, .. } = self.vfs.lookup(path, None, false) else {
            return;
        };
        let mut result = path.to_owned();
        if self.flags & GLOB_MARK != 0
            && !path.ends_with('/')
            && match node {
                VfsNode::Dir { .. } => true,
                VfsNode::Symlink { .. } => self.vfs.is_dir(path, None),
                VfsNode::File { .. } => false,
            }
        {
            result.push('/');
        }
        if result.len() >= self.limits.path_max {
            self.budget_exceeded = true;
            return;
        }
        self.out.push(GlobItem::Path(result));
    }

    fn consume_visit(&mut self) -> bool {
        if self.limits.remaining_visits == 0 {
            self.budget_exceeded = true;
            return false;
        }
        self.limits.remaining_visits -= 1;
        true
    }

    fn walk(&mut self, pattern: &str, hops: usize) {
        if !self.consume_visit() {
            return;
        }
        let Segment { name: seg, rest } = next_segment(pattern, &mut self.display_buf);
        if seg.is_empty() {
            if self.flags & GLOB_MARK != 0 && !self.display_buf.ends_with('/') {
                self.display_buf.push('/');
            }
            if self.display_buf.len() >= self.limits.path_max {
                self.budget_exceeded = true;
                return;
            }
            self.out.push(GlobItem::Path(self.display_buf.clone()));
            return;
        }

        let children = self
            .vfs
            .children
            .get(&self.canon_buf)
            .map_or(&[][..], Vec::as_slice);
        let noescape = self.flags & GLOB_NOESCAPE != 0;
        if !seg.contains(['*', '?', '[']) {
            let name = unescape(seg, noescape);
            if self.display_buf.len() + name.len() >= self.limits.path_max {
                self.budget_exceeded = true;
            } else if matches!(name.as_ref(), "." | "..") {
                self.visit_dot(&name, rest, hops);
            } else if let Ok(idx) = children.binary_search_by(|c| c.name.as_str().cmp(&name)) {
                self.visit_child(&children[idx], rest, hops);
            }
            return;
        }
        let dots = matches_dots(seg, self.flags);
        // PHP copies each visible directory entry before it tests the match.
        // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/php_glob.c#L831-L849
        let available = self
            .limits
            .path_max
            .saturating_sub(self.display_buf.len() + 2);
        if dots {
            if available <= "..".len() {
                self.budget_exceeded = true;
                return;
            }
            // The bundle stores no entries for the current and parent directories.
            for dot in [".", ".."] {
                if match_segment(seg, dot, self.flags) {
                    self.visit_dot(dot, rest, hops);
                    if self.needs_native || self.budget_exceeded {
                        return;
                    }
                }
            }
        }
        let suffix = seg
            .strip_prefix('*')
            .filter(|s| !s.contains(['*', '?', '[', '\\']));
        for child in children {
            if child.name.len() >= available && (dots || !child.name.starts_with('.')) {
                self.budget_exceeded = true;
                return;
            }
            let matched = match suffix {
                Some(suffix) => !child.name.starts_with('.') && child.name.ends_with(suffix),
                None => match_segment(seg, &child.name, self.flags),
            };
            if !matched {
                continue;
            }
            // PHP copies the next segment before it checks the file type.
            // Let PHP check the encoded length when the suffix might overflow.
            if self.display_buf.len() + child.name.len() + rest.len() >= self.lookup_limit {
                self.needs_native = true;
                return;
            }
            self.visit_child(child, rest, hops);
            if self.budget_exceeded || self.needs_native {
                return;
            }
        }
    }

    fn visit_dot(&mut self, dot: &str, rest: &str, hops: usize) {
        let previous = if dot == ".." {
            if self.canon_buf == MOUNT_ROOT || hops > 0 {
                self.needs_native = true;
                return;
            }
            let parent = self
                .canon_buf
                .rsplit_once('/')
                .expect("absolute path")
                .0
                .to_owned();
            Some(std::mem::replace(&mut self.canon_buf, parent))
        } else {
            None
        };
        let saved = self.display_buf.len();
        self.display_buf.push_str(dot);
        self.walk(rest, hops);
        self.display_buf.truncate(saved);
        if let Some(previous) = previous {
            self.canon_buf = previous;
        }
    }

    fn link_directory(&mut self, name: &str, hops: &mut usize) -> Option<&'a str> {
        let saved = self.canon_buf.len();
        self.canon_buf.push('/');
        self.canon_buf.push_str(name);
        let target = self.vfs.lookup_with_hops(&self.canon_buf, None, true, hops);
        self.canon_buf.truncate(saved);
        match target {
            VfsLookup::Found {
                canonical,
                node: VfsNode::Dir { .. },
            } => Some(canonical),
            _ => None,
        }
    }

    fn visit_child(&mut self, child: &'a DirEntry, rest: &str, mut hops: usize) {
        if !self.consume_visit() {
            return;
        }
        if rest.bytes().all(|b| b == b'/') {
            let require_dir = !rest.is_empty();
            let mark = self.flags & GLOB_MARK != 0;
            let effective_dir = child.is_dir
                || (child.is_symlink
                    && (require_dir || mark)
                    && self.link_directory(&child.name, &mut hops).is_some());
            if require_dir && !effective_dir {
                return;
            }
            let suffix = if rest.is_empty() && mark && effective_dir {
                "/"
            } else {
                rest
            };
            let len = self.display_buf.len() + child.name.len() + suffix.len();
            if len >= self.limits.path_max {
                self.budget_exceeded = true;
                return;
            }
            let mut result = String::with_capacity(len);
            result.push_str(&self.display_buf);
            result.push_str(&child.name);
            result.push_str(suffix);
            self.out.push(GlobItem::Path(result));
        } else if child.is_dir {
            let saved_canon = self.canon_buf.len();
            let saved_display = self.display_buf.len();
            self.canon_buf.push('/');
            self.canon_buf.push_str(&child.name);
            self.display_buf.push_str(&child.name);
            self.walk(rest, hops);
            self.display_buf.truncate(saved_display);
            self.canon_buf.truncate(saved_canon);
        } else if child.is_symlink
            && let Some(target) = self.link_directory(&child.name, &mut hops)
        {
            let previous = std::mem::replace(&mut self.canon_buf, target.to_owned());
            let saved_display = self.display_buf.len();
            self.display_buf.push_str(&child.name);
            self.walk(rest, hops);
            self.display_buf.truncate(saved_display);
            self.canon_buf = previous;
        }
    }
}

struct Segment<'a> {
    name: &'a str,
    rest: &'a str,
}

fn next_segment<'a>(pattern: &'a str, display: &mut String) -> Segment<'a> {
    // PHP copies each run of separators into the result. The lookup uses one slash.
    let path = pattern.trim_start_matches('/');
    display.push_str(&pattern[..pattern.len() - path.len()]);
    let (name, rest) = path.split_at(path.find('/').unwrap_or(path.len()));
    Segment { name, rest }
}

fn too_deep(pattern: &[u8]) -> bool {
    pattern.len() > 2 * MAX_GLOB_SEGMENTS
        && pattern
            .split(|&b| b == b'/')
            .filter(|s| !s.is_empty())
            .count()
            > MAX_GLOB_SEGMENTS + usize::from(pattern.starts_with(b"/"))
}

fn peek_mount_segment(pattern: &str, noescape: bool) -> &str {
    let mut rest = pattern;
    loop {
        let path = rest.trim_start_matches('/');
        let (name, tail) = path.split_at(path.find('/').unwrap_or(path.len()));
        if !matches!(unescape(name, noescape).as_ref(), "." | "..") {
            return name;
        }
        rest = tail;
    }
}

fn mount_segment<'a>(pattern: &'a str, noescape: bool, display: &mut String) -> Segment<'a> {
    let mut rest = pattern;
    loop {
        let seg = next_segment(rest, display);
        match unescape(seg.name, noescape).as_ref() {
            dot @ ("." | "..") => display.push_str(dot),
            _ => return seg,
        }
        rest = seg.rest;
    }
}

fn needs_vcwd(pattern: &str, noescape: bool) -> bool {
    let path = unescape(pattern, noescape);
    path.ends_with("/.") || path.split('/').any(|s| s == "..")
}

// A host directory can lead back to the mount through a parent. Check the
// possible root names before applying the VFS limits to brace expansion.
fn host_only(pattern: &[u8], flags: u32) -> bool {
    let Ok(path) = str::from_utf8(pattern) else {
        return false;
    };
    let mut at_root = true;
    let mut parts = path.split('/');
    while let Some(part) = parts.next() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part.contains('{') {
            // A brace can span several components. Only an explicit dot can
            // start a parent entry in any of its alternatives.
            if parts.next_back().is_none() {
                return !at_root || part.bytes().all(|b| matches!(b, b'{' | b',' | b'}'));
            }
            return !at_root
                && std::iter::once(part).chain(parts).all(|s| {
                    if s.contains(['{', ',', '}']) {
                        // Two alternatives can supply one dot each.
                        !s.split(['{', ',', '}']).any(|piece| {
                            match_segment(piece, ".", flags) || match_segment(piece, "..", flags)
                        })
                    } else {
                        !match_segment(s, "..", flags)
                    }
                });
        }
        let Some(part) = php_pattern(part, flags) else {
            return false;
        };
        if at_root && match_segment(part, MOUNT_SEG, flags) {
            return false;
        }
        at_root = match_segment(part, "..", flags) || (at_root && match_segment(part, ".", flags));
    }
    true
}

// PHP removes the quote from a slash before it splits the path. Keep other
// quotes for brace expansion and segment matching.
fn unquote_separators(pattern: &[u8], noescape: bool) -> Cow<'_, [u8]> {
    if noescape || !pattern.contains(&b'\\') {
        return Cow::Borrowed(pattern);
    }
    let mut out = Vec::with_capacity(pattern.len());
    let mut bytes = pattern.iter().copied();
    while let Some(ch) = bytes.next() {
        if ch == b'\\'
            && let Some(quoted) = bytes.next()
        {
            if quoted != b'/' {
                out.push(b'\\');
            }
            out.push(quoted);
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn unescape(pattern: &str, noescape: bool) -> Cow<'_, str> {
    if noescape || !pattern.contains('\\') {
        return Cow::Borrowed(pattern);
    }
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        out.push(if ch == '\\' {
            chars.next().unwrap_or(ch)
        } else {
            ch
        });
    }
    Cow::Owned(out)
}

fn expand_braces(pattern: &[u8], noescape: bool) -> Option<Vec<Vec<u8>>> {
    let mut work = vec![pattern.to_vec()];
    let mut out = Vec::new();
    let mut steps = 0usize;

    while let Some(mut cur) = work.pop() {
        steps += 1;
        if steps > MAX_BRACE_STEPS {
            return None;
        }
        if cur == b"{}" {
            out.push(cur);
            continue;
        }
        let mut depth = 0usize;
        let mut open = None;
        let mut parts = Vec::new();
        let mut part_start = 0usize;
        let mut close = None;

        let mut unclosed_bracket = false;
        let mut bytes = cur.iter().copied().enumerate();
        while let Some((i, b)) = bytes.next() {
            match b {
                b'\\' if !noescape => {
                    bytes.next();
                }
                b'[' if depth > 0 && !unclosed_bracket => {
                    let mut class = bytes.clone();
                    let mut closed = false;
                    while let Some((_, c)) = class.next() {
                        if c == b']' {
                            bytes = class;
                            closed = true;
                            break;
                        }
                        if c == b'\\' && !noescape {
                            class.next();
                        }
                    }
                    if !closed {
                        unclosed_bracket = true;
                    }
                }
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

        let Some(open_idx) = open else {
            out.push(cur);
            continue;
        };
        let Some(close_idx) = close else {
            // php_glob uses the prefix when it cannot find the closing brace.
            cur.truncate(open_idx);
            out.push(cur);
            continue;
        };

        let prefix = &cur[..open_idx];
        let suffix = &cur[close_idx + 1..];
        if out.len() + work.len() + parts.len() > MAX_BRACE_EXPANSIONS {
            return None;
        }
        for part in parts.into_iter().rev() {
            work.push([prefix, part, suffix].concat());
        }
    }
    Some(out)
}

// The PHP segment scan stops at the zero index of `alnum`. The matcher still
// reads the complete bracket expression.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/php_glob.c#L752-L774
fn php_pattern(pattern: &str, flags: u32) -> Option<&str> {
    let mut matched = pattern;
    if pattern.contains('[') && pattern.contains("[:alnum:]") {
        let mut bytes = pattern.as_bytes();
        while !bytes.is_empty() {
            if let Some(set) = bytes.strip_prefix(b"[").and_then(|s| bracket(s, 0, flags)) {
                // PHP validates the complete pattern before it scans the first segment.
                if !set.valid {
                    return None;
                }
                if set.alnum && matched.len() == pattern.len() {
                    matched = &pattern[..pattern.len() - set.rest.len()];
                }
                bytes = set.rest;
            } else {
                literal(&mut bytes, flags & GLOB_NOESCAPE != 0);
            }
        }
    }
    Some(matched)
}

fn matches_dots(pattern: &str, flags: u32) -> bool {
    pattern.starts_with('.') || (flags & GLOB_NOESCAPE == 0 && pattern.starts_with(r"\."))
}

fn match_segment(pattern: &str, text: &str, flags: u32) -> bool {
    if text.starts_with('.') && !matches_dots(pattern, flags) {
        return false;
    }
    // PHP matches one byte per question mark or bracket expression.
    let mut pattern = pattern.as_bytes();
    let mut text = text.as_bytes();
    let mut after_star = None;
    let mut retry = text;
    while let Some((&ch, rest)) = text.split_first() {
        if let Some(tail) = pattern.strip_prefix(b"*") {
            pattern = tail;
            after_star = Some(tail);
            retry = rest;
        } else if let Some(tail) = match_byte(pattern, ch, flags) {
            pattern = tail;
            text = rest;
        } else if let Some(tail) = after_star {
            pattern = tail;
            text = retry;
            retry = retry.get(1..).unwrap_or_default();
        } else {
            return false;
        }
    }
    pattern.iter().all(|&b| b == b'*')
}

fn literal(input: &mut &[u8], noescape: bool) -> Option<u8> {
    let first = *input.split_off_first()?;
    if first == b'\\' && !noescape {
        return Some(input.split_off_first().copied().unwrap_or(first));
    }
    Some(first)
}

fn match_byte(mut pattern: &[u8], ch: u8, flags: u32) -> Option<&[u8]> {
    if let Some(tail) = pattern.strip_prefix(b"?") {
        return Some(tail);
    }
    if let Some(bytes) = pattern.strip_prefix(b"[")
        && let Some(set) = bracket(bytes, ch, flags)
    {
        return set.matched.then_some(set.rest);
    }
    // An unmatched opening bracket is a literal.
    (literal(&mut pattern, flags & GLOB_NOESCAPE != 0)? == ch).then_some(pattern)
}

struct Bracket<'a> {
    rest: &'a [u8],
    matched: bool,
    alnum: bool,
    valid: bool,
}

fn bracket(mut set: &[u8], ch: u8, flags: u32) -> Option<Bracket<'_>> {
    let noescape = flags & GLOB_NOESCAPE != 0;
    let negate = matches!(set.first(), Some(b'!' | b'^'));
    if negate {
        set = &set[1..];
    }
    let mut matched = false;
    let mut alnum = false;
    let mut valid = true;
    while !set.is_empty() {
        if let Some(rest) = set.strip_prefix(b"[:")
            && let Some((class, tail)) = rest.split_once(|&b| b == b':')
            && let Some(after) = tail.strip_prefix(b"]")
        {
            if let Some(accept) = matches_class(class, ch) {
                matched |= accept;
                alnum |= class == b"alnum";
                set = after;
            } else {
                // With GLOB_NOCHECK, PHP treats the inner '[' as a set member.
                valid = flags & GLOB_NOCHECK != 0;
                matched |= ch == b'[';
                set = &set[1..];
            }
        } else {
            let lo = literal(&mut set, noescape)?;
            if matches!(set, [b'-', hi, ..] if *hi != b']') {
                set = &set[1..];
                let hi = literal(&mut set, noescape)?;
                matched |= (lo..=hi).contains(&ch);
            } else {
                matched |= ch == lo;
            }
        }
        if let Some(rest) = set.strip_prefix(b"]") {
            return Some(Bracket {
                rest,
                matched: valid && matched != negate,
                alnum,
                valid,
            });
        }
    }
    None
}

fn matches_class(name: &[u8], ch: u8) -> Option<bool> {
    Some(match name {
        b"alnum" => ch.is_ascii_alphanumeric(),
        b"alpha" => ch.is_ascii_alphabetic(),
        b"blank" => matches!(ch, b' ' | b'\t'),
        b"cntrl" => ch.is_ascii_control(),
        b"digit" => ch.is_ascii_digit(),
        b"graph" => ch.is_ascii_graphic(),
        b"lower" => ch.is_ascii_lowercase(),
        b"print" => ch.is_ascii_graphic() || ch == b' ',
        b"punct" => ch.is_ascii_punctuation(),
        b"space" => ch.is_ascii_whitespace() || ch == 0x0b,
        b"upper" => ch.is_ascii_uppercase(),
        b"xdigit" => ch.is_ascii_hexdigit(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Spec, mem_vfs};
    use super::*;

    fn matches(paths: Vec<GlobItem>) -> GlobLookup {
        GlobLookup::Matches {
            paths,
            blocked: false,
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
                name: "a quoted mount name selects the same file twice",
                pattern: r"{/a\pp\/sub/?.php,/app/sub/?.php}",
                cwd: None,
                flags: GLOB_BRACE,
                want: matches(vec!["/app/sub/c.php".into(), "/app/sub/c.php".into()]),
            },
            Case {
                name: "the result keeps the separators after a wildcard",
                pattern: r"s*\//?.php",
                cwd: Some("/app"),
                flags: 0,
                want: matches(vec!["sub//c.php".into()]),
            },
            Case {
                name: "mark keeps the leading and trailing separators",
                pattern: r"//./a\pp//s*///",
                cwd: None,
                flags: GLOB_MARK,
                want: matches(vec!["//./app//sub///".into()]),
            },
            Case {
                name: "quoted separators select the mount and the directory",
                pattern: r"\/app\/sub\/?.php",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/sub/c.php".into()]),
            },
            Case {
                name: "only the missing alternative needs a fallback",
                pattern: r"{sub\/?.php,missing}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_NOCHECK,
                want: matches(vec!["sub/c.php".into(), "missing".into()]),
            },
            Case {
                name: "a quoted backslash stays in the directory name",
                pattern: r"sub\\/*.php",
                cwd: Some("/app"),
                flags: GLOB_NOCHECK,
                want: matches(vec![r"sub\/*.php".into()]),
            },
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
                want: matches(vec![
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
                name: "escaped dot matches directory entries in a subdirectory",
                pattern: r"\.*",
                cwd: Some("/app/sub"),
                flags: GLOB_ONLYDIR | GLOB_MARK,
                want: matches(vec!["../".into(), "./".into()]),
            },
            Case {
                name: "a matched parent segment can precede a file",
                pattern: "/app/sub/.?/a.php",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/sub/../a.php".into()]),
            },
            Case {
                name: "each brace alternative sorts its own matches",
                pattern: "/app/*.{php,txt}",
                cwd: None,
                flags: GLOB_BRACE,
                want: matches(vec![
                    "/app/a.php".into(),
                    "/app/café.php".into(),
                    "/app/[raw.txt".into(),
                    "/app/].txt".into(),
                    "/app/b.txt".into(),
                    "/app/α.txt".into(),
                ]),
            },
            Case {
                name: "nocheck preserves missing and repeated alternatives in place",
                pattern: "{b.txt,missing,b.txt,a.php}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_NOCHECK,
                want: matches(vec![
                    "b.txt".into(),
                    "missing".into(),
                    "b.txt".into(),
                    "a.php".into(),
                ]),
            },
            Case {
                name: "overlapping brace expansion keeps repeated matches when sorted",
                pattern: "/app/{a,a,b}.{php,txt}",
                cwd: None,
                flags: GLOB_BRACE,
                want: matches(vec![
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
                want: matches(vec![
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
                want: matches(vec!["/app/dirlink/".into(), "/app/sub/".into()]),
            },
            Case {
                name: "nocheck returns pattern when nothing matches",
                pattern: "/app/*.none",
                cwd: None,
                flags: GLOB_NOCHECK,
                want: matches(vec!["/app/*.none".into()]),
            },
            Case {
                name: "onlydir with nocheck returns empty for missing path",
                pattern: "/app/no-such-dir",
                cwd: None,
                flags: GLOB_ONLYDIR | GLOB_NOCHECK,
                want: matches(vec![]),
            },
            Case {
                name: "onlydir with nocheck returns empty for regular file",
                pattern: "/app/a.php",
                cwd: None,
                flags: GLOB_ONLYDIR | GLOB_NOCHECK,
                want: matches(vec![]),
            },
            Case {
                name: "relative pattern uses virtual cwd",
                pattern: "*.php",
                cwd: Some("/app/sub"),
                flags: 0,
                want: matches(vec!["c.php".into()]),
            },
            Case {
                name: "literal segment and symlink directory recursion preserve display path",
                pattern: "/app/dirlink/*.php",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/dirlink/c.php".into()]),
            },
            Case {
                name: "dot and parent segments preserve display path",
                pattern: "/./app/sub/../*.php",
                cwd: None,
                flags: 0,
                want: matches(vec![
                    "/./app/sub/../a.php".into(),
                    "/./app/sub/../café.php".into(),
                ]),
            },
            Case {
                name: "one question mark matches one byte",
                pattern: "/app/caf?.php",
                cwd: None,
                flags: 0,
                want: matches(vec![]),
            },
            Case {
                name: "two question marks match two UTF-8 bytes",
                pattern: "/app/caf??.php",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/café.php".into()]),
            },
            Case {
                name: "named class matches one byte",
                pattern: "/app/[[:alpha:]].txt",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/b.txt".into()]),
            },
            Case {
                name: "the bundled PHP glob stops after the set with class zero",
                pattern: "/app/a.ph[[:alnum:]]/ignored",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/a.php".into()]),
            },
            Case {
                name: "closing bracket first in class matches literal bracket",
                pattern: "/app/[]a].txt",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/].txt".into()]),
            },
            Case {
                name: "unclosed character class matches literal opening bracket",
                pattern: "/app/[raw.txt",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/[raw.txt".into()]),
            },
            Case {
                name: "escaped opening bracket matches literal bracket",
                pattern: r"/app/\[raw.txt",
                cwd: None,
                flags: 0,
                want: matches(vec!["/app/[raw.txt".into()]),
            },
            Case {
                name: "unclosed brace matches the prefix",
                pattern: "/app/a.php{a,b",
                cwd: None,
                flags: GLOB_BRACE,
                want: matches(vec!["/app/a.php".into()]),
            },
            Case {
                name: "empty brace expansion with virtual cwd returns empty",
                pattern: "{}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_MARK,
                want: matches(vec![]),
            },
            Case {
                name: "empty brace expansion with nocheck returns pattern",
                pattern: "{}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_NOCHECK,
                want: matches(vec!["{}".into()]),
            },
            Case {
                name: "empty and literal brace alternatives match only literal",
                pattern: "{,a.php}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_MARK,
                want: matches(vec!["a.php".into()]),
            },
            Case {
                name: "mixed absolute and relative brace alternatives both match",
                pattern: "{/app/a.php,a.php}",
                cwd: Some("/app"),
                flags: GLOB_BRACE,
                want: matches(vec!["/app/a.php".into(), "a.php".into()]),
            },
        ];

        for case in cases {
            let got = vfs.glob(
                case.pattern.as_bytes(),
                case.cwd,
                case.flags,
                b"",
                &mut GlobLimits::new(4096),
            );
            assert_eq!(got, case.want, "{}", case.name);
        }

        let deep_dots = format!("/app/{}a.php", "./".repeat(MAX_GLOB_SEGMENTS + 1));
        assert_eq!(
            vfs.glob(
                deep_dots.as_bytes(),
                None,
                0,
                b"",
                &mut GlobLimits::new(4096)
            ),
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
            Spec::Dir("[b].txt"),
            Spec::File("[b]", b""),
            Spec::File("b]", b""),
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
                want: matches(vec!["/app/[a]".into()]),
            },
            Case {
                name: "a file match prevents fallback before onlydir removes the file",
                pattern: "/app/{[b].txt,dir2}",
                flags: GLOB_BRACE | GLOB_ONLYDIR | GLOB_NOCHECK,
                want: matches(vec!["/app/dir2".into()]),
            },
            Case {
                name: "an unknown class rejects only its alternative",
                pattern: "/app/{[[:bogus:]],dir1}",
                flags: GLOB_BRACE,
                want: matches(vec!["/app/dir1".into()]),
            },
            Case {
                name: "nocheck reads an unknown class as set members",
                pattern: "/app/[[:bogus:]]",
                flags: GLOB_NOCHECK,
                want: matches(vec!["/app/b]".into()]),
            },
            Case {
                name: "escaped closing bracket inside class matches literal bracket",
                pattern: r"/app/[\]].txt",
                flags: 0,
                want: matches(vec!["/app/].txt".into()]),
            },
            Case {
                name: "escaped closing bracket inside class is literal with noescape",
                pattern: r"/app/[\]].txt",
                flags: GLOB_NOESCAPE,
                want: matches(vec![]),
            },
            Case {
                name: "escaped dash inside class does not form a range",
                pattern: r"/app/[a\-c].txt",
                flags: 0,
                want: matches(vec!["/app/-.txt".into(), "/app/c.txt".into()]),
            },
            Case {
                name: "escaped backslash inside class matches literal backslash",
                pattern: r"/app/[\\].txt",
                flags: 0,
                want: matches(vec!["/app/\\.txt".into()]),
            },
            Case {
                name: "escaped range endpoints match character range",
                pattern: r"/app/[\a-\c].txt",
                flags: 0,
                want: matches(vec!["/app/b.txt".into(), "/app/c.txt".into()]),
            },
            Case {
                name: "unclosed escaped closing bracket falls back to literal bracket",
                pattern: r"/app/[\].txt",
                flags: 0,
                want: matches(vec![]),
            },
            Case {
                name: "negated class with escaped closing bracket excludes closing bracket",
                pattern: r"/app/[!\]].txt",
                flags: 0,
                want: matches(vec![
                    "/app/-.txt".into(),
                    "/app/\\.txt".into(),
                    "/app/b.txt".into(),
                    "/app/c.txt".into(),
                ]),
            },
            Case {
                name: "utf8 escaped closing bracket inside class matches literal bracket",
                pattern: r"/app/[\]é].txt",
                flags: 0,
                want: matches(vec!["/app/].txt".into()]),
            },
            Case {
                name: "utf8 escaped closing bracket inside class is literal with noescape",
                pattern: r"/app/[\]é].txt",
                flags: GLOB_NOESCAPE,
                want: matches(vec![]),
            },
            Case {
                name: "an escaped range consumes only one byte",
                pattern: r"/app/[\à-\ü].txt",
                flags: 0,
                want: matches(vec![]),
            },
        ];

        for case in cases {
            assert_eq!(
                vfs.glob(
                    case.pattern.as_bytes(),
                    None,
                    case.flags,
                    b"",
                    &mut GlobLimits::new(4096)
                ),
                case.want,
                "{}",
                case.name
            );
        }

        let branch_bomb = format!("/app/{}missing", "dir*/../".repeat(17));
        assert_eq!(
            vfs.glob(
                branch_bomb.as_bytes(),
                None,
                0,
                b"",
                &mut GlobLimits::new(4096)
            ),
            GlobLookup::TooComplex,
            "exponential parent backtracking returns TooComplex"
        );

        let shared_budget_bomb = format!("/app/{{dir1,dir2}}/../{}missing", "dir*/../".repeat(13));
        assert_eq!(
            vfs.glob(
                shared_budget_bomb.as_bytes(),
                None,
                GLOB_BRACE,
                b"",
                &mut GlobLimits::new(4096)
            ),
            GlobLookup::TooComplex,
            "brace alternatives share the glob visit budget"
        );
    }

    #[test]
    fn vfs_glob_symlink_loop_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::Link("loop_a", "loop_b"),
            Spec::Link("loop_b", "loop_a"),
        ]);
        struct Case {
            name: &'static str,
            pattern: &'static str,
            flags: u32,
            want: GlobLookup,
        }
        let cases = [
            Case {
                name: "plain glob includes symlink loops",
                pattern: "/app/loop_*",
                flags: 0,
                want: matches(vec!["/app/loop_a".into(), "/app/loop_b".into()]),
            },
            Case {
                name: "glob with GLOB_MARK does not append slash to symlink loop",
                pattern: "/app/loop_*",
                flags: GLOB_MARK,
                want: matches(vec!["/app/loop_a".into(), "/app/loop_b".into()]),
            },
            Case {
                name: "glob with GLOB_ONLYDIR excludes symlink loop",
                pattern: "/app/loop_*",
                flags: GLOB_ONLYDIR,
                want: matches(vec![]),
            },
        ];
        for case in cases {
            assert_eq!(
                vfs.glob(
                    case.pattern.as_bytes(),
                    None,
                    case.flags,
                    b"",
                    &mut GlobLimits::new(4096)
                ),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn vfs_glob_nested_brace_order_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::Dir("sub"),
            Spec::File("sub/a.php", b""),
            Spec::File("sub/b.php", b""),
            Spec::File("top.php", b""),
        ]);
        struct Case {
            name: &'static str,
            pattern: &'static str,
            want: GlobLookup,
        }
        let cases = [
            Case {
                name: "nested brace expands depth-first in left-to-right declaration order",
                pattern: "/app/{sub/{a,b},top}.php",
                want: matches(vec![
                    "/app/sub/a.php".into(),
                    "/app/sub/b.php".into(),
                    "/app/top.php".into(),
                ]),
            },
            Case {
                name: "reverse top-level order keeps declaration order under GLOB_NOSORT",
                pattern: "/app/{top,sub/{b,a}}.php",
                want: matches(vec![
                    "/app/top.php".into(),
                    "/app/sub/b.php".into(),
                    "/app/sub/a.php".into(),
                ]),
            },
        ];
        for case in cases {
            assert_eq!(
                vfs.glob(
                    case.pattern.as_bytes(),
                    None,
                    GLOB_BRACE | GLOB_NOSORT,
                    b"",
                    &mut GlobLimits::new(4096)
                ),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn vfs_glob_brace_unclosed_bracket_and_raw_scheme_edge_cases() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::Dir("sub"),
            Spec::File("sub/a.php", b""),
            Spec::File("sub/0.txt", b""),
            Spec::File("sub/A.txt", b""),
            Spec::File("sub/ .txt", b""),
            Spec::File("sub/\t.txt", b""),
            Spec::File("sub/!.txt", b""),
            Spec::File("sub/\x01.txt", b""),
            Spec::Link("sub/dir_link", "."),
            Spec::Link("sub/dangling", "missing"),
            Spec::Dir("brackets"),
            Spec::File("brackets/[].txt", b""),
            Spec::File("brackets/[[:alpha", b""),
        ]);

        // Scan each unclosed bracket expression once per brace step.
        let mut dos = b"/app/".to_vec();
        let repeat = if cfg!(miri) { 4 } else { 10 };
        let len = if cfg!(miri) { 64 } else { 3000 };
        for _ in 0..repeat {
            dos.extend_from_slice(b"{a,b}");
        }
        dos.push(b'{');
        dos.resize(len, b'[');
        let start = std::time::Instant::now();
        let res = vfs.glob(&dos, None, GLOB_BRACE, b"", &mut GlobLimits::new(4096));
        assert_eq!(res, matches(Vec::new()));
        if !cfg!(miri) {
            assert!(
                start.elapsed() < std::time::Duration::from_millis(500),
                "unclosed bracket brace expansion took {:?}",
                start.elapsed()
            );
        }

        // Non-UTF-8 stream wrapper schemes must delegate outside VFS.
        assert_eq!(
            vfs.glob(b"php://\xff", None, 0, b"", &mut GlobLimits::new(4096)),
            GlobLookup::Outside
        );

        // Exercise remaining POSIX classes, literal GLOB_MARK, and host_only paths.
        struct Case {
            name: &'static str,
            pattern: &'static [u8],
            cwd: Option<&'static str>,
            flags: u32,
            path_max: usize,
            want: GlobLookup,
        }
        let cases = [
            Case {
                name: "POSIX digit class",
                pattern: b"/app/sub/[[:digit:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/0.txt".into()]),
            },
            Case {
                name: "POSIX upper class",
                pattern: b"/app/sub/[[:upper:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/A.txt".into()]),
            },
            Case {
                name: "POSIX lower class",
                pattern: b"/app/sub/[[:lower:]].php",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/a.php".into()]),
            },
            Case {
                name: "POSIX xdigit class",
                pattern: b"/app/sub/[[:xdigit:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/0.txt".into(), "/app/sub/A.txt".into()]),
            },
            Case {
                name: "POSIX blank class",
                pattern: b"/app/sub/[[:blank:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/\t.txt".into(), "/app/sub/ .txt".into()]),
            },
            Case {
                name: "POSIX space class",
                pattern: b"/app/sub/[[:space:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/\t.txt".into(), "/app/sub/ .txt".into()]),
            },
            Case {
                name: "POSIX punct class",
                pattern: b"/app/sub/[[:punct:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/!.txt".into()]),
            },
            Case {
                name: "POSIX cntrl class",
                pattern: b"/app/sub/[[:cntrl:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/sub/\x01.txt".into(), "/app/sub/\t.txt".into()]),
            },
            Case {
                name: "POSIX graph and print classes",
                pattern: b"/app/sub/[[:graph:]][[:print:]]*",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec![
                    "/app/sub/!.txt".into(),
                    "/app/sub/0.txt".into(),
                    "/app/sub/A.txt".into(),
                    "/app/sub/a.php".into(),
                    "/app/sub/dangling".into(),
                    "/app/sub/dir_link".into(),
                ]),
            },
            Case {
                name: "literal GLOB_MARK appends slash to dir and dir symlink only",
                pattern: b"/app/sub/dir_link",
                cwd: None,
                flags: GLOB_MARK,
                path_max: 4096,
                want: matches(vec!["/app/sub/dir_link/".into()]),
            },
            Case {
                name: "literal GLOB_MARK leaves regular file unmarked",
                pattern: b"/app/sub/a.php",
                cwd: None,
                flags: GLOB_MARK,
                path_max: 4096,
                want: matches(vec!["/app/sub/a.php".into()]),
            },
            Case {
                name: "literal GLOB_MARK returns TooComplex at path_max",
                pattern: b"/app/sub",
                cwd: None,
                flags: GLOB_MARK,
                path_max: 9,
                want: GlobLookup::TooComplex,
            },
            Case {
                name: "host-only final brace skips VFS",
                pattern: b"/tmp/{a,b}",
                cwd: None,
                flags: GLOB_BRACE,
                path_max: 4096,
                want: GlobLookup::Outside,
            },
            Case {
                name: "dangling link in non-final segment yields no matches",
                pattern: b"/app/sub/dangling/*.php",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec![]),
            },
            Case {
                name: "empty brace alternative with GLOB_NOCHECK under VFS cwd",
                pattern: b"{,sub/a.php}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_NOCHECK,
                path_max: 4096,
                want: matches(vec!["".into(), "sub/a.php".into()]),
            },
            Case {
                name: "colon inside class not followed by bracket matches literal bracket",
                pattern: b"/app/brackets/[[:foo:bar:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/brackets/[].txt".into()]),
            },
            Case {
                name: "unknown POSIX class without GLOB_NOCHECK returns no matches",
                pattern: b"/app/brackets/[[:unknown:]].txt",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec![]),
            },
            Case {
                name: "unknown POSIX class with GLOB_NOCHECK treats inner bracket as literal",
                pattern: b"/app/brackets/[[:unknown:]].txt",
                cwd: None,
                flags: GLOB_NOCHECK,
                path_max: 4096,
                want: matches(vec!["/app/brackets/[].txt".into()]),
            },
            Case {
                name: "unclosed POSIX class matches literal file name",
                pattern: b"/app/brackets/[[:alpha",
                cwd: None,
                flags: 0,
                path_max: 4096,
                want: matches(vec!["/app/brackets/[[:alpha".into()]),
            },
        ];
        for case in cases {
            assert_eq!(
                vfs.glob(
                    case.pattern,
                    case.cwd,
                    case.flags,
                    b"",
                    &mut GlobLimits::new(case.path_max),
                ),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn glob_handles_non_utf8_open_basedir_entries() {
        let vfs = mem_vfs(&[
            Spec::File("rapira.toml", b""),
            Spec::File("sub/a.php", b"a"),
            Spec::File("other/b.php", b"b"),
        ]);

        struct Case {
            name: &'static str,
            pattern: &'static [u8],
            cwd: Option<&'static str>,
            open_basedir: &'static [u8],
            want: GlobLookup,
        }
        let cases = [
            Case {
                name: "non-UTF-8 host entry still allows matching /app subdir",
                pattern: b"/app/sub/*.php",
                cwd: None,
                open_basedir: b"/tmp/\xff:/app/sub",
                want: GlobLookup::Matches {
                    paths: vec!["/app/sub/a.php".into()],
                    blocked: false,
                },
            },
            Case {
                name: "non-UTF-8 host entry with relative cwd allows matching /app subdir",
                pattern: b"*.php",
                cwd: Some("/app/sub"),
                open_basedir: b"/tmp/\xff:/app/sub",
                want: GlobLookup::Matches {
                    paths: vec!["a.php".into()],
                    blocked: false,
                },
            },
            Case {
                name: "non-UTF-8 host entry still blocks disallowed /app subdir",
                pattern: b"/app/sub/*.php",
                cwd: None,
                open_basedir: b"/tmp/\xff:/app/other",
                want: GlobLookup::Matches {
                    paths: vec![],
                    blocked: true,
                },
            },
        ];
        for case in cases {
            assert_eq!(
                vfs.glob(
                    case.pattern,
                    case.cwd,
                    0,
                    case.open_basedir,
                    &mut GlobLimits::new(4096),
                ),
                case.want,
                "{}",
                case.name
            );
        }
    }
}
