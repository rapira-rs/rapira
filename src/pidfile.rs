//! The pidfile identifies the server until it exits.

use std::io;
use std::path::Path;

pub struct PidFile {
    _cleanup: rapira_sapi::exit::CleanupGuard,
}

impl PidFile {
    pub fn write(path: &Path) -> io::Result<PidFile> {
        std::fs::write(path, format!("{}\n", std::process::id()))?;
        let cleanup_path = path.to_path_buf();
        let cleanup = rapira_sapi::exit::register(move || {
            let _ = std::fs::remove_file(&cleanup_path);
        });
        Ok(PidFile { _cleanup: cleanup })
    }
}
