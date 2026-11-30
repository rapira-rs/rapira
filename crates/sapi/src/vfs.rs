//! C FFI bridge exposing the active read-only `rapira_bundle::Vfs` to `rapira_vfs.c`.

use std::ffi::{c_char, c_int};
use std::ptr::null_mut;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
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

pub struct VfsFileHandle {
    data: Bytes,
    pos: usize,
    meta: VfsMeta,
}

pub struct VfsDirHandle {
    entries: &'static [DirEntry],
    /// 0 => ".", 1 => "..", 2.. => entries[pos - 2].
    pos: usize,
}

pub struct VfsGlobList {
    paths: Vec<String>,
}

/// Clamps `mtime` to >= 1 and strictly older than `now - 10` so OPcache's
/// `opcache.file_update_protection` never rejects a newly packed file.
fn safe_opcache_mtime(mtime: u64) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let clamped = if now > 10 { mtime.min(now - 10) } else { mtime };
    clamped.max(1)
}

unsafe fn fill_stat(meta: VfsMeta, out: *mut RapiraVfsStat) {
    if out.is_null() {
        return;
    }
    // SAFETY: caller provides a writable `RapiraVfsStat` pointer.
    unsafe {
        *out = RapiraVfsStat {
            size: meta.size,
            mtime: safe_opcache_mtime(meta.mtime),
            ino: meta.ino,
            mode: meta.mode,
            is_dir: meta.is_dir,
            is_symlink: meta.is_symlink,
        };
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
            if !unsafe { write_c_str(&canonical, canon_buf, canon_cap, canon_len) } {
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
/// Pointer arguments must follow C FFI contracts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_open(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    out_handle: *mut *mut VfsFileHandle,
    canon_buf: *mut c_char,
    canon_cap: usize,
    canon_len: *mut usize,
) -> c_int {
    if !out_handle.is_null() {
        unsafe { *out_handle = null_mut() };
    }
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
            if !unsafe { write_c_str(&canonical, canon_buf, canon_cap, canon_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            if !out_handle.is_null() {
                let handle = Box::new(VfsFileHandle {
                    data: data.clone(),
                    pos: 0,
                    meta: *meta,
                });
                unsafe { *out_handle = Box::into_raw(handle) };
            }
            RAPIRA_VFS_FOUND
        }
        VfsLookup::Found { .. } => RAPIRA_VFS_NOT_FOUND,
    }
}

/// # Safety
/// `handle` must come from `rapira_rs_vfs_open`; `buf` must have `count` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_read(
    handle: *mut VfsFileHandle,
    buf: *mut c_char,
    count: usize,
    eof: *mut bool,
) -> usize {
    if handle.is_null() {
        if !eof.is_null() {
            unsafe { *eof = true };
        }
        return 0;
    }
    let h = unsafe { &mut *handle };
    let to_copy = h.data.len().saturating_sub(h.pos).min(count);
    if to_copy > 0 && !buf.is_null() {
        unsafe {
            std::ptr::copy_nonoverlapping(
                h.data.as_ptr().add(h.pos).cast::<c_char>(),
                buf,
                to_copy,
            );
        }
        h.pos += to_copy;
    }
    if !eof.is_null() {
        unsafe { *eof = to_copy == 0 && count > 0 };
    }
    to_copy
}

/// # Safety
/// `handle` must come from `rapira_rs_vfs_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_seek(
    handle: *mut VfsFileHandle,
    offset: i64,
    whence: c_int,
    newoffs: *mut i64,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let h = unsafe { &mut *handle };
    let base: i128 = match whence {
        libc::SEEK_SET => 0,
        libc::SEEK_CUR => h.pos as i128,
        libc::SEEK_END => h.data.len() as i128,
        _ => return -1,
    };
    let next = base + i128::from(offset);
    if next < 0 || next > i128::from(i64::MAX) || next > usize::MAX as i128 {
        return -1;
    }
    h.pos = next as usize;
    if !newoffs.is_null() {
        unsafe { *newoffs = h.pos as i64 };
    }
    0
}

/// # Safety
/// `handle` must come from `rapira_rs_vfs_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_fstat(
    handle: *const VfsFileHandle,
    out_stat: *mut RapiraVfsStat,
) {
    if !handle.is_null() {
        unsafe { fill_stat((*handle).meta, out_stat) };
    }
}

/// # Safety
/// `handle` must be null or a live pointer from `rapira_rs_vfs_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_close(handle: *mut VfsFileHandle) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// # Safety
/// Pointer arguments must follow C FFI contracts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_opendir(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    out_handle: *mut *mut VfsDirHandle,
    canon_buf: *mut c_char,
    canon_cap: usize,
    canon_len: *mut usize,
) -> c_int {
    if !out_handle.is_null() {
        unsafe { *out_handle = null_mut() };
    }
    let Some((vfs, raw, cwd_str)) = (unsafe { vfs_args(path, len, cwd, cwd_len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    match vfs.list_dir_with_canonical(raw, cwd_str) {
        Ok(None) => RAPIRA_VFS_OUTSIDE,
        Ok(Some((canonical, entries))) => {
            if !unsafe { write_c_str(&canonical, canon_buf, canon_cap, canon_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            if !out_handle.is_null() {
                unsafe { *out_handle = Box::into_raw(Box::new(VfsDirHandle { entries, pos: 0 })) };
            }
            RAPIRA_VFS_FOUND
        }
        Err(VfsDirError::NotFound) => RAPIRA_VFS_NOT_FOUND,
        Err(VfsDirError::NotDir) => RAPIRA_VFS_NOT_DIR,
        Err(VfsDirError::Loop) => RAPIRA_VFS_LOOP,
    }
}

/// # Safety
/// `handle` must come from `rapira_rs_vfs_opendir`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_readdir(
    handle: *mut VfsDirHandle,
    name_buf: *mut c_char,
    name_cap: usize,
    name_len: *mut usize,
    is_dir: *mut bool,
    is_symlink: *mut bool,
) -> bool {
    if handle.is_null() {
        return false;
    }
    let h = unsafe { &mut *handle };
    let (name, dir, link) = match h.pos {
        0 => (".", true, false),
        1 => ("..", true, false),
        idx => match h.entries.get(idx - 2) {
            Some(e) => (e.name.as_str(), e.is_dir, e.is_symlink),
            None => return false,
        },
    };
    h.pos += 1;
    if !unsafe { write_c_str(name, name_buf, name_cap, name_len) } {
        return false;
    }
    if !is_dir.is_null() {
        unsafe { *is_dir = dir };
    }
    if !is_symlink.is_null() {
        unsafe { *is_symlink = link };
    }
    true
}

/// # Safety
/// `handle` must come from `rapira_rs_vfs_opendir`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_rewinddir(handle: *mut VfsDirHandle) {
    if !handle.is_null() {
        unsafe { (*handle).pos = 0 };
    }
}

/// # Safety
/// `handle` must be null or a live pointer from `rapira_rs_vfs_opendir`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_closedir(handle: *mut VfsDirHandle) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle) });
    }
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
            if let Some(obd) = unsafe { slice_str(open_basedir, obd_len) }
                && !obd.is_empty()
            {
                let before = paths.len();
                paths.retain(|item| match vfs.lookup(item, cwd_str, true) {
                    VfsLookup::Found { canonical, .. } => {
                        vfs.check_open_basedir(&canonical, obd, cwd_str)
                    }
                    _ => vfs.check_open_basedir(item, obd, cwd_str),
                });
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
