//! The pidfile identifies the server until it exits.

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

#[derive(Clone, Copy)]
struct FileId {
    dev: u64,
    ino: u64,
}

pub struct PidFile<'a> {
    // Remove the name before the file releases the lock.
    _cleanup: rapira_sapi::exit::CleanupGuard,
    file: File,
    id: FileId,
    path: &'a Path,
}

impl<'a> PidFile<'a> {
    pub fn claim(path: &'a Path) -> io::Result<Self> {
        for _ in 0..4 {
            let file = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        ErrorKind::WouldBlock,
                        "pidfile is locked by another process",
                    ));
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
            let open = file.metadata()?;
            if !open.is_file() {
                return Err(io::Error::other("expected a regular pidfile"));
            }
            let id = FileId {
                dev: open.dev(),
                ino: open.ino(),
            };
            // A stopping server can unlink the old pidfile between open and try_lock.
            if !matches_path(path, id)? {
                continue;
            }
            file.set_len(0)?;
            let name = path.to_owned();
            let cleanup = rapira_sapi::exit::register(move || {
                if matches!(matches_path(&name, id), Ok(true)) {
                    let _ = fs::remove_file(name);
                }
            });
            return Ok(Self {
                _cleanup: cleanup,
                file,
                id,
                path,
            });
        }
        Err(io::Error::other("pidfile changed during startup"))
    }

    pub fn publish(&self) -> io::Result<()> {
        if !matches_path(self.path, self.id)? {
            return Err(io::Error::other("pidfile changed during startup"));
        }
        let body = format!("{}\n", std::process::id());
        (&self.file).write_all(body.as_bytes())
    }
}

fn matches_path(path: &Path, id: FileId) -> io::Result<bool> {
    let entry = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    Ok(entry.is_file() && entry.dev() == id.dev && entry.ino() == id.ino)
}
