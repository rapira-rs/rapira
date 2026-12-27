//! Process spool directory locking, cleanup, and sharded upload file creation.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use anyhow::Context as _;

/// The exchange removes the upload at finalization. Drop also covers a PHP bailout.
pub struct SpooledFile {
    path: CString,
    /// The upload can outlive the listener. Release the directory after unlink.
    uploads: Option<Arc<Uploads>>,
}

impl SpooledFile {
    pub fn path(&self) -> &Path {
        Path::new(OsStr::from_bytes(self.path.as_bytes()))
    }

    /// Removes the file once; a later call and the Drop do nothing.
    pub fn unlink(&mut self) {
        let Some(uploads) = self.uploads.take() else {
            return;
        };
        let Some(dir) = uploads.lock.upgrade() else {
            return;
        };
        let name = dir.relative_name(&self.path);
        // SAFETY: The locked directory and the generated relative name stay live for unlinkat.
        if unsafe { libc::unlinkat(dir.file.as_raw_fd(), name.as_ptr(), 0) } == -1 {
            let e = io::Error::last_os_error();
            if e.kind() != ErrorKind::NotFound {
                tracing::warn!(target: "rapira", "removing spool file {}: {e}", self.path().display());
            }
        }
    }
}

impl Drop for SpooledFile {
    fn drop(&mut self) {
        self.unlink();
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub dir: PathBuf,
    pub max_file_size: u64,
    pub max_field_size: usize,
    pub max_files: usize,
    pub max_parts: usize,
    pub max_part_headers: usize,
}

/// The parser and each upload keep the process directory until the last unlink.
pub struct Uploads {
    pub(super) limits: Limits,
    pub(super) lock: Weak<LockedDir>,
    pub(super) _cleanup: rapira_sapi::exit::CleanupGuard,
}

impl Uploads {
    pub fn prepare(limits: Limits) -> anyhow::Result<Arc<Self>> {
        let base = &limits.dir;
        fs::create_dir_all(base)
            .with_context(|| format!("creating http.uploads.dir {}", base.display()))?;
        sweep_spool_dirs(base);
        // Containers can share this directory and have the same PID.
        let name = format!("rapira-spool-{}", std::process::id());
        for suffix in 0..=u32::MAX {
            let dir = if suffix == 0 {
                base.join(&name)
            } else {
                base.join(format!("{name}-{suffix}"))
            };
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("creating spool dir {}", dir.display()));
                }
            }
            // A peer can sweep this name between mkdir and open.
            let Some(lock) = lock_directory(&dir)
                .with_context(|| format!("locking spool dir {}", dir.display()))?
            else {
                continue;
            };
            let spool = Arc::new(lock);
            let lock = Arc::downgrade(&spool);
            // Both paths remove the directory under the exit lock. A forced
            // exit waits for removal if normal cleanup has started.
            return Ok(Arc::new(Self {
                limits,
                lock,
                _cleanup: rapira_sapi::exit::register(move || {
                    if let Err(e) = spool.remove() {
                        tracing::warn!(
                            target: "rapira",
                            "removing spool dir {}: {e}",
                            spool.path.display()
                        );
                    }
                }),
            }));
        }
        anyhow::bail!("no free spool directory under {}", base.display())
    }

    pub(super) fn open_spool(self: &Arc<Self>) -> io::Result<OpenSpool> {
        use std::fmt::NumBuffer;

        let dir = self.lock.upgrade().ok_or(ErrorKind::NotFound)?;
        let n = dir.reserve()?;
        let mut sub_buf = NumBuffer::new();
        let mut seq_buf = NumBuffer::new();
        let sub = (n % SPOOL_SUBDIRS).format_into(&mut sub_buf);
        let seq = n.format_into(&mut seq_buf);
        let path = spool_path(&dir.path, sub, seq)?;
        let name = dir.relative_name(&path);
        let open = || {
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
            // SAFETY: The directory is open. The name contains only two decimal numbers and a slash.
            let fd = unsafe {
                libc::openat(
                    dir.file.as_raw_fd(),
                    name.as_ptr(),
                    flags,
                    0o600 as libc::c_int,
                )
            };
            if fd == -1 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: A successful openat returns a new descriptor that this File owns.
            Ok(unsafe { File::from_raw_fd(fd) })
        };
        let out = match open() {
            // The first file of a subdirectory creates it. Another thread can create it at the same time.
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let sub = CString::new(sub).expect("decimal subdirectory");
                // SAFETY: The directory and the decimal name stay live for mkdirat.
                if unsafe { libc::mkdirat(dir.file.as_raw_fd(), sub.as_ptr(), 0o700) } == -1 {
                    let e = io::Error::last_os_error();
                    if e.kind() != ErrorKind::AlreadyExists {
                        return Err(e);
                    }
                }
                open()
            }
            out => out,
        }?;
        Ok(OpenSpool {
            file: SpooledFile {
                path,
                uploads: Some(Arc::clone(self)),
            },
            out,
        })
    }
}

/// Stop issuing names when cleanup starts.
const CLOSED: u64 = 1 << 63;

/// The number of subdirectories of the spool directory. A file create and an unlink take the lock of their directory. With one directory, all IO threads and PHP threads wait for the same lock.
const SPOOL_SUBDIRS: u64 = 64;

pub(super) struct OpenSpool {
    pub(super) file: SpooledFile,
    pub(super) out: File,
}

pub(super) struct LockedDir {
    path: PathBuf,
    file: File,
    dev: u64,
    ino: u64,
    next: AtomicU64,
}

impl LockedDir {
    fn relative_name<'a>(&self, path: &'a CStr) -> &'a CStr {
        &path[self.path.as_os_str().len() + 1..]
    }

    fn reserve(&self) -> io::Result<u64> {
        // Publish the parser's directory reference before cleanup counts it.
        let n = self.next.fetch_add(1, Ordering::Release);
        if n >= CLOSED || !self.matches()? {
            return Err(io::Error::other("spool directory changed"));
        }
        Ok(n)
    }

    fn remove(self: &Arc<Self>) -> io::Result<()> {
        self.next.fetch_or(CLOSED, Ordering::Acquire);
        // Each parser with a reservation can still add one directory and one file.
        let retries = 2 * (Arc::strong_count(self) - 1);
        self.remove_with_retries(retries)
    }

    fn remove_with_retries(&self, mut retries: usize) -> io::Result<()> {
        loop {
            match clear_dir(&self.file) {
                Ok(()) => {}
                Err(e) if is_dir_not_empty(&e) && retries > 0 => {
                    retries -= 1;
                    continue;
                }
                Err(e) => return Err(e),
            }
            if !self.matches()? {
                return Ok(());
            }
            match fs::remove_dir(&self.path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => {
                    if matches!(self.matches(), Ok(false)) {
                        return Ok(());
                    }
                    if is_dir_not_empty(&e) && retries > 0 {
                        retries -= 1;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    fn matches(&self) -> io::Result<bool> {
        let entry = match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        Ok(entry.is_dir() && self.ino == entry.ino() && self.dev == entry.dev())
    }
}

struct DirStream {
    raw: NonNull<libc::DIR>,
    fd: RawFd,
}

impl DirStream {
    fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        let raw_fd = fd.as_raw_fd();
        // SAFETY: raw_fd is an open directory descriptor; fdopendir takes ownership on non-null return.
        let raw = unsafe { libc::fdopendir(raw_fd) };
        let Some(raw) = NonNull::new(raw) else {
            return Err(io::Error::last_os_error());
        };
        // Transfer descriptor ownership to libc::closedir.
        let _ = fd.into_raw_fd();
        Ok(Self { raw, fd: raw_fd })
    }

    fn open_dup(file: &File) -> io::Result<Self> {
        let dup: OwnedFd = file.try_clone()?.into();
        let stream = Self::from_fd(dup)?;
        // Reset the shared directory offset so retries read every entry.
        // SAFETY: stream.raw is an open DIR stream owned by stream.
        unsafe { libc::rewinddir(stream.raw.as_ptr()) };
        Ok(stream)
    }

    fn open_child(parent_fd: RawFd, name: &CStr) -> io::Result<Self> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        loop {
            // SAFETY: parent_fd is open and name is a NUL-terminated entry name.
            let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
            if fd != -1 {
                // SAFETY: A successful openat returns a new owned descriptor.
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                return Self::from_fd(owned);
            }
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: self.raw is a live DIR stream owned by this guard.
        unsafe {
            libc::closedir(self.raw.as_ptr());
        }
    }
}

fn is_dir_not_empty(err: &io::Error) -> bool {
    // POSIX allows either ENOTEMPTY or EEXIST when removing a non-empty directory.
    matches!(
        err.kind(),
        ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists
    )
}

fn clear_errno() {
    #[cfg(target_os = "linux")]
    // SAFETY: __errno_location returns the calling thread's errno pointer.
    unsafe {
        *libc::__errno_location() = 0;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: __error returns the calling thread's errno pointer.
    unsafe {
        *libc::__error() = 0;
    }
}

fn clear_dir(file: &File) -> io::Result<()> {
    let mut stream = DirStream::open_dup(file)?;
    clear_dir_stream(&mut stream)
}

fn clear_dir_stream(stream: &mut DirStream) -> io::Result<()> {
    loop {
        clear_errno();
        // SAFETY: stream.raw is a live DIR stream accessed exclusively through &mut self.
        let entry = unsafe { libc::readdir(stream.raw.as_ptr()) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(0) | None => Ok(()),
                Some(_) => Err(err),
            };
        }
        // SAFETY: readdir returned a valid dirent whose d_name is NUL-terminated.
        // Project through raw pointers because the kernel allocation can be shorter than size_of::<libc::dirent>().
        let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast()) };
        // SAFETY: entry is a valid dirent returned by readdir.
        let d_type = unsafe { (*entry).d_type };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        remove_child(stream.fd, name, d_type)?;
    }
}

fn remove_child(parent_fd: RawFd, name: &CStr, d_type: u8) -> io::Result<()> {
    if d_type == libc::DT_DIR || d_type == libc::DT_UNKNOWN {
        return remove_child_dir(parent_fd, name);
    }
    match unlinkat_entry(parent_fd, name, 0) {
        Ok(()) => Ok(()),
        // Linux returns EISDIR and macOS returns EPERM when unlinking a directory without AT_REMOVEDIR.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) => {
            remove_child_dir(parent_fd, name)
        }
        Err(e) => Err(e),
    }
}

fn remove_child_dir(parent_fd: RawFd, name: &CStr) -> io::Result<()> {
    let mut child = match DirStream::open_child(parent_fd, name) {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotADirectory || e.raw_os_error() == Some(libc::ELOOP) => {
            return unlinkat_entry(parent_fd, name, 0);
        }
        Err(e) => return Err(e),
    };
    clear_dir_stream(&mut child)?;
    drop(child);
    unlinkat_entry(parent_fd, name, libc::AT_REMOVEDIR)
}

fn unlinkat_entry(parent_fd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: parent_fd is open and name is a NUL-terminated entry name.
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), flags) } == -1 {
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::NotFound {
            return Err(err);
        }
    }
    Ok(())
}

fn lock_directory(path: &Path) -> io::Result<Option<LockedDir>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
    {
        Err(e)
            if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(None);
        }
        result => result?,
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    let metadata = file.metadata()?;
    let lock = LockedDir {
        path: path.to_owned(),
        file,
        dev: metadata.dev(),
        ino: metadata.ino(),
        next: AtomicU64::new(0),
    };
    Ok(lock.matches()?.then_some(lock))
}

fn spool_dir_reclaimable(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("rapira-spool-") else {
        return false;
    };
    let pid = match rest.split_once('-') {
        Some((pid, suffix)) if suffix.parse::<u32>().is_ok_and(|n| n > 0) => pid,
        Some(_) => return false,
        None => rest,
    };
    let Ok(pid) = pid.parse::<i32>() else {
        return false;
    };
    // A restart in a container can reuse the previous PID. The lock still protects a live owner.
    if pid as u32 == std::process::id() {
        return true;
    }
    // SAFETY: Signal zero only checks whether this PID exists.
    pid > 0
        && unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn sweep_spool_dirs(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        if !spool_dir_reclaimable(&entry.file_name().to_string_lossy())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = entry.path();
        let result = match lock_directory(&path) {
            Ok(Some(lock)) => lock.remove_with_retries(0),
            Ok(None) => continue,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(target: "rapira", "sweeping spool dir {}: {e}", path.display());
        }
    }
}

fn spool_path(dir: &Path, sub: &str, seq: &str) -> io::Result<CString> {
    let base = dir.as_os_str().as_bytes();
    // PHP requires a path shorter than MAXPATHLEN - 1 bytes.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/Zend/zend_virtual_cwd.c#L1017
    if base.len() + sub.len() + seq.len() + 2 >= libc::PATH_MAX as usize - 1 {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    Ok(CString::from_vec_with_nul(
        [base, b"/", sub.as_bytes(), b"/", seq.as_bytes(), b"\0"].concat(),
    )
    .expect("the directory and decimal names have no NUL"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_longer_sequence_number_can_exceed_the_php_path_limit() {
        let max = libc::PATH_MAX as usize - 2;
        let dir = PathBuf::from("a".repeat(max - "/1/1".len()));
        assert_eq!(spool_path(&dir, "1", "1").unwrap().as_bytes().len(), max);
        assert_eq!(
            spool_path(&dir, "1", "65").unwrap_err().raw_os_error(),
            Some(libc::ENAMETOOLONG)
        );
    }

    #[test]
    fn a_restart_can_reclaim_the_same_pid_under_lock() {
        let name = format!("rapira-spool-{}", std::process::id());
        assert!(spool_dir_reclaimable(&name));
        assert!(spool_dir_reclaimable(&format!("{name}-1")));
        assert!(!spool_dir_reclaimable(&format!("{name}-other")));
    }
}
