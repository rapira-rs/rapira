//! C FFI bridge exposing the active read-only `rapira_bundle::Vfs` to `rapira_vfs*.c`.

use std::ffi::{c_char, c_int};
use std::ptr::null;

use rapira_bundle::vfs::{DirEntry, Vfs, VfsMeta, VfsNode, VfsResolve};

const RAPIRA_VFS_OUTSIDE: c_int = 0;
const RAPIRA_VFS_FOUND: c_int = 1;
const RAPIRA_VFS_NOT_FOUND: c_int = -1;
const RAPIRA_VFS_LOOP: c_int = -2;

#[repr(C)]
struct RapiraVfsStat {
    size: u64,
    mtime: u64,
    ino: u64,
    mode: u32,
    is_dir: bool,
    is_symlink: bool,
}

#[repr(C)]
pub struct RapiraVfsLookup {
    stat: RapiraVfsStat,
    canonical: *const c_char,
    canonical_len: usize,
    data: *const c_char,
    data_len: usize,
    entries: *const DirEntry,
    entries_count: usize,
    host_exit_offset: usize,
    obd_blocked: bool,
}

fn make_stat(meta: VfsMeta) -> RapiraVfsStat {
    RapiraVfsStat {
        size: meta.size,
        mtime: meta.mtime,
        ino: meta.ino,
        mode: meta.mode,
        is_dir: meta.is_dir,
        is_symlink: meta.is_symlink,
    }
}

fn empty_lookup() -> RapiraVfsLookup {
    RapiraVfsLookup {
        stat: RapiraVfsStat {
            size: 0,
            mtime: 0,
            ino: 0,
            mode: 0,
            is_dir: false,
            is_symlink: false,
        },
        canonical: null(),
        canonical_len: 0,
        data: null(),
        data_len: 0,
        entries: null(),
        entries_count: 0,
        host_exit_offset: usize::MAX,
        obd_blocked: false,
    }
}

unsafe fn slice_bytes<'a>(ptr: *const c_char, len: usize) -> Option<&'a [u8]> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` points to `len` readable bytes.
    Some(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
}

struct VfsBytes<'a> {
    vfs: &'static Vfs,
    raw: &'a [u8],
    cwd: Option<&'a [u8]>,
}

unsafe fn vfs_byte_args<'a>(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
) -> Option<VfsBytes<'a>> {
    let vfs = rapira_bundle::vfs()?;
    let raw = unsafe { slice_bytes(path, len) }?;
    let cwd = unsafe { slice_bytes(cwd, cwd_len) };
    Some(VfsBytes { vfs, raw, cwd })
}

#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_vfs_active() -> bool {
    rapira_bundle::vfs().is_some()
}

/// # Safety
/// `out_ptr` and `out_len` must be valid writable pointers or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_bundle_id(
    out_ptr: *mut *const c_char,
    out_len: *mut usize,
) -> bool {
    let Some(vfs) = rapira_bundle::vfs() else {
        return false;
    };
    let id = vfs.bundle_id();
    if !out_ptr.is_null() {
        unsafe { *out_ptr = id.as_ptr().cast::<c_char>() };
    }
    if !out_len.is_null() {
        unsafe { *out_len = id.len() };
    }
    true
}

/// Unified single-call VFS lookup for stat, open, opendir, readlink, write-checks, and `open_basedir`.
///
/// # Safety
/// Pointer arguments must follow C FFI contracts. `out` must be a valid writable pointer.
/// Borrowed slices in `out` point into the `'static` VFS and have no NUL terminator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_lookup(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    follow_links: bool,
    open_basedir: *const c_char,
    obd_len: usize,
    out: *mut RapiraVfsLookup,
) -> c_int {
    let mut res = empty_lookup();
    let Some(args) = (unsafe { vfs_byte_args(path, len, cwd, cwd_len) }) else {
        unsafe { out.write(res) };
        return RAPIRA_VFS_OUTSIDE;
    };
    let obd = unsafe { slice_bytes(open_basedir, obd_len) }.filter(|s| !s.is_empty());

    let rc = match args.vfs.resolve_bytes(args.raw, args.cwd, follow_links) {
        VfsResolve::Outside { host_exit_offset } => {
            res.host_exit_offset = host_exit_offset.unwrap_or(usize::MAX);
            RAPIRA_VFS_OUTSIDE
        }
        VfsResolve::NotFound => {
            if let Some(dirs) = obd {
                res.obd_blocked = !args.vfs.check_open_basedir_bytes(args.raw, dirs, args.cwd);
            }
            RAPIRA_VFS_NOT_FOUND
        }
        VfsResolve::Loop => {
            if obd.is_some() {
                res.obd_blocked = true;
            }
            RAPIRA_VFS_LOOP
        }
        VfsResolve::Found { canonical, node } => {
            res.stat = make_stat(node.meta());
            res.canonical = canonical.as_ptr().cast();
            res.canonical_len = canonical.len();
            match node {
                VfsNode::File { data, .. } => {
                    res.data = data.as_ptr().cast();
                    res.data_len = data.len();
                    if let Some(dirs) = obd {
                        res.obd_blocked = !args.vfs.check_open_basedir_resolved(
                            canonical.as_bytes(),
                            dirs,
                            args.cwd,
                        );
                    }
                }
                VfsNode::Dir { .. } => {
                    let entries = args.vfs.dir_entries(canonical);
                    res.entries = entries.as_ptr();
                    res.entries_count = entries.len();
                    if let Some(dirs) = obd {
                        res.obd_blocked = !args.vfs.check_open_basedir_resolved(
                            canonical.as_bytes(),
                            dirs,
                            args.cwd,
                        );
                    }
                }
                VfsNode::Symlink { target, .. } => {
                    res.data = target.as_ptr().cast();
                    res.data_len = target.len();
                    // Symlinks require resolving the target (including dangling targets) for open_basedir.
                    if let Some(dirs) = obd {
                        res.obd_blocked =
                            !args.vfs.check_open_basedir_bytes(args.raw, dirs, args.cwd);
                    }
                }
            }
            RAPIRA_VFS_FOUND
        }
    };

    // SAFETY: Caller provides a writable `RapiraVfsLookup` slot.
    unsafe { out.write(res) };
    rc
}
