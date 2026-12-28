//! Checks `Vfs::lookup`, `Vfs::resolve_bytes`, `Vfs::check_open_basedir_bytes`, `Vfs::check_open_basedir_resolved`, and `validate_relative_path` on arbitrary paths.
//! Byte 0 selects `cwd` and `follow_last`. The rest is a path byte slice.

#![no_main]

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use bytes::Bytes;
use rapira_bundle::{
    Bundle, DirEntry, Entry, EntryKind, Manifest, Vfs, VfsLookup, VfsNode, VfsResolve,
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
    add_file(&mut entries, &mut payload, "public/7", b"digit");
    add_file(&mut entries, &mut payload, "public/.hidden", b"dot");
    add_file(
        &mut entries,
        &mut payload,
        "public/caf\u{00e9}.php",
        b"utf8",
    );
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

fn local_file_path(raw: &[u8]) -> Option<&[u8]> {
    if raw.starts_with(b"/") {
        return Some(raw);
    }
    let rest = if raw
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"file://"))
    {
        &raw[7..]
    } else {
        return None;
    };
    if rest.starts_with(b"/") {
        Some(rest)
    } else if rest
        .get(..10)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"localhost/"))
    {
        Some(&rest[9..])
    } else {
        None
    }
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Some((&ctrl, body)) = data.split_first() else {
        return;
    };
    let vfs = fixture_vfs();
    let cwd: Option<&str> = match ctrl & 7 {
        0 => None,
        1 => Some("/app"),
        2 => Some("/app/public"),
        3 => Some("/tmp"),
        4 => Some("//"),
        5 => Some("/tmp/.."),
        6 => Some("/tmp/."),
        _ => Some("/"),
    };
    let cwd_utf8 = cwd.map(str::as_bytes);
    let cwd_bytes: Option<&[u8]> = if ctrl & 16 != 0 {
        match ctrl & 3 {
            0 => Some(b"/tmp/\xff"),
            1 => Some(b"/app/\xff"),
            2 => Some(b"/tmp/\xfe/sub"),
            _ => Some(b"/app/public/\xff"),
        }
    } else {
        cwd_utf8
    };
    let follow = ctrl & 8 != 0;

    // Exercise raw byte lookups, host-exit offsets, and non-UTF-8 confinement.
    let has_parent_seg = |p: &[u8]| p.split(|&b| b == b'/').any(|s| s == b"..");
    let resolve = vfs.resolve_bytes(body, cwd_bytes, follow);
    let lookup_bytes = vfs.lookup_bytes(body, cwd_bytes, follow);
    let lookup_bytes_follow = vfs.lookup_bytes(body, cwd_bytes, true);

    match (&resolve, &lookup_bytes) {
        (
            VfsResolve::Outside {
                host_exit_offset: Some(off),
            },
            _,
        ) => {
            assert!(
                *off >= 2 && *off <= body.len(),
                "host_exit_offset {off} out of range for input len {}",
                body.len()
            );
            assert_eq!(
                &body[off - 2..*off],
                b"..",
                "host_exit_offset {off} does not end on '..' in {body:?}"
            );
            assert!(
                body[*off..].is_empty() || body[*off] == b'/',
                "host_exit_offset {off} is not at end or '/' in {body:?}"
            );
        }
        (
            VfsResolve::Outside {
                host_exit_offset: None,
            },
            VfsLookup::Outside,
        )
        | (VfsResolve::NotFound, VfsLookup::NotFound)
        | (VfsResolve::Loop, VfsLookup::Loop) => {}
        (VfsResolve::Found { canonical: a, .. }, VfsLookup::Found { canonical: b, .. }) => {
            assert_eq!(
                a, b,
                "resolve_bytes disagreed with lookup_bytes for {body:?}"
            );
        }
        (a, b) => panic!("resolve_bytes disagreed with lookup_bytes for {body:?}: {a:?} vs {b:?}"),
    }
    if !has_parent_seg(body) && matches!(lookup_bytes, VfsLookup::Outside) {
        assert!(
            matches!(
                resolve,
                VfsResolve::Outside {
                    host_exit_offset: None
                }
            ),
            "path without '..' must not report host_exit_offset: {body:?} -> {resolve:?}"
        );
    }
    if body == b"/app/.." || body.starts_with(b"/app/../") {
        assert!(
            matches!(
                resolve,
                VfsResolve::Outside {
                    host_exit_offset: Some(7)
                }
            ),
            "expected host_exit_offset Some(7) for {body:?}, got {resolve:?}"
        );
    }
    if body == b"file:///app/.." || body.starts_with(b"file:///app/../") {
        assert!(
            matches!(
                resolve,
                VfsResolve::Outside {
                    host_exit_offset: Some(14)
                }
            ),
            "expected host_exit_offset Some(14) for {body:?}, got {resolve:?}"
        );
    }
    if body == b"file://localhost/app/.." || body.starts_with(b"file://localhost/app/../") {
        assert!(
            matches!(
                resolve,
                VfsResolve::Outside {
                    host_exit_offset: Some(23)
                }
            ),
            "expected host_exit_offset Some(23) for {body:?}, got {resolve:?}"
        );
    }
    if cwd_bytes == Some(b"/app") && (body == b".." || body.starts_with(b"../")) {
        assert!(
            matches!(
                resolve,
                VfsResolve::Outside {
                    host_exit_offset: Some(2)
                }
            ),
            "expected host_exit_offset Some(2) for relative {body:?}, got {resolve:?}"
        );
    }
    if body.starts_with(b"/app/") && !has_parent_seg(body) {
        assert!(
            !matches!(lookup_bytes, VfsLookup::Outside),
            "path under /app without .. must not escape mount: {body:?}"
        );
    }
    if body
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"file://"))
        && let Some(local) = local_file_path(body)
        && local.starts_with(b"/app/")
        && !has_parent_seg(local)
    {
        assert!(
            !matches!(lookup_bytes, VfsLookup::Outside),
            "file:// path under /app without .. must not escape mount: {body:?}"
        );
    }
    if let VfsLookup::Found { canonical, node } = lookup_bytes {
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
                "lookup_bytes(follow=true) returned symlink for {body:?}"
            );
        }
        match vfs.lookup_bytes(canonical.as_bytes(), None, false) {
            VfsLookup::Found { canonical: c2, .. } => {
                assert_eq!(c2, canonical, "canonical lookup_bytes must be idempotent");
            }
            other => panic!("re-lookup_bytes of canonical {canonical:?} failed: {other:?}"),
        }
    }
    assert!(
        vfs.check_open_basedir_bytes(body, b"", cwd_bytes),
        "empty open_basedir must allow all byte paths"
    );
    let obd_public_bytes = vfs.check_open_basedir_bytes(body, b"/app/public", cwd_bytes);
    let obd_mixed_bytes = vfs.check_open_basedir_bytes(body, b"/tmp/\xff:/app/public", cwd_bytes);
    let obd_body_bytes = vfs.check_open_basedir_bytes(b"/app/public/asset.txt", body, cwd_bytes);
    let obd_body_resolved =
        vfs.check_open_basedir_resolved(b"/app/public/asset.txt", body, cwd_bytes);
    assert_eq!(
        obd_body_bytes, obd_body_resolved,
        "open_basedir body check disagreed between bytes and resolved for {body:?}"
    );
    let obd_host_bytes = vfs.check_open_basedir_bytes(b"/tmp/a.php", body, cwd_bytes);
    let obd_host_resolved = vfs.check_open_basedir_resolved(b"/tmp/a.php", body, cwd_bytes);
    assert_eq!(
        obd_host_bytes, obd_host_resolved,
        "host open_basedir body check disagreed between bytes and resolved for {body:?}"
    );
    if matches!(
        body,
        b"/" | b"//" | b"/." | b"/.." | b"/tmp/.." | b"/tmp/../"
    ) {
        assert!(
            obd_body_resolved,
            "root open_basedir {body:?} must allow /app/public/asset.txt"
        );
        assert!(
            obd_host_resolved,
            "root open_basedir {body:?} must allow /tmp/a.php"
        );
    }
    if matches!(
        body,
        b"/tmp" | b"/tmp/" | b"/tmp//" | b"/tmp/." | b"/var/../tmp"
    ) {
        assert!(
            !obd_body_resolved,
            "host open_basedir {body:?} must reject /app/public/asset.txt"
        );
        assert!(
            obd_host_resolved,
            "host open_basedir {body:?} must allow /tmp/a.php"
        );
        assert!(
            !vfs.check_open_basedir_resolved(b"/tmp2/a.php", body, cwd_bytes),
            "host open_basedir {body:?} must reject sibling /tmp2/a.php"
        );
    }
    if !body.starts_with(b"/") && !body.contains(&b':') && !body.is_empty() {
        assert!(
            !vfs.check_open_basedir_missing_bytes(body, b"/", Some(b"rel/cwd")),
            "non-absolute cwd must reject relative missing path {body:?}"
        );
    }
    match (cwd_bytes, body) {
        (Some(b"/"), b"app/public")
        | (Some(b"/app"), b"public")
        | (Some(b"/app/public"), b".")
        | (Some(b"/tmp"), b"..") => {
            assert!(
                obd_body_resolved,
                "relative open_basedir {body:?} with cwd {cwd_bytes:?} must allow /app/public/asset.txt"
            );
        }
        (None, b"app/public") => {
            assert!(
                !obd_body_resolved,
                "relative open_basedir {body:?} without cwd must reject /app/public/asset.txt"
            );
        }
        (Some(b"/tmp"), b".") => {
            assert!(
                !obd_body_resolved,
                "relative open_basedir '.' in /tmp must reject /app/public/asset.txt"
            );
            assert!(
                obd_host_resolved,
                "relative open_basedir '.' in /tmp must allow /tmp/a.php"
            );
        }
        _ => {}
    }
    if matches!(
        lookup_bytes_follow,
        VfsLookup::NotFound | VfsLookup::Outside
    ) {
        assert!(
            vfs.check_open_basedir_missing_bytes(body, b"", cwd_bytes),
            "empty open_basedir must allow missing byte path {body:?}"
        );
        assert_eq!(
            vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
            obd_public_bytes,
            "check_open_basedir_missing_bytes(/app/public) disagreed with check_open_basedir_bytes for {body:?}"
        );
        assert_eq!(
            vfs.check_open_basedir_missing_bytes(body, b"/tmp/\xff:/app/public", cwd_bytes),
            obd_mixed_bytes,
            "check_open_basedir_missing_bytes(mixed) disagreed with check_open_basedir_bytes for {body:?}"
        );
        assert_eq!(
            vfs.check_open_basedir_missing_bytes(body, b"/", cwd_bytes),
            vfs.check_open_basedir_bytes(body, b"/", cwd_bytes),
            "check_open_basedir_missing_bytes(/) disagreed with check_open_basedir_bytes for {body:?}"
        );
        if matches!(lookup_bytes_follow, VfsLookup::NotFound)
            && let Some(local) = local_file_path(body)
        {
            let mut trimmed = local;
            while let Some(rest) = trimmed.strip_suffix(b"/") {
                trimmed = rest;
            }
            if trimmed == b"/app/public/dangling_in" {
                assert!(
                    vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
                    "dangling_in must be allowed under /app/public: {body:?}"
                );
                assert!(
                    vfs.check_open_basedir_missing_bytes(body, b"/", cwd_bytes),
                    "dangling_in must be allowed under /: {body:?}"
                );
            } else if trimmed == b"/app/public/outside" {
                assert!(
                    !vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
                    "outside must be rejected under /app/public: {body:?}"
                );
                assert!(
                    !vfs.check_open_basedir_missing_bytes(body, b"/", cwd_bytes),
                    "outside must be rejected under /: {body:?}"
                );
            } else if matches!(trimmed, b"/app/public/dangling_out" | b"/app/public/escape") {
                assert!(
                    !vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
                    "{trimmed:?} must be rejected under /app/public: {body:?}"
                );
                assert!(
                    vfs.check_open_basedir_missing_bytes(body, b"/", cwd_bytes),
                    "{trimmed:?} must be allowed under /: {body:?}"
                );
            } else if let Some(name) = trimmed.strip_prefix(b"/app/public/")
                && !name.is_empty()
                && !name.contains(&b'/')
                && name != b"."
                && name != b".."
            {
                assert!(
                    vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
                    "missing child under /app/public must be allowed: {body:?}"
                );
                assert!(
                    !vfs.check_open_basedir_missing_bytes(body, b"/tmp", cwd_bytes),
                    "missing child under /app/public must be rejected under /tmp: {body:?}"
                );
            } else if let Some(name) = trimmed.strip_prefix(b"/app/secret/")
                && !name.is_empty()
                && !name.contains(&b'/')
                && name != b"."
                && name != b".."
            {
                assert!(
                    !vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
                    "missing child under /app/secret must be rejected under /app/public: {body:?}"
                );
                assert!(
                    vfs.check_open_basedir_missing_bytes(body, b"/app/secret", cwd_bytes),
                    "missing child under /app/secret must be allowed under /app/secret: {body:?}"
                );
            } else if let Some(name) = trimmed.strip_prefix(b"/app/public2/")
                && !name.is_empty()
                && !name.contains(&b'/')
                && name != b"."
                && name != b".."
            {
                assert!(
                    !vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
                    "missing child under /app/public2 must be rejected under /app/public: {body:?}"
                );
            }
        }
        if matches!(lookup_bytes_follow, VfsLookup::NotFound)
            && cwd_bytes == Some(b"/app/public")
            && !body.is_empty()
            && !body.contains(&b'/')
            && body != b"."
            && body != b".."
            && !body.windows(3).any(|w| w == b"://")
        {
            let want = !matches!(body, b"dangling_out" | b"outside" | b"escape");
            assert_eq!(
                vfs.check_open_basedir_missing_bytes(body, b"/app/public", cwd_bytes),
                want,
                "relative missing child in /app/public mismatch for {body:?}"
            );
        }
    }
    if matches!(lookup_bytes_follow, VfsLookup::Loop) {
        assert!(
            !vfs.check_open_basedir_bytes(body, b"/app", cwd_bytes),
            "symlink loop target must be rejected under /app open_basedir: {body:?}"
        );
        if !body.contains(&b':') {
            assert!(
                !vfs.check_open_basedir_bytes(b"/app/public/asset.txt", body, cwd_bytes),
                "symlink loop open_basedir must reject paths: {body:?}"
            );
        }
    }
    if let VfsLookup::Found { canonical, .. } = lookup_bytes_follow {
        let want_public = canonical == "/app/public" || canonical.starts_with("/app/public/");
        assert_eq!(
            obd_public_bytes, want_public,
            "check_open_basedir_bytes(/app/public) mismatch for {body:?} -> {canonical:?}"
        );
        assert_eq!(
            vfs.check_open_basedir_resolved(canonical.as_bytes(), b"/app/public", cwd_bytes),
            want_public,
            "check_open_basedir_resolved(/app/public) mismatch for {body:?} -> {canonical:?}"
        );
        assert_eq!(
            obd_mixed_bytes, want_public,
            "non-UTF-8 host open_basedir entry broke /app/public check for {body:?} -> {canonical:?}"
        );
        if canonical == "/app/public" && !body.contains(&b':') {
            assert!(
                !vfs.check_open_basedir_resolved(b"/app/public2/other.php", body, cwd_bytes),
                "sibling prefix /app/public2 must not match {body:?} open_basedir"
            );
        }
    }

    let io_expected = vfs.lookup_bytes(body, None, true);
    let io_res = vfs.lookup_io(Path::new(OsStr::from_bytes(body)));
    match (&io_expected, io_res) {
        (VfsLookup::Outside, None) => {}
        (VfsLookup::Found { canonical, .. }, Some(Ok((c2, _)))) => assert_eq!(*canonical, c2),
        (VfsLookup::NotFound, Some(Err(e))) if e.kind() == ErrorKind::NotFound => {}
        (VfsLookup::Loop, Some(Err(_))) => {}
        (a, b) => panic!("lookup_io disagreed with lookup_bytes: {a:?} vs {b:?}"),
    }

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

    let lookup = vfs.lookup(raw, cwd, follow);
    if ctrl & 16 == 0 {
        match (&lookup, &lookup_bytes) {
            (VfsLookup::Outside, VfsLookup::Outside)
            | (VfsLookup::NotFound, VfsLookup::NotFound)
            | (VfsLookup::Loop, VfsLookup::Loop) => {}
            (VfsLookup::Found { canonical: a, .. }, VfsLookup::Found { canonical: b, .. }) => {
                assert_eq!(a, b, "lookup_bytes disagreed with lookup for {raw:?}");
            }
            (a, b) => panic!("lookup_bytes disagreed with lookup for {raw:?}: {a:?} vs {b:?}"),
        }
    }
    if raw.trim_end_matches('/') == "/app/public" {
        assert!(matches!(
            lookup,
            VfsLookup::Found {
                canonical: "/app/public",
                node: VfsNode::Dir { .. }
            }
        ));
    }
    if let Some(local) = raw.strip_prefix("/app/")
        && let VfsLookup::Found { canonical, .. } = lookup
    {
        let relative = format!("./app/{local}");
        assert!(matches!(
            vfs.lookup(&relative, Some("/"), follow),
            VfsLookup::Found { canonical: path, .. } if path == canonical
        ));
        let parent = format!("../app/{local}");
        assert!(matches!(
            vfs.lookup(&parent, Some("/usr"), follow),
            VfsLookup::Found { canonical: path, .. } if path == canonical
        ));
        let plain = format!("app/{local}");
        assert!(matches!(
            vfs.lookup(&plain, Some("//"), follow),
            VfsLookup::Found { canonical: path, .. } if path == canonical
        ));
        assert!(matches!(
            vfs.lookup(&plain, Some("/tmp/.."), follow),
            VfsLookup::Found { canonical: path, .. } if path == canonical
        ));
    }
    if let Some(local) = raw.strip_prefix("file://localhost")
        && local.starts_with('/')
        && let VfsLookup::Found { canonical, .. } = vfs.lookup(local, None, follow)
    {
        assert!(
            matches!(lookup, VfsLookup::Found { canonical: path, .. } if path == canonical),
            "local file URL {raw:?} must select {canonical}"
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
        if let VfsNode::Dir { entries, .. } = node {
            assert!(
                entries.windows(2).all(|w| w[0].name() < w[1].name()),
                "dir entries must be strictly sorted for {canonical:?}"
            );
            for entry in entries {
                assert!(!entry.name().is_empty() && !entry.name().contains('/'));
            }
            let _: &[DirEntry] = entries;
        }
    }

    assert_eq!(
        vfs.is_under_mount(raw, cwd),
        !matches!(vfs.lookup(raw, cwd, false), VfsLookup::Outside),
        "is_under_mount disagrees with lookup(follow=false)"
    );

    if let VfsLookup::Found { canonical, .. } = vfs.lookup(raw, cwd, true) {
        let want_public = canonical == "/app/public" || canonical.starts_with("/app/public/");
        assert_eq!(
            vfs.check_open_basedir_bytes(canonical.as_bytes(), b"/app/public", cwd_utf8),
            want_public,
            "open_basedir(/app/public) mismatch for {canonical:?}"
        );
        assert_eq!(
            vfs.check_open_basedir_resolved(canonical.as_bytes(), b"/app/public", cwd_utf8),
            want_public,
            "check_open_basedir_resolved(/app/public) mismatch for {canonical:?}"
        );
        assert_eq!(
            vfs.check_open_basedir_bytes(raw.as_bytes(), b"/app/public", cwd_utf8),
            want_public,
            "open_basedir(/app/public) raw mismatch for {raw:?} -> {canonical:?}"
        );
        assert!(
            vfs.check_open_basedir_bytes(canonical.as_bytes(), canonical.as_bytes(), cwd_utf8),
            "canonical self open_basedir must allow {canonical:?}"
        );
        assert!(
            vfs.check_open_basedir_resolved(canonical.as_bytes(), canonical.as_bytes(), cwd_utf8),
            "canonical self check_open_basedir_resolved must allow {canonical:?}"
        );
        if !raw.contains(':') {
            assert!(
                vfs.check_open_basedir_bytes(raw.as_bytes(), raw.as_bytes(), cwd_utf8),
                "raw self open_basedir must allow {raw:?} -> {canonical:?}"
            );
        }
    }
});
