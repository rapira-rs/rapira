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
pub use embed::{
    binary_has_embedded_bundle, embed_into_binary, has_embedded_bundle, load_embedded,
};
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
            Case {
                name: "windows drive prefix rejected",
                input: "C:worker.php",
                want: Err("drive prefix"),
            },
            Case {
                name: "windows drive slash path rejected",
                input: "d:/app/worker.php",
                want: Err("drive prefix"),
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
            Case {
                name: "drive-prefixed symlink target rejected",
                link: "public/bad",
                target: "C:secret.txt",
                want_err: Some("drive-prefixed"),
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
        // Second call hits marker fast path without rewriting extracted files.
        let known_mtime = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let probe_file = out.join("public/hello.txt");
        fs::OpenOptions::new()
            .write(true)
            .open(&probe_file)
            .unwrap()
            .set_modified(known_mtime)
            .unwrap();
        let cfg_path2 = extract_to_dir(&bundle, &out).unwrap();
        assert_eq!(cfg_path2, cfg_path);
        assert_eq!(
            fs::metadata(&probe_file).unwrap().modified().unwrap(),
            known_mtime
        );

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn manifest_rejects_reserved_metadata_and_oversized_payload() {
        // 1. Packing a directory containing the reserved marker filename must fail.
        let src = temp_dir("reserved");
        fs::write(
            src.join("rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:8000\"\n",
        )
        .unwrap();
        fs::write(src.join(".rapira-bundle.sha256"), "user-file").unwrap();
        let err = pack_dir(&src, &PackOptions::default()).unwrap_err();
        assert!(
            err.to_string().contains("reserved extraction metadata"),
            "unexpected error: {err}"
        );
        let _ = fs::remove_dir_all(&src);

        // 2. Oversized declared payload_size in manifest must fail validation before decompression.
        let oversized = Manifest {
            root: VIRTUAL_ROOT.to_string(),
            config: "rapira.toml".to_string(),
            php_ini: None,
            created_at: 1,
            payload_sha256: "0".repeat(64),
            payload_size: archive::MAX_PAYLOAD_BYTES + 1,
            entries: vec![Entry {
                path: "rapira.toml".to_string(),
                kind: EntryKind::File {
                    offset: 0,
                    size: 0,
                    sha256: archive::sha256_hex(b""),
                },
                mode: 0o644,
                mtime: 1,
            }],
        };
        let err = archive::validate_manifest(&oversized).unwrap_err();
        assert!(
            err.to_string().contains("exceeds limit"),
            "unexpected error: {err}"
        );

        // 3. Decompression stops when compressed stream expands past manifest.payload_size.
        let small_payload = b"[http]\n";
        let big_payload = vec![b'A'; 256 * 1024];
        let big_compressed = zstd::stream::encode_all(&big_payload[..], 3).unwrap();
        let manifest = Manifest {
            root: VIRTUAL_ROOT.to_string(),
            config: "rapira.toml".to_string(),
            php_ini: None,
            created_at: 1,
            payload_sha256: archive::sha256_hex(small_payload),
            payload_size: small_payload.len() as u64,
            entries: vec![Entry {
                path: "rapira.toml".to_string(),
                kind: EntryKind::File {
                    offset: 0,
                    size: small_payload.len() as u64,
                    sha256: archive::sha256_hex(small_payload),
                },
                mode: 0o644,
                mtime: 1,
            }],
        };
        let manifest_json = serde_json::to_vec(&manifest).unwrap();
        let mut forged = Vec::new();
        forged.extend_from_slice(archive::MAGIC);
        forged.extend_from_slice(&archive::FORMAT_VERSION.to_le_bytes());
        forged.extend_from_slice(&0u32.to_le_bytes());
        forged.extend_from_slice(&(manifest_json.len() as u32).to_le_bytes());
        forged.extend_from_slice(&manifest_json);
        forged.extend_from_slice(&(big_compressed.len() as u64).to_le_bytes());
        forged.extend_from_slice(&big_compressed);
        let err = decode(&forged).unwrap_err();
        assert!(
            err.to_string().contains("decompressed payload size"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_resolves_config_and_ini_through_directory_symlink() {
        let src = temp_dir("dir-symlink-config");
        fs::create_dir_all(src.join("release")).unwrap();
        fs::write(
            src.join("release/rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        fs::write(src.join("release/php.ini"), "precision = 8\n").unwrap();
        std::os::unix::fs::symlink("release", src.join("current")).unwrap();

        let opts = PackOptions {
            config: "current/rapira.toml".to_string(),
            php_ini: Some("current/php.ini".to_string()),
            compression_level: 3,
            skip_output: None,
        };
        let encoded = pack_dir(&src, &opts).unwrap();
        let bundle = decode(&encoded).unwrap();
        let vfs = Vfs::from_bundle(&bundle);
        assert!(matches!(
            vfs.lookup(vfs.config_path(), None, true),
            VfsLookup::Found { ref canonical, .. } if canonical == "/app/release/rapira.toml"
        ));
        let _ = fs::remove_dir_all(&src);
    }

    #[cfg(unix)]
    #[test]
    fn extract_to_dir_retires_stale_entries_and_enforces_containment() {
        let src_a = temp_dir("ext-a");
        fs::create_dir_all(src_a.join("public")).unwrap();
        fs::write(
            src_a.join("rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        fs::write(src_a.join("public/old.php"), "<?php echo 'old';").unwrap();
        fs::write(src_a.join("public/keep.php"), "<?php echo 'v1';").unwrap();
        let bundle_a = decode(&pack_dir(&src_a, &PackOptions::default()).unwrap()).unwrap();

        let src_b = temp_dir("ext-b");
        fs::create_dir_all(src_b.join("public")).unwrap();
        fs::write(
            src_b.join("rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        fs::write(src_b.join("public/keep.php"), "<?php echo 'v2';").unwrap();
        let bundle_b = decode(&pack_dir(&src_b, &PackOptions::default()).unwrap()).unwrap();

        // 1. Upgrade retires removed files while preserving unrelated operator files.
        let dest = temp_dir("ext-upgrade");
        extract_to_dir(&bundle_a, &dest).unwrap();
        fs::create_dir_all(dest.join("var")).unwrap();
        fs::write(dest.join("var/operator.log"), "keep-me").unwrap();

        extract_to_dir(&bundle_b, &dest).unwrap();
        assert!(!dest.join("public/old.php").exists());
        assert_eq!(
            fs::read_to_string(dest.join("public/keep.php")).unwrap(),
            "<?php echo 'v2';"
        );
        assert_eq!(
            fs::read_to_string(dest.join("var/operator.log")).unwrap(),
            "keep-me"
        );

        // 2. Existing symlink at marker path is replaced atomically without modifying its target.
        let outside = temp_dir("ext-outside");
        let victim = outside.join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        fs::remove_file(dest.join(".rapira-bundle.sha256")).unwrap();
        std::os::unix::fs::symlink(&victim, dest.join(".rapira-bundle.sha256")).unwrap();
        extract_to_dir(&bundle_b, &dest).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(
            !fs::symlink_metadata(dest.join(".rapira-bundle.sha256"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // 3. Existing directory symlink in destination must be rejected and cannot redirect writes.
        let poisoned = temp_dir("ext-poisoned");
        std::os::unix::fs::symlink(&outside, poisoned.join("public")).unwrap();
        assert!(extract_to_dir(&bundle_b, &poisoned).is_err());
        assert!(!outside.join("keep.php").exists());

        // 4. Failed upgrade after invalidation must not leave the old marker valid.
        let fail_dir = temp_dir("ext-fail-invalidation");
        extract_to_dir(&bundle_a, &fail_dir).unwrap();
        assert!(fail_dir.join(".rapira-bundle.sha256").is_file());
        // Replace public with a symlink so extracting B fails after marker invalidation.
        fs::remove_dir_all(fail_dir.join("public")).unwrap();
        std::os::unix::fs::symlink(&outside, fail_dir.join("public")).unwrap();
        assert!(extract_to_dir(&bundle_b, &fail_dir).is_err());
        assert!(!fail_dir.join(".rapira-bundle.sha256").exists());

        // 5. Concurrent extractors on the same destination serialize and leave a consistent tree.
        let conc_dir = temp_dir("ext-concurrent");
        let a_clone = bundle_a.clone();
        let b_clone = bundle_b.clone();
        let d1 = conc_dir.clone();
        let d2 = conc_dir.clone();
        let t1 = std::thread::spawn(move || extract_to_dir(&a_clone, &d1).unwrap());
        let t2 = std::thread::spawn(move || extract_to_dir(&b_clone, &d2).unwrap());
        t1.join().unwrap();
        t2.join().unwrap();
        let keep_text = fs::read_to_string(conc_dir.join("public/keep.php")).unwrap();
        if keep_text == "<?php echo 'v2';" {
            assert!(!conc_dir.join("public/old.php").exists());
        } else {
            assert_eq!(keep_text, "<?php echo 'v1';");
            assert!(conc_dir.join("public/old.php").is_file());
        }

        for dir in [src_a, src_b, dest, outside, poisoned, fail_dir, conc_dir] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn vfs_lookup_resolves_components_before_parent_traversal() {
        let src = temp_dir("vfs-dotdot");
        fs::create_dir_all(src.join("sub/deep")).unwrap();
        fs::write(
            src.join("rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        fs::write(src.join("note.txt"), "root-note").unwrap();
        fs::write(src.join("sub/note.txt"), "sub-note").unwrap();
        fs::write(src.join("worker.php"), "<?php").unwrap();
        std::os::unix::fs::symlink("sub/deep", src.join("link")).unwrap();
        std::os::unix::fs::symlink("link/../note.txt", src.join("via-target.txt")).unwrap();

        let bundle = decode(&pack_dir(&src, &PackOptions::default()).unwrap()).unwrap();
        let vfs = Vfs::from_bundle(&bundle);

        enum Want {
            Found(&'static str),
            NotFound,
            Outside,
        }
        struct Case {
            name: &'static str,
            path: &'static str,
            want: Want,
        }
        let cases = [
            Case {
                name: "parent after symlink resolves target parent not lexical parent",
                path: "/app/link/../note.txt",
                want: Want::Found("/app/sub/note.txt"),
            },
            Case {
                name: "symlink target with symlink before parent resolves target parent",
                path: "/app/via-target.txt",
                want: Want::Found("/app/sub/note.txt"),
            },
            Case {
                name: "missing component before parent is rejected",
                path: "/app/missing/../worker.php",
                want: Want::NotFound,
            },
            Case {
                name: "regular file before parent is rejected",
                path: "/app/worker.php/../note.txt",
                want: Want::NotFound,
            },
            Case {
                name: "trailing slash on regular file is rejected",
                path: "/app/worker.php/",
                want: Want::NotFound,
            },
            Case {
                name: "parent past virtual root returns outside",
                path: "/app/../tmp/file.txt",
                want: Want::Outside,
            },
        ];

        for case in cases {
            match (vfs.lookup(case.path, None, true), case.want) {
                (VfsLookup::Found { canonical, .. }, Want::Found(expected)) => {
                    assert_eq!(canonical, expected, "{}", case.name);
                }
                (VfsLookup::NotFound, Want::NotFound) => {}
                (VfsLookup::Outside, Want::Outside) => {}
                (got, _) => panic!("{}: unexpected lookup result {got:?}", case.name),
            }
        }
        let _ = fs::remove_dir_all(&src);
    }

    #[cfg(unix)]
    #[test]
    fn vfs_glob_handles_trailing_slash_mount_boundary_dir_symlinks_and_wildcards() {
        let src = temp_dir("vfs-glob-edge");
        fs::create_dir_all(src.join("public/assets")).unwrap();
        fs::create_dir_all(src.join("release")).unwrap();
        fs::write(
            src.join("rapira.toml"),
            "[http]\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        fs::write(src.join("public/logo.png"), "png").unwrap();
        fs::write(src.join("release/main.php"), "<?php").unwrap();
        fs::write(
            src.join("release/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.txt"),
            "x",
        )
        .unwrap();
        std::os::unix::fs::symlink("release", src.join("current")).unwrap();

        let bundle = decode(&pack_dir(&src, &PackOptions::default()).unwrap()).unwrap();
        let vfs = Vfs::from_bundle(&bundle);

        struct Case {
            name: &'static str,
            pattern: &'static str,
            flags: u32,
            want: GlobLookup,
        }
        let cases = [
            Case {
                name: "trailing slash matches directories only and preserves slash",
                pattern: "/app/public/*/",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/public/assets/".to_string()]),
            },
            Case {
                name: "normalized escape above mount returns outside",
                pattern: "/app/../app2/*.php",
                flags: 0,
                want: GlobLookup::Outside,
            },
            Case {
                name: "directory symlink is traversed and alias name is preserved",
                pattern: "/app/current/*.php",
                flags: 0,
                want: GlobLookup::Matches(vec!["/app/current/main.php".to_string()]),
            },
            Case {
                name: "repeated separated wildcards non-match does not backtrack exponentially",
                pattern: "/app/release/*a*a*a*a*a*a*a*a*a*a*a*a*b",
                flags: 0,
                want: GlobLookup::Matches(vec![]),
            },
        ];

        for case in cases {
            assert_eq!(
                vfs.glob(case.pattern, None, case.flags),
                case.want,
                "{}",
                case.name
            );
        }
        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn embed_into_current_exe_produces_valid_binary() {
        let exe = std::env::current_exe().unwrap();
        let base_bytes = fs::read(&exe).unwrap();
        assert!(!binary_has_embedded_bundle(&base_bytes));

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
        assert!(binary_has_embedded_bundle(&packed));
        #[cfg(target_os = "linux")]
        assert!(libsui::utils::is_elf(&packed));
        #[cfg(target_os = "macos")]
        assert!(libsui::utils::is_macho(&packed));

        let _ = fs::remove_dir_all(&dir);
    }
}
