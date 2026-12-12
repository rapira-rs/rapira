//! Checks `Vfs::lookup`, `Vfs::check_open_basedir`, `Vfs::glob`, and `has_non_file_scheme` on arbitrary paths and patterns.
//! Byte 0 selects `cwd` and `follow_last`. Byte 1 selects the `GLOB_*` flags. The rest is UTF-8 path or pattern text.

#![no_main]

use std::io::ErrorKind;
use std::path::Path;
use std::sync::OnceLock;

use bytes::Bytes;
use rapira_bundle::{
    Bundle, Entry, EntryKind, GLOB_MARK, GLOB_NOCHECK, GLOB_NOSORT, GLOB_ONLYDIR, GlobLookup,
    Manifest, Vfs, VfsLookup, VfsNode, has_non_file_scheme,
};

fn build_vfs() -> Vfs {
    let mut payload = Vec::new();
    let mut entries = Vec::new();

    fn add_file(entries: &mut Vec<Entry>, payload: &mut Vec<u8>, path: &str, body: &[u8]) {
        let offset = payload.len() as u64;
        payload.extend_from_slice(body);
        entries.push(Entry {
            path: path.to_string(),
            kind: EntryKind::File {
                offset,
                size: body.len() as u64,
            },
            mode: 0o644,
            mtime: 1_700_000_000,
        });
    }
    fn add_dir(entries: &mut Vec<Entry>, path: &str) {
        entries.push(Entry {
            path: path.to_string(),
            kind: EntryKind::Dir,
            mode: 0o755,
            mtime: 1_700_000_000,
        });
    }
    fn add_link(entries: &mut Vec<Entry>, path: &str, target: &str) {
        entries.push(Entry {
            path: path.to_string(),
            kind: EntryKind::Symlink {
                target: target.to_string(),
            },
            mode: 0o777,
            mtime: 1_700_000_000,
        });
    }

    add_file(&mut entries, &mut payload, "rapira.toml", b"[http]\n");
    add_file(&mut entries, &mut payload, "public/index.php", b"<?php\n");
    add_file(&mut entries, &mut payload, "public/asset.txt", b"hello");
    add_file(&mut entries, &mut payload, "public/.hidden", b"dot");
    add_file(
        &mut entries,
        &mut payload,
        "public/caf\u{00e9}.php",
        b"utf8",
    );
    add_file(&mut entries, &mut payload, "public/].txt", b"rb");
    add_file(&mut entries, &mut payload, "public/[raw.txt", b"lb");
    add_file(&mut entries, &mut payload, "public/-.txt", b"dash");
    add_file(&mut entries, &mut payload, "public/\\.txt", b"bs");
    add_dir(&mut entries, "public/[a]");
    add_file(&mut entries, &mut payload, "public/sub/a.php", b"a");
    add_link(&mut entries, "public/sub/link", "../asset.txt");
    add_link(&mut entries, "public/dirlink", "sub");
    add_link(&mut entries, "public/escape", "../secret/key.txt");
    add_link(&mut entries, "public/outside", "../../etc/passwd");
    add_link(&mut entries, "public/dangling_out", "../secret/missing");
    add_link(&mut entries, "public/dangling_in", "sub/missing");
    add_file(&mut entries, &mut payload, "secret/key.txt", b"secret");
    add_file(&mut entries, &mut payload, "public2/other.php", b"other");
    add_dir(&mut entries, "dir1");
    add_dir(&mut entries, "dir2");
    add_link(&mut entries, "loop_a", "loop_b");
    add_link(&mut entries, "loop_b", "loop_a");

    Vfs::from_bundle(Bundle {
        manifest: Manifest {
            config: "rapira.toml".to_string(),
            php_ini: None,
            created_at: 1_700_000_000,
            payload_sha256: String::new(),
            payload_size: payload.len() as u64,
            entries,
        },
        manifest_sha256: String::new(),
        payload: Bytes::from(payload),
    })
}

fn fixture_vfs() -> &'static Vfs {
    static VFS: OnceLock<Vfs> = OnceLock::new();
    VFS.get_or_init(build_vfs)
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Some((&ctrl, rest)) = data.split_first() else {
        return;
    };
    let Some((&gbyte, body)) = rest.split_first() else {
        return;
    };
    let Ok(raw) = std::str::from_utf8(body) else {
        return;
    };

    let portable = !raw.contains(['\0', '\\'])
        && raw
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."));
    assert_eq!(
        rapira_bundle::validate_relative_path(raw).ok(),
        portable.then_some(raw)
    );

    let vfs = fixture_vfs();
    let cwd = match ctrl & 3 {
        0 => None,
        1 => Some("/app"),
        2 => Some("/app/public"),
        _ => Some("/tmp"),
    };
    let follow = ctrl & 4 != 0;
    let glob_flags = u32::from(gbyte & 0x3f);

    let lookup = vfs.lookup(raw, cwd, follow);
    let under_mount = vfs.is_under_mount(raw, cwd);
    assert_eq!(
        under_mount,
        !matches!(vfs.lookup(raw, cwd, false), VfsLookup::Outside),
        "is_under_mount disagrees with lookup(follow=false)"
    );

    if has_non_file_scheme(raw) {
        assert!(
            matches!(lookup, VfsLookup::Outside),
            "non-file scheme must stay outside VFS: {raw:?}"
        );
        assert!(
            !under_mount,
            "non-file scheme must not be under mount: {raw:?}"
        );
    }

    if let VfsLookup::Found { canonical, node } = lookup {
        assert!(
            canonical == "/app" || canonical.starts_with("/app/"),
            "canonical path escaped /app: {canonical:?}"
        );
        assert!(
            !canonical.ends_with('/') && !canonical.contains("//"),
            "canonical path is not normalized: {canonical:?}"
        );
        assert!(
            canonical.split('/').all(|s| s != "." && s != ".."),
            "canonical path contains dot segments: {canonical:?}"
        );
        if follow {
            assert!(
                !matches!(node, VfsNode::Symlink { .. }),
                "lookup(follow=true) returned symlink for {raw:?}"
            );
        }
        match vfs.lookup(canonical, None, false) {
            VfsLookup::Found { canonical: c2, .. } => {
                assert_eq!(c2, canonical, "canonical lookup must be idempotent");
            }
            other => panic!("re-lookup of canonical {canonical:?} failed: {other:?}"),
        }

        if cwd.is_none() && follow {
            let io_res = vfs.lookup_io(Path::new(raw));
            match io_res {
                Some(Ok((c2, _))) => assert_eq!(c2, canonical),
                other => panic!("lookup_io disagreed with lookup for {raw:?}: {other:?}"),
            }
            let open_res = vfs.open_file_io(Path::new(raw));
            match (node, open_res) {
                (VfsNode::File { .. }, Some(Ok(_))) => {}
                (VfsNode::Dir { .. }, Some(Err(e))) if e.kind() == ErrorKind::IsADirectory => {}
                (n, got) => panic!("open_file_io mismatch for {raw:?} ({n:?}): {got:?}"),
            }
        }
    }

    assert!(
        vfs.check_open_basedir(raw, "", cwd),
        "empty open_basedir must allow all paths"
    );
    if let VfsLookup::Found { canonical, .. } = vfs.lookup(raw, cwd, true) {
        let want_public = canonical == "/app/public" || canonical.starts_with("/app/public/");
        assert_eq!(
            vfs.check_open_basedir(canonical, "/app/public", cwd),
            want_public,
            "open_basedir(/app/public) mismatch for {canonical:?}"
        );
        assert_eq!(
            vfs.check_open_basedir(raw, "/app/public", cwd),
            want_public,
            "open_basedir(/app/public) raw mismatch for {raw:?} -> {canonical:?}"
        );
        assert!(
            vfs.check_open_basedir(canonical, canonical, cwd),
            "canonical self open_basedir must allow {canonical:?}"
        );
        if !raw.contains(':') {
            assert!(
                vfs.check_open_basedir(raw, raw, cwd),
                "raw self open_basedir must allow {raw:?} -> {canonical:?}"
            );
        }
    }
    assert!(
        !vfs.check_open_basedir("/app/public/dangling_out", "/app/public", cwd),
        "dangling symlink escaping open_basedir must be rejected"
    );
    assert!(
        vfs.check_open_basedir("/app/public/dangling_in", "/app/public", cwd),
        "dangling symlink staying inside open_basedir must be allowed"
    );

    if let GlobLookup::Matches(paths) = vfs.glob(raw, cwd, glob_flags) {
        if glob_flags & GLOB_NOSORT == 0 {
            assert!(
                paths.windows(2).all(|w| w[0] <= w[1]),
                "glob output is not sorted for {raw:?} flags={glob_flags:#x}: {paths:?}"
            );
        }
        for item in &paths {
            if glob_flags & GLOB_ONLYDIR != 0 {
                assert!(
                    matches!(
                        vfs.lookup(item, cwd, true),
                        VfsLookup::Found {
                            node: VfsNode::Dir { .. },
                            ..
                        }
                    ),
                    "GLOB_ONLYDIR returned non-directory {item:?} for {raw:?}"
                );
            }
            if glob_flags & GLOB_NOCHECK == 0 {
                assert!(
                    matches!(vfs.lookup(item, cwd, false), VfsLookup::Found { .. }),
                    "glob returned missing path {item:?} for {raw:?}"
                );
                if glob_flags & GLOB_MARK != 0 {
                    let is_dir = matches!(
                        vfs.lookup(item, cwd, true),
                        VfsLookup::Found {
                            node: VfsNode::Dir { .. },
                            ..
                        }
                    );
                    assert_eq!(
                        item.ends_with('/'),
                        is_dir,
                        "GLOB_MARK trailing slash mismatch on {item:?} for {raw:?}"
                    );
                }
            }
        }
    }
});
