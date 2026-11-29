//! Indexed zstd application bundles, `libsui` binary embedding, and read-only in-memory VFS.

pub mod archive;
pub mod embed;
pub mod vfs;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::ensure;
use bytes::Bytes;

pub use archive::{
    Bundle, Entry, EntryKind, Manifest, PackOptions, decode, extract_to_dir, pack_dir,
};
pub use embed::{embed_into_binary, has_embedded_bundle, load_embedded};
pub use vfs::{DirEntry, GlobLookup, Vfs, VfsDirError, VfsLookup, VfsMeta};

/// Deterministic POSIX virtual mount point used for in-memory execution.
pub const VIRTUAL_ROOT: &str = "/app";

/// Section / resource name embedded by `libsui` (<= 16 bytes for Mach-O compatibility).
pub const SECTION_NAME: &str = "rapira_app";

static ACTIVE_VFS: OnceLock<Arc<Vfs>> = OnceLock::new();

/// Installs the process-wide read-only VFS once at startup before plugins or PHP start.
pub fn install_vfs(vfs: Arc<Vfs>) -> anyhow::Result<()> {
    ensure!(
        ACTIVE_VFS.set(vfs).is_ok(),
        "an embedded VFS is already installed"
    );
    Ok(())
}

/// Returns the active embedded VFS, or `None` for normal filesystem execution.
pub fn active_vfs() -> Option<&'static Arc<Vfs>> {
    ACTIVE_VFS.get()
}

/// Returns `Some(Ok(meta))` if `path` resolves inside the active VFS, `Some(Err(_))` on a VFS error,
/// or `None` when no VFS is active or `path` is outside `/app`.
pub fn vfs_stat(path: &Path) -> Option<io::Result<VfsMeta>> {
    let vfs = active_vfs()?;
    let raw = path.to_str()?;
    match vfs.lookup(raw, None, true) {
        VfsLookup::Outside => None,
        VfsLookup::NotFound => Some(Err(io::Error::from(io::ErrorKind::NotFound))),
        VfsLookup::Loop => Some(Err(io::Error::from_raw_os_error(libc::ELOOP))),
        VfsLookup::Found { node, .. } => Some(Ok(node.meta())),
    }
}

/// Returns `Some(Ok((bytes, meta)))` for a regular file in the active VFS, `Some(Err(_))` on a VFS error
/// (including `IsADirectory` for directories), or `None` when no VFS is active or `path` is outside `/app`.
pub fn vfs_open_file(path: &Path) -> Option<io::Result<(Bytes, VfsMeta)>> {
    let vfs = active_vfs()?;
    let raw = path.to_str()?;
    match vfs.lookup(raw, None, true) {
        VfsLookup::Outside => None,
        VfsLookup::NotFound => Some(Err(io::Error::from(io::ErrorKind::NotFound))),
        VfsLookup::Loop => Some(Err(io::Error::from_raw_os_error(libc::ELOOP))),
        VfsLookup::Found {
            node: vfs::VfsNode::File { data, meta },
            ..
        } => Some(Ok((data.clone(), *meta))),
        VfsLookup::Found {
            node: vfs::VfsNode::Dir { .. },
            ..
        } => Some(Err(io::Error::from(io::ErrorKind::IsADirectory))),
        VfsLookup::Found { .. } => Some(Err(io::Error::from(io::ErrorKind::NotFound))),
    }
}

/// Reads a file from the active VFS when `path` is under `/app`, otherwise from `std::fs`.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    if let Some(res) = vfs_open_file(path) {
        return res.map(|(data, _)| data.to_vec());
    }
    std::fs::read(path)
}

/// Reads a UTF-8 text file from the active VFS when `path` is under `/app`, otherwise from `std::fs`.
pub fn read_to_string(path: &Path) -> io::Result<String> {
    let bytes = read(path)?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Resolves the canonical path through the active VFS when under `/app`, otherwise `std::fs::canonicalize`.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    if let Some(vfs) = active_vfs()
        && let Some(raw) = path.to_str()
    {
        match vfs.lookup(raw, None, true) {
            VfsLookup::Found { canonical, .. } => return Ok(PathBuf::from(canonical)),
            VfsLookup::NotFound => return Err(io::Error::from(io::ErrorKind::NotFound)),
            VfsLookup::Loop => return Err(io::Error::from_raw_os_error(libc::ELOOP)),
            VfsLookup::Outside => {}
        }
    }
    std::fs::canonicalize(path)
}

/// Checks whether `path` is a readable regular file in the active VFS or on disk.
pub fn check_regular_file(path: &Path) -> io::Result<bool> {
    if let Some(res) = vfs_stat(path) {
        return res.map(|meta| !meta.is_dir && !meta.is_symlink);
    }
    let meta = std::fs::File::open(path)?.metadata()?;
    Ok(meta.is_file())
}

/// Checks whether `path` is a readable directory in the active VFS or on disk.
pub fn check_dir(path: &Path) -> io::Result<bool> {
    if let Some(res) = vfs_stat(path) {
        return res.map(|meta| meta.is_dir);
    }
    let meta = std::fs::metadata(path)?;
    if !meta.is_dir() {
        return Ok(false);
    }
    let _ = std::fs::metadata(path.join("."))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rapira-bundle-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_relative_path_cases() {
        struct Case {
            name: &'static str,
            input: &'static str,
            want: Result<&'static str, &'static str>,
        }
        let cases = [
            Case {
                name: "simple file",
                input: "rapira.toml",
                want: Ok("rapira.toml"),
            },
            Case {
                name: "nested file",
                input: "vendor/autoload.php",
                want: Ok("vendor/autoload.php"),
            },
            Case {
                name: "empty rejected",
                input: "",
                want: Err("empty"),
            },
            Case {
                name: "leading slash rejected",
                input: "/app/worker.php",
                want: Err("relative"),
            },
            Case {
                name: "parent traversal rejected",
                input: "a/../b.php",
                want: Err("invalid segment"),
            },
            Case {
                name: "dot segment rejected",
                input: "./worker.php",
                want: Err("invalid segment"),
            },
            Case {
                name: "double slash rejected",
                input: "a//b.php",
                want: Err("invalid segment"),
            },
            Case {
                name: "backslash rejected",
                input: "a\\b.php",
                want: Err("backslashes"),
            },
            Case {
                name: "nul rejected",
                input: "a\0b.php",
                want: Err("NUL"),
            },
        ];
        for case in cases {
            let got = archive::validate_relative_path(case.input);
            match (got, case.want) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (Err(err), Err(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected {needle:?}, got {err}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn validate_symlink_target_cases() {
        struct Case {
            name: &'static str,
            link: &'static str,
            target: &'static str,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "sibling relative link",
                link: "public/current.txt",
                target: "hello.txt",
                want_err: None,
            },
            Case {
                name: "parent relative link within root",
                link: "public/assets/logo.txt",
                target: "../hello.txt",
                want_err: None,
            },
            Case {
                name: "absolute link rejected",
                link: "public/bad",
                target: "/etc/passwd",
                want_err: Some("absolute target"),
            },
            Case {
                name: "escaping relative link rejected",
                link: "public/escape",
                target: "../../etc/passwd",
                want_err: Some("escapes bundle root"),
            },
            Case {
                name: "root escape from top level rejected",
                link: "escape",
                target: "../secret",
                want_err: Some("escapes bundle root"),
            },
        ];
        for case in cases {
            let got = archive::validate_symlink_target(case.link, case.target);
            match (got, case.want_err) {
                (Ok(()), None) => {}
                (Err(err), Some(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected {needle:?}, got {err}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn pack_decode_vfs_glob_and_extract_round_trip() {
        let src = temp_dir("src");
        fs::create_dir_all(src.join("public/sub")).unwrap();
        fs::create_dir_all(src.join("config/packages")).unwrap();
        fs::write(
            src.join("rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:8000\"\n",
        )
        .unwrap();
        fs::write(src.join("php.ini"), "opcache.enable=1\n").unwrap();
        fs::write(src.join("worker.php"), "<?php echo 'ok';").unwrap();
        fs::write(src.join(".env"), "APP_ENV=prod\n").unwrap();
        fs::write(src.join("public/hello.txt"), "hello-vfs").unwrap();
        fs::write(src.join("config/packages/a.yaml"), "a: 1\n").unwrap();
        fs::write(src.join("config/packages/b.yml"), "b: 2\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../hello.txt", src.join("public/sub/link.txt")).unwrap();

        let opts = PackOptions {
            config: "rapira.toml".to_string(),
            php_ini: Some("php.ini".to_string()),
            compression_level: 3,
            skip_output: None,
        };
        let encoded = pack_dir(&src, &opts).unwrap();
        let bundle = decode(&encoded).unwrap();
        assert_eq!(bundle.manifest.root, "/app");
        assert_eq!(bundle.manifest.config, "rapira.toml");
        assert_eq!(bundle.manifest.php_ini.as_deref(), Some("php.ini"));

        // Corrupting payload must fail SHA-256 or zstd verification.
        let mut tampered = encoded.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(decode(&tampered).is_err());

        // VFS lookups, symlink resolution, and directory listing.
        let vfs = Vfs::from_bundle(&bundle);
        assert!(matches!(
            vfs.lookup("/tmp/x", None, true),
            VfsLookup::Outside
        ));
        assert!(matches!(
            vfs.lookup("/app2/worker.php", None, true),
            VfsLookup::Outside
        ));
        assert!(matches!(
            vfs.lookup("php://memory", Some("/app"), true),
            VfsLookup::Outside
        ));
        assert!(matches!(
            vfs.lookup("phar:///tmp/app.phar/index.php", Some("/app"), true),
            VfsLookup::Outside
        ));
        assert!(matches!(
            vfs.lookup("file:///app/worker.php", None, true),
            VfsLookup::Found { .. }
        ));
        assert!(matches!(
            vfs.lookup("/app/missing.php", None, true),
            VfsLookup::NotFound
        ));
        match vfs.lookup("worker.php", Some("/app"), true) {
            VfsLookup::Found {
                canonical,
                node: vfs::VfsNode::File { data, meta },
            } => {
                assert_eq!(canonical, "/app/worker.php");
                assert_eq!(&data[..], b"<?php echo 'ok';");
                assert!(meta.mtime >= 1);
            }
            other => panic!("expected file, got {other:?}"),
        }
        #[cfg(unix)]
        match vfs.lookup("/app/public/sub/link.txt", None, true) {
            VfsLookup::Found {
                canonical,
                node: vfs::VfsNode::File { data, .. },
            } => {
                assert_eq!(canonical, "/app/public/hello.txt");
                assert_eq!(&data[..], b"hello-vfs");
            }
            other => panic!("expected symlink target file, got {other:?}"),
        }
        let entries = vfs.list_dir("/app/config/packages", None).unwrap().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a.yaml", "b.yml"]);

        // Glob cases.
        assert_eq!(vfs.glob("/tmp/*.txt", None, 0), GlobLookup::Outside);
        assert_eq!(
            vfs.glob("/app/config/packages/*.{yaml,yml}", None, vfs::GLOB_BRACE),
            GlobLookup::Matches(vec![
                "/app/config/packages/a.yaml".to_string(),
                "/app/config/packages/b.yml".to_string(),
            ])
        );
        // Dotfiles are excluded by '*' unless explicitly matched.
        assert_eq!(
            vfs.glob("/app/.*", None, 0),
            GlobLookup::Matches(vec!["/app/.env".to_string()])
        );
        assert_eq!(
            vfs.glob("/app/*", None, vfs::GLOB_ONLYDIR | vfs::GLOB_MARK),
            GlobLookup::Matches(vec!["/app/config/".to_string(), "/app/public/".to_string()])
        );
        assert_eq!(
            vfs.glob("/app/no-match-*.php", None, vfs::GLOB_NOCHECK),
            GlobLookup::Matches(vec!["/app/no-match-*.php".to_string()])
        );

        // Extract to directory and verify idempotency.
        let out = temp_dir("extract");
        let cfg_path = extract_to_dir(&bundle, &out).unwrap();
        assert_eq!(cfg_path, out.join("rapira.toml"));
        assert_eq!(
            fs::read_to_string(out.join("public/hello.txt")).unwrap(),
            "hello-vfs"
        );
        #[cfg(unix)]
        assert_eq!(
            fs::read_to_string(out.join("public/sub/link.txt")).unwrap(),
            "hello-vfs"
        );
        // Second call hits marker fast path.
        let cfg_path2 = extract_to_dir(&bundle, &out).unwrap();
        assert_eq!(cfg_path2, cfg_path);

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn embed_into_current_exe_produces_valid_binary() {
        let exe = std::env::current_exe().unwrap();
        let base_bytes = fs::read(&exe).unwrap();
        let dir = temp_dir("embed");
        fs::write(
            dir.join("rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:8000\"\n",
        )
        .unwrap();
        let bundle = pack_dir(&dir, &PackOptions::default()).unwrap();

        let out_bin = dir.join("packed-bin");
        embed_into_binary(&base_bytes, &bundle, &out_bin).unwrap();
        let packed = fs::read(&out_bin).unwrap();
        assert!(packed.len() > base_bytes.len());
        #[cfg(target_os = "linux")]
        assert!(libsui::utils::is_elf(&packed));
        #[cfg(target_os = "macos")]
        assert!(libsui::utils::is_macho(&packed));

        let _ = fs::remove_dir_all(&dir);
    }
}
