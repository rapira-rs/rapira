//! The pidfile identifies the server until it exits.

use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub struct PidFile<'a> {
    // Remove the name before the file releases the lock.
    _cleanup: rapira_sapi::exit::CleanupGuard,
    file: File,
    path: &'a Path,
}

impl<'a> PidFile<'a> {
    pub fn claim(path: &'a Path) -> io::Result<Self> {
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        file.try_lock()?;
        let open = file.metadata()?;
        if !open.is_file() {
            return Err(io::Error::other("expected a regular pidfile"));
        }
        check_path(path, &open)?;
        file.set_len(0)?;
        let name = path.to_owned();
        let cleanup = rapira_sapi::exit::register(move || {
            if check_path(&name, &open).is_ok() {
                let _ = fs::remove_file(name);
            }
        });
        Ok(Self {
            _cleanup: cleanup,
            file,
            path,
        })
    }

    pub fn publish(&self) -> io::Result<()> {
        check_path(self.path, &self.file.metadata()?)?;
        writeln!(&self.file, "{}", std::process::id())
    }
}

fn check_path(path: &Path, open: &Metadata) -> io::Result<()> {
    let entry = fs::symlink_metadata(path)?;
    if entry.dev() != open.dev() || entry.ino() != open.ino() {
        return Err(io::Error::other("pidfile changed during startup"));
    }
    Ok(())
}
