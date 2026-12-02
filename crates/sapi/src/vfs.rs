//! C FFI bridge exposing the active read-only `rapira_bundle::Vfs` to `rapira_vfs.c`.

use std::ffi::{c_char, c_int};
use std::ptr::{null, null_mut};

use rapira_bundle::vfs::{DirEntry, GlobLookup, Vfs, VfsDirError, VfsLookup, VfsMeta, VfsNode};

pub const RAPIRA_VFS_OUTSIDE: c_int = 0;
pub const RAPIRA_VFS_FOUND: c_int = 1;
pub const RAPIRA_VFS_NOT_FOUND: c_int = -1;
pub const RAPIRA_VFS_LOOP: c_int = -2;
pub const RAPIRA_VFS_NOT_DIR: c_int = -3;
pub const RAPIRA_VFS_IS_DIR: c_int = -4;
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
}

pub struct VfsGlobList {
    paths: Vec<String>,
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

unsafe fn slice_str<'a>(ptr: *const c_char, len: usize) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `ptr` points to `len` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).ok()
}

unsafe fn vfs_args<'a>(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
) -> Option<(&'static Vfs, &'a str, Option<&'a str>)> {
    let vfs = rapira_bundle::vfs()?;
    let raw = unsafe { slice_str(path, len) }?;
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
    Some((vfs, raw, cwd_str))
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
    unsafe { slice_str(path, len) }.is_some_and(rapira_bundle::vfs::has_non_file_scheme)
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
    unsafe { vfs_args(path, len, cwd, cwd_len) }
        .is_some_and(|(vfs, raw, cwd_str)| vfs.is_under_mount(raw, cwd_str))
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
    let Some((vfs, raw, cwd_str)) = (unsafe { vfs_args(path, len, cwd, cwd_len) }) else {
        return false;
    };
    let Some(obd) = (unsafe { slice_str(open_basedir, obd_len) }) else {
        return false;
    };
    vfs.check_open_basedir(raw, obd, cwd_str)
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
    let Some((vfs, raw, cwd_str)) = (unsafe { vfs_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match vfs.lookup(raw, cwd_str, follow_links) {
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
    let Some((vfs, raw, cwd_str)) = (unsafe { vfs_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match vfs.lookup(raw, cwd_str, false) {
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
/// Pointer arguments must follow C FFI contracts. The returned `data` pointer borrows from the `'static` VFS.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_open(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    out_file: *mut RapiraVfsFile,
    canon_buf: *mut c_char,
    canon_cap: usize,
    canon_len: *mut usize,
) -> c_int {
    let Some((vfs, raw, cwd_str)) = (unsafe { vfs_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match vfs.lookup(raw, cwd_str, true) {
        VfsLookup::Outside => RAPIRA_VFS_OUTSIDE,
        VfsLookup::NotFound => RAPIRA_VFS_NOT_FOUND,
        VfsLookup::Loop => RAPIRA_VFS_LOOP,
        VfsLookup::Found {
            node: VfsNode::Dir { .. },
            ..
        } => RAPIRA_VFS_IS_DIR,
        VfsLookup::Found {
            canonical,
            node: VfsNode::File { data, meta },
        } => {
            if !unsafe { write_c_str(canonical, canon_buf, canon_cap, canon_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            if !out_file.is_null() {
                unsafe {
                    *out_file = RapiraVfsFile {
                        data: data.as_ptr().cast::<c_char>(),
                        len: data.len(),
                        stat: make_stat(*meta),
                    };
                }
            }
            RAPIRA_VFS_FOUND
        }
        VfsLookup::Found { .. } => RAPIRA_VFS_NOT_FOUND,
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
    let Some((vfs, raw, cwd_str)) = (unsafe { vfs_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match vfs.list_dir_with_canonical(raw, cwd_str) {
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
/// Pointer arguments must follow C FFI contracts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob(
    pattern: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    flags: u32,
    open_basedir: *const c_char,
    obd_len: usize,
    out_list: *mut *mut VfsGlobList,
    out_blocked: *mut usize,
) -> c_int {
    if !out_list.is_null() {
        unsafe { *out_list = null_mut() };
    }
    if !out_blocked.is_null() {
        unsafe { *out_blocked = 0 };
    }
    let Some((vfs, raw, cwd_str)) = (unsafe { vfs_args(pattern, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match vfs.glob(raw, cwd_str, flags) {
        GlobLookup::Outside => RAPIRA_VFS_OUTSIDE,
        GlobLookup::TooComplex => RAPIRA_VFS_TOO_LONG,
        GlobLookup::Matches(mut paths) => {
            if !open_basedir.is_null() && obd_len > 0 {
                let before = paths.len();
                match unsafe { slice_str(open_basedir, obd_len) } {
                    Some(obd) => paths.retain(|item| match vfs.lookup(item, cwd_str, true) {
                        VfsLookup::Found { canonical, .. } => {
                            vfs.check_open_basedir(canonical, obd, cwd_str)
                        }
                        _ => vfs.check_open_basedir(item, obd, cwd_str),
                    }),
                    None => paths.clear(),
                }
                if !out_blocked.is_null() {
                    unsafe { *out_blocked = before - paths.len() };
                }
            }
            if !out_list.is_null() {
                unsafe { *out_list = Box::into_raw(Box::new(VfsGlobList { paths })) };
            }
            RAPIRA_VFS_FOUND
        }
    }
}

/// # Safety
/// `list` must come from `rapira_rs_vfs_glob`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_count(list: *const VfsGlobList) -> usize {
    if list.is_null() {
        0
    } else {
        unsafe { (*list).paths.len() }
    }
}

/// # Safety
/// `list` must come from `rapira_rs_vfs_glob`. The returned pointer borrows from `list`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_get(
    list: *const VfsGlobList,
    index: usize,
    out_ptr: *mut *const c_char,
    out_len: *mut usize,
) -> bool {
    if list.is_null() {
        return false;
    }
    let Some(item) = (unsafe { &*list }).paths.get(index) else {
        return false;
    };
    if !out_ptr.is_null() {
        unsafe { *out_ptr = item.as_ptr().cast::<c_char>() };
    }
    if !out_len.is_null() {
        unsafe { *out_len = item.len() };
    }
    true
}

/// # Safety
/// `list` must be null or a live pointer from `rapira_rs_vfs_glob`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_free(list: *mut VfsGlobList) {
    if !list.is_null() {
        drop(unsafe { Box::from_raw(list) });
    }
}
