//! C FFI bridge exposing the active read-only `rapira_bundle::Vfs` to `rapira_vfs.c`.

use std::ffi::{c_char, c_int};
use std::ptr::null_mut;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use rapira_bundle::vfs::{DirEntry, GlobLookup, VfsLookup, VfsMeta, VfsNode};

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
    pos: usize,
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

fn fill_stat(meta: VfsMeta, out: *mut RapiraVfsStat) {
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

/// Copies `src` with a trailing NUL byte into `dst` (capacity `cap`).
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

/// # Safety
/// `ptr` must be null or point to `len` readable bytes.
unsafe fn slice_str<'a>(ptr: *const c_char, len: usize) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `ptr` points to `len` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).ok()
}

#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_vfs_active() -> bool {
    rapira_bundle::active_vfs().is_some()
}

/// Returns the active bundle's manifest identity hash bytes (borrows static VFS memory).
///
/// # Safety
/// `out_ptr` and `out_len` must be valid writable pointers or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_bundle_id(
    out_ptr: *mut *const c_char,
    out_len: *mut usize,
) -> bool {
    let Some(vfs) = rapira_bundle::active_vfs() else {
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

/// Returns true when `(path, cwd)` resolves inside the virtual mount `/app`,
/// regardless of whether the target entry exists (used to reject writes with `EROFS`).
///
/// # Safety
/// `path` and `cwd` must be null or point to `len` / `cwd_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_is_under_root(
    path: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
) -> bool {
    let Some(vfs) = rapira_bundle::active_vfs() else {
        return false;
    };
    let Some(raw) = (unsafe { slice_str(path, len) }) else {
        return false;
    };
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
    vfs.is_under_mount(raw, cwd_str)
}

/// Looks up a path in the VFS, writing optional stat metadata and canonical path.
///
/// # Safety
/// `path`, `cwd`, `out_stat`, `canon_buf`, and `canon_len` must follow C FFI contracts.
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
    let Some(vfs) = rapira_bundle::active_vfs() else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let Some(raw) = (unsafe { slice_str(path, len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
    match vfs.lookup(raw, cwd_str, follow_links) {
        VfsLookup::Outside => RAPIRA_VFS_OUTSIDE,
        VfsLookup::NotFound => RAPIRA_VFS_NOT_FOUND,
        VfsLookup::Loop => RAPIRA_VFS_LOOP,
        VfsLookup::Found { canonical, node } => {
            if !unsafe { write_c_str(&canonical, canon_buf, canon_cap, canon_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            fill_stat(node.meta(), out_stat);
            RAPIRA_VFS_FOUND
        }
    }
}

/// Reads the raw target of a VFS symlink.
///
/// # Safety
/// `path`, `cwd`, `out_buf`, and `out_len` must follow C FFI contracts.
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
    let Some(vfs) = rapira_bundle::active_vfs() else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let Some(raw) = (unsafe { slice_str(path, len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
    match vfs.lookup(raw, cwd_str, false) {
        VfsLookup::Outside => RAPIRA_VFS_OUTSIDE,
        VfsLookup::NotFound => RAPIRA_VFS_NOT_FOUND,
        VfsLookup::Loop => RAPIRA_VFS_LOOP,
        VfsLookup::Found {
            node: VfsNode::Symlink { target, .. },
            ..
        } => {
            if !unsafe { write_c_str(target, out_buf, out_cap, out_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            RAPIRA_VFS_FOUND
        }
        VfsLookup::Found { .. } => RAPIRA_VFS_NOT_LINK,
    }
}

/// Opens a regular VFS file as a zero-copy `VfsFileHandle`.
///
/// # Safety
/// Pointer arguments must be valid per C FFI contracts.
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
    let Some(vfs) = rapira_bundle::active_vfs() else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let Some(raw) = (unsafe { slice_str(path, len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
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

/// Reads up to `count` bytes from an open `VfsFileHandle`.
///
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
    let remaining = h.data.len().saturating_sub(h.pos);
    let to_copy = remaining.min(count);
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
        unsafe { *eof = h.pos >= h.data.len() };
    }
    to_copy
}

/// Seeks within an open `VfsFileHandle`. Returns 0 on success, -1 on invalid position.
///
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

/// Writes stat metadata for an open `VfsFileHandle`.
///
/// # Safety
/// `handle` must come from `rapira_rs_vfs_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_fstat(
    handle: *const VfsFileHandle,
    out_stat: *mut RapiraVfsStat,
) {
    if handle.is_null() {
        return;
    }
    let h = unsafe { &*handle };
    fill_stat(h.meta, out_stat);
}

/// Frees a `VfsFileHandle`.
///
/// # Safety
/// `handle` must be null or a live pointer from `rapira_rs_vfs_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_close(handle: *mut VfsFileHandle) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// Opens a VFS directory for iteration.
///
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
    let Some(vfs) = rapira_bundle::active_vfs() else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let Some(raw) = (unsafe { slice_str(path, len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
    match vfs.list_dir_with_canonical(raw, cwd_str) {
        Ok(None) => RAPIRA_VFS_OUTSIDE,
        Ok(Some((canonical, entries))) => {
            if !unsafe { write_c_str(&canonical, canon_buf, canon_cap, canon_len) } {
                return RAPIRA_VFS_TOO_LONG;
            }
            if !out_handle.is_null() {
                let handle = Box::new(VfsDirHandle { entries, pos: 0 });
                unsafe { *out_handle = Box::into_raw(handle) };
            }
            RAPIRA_VFS_FOUND
        }
        Err(rapira_bundle::VfsDirError::NotFound) => RAPIRA_VFS_NOT_FOUND,
        Err(rapira_bundle::VfsDirError::NotDir) => RAPIRA_VFS_NOT_DIR,
        Err(rapira_bundle::VfsDirError::Loop) => RAPIRA_VFS_LOOP,
    }
}

/// Reads the next directory entry (yielding `.` and `..` first, matching POSIX `readdir`).
/// Returns `true` when an entry was written, `false` at end-of-directory.
///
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
        idx => {
            let entry_idx = idx - 2;
            let Some(entry) = h.entries.get(entry_idx) else {
                return false;
            };
            (entry.name.as_str(), entry.is_dir, entry.is_symlink)
        }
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

/// Rewinds an open `VfsDirHandle` back to `.`.
///
/// # Safety
/// `handle` must come from `rapira_rs_vfs_opendir`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_rewinddir(handle: *mut VfsDirHandle) {
    if !handle.is_null() {
        unsafe { (*handle).pos = 0 };
    }
}

/// Frees a `VfsDirHandle`.
///
/// # Safety
/// `handle` must be null or a live pointer from `rapira_rs_vfs_opendir`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_closedir(handle: *mut VfsDirHandle) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// Evaluates a POSIX glob pattern against the VFS when targeting `/app`.
///
/// # Safety
/// Pointer arguments must follow C FFI contracts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob(
    pattern: *const c_char,
    len: usize,
    cwd: *const c_char,
    cwd_len: usize,
    flags: u32,
    out_list: *mut *mut VfsGlobList,
) -> c_int {
    if !out_list.is_null() {
        unsafe { *out_list = null_mut() };
    }
    let Some(vfs) = rapira_bundle::active_vfs() else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let Some(raw) = (unsafe { slice_str(pattern, len) }) else {
        return RAPIRA_VFS_OUTSIDE;
    };
    let cwd_str = unsafe { slice_str(cwd, cwd_len) };
    match vfs.glob(raw, cwd_str, flags) {
        GlobLookup::Outside => RAPIRA_VFS_OUTSIDE,
        GlobLookup::TooComplex => RAPIRA_VFS_TOO_LONG,
        GlobLookup::Matches(paths) => {
            if !out_list.is_null() {
                let list = Box::new(VfsGlobList { paths, pos: 0 });
                unsafe { *out_list = Box::into_raw(list) };
            }
            RAPIRA_VFS_FOUND
        }
    }
}

/// Returns the number of matches in a `VfsGlobList`.
///
/// # Safety
/// `list` must come from `rapira_rs_vfs_glob`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_count(list: *const VfsGlobList) -> usize {
    if list.is_null() {
        return 0;
    }
    let l = unsafe { &*list };
    l.paths.len()
}

/// Returns the `index`-th match pointer and byte length in a `VfsGlobList`.
///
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
    let l = unsafe { &*list };
    let Some(item) = l.paths.get(index) else {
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

/// Reads the next match from a `VfsGlobList` (for `glob://` directory streams).
///
/// # Safety
/// `list` must come from `rapira_rs_vfs_glob`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_next(
    list: *mut VfsGlobList,
    name_buf: *mut c_char,
    name_cap: usize,
    name_len: *mut usize,
) -> bool {
    if list.is_null() {
        return false;
    }
    let l = unsafe { &mut *list };
    let Some(item) = l.paths.get(l.pos) else {
        return false;
    };
    l.pos += 1;
    unsafe { write_c_str(item, name_buf, name_cap, name_len) }
}

/// Rewinds a `VfsGlobList` cursor to index 0.
///
/// # Safety
/// `list` must come from `rapira_rs_vfs_glob`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_rewind(list: *mut VfsGlobList) {
    if !list.is_null() {
        unsafe { (*list).pos = 0 };
    }
}

/// Filters a `VfsGlobList` in place using `allow`, resetting the cursor and returning the number of removed items.
///
/// # Safety
/// `list` must come from `rapira_rs_vfs_glob`. `allow` must be safe to call with each path slice and `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_filter(
    list: *mut VfsGlobList,
    allow: Option<unsafe extern "C" fn(*const c_char, usize, *mut std::ffi::c_void) -> bool>,
    ctx: *mut std::ffi::c_void,
) -> usize {
    if list.is_null() {
        return 0;
    }
    let Some(allow_fn) = allow else {
        return 0;
    };
    let l = unsafe { &mut *list };
    let before = l.paths.len();
    l.paths
        .retain(|item| unsafe { allow_fn(item.as_ptr().cast::<c_char>(), item.len(), ctx) });
    l.pos = 0;
    before - l.paths.len()
}

/// Frees a `VfsGlobList`.
///
/// # Safety
/// `list` must be null or a live pointer from `rapira_rs_vfs_glob`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_vfs_glob_free(list: *mut VfsGlobList) {
    if !list.is_null() {
        drop(unsafe { Box::from_raw(list) });
    }
}
