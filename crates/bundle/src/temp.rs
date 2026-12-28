use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Removes a temporary file or directory on drop unless disarmed.
pub(crate) struct TempPathGuard {
    path: PathBuf,
    is_dir: bool,
    active: bool,
}

impl TempPathGuard {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.active {
            if self.is_dir {
                if let Err(e) = fs::remove_dir_all(&self.path)
                    && e.kind() == io::ErrorKind::PermissionDenied
                {
                    make_dirs_writable(&self.path);
                    let _ = fs::remove_dir_all(&self.path);
                }
            } else {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn make_dirs_writable(root: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
}

/// Retries creating a unique sibling path under `parent` on `AlreadyExists`.
pub(crate) fn create_unique<T>(
    parent: &Path,
    prefix: &str,
    suffix: &str,
    is_dir: bool,
    mut create: impl FnMut(&Path) -> io::Result<T>,
) -> Result<(T, TempPathGuard), (PathBuf, io::Error)> {
    let pid = std::process::id();
    loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("{prefix}{pid}-{seq}{suffix}"));
        match create(&candidate) {
            Ok(value) => {
                return Ok((
                    value,
                    TempPathGuard {
                        path: candidate,
                        is_dir,
                        active: true,
                    },
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err((candidate, e)),
        }
    }
}
