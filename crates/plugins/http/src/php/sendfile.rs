//! This module implements sendFile(), with the root check and pooled blocking pread streaming.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use super::respond::{
    PendingHead, Verb, closed, discard_unit, emit_head, seal, set_length, take_pending_head,
    throw_verb,
};
use super::*;

#[derive(Debug, PartialEq, Eq)]
enum ResolvedRoot {
    Vfs(PathBuf),
    Host(PathBuf),
    Invalid,
}

impl ResolvedRoot {
    fn contains(&self, canonical: &Path, in_vfs: bool) -> bool {
        match (self, in_vfs) {
            (Self::Vfs(root), true) | (Self::Host(root), false) => canonical.starts_with(root),
            _ => false,
        }
    }
}

/// The real path of the root for the app instance of `cycle`.
struct CycleRoot {
    cycle: u64,
    root: ResolvedRoot,
}

struct SendfileRoot {
    /// Configured root path that `Server::worker_init` installs without resolving symlinks.
    configured: Option<PathBuf>,
    /// Canonicalized root for the current app cycle.
    resolved: Option<CycleRoot>,
}

thread_local! {
    static SENDFILE_ROOT: RefCell<SendfileRoot> = const { RefCell::new(SendfileRoot { configured: None, resolved: None }) };
}

/// Sets the sendFile() root on the calling PHP worker thread.
pub(crate) fn set_sendfile_root(root: PathBuf) {
    SENDFILE_ROOT.with_borrow_mut(|state| {
        state.configured = Some(root);
        state.resolved = None;
    });
}

fn resolve_root(root: &Path) -> ResolvedRoot {
    if let Some(vfs) = rapira_bundle::vfs()
        && let Some(raw) = root.to_str()
    {
        match vfs.lookup(raw, None, true) {
            rapira_bundle::VfsLookup::Outside => {}
            rapira_bundle::VfsLookup::Found { canonical, .. } => {
                return ResolvedRoot::Vfs(PathBuf::from(canonical));
            }
            rapira_bundle::VfsLookup::NotFound => {
                tracing::warn!(
                    target: "rapira",
                    "sendfile root {} cannot be canonicalized (not found in VFS); sendFile() will reject every path",
                    root.display()
                );
                return ResolvedRoot::Invalid;
            }
            rapira_bundle::VfsLookup::Loop => {
                tracing::warn!(
                    target: "rapira",
                    "sendfile root {} cannot be canonicalized (symlink loop); sendFile() will reject every path",
                    root.display()
                );
                return ResolvedRoot::Invalid;
            }
        }
    }
    match std::fs::canonicalize(root) {
        Ok(real) => ResolvedRoot::Host(real),
        Err(e) => {
            tracing::warn!(
                target: "rapira",
                "sendfile root {} cannot be canonicalized ({e}); sendFile() will reject every path",
                root.display()
            );
            ResolvedRoot::Invalid
        }
    }
}

/// Returns true when `canonical` is under the root in the same filesystem namespace.
/// The first call of an app instance resolves the root. After a symlink deploy and a reload, the root resolves into the new release.
fn under_root(canonical: &Path, in_vfs: bool) -> bool {
    let cycle = rapira_sapi::exchange::cycle();
    SENDFILE_ROOT.with_borrow_mut(|state| {
        if state.resolved.as_ref().is_none_or(|r| r.cycle != cycle) {
            let root = state
                .configured
                .as_ref()
                .expect("set in Server::worker_init");
            state.resolved = Some(CycleRoot {
                cycle,
                root: resolve_root(root),
            });
        }
        state
            .resolved
            .as_ref()
            .is_some_and(|r| r.root.contains(canonical, in_vfs))
    })
}

enum SendSource {
    Disk(std::fs::File),
    Memory(bytes::Bytes),
}

pub(super) struct FileSlice {
    source: SendSource,
    /// The slice length in bytes, checked against the file size.
    pub(super) len: u64,
    pub(super) is_slice: bool,
}

fn slice_length(size: u64, offset: u64, length: Option<u64>) -> Result<u64, &'static CStr> {
    if offset > size {
        return Err(c"the requested slice runs past the end of the file");
    }
    match length {
        Some(l) => {
            if offset.checked_add(l).is_none_or(|end| end > size) {
                return Err(c"the requested slice runs past the end of the file");
            }
            Ok(l)
        }
        None => Ok(size - offset),
    }
}

fn has_file_scheme(raw: &str) -> bool {
    raw.as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"file://"))
}

/// `cwd` is the cwd of PHP for a relative `path`. None resolves `path` against the process cwd.
fn open_send_file(
    path: &[u8],
    cwd: Option<&CStr>,
    offset: u64,
    length: Option<u64>,
) -> Result<FileSlice, &'static CStr> {
    use std::borrow::Cow;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    if let Some(vfs) = rapira_bundle::vfs()
        && let Ok(raw) = std::str::from_utf8(path)
        && !has_file_scheme(raw)
    {
        let cwd_str = cwd.and_then(|c| c.to_str().ok());
        match vfs.lookup(raw, cwd_str, true) {
            rapira_bundle::VfsLookup::Outside => {}
            rapira_bundle::VfsLookup::NotFound | rapira_bundle::VfsLookup::Loop => {
                return Err(c"no readable file at the path");
            }
            rapira_bundle::VfsLookup::Found { canonical, node } => {
                if !under_root(Path::new(canonical), true) {
                    return Err(c"the path is outside the configured sendfile root");
                }
                let rapira_bundle::VfsNode::File { data, meta } = node else {
                    return Err(c"not a regular file");
                };
                let len = slice_length(meta.size, offset, length)?;
                let start = offset as usize;
                let end = start + len as usize;
                return Ok(FileSlice {
                    source: SendSource::Memory(data.slice(start..end)),
                    len,
                    is_slice: len != meta.size,
                });
            }
        }
    }

    let path = Path::new(OsStr::from_bytes(path));
    let joined: Cow<'_, Path> = match cwd {
        Some(cwd) => Cow::Owned(Path::new(OsStr::from_bytes(cwd.to_bytes())).join(path)),
        None => Cow::Borrowed(path),
    };
    let canonical = std::fs::canonicalize(&*joined).map_err(|_| c"no readable file at the path")?;
    if !under_root(&canonical, false) {
        return Err(c"the path is outside the configured sendfile root");
    }
    let file = std::fs::File::open(&canonical).map_err(|_| c"no readable file at the path")?;
    let meta = file
        .metadata()
        .map_err(|_| c"no readable file at the path")?;
    if !meta.is_file() {
        return Err(c"not a regular file");
    }
    let len = slice_length(meta.len(), offset, length)?;
    Ok(FileSlice {
        source: SendSource::Disk(file),
        len,
        is_slice: len != meta.len(),
    })
}

/// # Safety
/// The engine is active on this thread.
pub(super) unsafe fn send_file_core(
    st: &mut ExchangeState,
    path: &[u8],
    cwd: Option<&CStr>,
    offset: u64,
    length: Option<u64>,
    eos: bool,
) -> Verb {
    if let Some(verb) = closed(st) {
        return verb;
    }
    let file = match open_send_file(path, cwd, offset, length) {
        Ok(opened) => opened,
        Err(msg) => return Verb::FileNotSendable(msg),
    };
    // The slice length is known here, so the call writes nothing when the slice goes past the declared length.
    if st
        .declared_cl
        .is_some_and(|cl| st.sent_body + file.len > cl)
    {
        return Verb::ContentLengthExceeded;
    }
    // One-shot fast path: send the file over ResponseSlot directly without allocating an mpsc channel.
    if eos && st.sent_body == 0 && matches!(st.phase, Phase::Open | Phase::Committed(_)) {
        return send_file_one_shot(st, file, offset);
    }
    if emit_head(st, Some(&file), eos).is_err() {
        discard_unit(st);
        return Verb::Discarded;
    }
    let FileSlice { source, len, .. } = file;
    st.sent_body += len;
    if len > 0 && !st.bodiless {
        let Some(responder) = st.responder.as_mut() else {
            discard_unit(st);
            return Verb::Discarded;
        };
        let send_res = match source {
            SendSource::Disk(file) => unsafe { responder.send_file(file, offset, len) },
            SendSource::Memory(bytes) => unsafe { responder.write_bytes(bytes) },
        };
        if send_res.is_err() {
            discard_unit(st);
            return Verb::Discarded;
        }
    }
    if eos {
        unsafe { seal(st) };
    }
    Verb::Ok
}

fn send_file_one_shot(st: &mut ExchangeState, file: FileSlice, offset: u64) -> Verb {
    st.unlink_spools();
    let PendingHead {
        mut head,
        needs_hop_strip,
    } = take_pending_head(st);
    let FileSlice {
        source,
        len,
        is_slice,
    } = file;
    head.no_transform = is_slice;
    set_length(st, &mut head, Some(len));
    let Some(mut responder) = st.responder.take() else {
        discard_unit(st);
        return Verb::Discarded;
    };
    let send_res = if st.bodiless || len == 0 {
        responder.write_complete_bytes(head, bytes::Bytes::new(), false, needs_hop_strip)
    } else {
        match source {
            SendSource::Memory(bytes) => {
                responder.write_complete_bytes(head, bytes, false, needs_hop_strip)
            }
            SendSource::Disk(disk_file) => {
                responder.write_file(head, disk_file, offset, len, needs_hop_strip)
            }
        }
    };
    if send_res.is_err() {
        st.phase = Phase::Discarded;
        Outcome::Failure.record();
        return Verb::Discarded;
    }
    st.sent_body = len;
    st.phase = Phase::Sealed;
    Outcome::Success.record();
    Verb::Ok
}

/// # Safety
/// `held` is the slot of a live exchange. `path` points at `path_len` readable bytes that ZPP owns. `cwd` is null or a NUL-terminated string that stays valid for the call. `offset >= 0`, and `length >= 1` unless `length_is_null`. The engine is active on this thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_exchange_send_file(
    held: *const HeldPtr,
    path: *const c_char,
    path_len: usize,
    cwd: *const c_char,
    offset: i64,
    length: i64,
    length_is_null: bool,
    eos: bool,
) -> bool {
    guard(false, || unsafe {
        let st = &mut *(*held).state::<ExchangeState>();
        let path = std::slice::from_raw_parts(path.cast::<u8>(), path_len);
        let cwd = (!cwd.is_null()).then(|| CStr::from_ptr(cwd));
        let length = (!length_is_null).then_some(length as u64);
        throw_verb(send_file_core(st, path, cwd, offset as u64, length, eos))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_root_contains_isolates_vfs_and_host_namespaces() {
        struct Case {
            name: &'static str,
            root: ResolvedRoot,
            canonical: &'static str,
            in_vfs: bool,
            want: bool,
        }

        let cases = [
            Case {
                name: "vfs root accepts vfs path under root",
                root: ResolvedRoot::Vfs(PathBuf::from("/app/downloads")),
                canonical: "/app/downloads/report.bin",
                in_vfs: true,
                want: true,
            },
            Case {
                name: "vfs root rejects host path with same prefix",
                root: ResolvedRoot::Vfs(PathBuf::from("/app/downloads")),
                canonical: "/app/downloads/secret.txt",
                in_vfs: false,
                want: false,
            },
            Case {
                name: "vfs root rejects vfs path outside root",
                root: ResolvedRoot::Vfs(PathBuf::from("/app/downloads")),
                canonical: "/app/other/report.bin",
                in_vfs: true,
                want: false,
            },
            Case {
                name: "vfs root rejects partial directory prefix",
                root: ResolvedRoot::Vfs(PathBuf::from("/app/downloads")),
                canonical: "/app/downloads2/report.bin",
                in_vfs: true,
                want: false,
            },
            Case {
                name: "host root accepts host path under root",
                root: ResolvedRoot::Host(PathBuf::from("/app/downloads")),
                canonical: "/app/downloads/report.bin",
                in_vfs: false,
                want: true,
            },
            Case {
                name: "host root rejects vfs path with same prefix",
                root: ResolvedRoot::Host(PathBuf::from("/app/downloads")),
                canonical: "/app/downloads/report.bin",
                in_vfs: true,
                want: false,
            },
            Case {
                name: "host root rejects host path outside root",
                root: ResolvedRoot::Host(PathBuf::from("/app/downloads")),
                canonical: "/var/other/report.bin",
                in_vfs: false,
                want: false,
            },
            Case {
                name: "invalid root rejects vfs path",
                root: ResolvedRoot::Invalid,
                canonical: "/app/downloads/report.bin",
                in_vfs: true,
                want: false,
            },
            Case {
                name: "invalid root rejects host path",
                root: ResolvedRoot::Invalid,
                canonical: "/app/downloads/report.bin",
                in_vfs: false,
                want: false,
            },
        ];

        for case in cases {
            assert_eq!(
                case.root.contains(Path::new(case.canonical), case.in_vfs),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn has_file_scheme_matches_case_insensitively() {
        struct Case {
            name: &'static str,
            raw: &'static str,
            want: bool,
        }
        let cases = [
            Case {
                name: "lowercase file scheme",
                raw: "file:///app/downloads/report.bin",
                want: true,
            },
            Case {
                name: "uppercase FILE scheme",
                raw: "FILE:///app/downloads/report.bin",
                want: true,
            },
            Case {
                name: "relative path starting with file",
                raw: "file/report.bin",
                want: false,
            },
            Case {
                name: "absolute path",
                raw: "/app/downloads/report.bin",
                want: false,
            },
        ];
        for case in cases {
            assert_eq!(has_file_scheme(case.raw), case.want, "{}", case.name);
        }
    }
}
