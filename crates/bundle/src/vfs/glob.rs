use super::{
    DirEntry, MOUNT_ROOT, MOUNT_SEG, Vfs, VfsLookup, VfsNode, is_mount_path, split_scheme,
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
    /// Pattern targets `/app` and returns matched virtual paths.
    Matches(Vec<String>),
    /// Pattern exceeded a glob complexity limit.
    TooComplex,
}

impl Vfs {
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
        let base_cwd = cwd.filter(|c| strip_mount_prefix(c).is_some());
        if is_relative
            && base_cwd.is_none()
            && (flags & GLOB_BRACE == 0 || !stripped.starts_with('{'))
        {
            return GlobLookup::Outside;
        }

        if !is_relative && !pattern_may_target_mount(stripped) {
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
            canon_buf: String::with_capacity(stripped.len().max(MOUNT_ROOT.len()) + 32),
            display_buf: String::with_capacity(stripped.len() + 32),
            out: Vec::new(),
        };
        let only_dir = flags & GLOB_ONLYDIR != 0;
        let mark = flags & GLOB_MARK != 0;
        let mut raw_segs: Vec<&str> = Vec::new();

        for &pat in patterns {
            if pat.is_empty() {
                if base_cwd.is_some() {
                    walker.stayed_in_mount = true;
                }
                continue;
            }
            let trailing_slash = pat.ends_with('/');
            raw_segs.clear();
            raw_segs.extend(pat.split('/').filter(|s| !s.is_empty()));

            walker.canon_buf.clear();
            walker.display_buf.clear();
            let pat_segs: &[&str] = if pat.starts_with('/') {
                let Some(consumed) = write_mount_prefix(&raw_segs, &mut walker.display_buf) else {
                    continue;
                };
                walker.canon_buf.push_str(MOUNT_ROOT);
                &raw_segs[consumed..]
            } else {
                let Some(c) = base_cwd else {
                    continue;
                };
                let VfsLookup::Found {
                    canonical,
                    node: VfsNode::Dir { .. },
                } = self.lookup(c, None, true)
                else {
                    continue;
                };
                walker.canon_buf.push_str(canonical);
                &raw_segs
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
                if self.canon_buf == MOUNT_ROOT || !is_mount_path(&self.canon_buf) {
                    return;
                }
                let parent_len = self.canon_buf.rfind('/').unwrap_or(MOUNT_ROOT.len());
                let parent = self.canon_buf[..parent_len].to_string();
                let prev_canon = std::mem::replace(&mut self.canon_buf, parent);
                let saved_display = self.display_buf.len();
                push_display(&mut self.display_buf, "..");
                self.walk(rest, hops);
                self.display_buf.truncate(saved_display);
                self.canon_buf = prev_canon;
            }
            _ => {
                if !is_mount_path(&self.canon_buf) {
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
                if !self.require_dir && !self.append_slash {
                    false
                } else {
                    let saved_canon = self.canon_buf.len();
                    self.canon_buf.push('/');
                    self.canon_buf.push_str(&child.name);
                    let lookup = self
                        .vfs
                        .lookup_with_hops(&self.canon_buf, None, true, hops)
                        .0;
                    self.canon_buf.truncate(saved_canon);
                    matches!(
                        lookup,
                        VfsLookup::Found {
                            node: VfsNode::Dir { .. },
                            ..
                        }
                    )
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

/// Writes the mount display prefix from `raw_segs` into `out` while skipping `.` components.
fn write_mount_prefix(raw_segs: &[&str], out: &mut String) -> Option<usize> {
    for (idx, &seg) in raw_segs.iter().enumerate() {
        if seg == "." {
            continue;
        }
        if seg != MOUNT_SEG {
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

/// Rejects absolute patterns whose literal first component cannot match `/app`.
fn pattern_may_target_mount(pattern: &str) -> bool {
    for seg in pattern.split('/').filter(|s| !s.is_empty()) {
        if seg == "." {
            continue;
        }
        return seg == MOUNT_SEG || seg.contains('{') || seg.contains('}');
    }
    false
}

fn expand_braces(pattern: &str, max_outputs: usize, max_steps: usize) -> Option<Vec<String>> {
    let mut work = vec![pattern.to_string()];
    let mut out = Vec::new();
    let mut steps = 0usize;

    while let Some(cur) = work.pop() {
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
        for part in parts.into_iter().rev() {
            work.push(format!("{prefix}{part}{suffix}"));
        }
    }
    Some(out)
}

trait GlobAtom: Copy + Ord {
    const STAR: Self;
    const QMARK: Self;
    const LBRACKET: Self;
    const RBRACKET: Self;
    const BANG: Self;
    const CARET: Self;
    const DASH: Self;
    const BACKSLASH: Self;
}

impl GlobAtom for u8 {
    const STAR: Self = b'*';
    const QMARK: Self = b'?';
    const LBRACKET: Self = b'[';
    const RBRACKET: Self = b']';
    const BANG: Self = b'!';
    const CARET: Self = b'^';
    const DASH: Self = b'-';
    const BACKSLASH: Self = b'\\';
}

impl GlobAtom for char {
    const STAR: Self = '*';
    const QMARK: Self = '?';
    const LBRACKET: Self = '[';
    const RBRACKET: Self = ']';
    const BANG: Self = '!';
    const CARET: Self = '^';
    const DASH: Self = '-';
    const BACKSLASH: Self = '\\';
}

trait GlobInput {
    type Atom: GlobAtom;
    fn byte_len(&self) -> usize;
    fn next_at(&self, idx: usize) -> Option<(Self::Atom, usize)>;
}

impl GlobInput for [u8] {
    type Atom = u8;

    #[inline]
    fn byte_len(&self) -> usize {
        self.len()
    }

    #[inline]
    fn next_at(&self, idx: usize) -> Option<(u8, usize)> {
        self.get(idx).map(|&b| (b, idx + 1))
    }
}

impl GlobInput for str {
    type Atom = char;

    #[inline]
    fn byte_len(&self) -> usize {
        self.len()
    }

    #[inline]
    fn next_at(&self, idx: usize) -> Option<(char, usize)> {
        let ch = self[idx..].chars().next()?;
        Some((ch, idx + ch.len_utf8()))
    }
}

fn match_segment(pattern: &str, text: &str, noescape: bool) -> bool {
    // POSIX glob requires a leading '.' in text to match an explicit leading '.' in pattern.
    if text.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    if pattern.is_ascii() && text.is_ascii() {
        match_segment_with(pattern.as_bytes(), text.as_bytes(), noescape)
    } else {
        match_segment_with(pattern, text, noescape)
    }
}

fn match_segment_with<I: GlobInput + ?Sized>(p: &I, t: &I, noescape: bool) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while let Some((tch, next_ti)) = t.next_at(ti) {
        if let Some((pch, _)) = p.next_at(pi)
            && pch == I::Atom::STAR
        {
            while let Some((pch, next_pi)) = p.next_at(pi)
                && pch == I::Atom::STAR
            {
                pi = next_pi;
            }
            star_pi = Some(pi);
            star_ti = ti;
            continue;
        }
        if let Some(next_pi) = match_single_with(p, pi, tch, noescape) {
            pi = next_pi;
            ti = next_ti;
            continue;
        }
        if let Some(sp) = star_pi {
            let (_, next_star_ti) = t.next_at(star_ti).expect("star_ti < t.byte_len()");
            star_ti = next_star_ti;
            ti = star_ti;
            pi = sp;
            continue;
        }
        return false;
    }
    while let Some((pch, next_pi)) = p.next_at(pi)
        && pch == I::Atom::STAR
    {
        pi = next_pi;
    }
    pi == p.byte_len()
}

fn match_single_with<I: GlobInput + ?Sized>(
    p: &I,
    pi: usize,
    ch: I::Atom,
    noescape: bool,
) -> Option<usize> {
    let (first, after_first) = p.next_at(pi)?;
    if first == I::Atom::QMARK {
        return Some(after_first);
    }
    if first == I::Atom::LBRACKET {
        let mut j = after_first;
        let negate = match p.next_at(j) {
            Some((c, next)) if c == I::Atom::BANG || c == I::Atom::CARET => {
                j = next;
                true
            }
            _ => false,
        };
        let mut matched = false;
        let start = j;
        while let Some((c, after_c)) = p.next_at(j) {
            if c == I::Atom::RBRACKET && j != start {
                break;
            }
            let (lo, next_j) = if !noescape && c == I::Atom::BACKSLASH {
                let Some((ec, after_ec)) = p.next_at(after_c) else {
                    j = p.byte_len();
                    break;
                };
                (ec, after_ec)
            } else {
                (c, after_c)
            };
            if let Some((dash, after_dash)) = p.next_at(next_j)
                && dash == I::Atom::DASH
                && let Some((raw_hi, after_raw_hi)) = p.next_at(after_dash)
                && raw_hi != I::Atom::RBRACKET
            {
                let (hi, after_hi) = if !noescape && raw_hi == I::Atom::BACKSLASH {
                    let Some((ec, after_ec)) = p.next_at(after_raw_hi) else {
                        j = p.byte_len();
                        break;
                    };
                    (ec, after_ec)
                } else {
                    (raw_hi, after_raw_hi)
                };
                matched |= ch >= lo && ch <= hi;
                j = after_hi;
            } else {
                matched |= ch == lo;
                j = next_j;
            }
        }
        return match p.next_at(j) {
            Some((c, after_close)) if c == I::Atom::RBRACKET => {
                (matched != negate).then_some(after_close)
            }
            _ => (ch == I::Atom::LBRACKET).then_some(after_first),
        };
    }
    if !noescape && first == I::Atom::BACKSLASH {
        return match p.next_at(after_first) {
            Some((ec, after_ec)) => (ch == ec).then_some(after_ec),
            None => (ch == I::Atom::BACKSLASH).then_some(after_first),
        };
    }
    (ch == first).then_some(after_first)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Spec, mem_vfs};
    use super::*;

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
            Case {
                name: "empty brace expansion with virtual cwd returns empty",
                pattern: "{}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_MARK,
                want: GlobLookup::Matches(vec![]),
            },
            Case {
                name: "empty brace expansion with nocheck returns pattern",
                pattern: "{}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_NOCHECK,
                want: GlobLookup::Matches(vec!["{}".into()]),
            },
            Case {
                name: "empty and literal brace alternatives match only literal",
                pattern: "{,a.php}",
                cwd: Some("/app"),
                flags: GLOB_BRACE | GLOB_MARK,
                want: GlobLookup::Matches(vec!["a.php".into()]),
            },
            Case {
                name: "mixed absolute and relative brace alternatives both match",
                pattern: "{/app/a.php,a.php}",
                cwd: Some("/app"),
                flags: GLOB_BRACE,
                want: GlobLookup::Matches(vec!["/app/a.php".into(), "a.php".into()]),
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
                want: GlobLookup::Matches(vec!["/app/loop_a".into(), "/app/loop_b".into()]),
            },
            Case {
                name: "glob with GLOB_MARK does not append slash to symlink loop",
                pattern: "/app/loop_*",
                flags: GLOB_MARK,
                want: GlobLookup::Matches(vec!["/app/loop_a".into(), "/app/loop_b".into()]),
            },
            Case {
                name: "glob with GLOB_ONLYDIR excludes symlink loop",
                pattern: "/app/loop_*",
                flags: GLOB_ONLYDIR,
                want: GlobLookup::Matches(vec![]),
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
                want: GlobLookup::Matches(vec![
                    "/app/sub/a.php".into(),
                    "/app/sub/b.php".into(),
                    "/app/top.php".into(),
                ]),
            },
            Case {
                name: "reverse top-level order keeps declaration order under GLOB_NOSORT",
                pattern: "/app/{top,sub/{b,a}}.php",
                want: GlobLookup::Matches(vec![
                    "/app/top.php".into(),
                    "/app/sub/b.php".into(),
                    "/app/sub/a.php".into(),
                ]),
            },
        ];
        for case in cases {
            assert_eq!(
                vfs.glob(case.pattern, None, GLOB_BRACE | GLOB_NOSORT),
                case.want,
                "{}",
                case.name
            );
        }
    }
}
