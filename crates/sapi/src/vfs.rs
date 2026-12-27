//! C FFI bridge exposing the active read-only `rapira_bundle::Vfs` to `rapira_vfs.c`.

use std::ffi::{c_char, c_int};
use std::ptr::null;

use rapira_bundle::vfs::{
    DirEntry, GlobItem, GlobLimits, GlobLookup, Vfs, VfsDirError, VfsLookup, VfsMeta, VfsNode,
};

pub const RAPIRA_VFS_OUTSIDE: c_int = 0;
pub const RAPIRA_VFS_FOUND: c_int = 1;
const RAPIRA_GLOB_NATIVE: c_int = 2;
pub const RAPIRA_VFS_NOT_FOUND: c_int = -1;
pub const RAPIRA_VFS_LOOP: c_int = -2;
pub const RAPIRA_VFS_NOT_DIR: c_int = -3;
pub const RAPIRA_VFS_NOT_LINK: c_int = -5;
pub const RAPIRA_VFS_TOO_LONG: c_int = -6;

#[repr(C)]
pub struct RapiraVfsStat {
    pub size: u64,
    pub mtime: u64,
    pub ino: u64,
    pub mode: u32,
    pub is_dir: bool,
    pub is_symlink: bool,
}

#[repr(C)]
pub struct RapiraVfsFile {
    pub data: *const c_char,
    pub len: usize,
    pub stat: RapiraVfsStat,
    pub canonical: *const c_char,
    pub canonical_len: usize,
}

#[repr(C)]
pub struct RapiraVfsGlob {
    list: *mut Vec<GlobItem>,
    count: usize,
    remaining_visits: usize,
    blocked: bool,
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

unsafe fn fill_stat(meta: VfsMeta, out: *mut RapiraVfsStat) {
    if !out.is_null() {
        // SAFETY: caller provides a writable `RapiraVfsStat` pointer.
        unsafe { *out = make_stat(meta) };
    }
}

unsafe fn write_c_str(src: &str, dst: *mut c_char, cap: usize, out_len: *mut usize) -> bool {
    if dst.is_null() {
        return true;
    }
    let bytes = src.as_bytes();
    if bytes.len() + 1 > cap {
        return false;
    }
    // SAFETY: `dst` has at least `bytes.len() + 1` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), dst, bytes.len());
        *dst.add(bytes.len()) = 0;
        if !out_len.is_null() {
            *out_len = bytes.len();
        }
    }
    true
}

unsafe fn slice_bytes<'a>(ptr: *const c_char, len: usize) -> Option<&'a [u8]> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `ptr` points to `len` readable bytes.
    Some(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
}

unsafe fn slice_str<'a>(ptr: *const c_char, len: usize) -> Option<&'a str> {
    let bytes = unsafe { slice_bytes(ptr, len) }?;
    std::str::from_utf8(bytes).ok()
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

/// # Safety
/// `path` must be null or point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_has_non_file_scheme(
    path: *const c_char,
    len: usize,
) -> bool {
    unsafe { slice_bytes(path, len) }.is_some_and(rapira_bundle::vfs::has_non_file_scheme_bytes)
}

/// # Safety
/// `path` and `cwd` must be null or point to `len` / `cwd_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_is_under_root(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
) -> bool {
    unsafe { vfs_byte_args(path, len, cwd, cwd_len) }
        .is_some_and(|args| args.vfs.is_under_mount_bytes(args.raw, args.cwd))
}

/// # Safety
/// `path`, `open_basedir`, and `cwd` must be null or point to readable byte slices.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_check_open_basedir(
    path: *const c_char,
    len: usize,
    open_basedir: *const c_char,
    obd_len: usize,
    cwd: *const c_char,
    cwd_len: usize,
) -> bool {
    let Some(args) = (unsafe { vfs_byte_args(path, len, cwd, cwd_len) }) else {
        return false;
    };
    let Some(obd) = (unsafe { slice_bytes(open_basedir, obd_len) }) else {
        return false;
    };
    args.vfs.check_open_basedir_bytes(args.raw, obd, args.cwd)
}

/// # Safety
/// Pointer arguments must follow C FFI contracts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_stat(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    follow_links: bool,
    out_stat: *mut RapiraVfsStat,
    canon_buf: *mut c_char,
    canon_cap: usize,
    canon_len: *mut usize,
) -> c_int {
    let Some(args) = (unsafe { vfs_byte_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match args.vfs.lookup_bytes(args.raw, args.cwd, follow_links) {
        VfsLookup::Outside => RAPIRA_VFS_OUTSIDE,
        VfsLookup::NotFound => RAPIRA_VFS_NOT_FOUND,
        VfsLookup::Loop => RAPIRA_VFS_LOOP,
        VfsLookup::Found { canonical, node } => {
            if !unsafe { write_c_str(canonical, canon_buf, canon_cap, canon_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            unsafe { fill_stat(node.meta(), out_stat) };
            RAPIRA_VFS_FOUND
        }
    }
}

/// # Safety
/// Pointer arguments must follow C FFI contracts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_readlink(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    out_buf: *mut c_char,
    out_cap: usize,
    out_len: *mut usize,
) -> c_int {
    let Some(args) = (unsafe { vfs_byte_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match args.vfs.lookup_bytes(args.raw, args.cwd, false) {
        VfsLookup::Outside => RAPIRA_VFS_OUTSIDE,
        VfsLookup::NotFound => RAPIRA_VFS_NOT_FOUND,
        VfsLookup::Loop => RAPIRA_VFS_LOOP,
        VfsLookup::Found {
            node: VfsNode::Symlink { target, .. },
            ..
        } => {
            if unsafe { write_c_str(target, out_buf, out_cap, out_len) } {
                RAPIRA_VFS_FOUND
            } else {
                RAPIRA_VFS_TOO_LONG
            }
        }
        VfsLookup::Found { .. } => RAPIRA_VFS_NOT_LINK,
    }
}

/// # Safety
/// `path` and non-null `cwd` must contain the specified bytes. `out_file` must
/// be writable. Both byte slices borrow from the process VFS and have no NUL terminator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_open(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    out_file: *mut RapiraVfsFile,
    path_max: usize,
) -> c_int {
    let Some(args) = (unsafe { vfs_byte_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match args.vfs.lookup_bytes(args.raw, args.cwd, true) {
        VfsLookup::Outside => RAPIRA_VFS_OUTSIDE,
        VfsLookup::NotFound => RAPIRA_VFS_NOT_FOUND,
        VfsLookup::Loop => RAPIRA_VFS_LOOP,
        VfsLookup::Found { canonical, node } => {
            let data: &[u8] = match node {
                VfsNode::File { data, .. } => data,
                VfsNode::Dir { .. } => &[],
                VfsNode::Symlink { .. } => return RAPIRA_VFS_NOT_FOUND,
            };
            if canonical.len() >= path_max {
                return RAPIRA_VFS_TOO_LONG;
            }
            // SAFETY: The plain opener supplies a writable file record.
            unsafe {
                *out_file = RapiraVfsFile {
                    data: data.as_ptr().cast(),
                    len: data.len(),
                    stat: make_stat(node.meta()),
                    canonical: canonical.as_ptr().cast(),
                    canonical_len: canonical.len(),
                };
            }
            RAPIRA_VFS_FOUND
        }
    }
}

/// # Safety
/// Pointer arguments must follow C FFI contracts. The returned `entries` pointer borrows from the `'static` VFS.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_opendir(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    out_entries: *mut *const DirEntry,
    out_count: *mut usize,
    canon_buf: *mut c_char,
    canon_cap: usize,
    canon_len: *mut usize,
) -> c_int {
    if !out_entries.is_null() {
        unsafe { *out_entries = null() };
    }
    if !out_count.is_null() {
        unsafe { *out_count = 0 };
    }
    let Some(args) = (unsafe { vfs_byte_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match args.vfs.list_dir_with_canonical_bytes(args.raw, args.cwd) {
        Ok(None) => RAPIRA_VFS_OUTSIDE,
        Ok(Some((canonical, entries))) => {
            if !unsafe { write_c_str(canonical, canon_buf, canon_cap, canon_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            if !out_entries.is_null() {
                unsafe { *out_entries = entries.as_ptr() };
            }
            if !out_count.is_null() {
                unsafe { *out_count = entries.len() };
            }
            RAPIRA_VFS_FOUND
        }
        Err(VfsDirError::NotFound) => RAPIRA_VFS_NOT_FOUND,
        Err(VfsDirError::NotDir) => RAPIRA_VFS_NOT_DIR,
        Err(VfsDirError::Loop) => RAPIRA_VFS_LOOP,
    }
}

/// # Safety
/// `entries` and `count` must come from `rapira_rs_vfs_opendir`. The returned name pointer borrows from the `'static` VFS.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_dir_entry(
    entries: *const DirEntry,
    count: usize,
    index: usize,
    out_name: *mut *const c_char,
    out_len: *mut usize,
    is_dir: *mut bool,
    is_symlink: *mut bool,
) -> bool {
    if entries.is_null() || index >= count {
        return false;
    }
    let entry = unsafe { &std::slice::from_raw_parts(entries, count)[index] };
    if !out_name.is_null() {
        unsafe { *out_name = entry.name.as_ptr().cast::<c_char>() };
    }
    if !out_len.is_null() {
        unsafe { *out_len = entry.name.len() };
    }
    if !is_dir.is_null() {
        unsafe { *is_dir = entry.is_dir };
    }
    if !is_symlink.is_null() {
        unsafe { *is_symlink = entry.is_symlink };
    }
    true
}

/// # Safety
/// The input strings must stay readable for their given lengths.
/// `out` must be writable. On success, the caller must free the list once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob(
    pattern: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    flags: u32,
    open_basedir: *const c_char,
    obd_len: usize,
    path_max: usize,
    out: *mut RapiraVfsGlob,
) -> c_int {
    let Some(vfs) = rapira_bundle::vfs() else {
        return RAPIRA_VFS_OUTSIDE;
    };
    if pattern.is_null() {
        return RAPIRA_VFS_OUTSIDE;
    }
    // SAFETY: PHP keeps the pattern and the optional working directory alive.
    let raw = unsafe { std::slice::from_raw_parts(pattern.cast::<u8>(), len) };
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
    let dirs = if open_basedir.is_null() {
        &[][..]
    } else {
        // SAFETY: PHP keeps this string alive for the duration of the call.
        unsafe { std::slice::from_raw_parts(open_basedir.cast::<u8>(), obd_len) }
    };
    let mut limits = GlobLimits::new(path_max);
    match vfs.glob(raw, cwd_str, flags, dirs, &mut limits) {
        GlobLookup::Outside => RAPIRA_VFS_OUTSIDE,
        GlobLookup::TooComplex => RAPIRA_VFS_TOO_LONG,
        GlobLookup::Matches { paths, blocked } => {
            let result = RapiraVfsGlob {
                count: paths.len(),
                list: Box::into_raw(Box::new(paths)),
                remaining_visits: limits.remaining_visits,
                blocked,
            };
            // SAFETY: The caller provides one writable result.
            unsafe { out.write(result) };
            RAPIRA_VFS_FOUND
        }
    }
}

/// # Safety
/// `list` must come from `rapira_rs_vfs_glob`. The output pointers must be writable.
/// The returned bytes borrow from `list` until `rapira_rs_vfs_glob_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_get(
    list: *const Vec<GlobItem>,
    index: usize,
    out_ptr: *mut *const c_char,
    out_len: *mut usize,
) -> c_int {
    // SAFETY: The caller holds the list until it finishes with the path.
    let Some(item) = (unsafe { list.as_ref() }).and_then(|list| list.get(index)) else {
        return RAPIRA_VFS_NOT_FOUND;
    };
    let (path, status) = match item {
        GlobItem::Path(path) => (path.as_bytes(), RAPIRA_VFS_FOUND),
        GlobItem::NativePattern(pattern) => (pattern.as_slice(), RAPIRA_GLOB_NATIVE),
    };
    // SAFETY: Both outputs point to live variables in the C caller.
    unsafe {
        *out_ptr = path.as_ptr().cast();
        *out_len = path.len();
    }
    status
}

/// # Safety
/// `list` must be null or a live pointer from `rapira_rs_vfs_glob`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_free(list: *mut Vec<GlobItem>) {
    if !list.is_null() {
        drop(unsafe { Box::from_raw(list) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_non_file_scheme_handles_non_utf8_bytes() {
        struct Case {
            name: &'static str,
            input: &'static [u8],
            want: bool,
        }
        let cases = [
            Case {
                name: "non-file scheme with invalid UTF-8 suffix",
                input: b"nosuch://\xff",
                want: true,
            },
            Case {
                name: "file scheme with invalid UTF-8 suffix",
                input: b"file:///app/\xff",
                want: false,
            },
            Case {
                name: "plain path with invalid UTF-8 bytes",
                input: b"/app/\xff",
                want: false,
            },
            Case {
                name: "empty slice",
                input: b"",
                want: false,
            },
        ];
        for case in cases {
            let got = unsafe {
                rapira_rs_vfs_has_non_file_scheme(case.input.as_ptr().cast(), case.input.len())
            };
            assert_eq!(got, case.want, "{}", case.name);
        }
        assert!(!unsafe { rapira_rs_vfs_has_non_file_scheme(null(), 0) });
    }
}
