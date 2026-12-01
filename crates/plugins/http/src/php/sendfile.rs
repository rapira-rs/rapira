//! This module implements sendFile(), with the root check and direct kernel sendfile(2).

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use super::respond::{Verb, closed, discard_unit, emit_head, seal, throw_verb};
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

#[derive(Default)]
struct SendfileRoot {
    /// Configured root installed by `Server::worker_init`, with symlinks unresolved.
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

fn resolve_root(root: &Path, vfs: Option<&rapira_bundle::Vfs>) -> ResolvedRoot {
    if let Some(vfs) = vfs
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
                root: resolve_root(root, rapira_bundle::vfs()),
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

struct FileSlice {
    source: SendSource,
    /// The slice length in bytes, checked against the file size.
    len: u64,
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
    {
        let cwd_str = cwd.and_then(|c| c.to_str().ok());
        let lookup = if raw.starts_with('/') {
            vfs.lookup(raw, None, true)
        } else if let Some(c) = cwd_str {
            match vfs.lookup(raw, Some(c), true) {
                rapira_bundle::VfsLookup::Outside if raw.contains("..") => {
                    let joined = Path::new(c).join(raw);
                    joined
                        .to_str()
                        .map_or(rapira_bundle::VfsLookup::Outside, |s| {
                            vfs.lookup(s, None, true)
                        })
                }
                other => other,
            }
        } else {
            vfs.lookup(raw, None, true)
        };
        match lookup {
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
    let FileSlice { source, len } = match open_send_file(path, cwd, offset, length) {
        Ok(opened) => opened,
        Err(msg) => return Verb::FileNotSendable(msg),
    };
    // The slice length is known here, so the call writes nothing when the slice goes past the declared length.
    if st.declared_cl.is_some_and(|cl| st.sent_body + len > cl) {
        return Verb::ContentLengthExceeded;
    }
    let finalizing = (eos && st.sent_body == 0).then_some(len);
    if emit_head(st, finalizing).is_err() {
        discard_unit(st);
        return Verb::Discarded;
    }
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
    use bytes::Bytes;
    use rapira_bundle::{Bundle, Entry, EntryKind, Manifest, Vfs};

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
    fn resolve_root_resolves_vfs_paths_without_host_fallback() {
        let vfs = Vfs::from_bundle(Bundle {
            manifest: Manifest {
                config: "rapira.toml".to_string(),
                php_ini: None,
                created_at: 1_700_000_000,
                payload_sha256: String::new(),
                payload_size: 0,
                entries: vec![
                    Entry {
                        path: "downloads".to_string(),
                        kind: EntryKind::Dir,
                        mode: 0o755,
                        mtime: 1_700_000_000,
                    },
                    Entry {
                        path: "dl-link".to_string(),
                        kind: EntryKind::Symlink {
                            target: "downloads".to_string(),
                        },
                        mode: 0o777,
                        mtime: 1_700_000_000,
                    },
                    Entry {
                        path: "loop-a".to_string(),
                        kind: EntryKind::Symlink {
                            target: "loop-b".to_string(),
                        },
                        mode: 0o777,
                        mtime: 1_700_000_000,
                    },
                    Entry {
                        path: "loop-b".to_string(),
                        kind: EntryKind::Symlink {
                            target: "loop-a".to_string(),
                        },
                        mode: 0o777,
                        mtime: 1_700_000_000,
                    },
                ],
            },
            payload: Bytes::new(),
        });

        struct Case {
            name: &'static str,
            root: &'static str,
            want: ResolvedRoot,
        }

        let cases = [
            Case {
                name: "vfs directory resolves to vfs root",
                root: "/app/downloads",
                want: ResolvedRoot::Vfs(PathBuf::from("/app/downloads")),
            },
            Case {
                name: "vfs symlink resolves to canonical vfs target",
                root: "/app/dl-link",
                want: ResolvedRoot::Vfs(PathBuf::from("/app/downloads")),
            },
            Case {
                name: "missing vfs path resolves to invalid",
                root: "/app/missing",
                want: ResolvedRoot::Invalid,
            },
            Case {
                name: "vfs symlink loop resolves to invalid",
                root: "/app/loop-a",
                want: ResolvedRoot::Invalid,
            },
        ];

        for case in cases {
            assert_eq!(
                resolve_root(Path::new(case.root), Some(&vfs)),
                case.want,
                "{}",
                case.name
            );
        }
    }
}
