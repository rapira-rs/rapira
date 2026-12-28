//! Checks `Vfs::lookup`, `Vfs::check_open_basedir_bytes`, `Vfs::glob`, and `has_non_file_scheme` on arbitrary paths and patterns.
//! Byte 0 selects `cwd` and `follow_last`. Byte 1 selects the `GLOB_*` flags. The rest is a path or a byte pattern.

#![no_main]

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use bytes::Bytes;
use rapira_bundle::vfs::has_non_file_scheme_bytes;
use rapira_bundle::{
    Bundle, Entry, EntryKind, GLOB_BRACE, GLOB_MARK, GLOB_NOCHECK, GLOB_NOESCAPE, GLOB_NOSORT,
    GLOB_ONLYDIR, GlobItem, GlobLimits, GlobLookup, Manifest, Vfs, VfsDirError, VfsLookup, VfsNode,
    has_non_file_scheme,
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
    add_file(&mut entries, &mut payload, "public/].txt", b"rb");
    add_file(&mut entries, &mut payload, "public/[raw.txt", b"lb");
    add_file(&mut entries, &mut payload, "public/-.txt", b"dash");
    add_file(&mut entries, &mut payload, "public/\\.txt", b"bs");
    add_dir(&mut entries, "public/[a]");
    add_dir(&mut entries, "public/[7]");
    add_file(&mut entries, &mut payload, "public/[b]", b"");
    add_file(&mut entries, &mut payload, "public/b]", b"");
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
    let vfs = fixture_vfs();
    let glob_flags = u32::from(gbyte & 0x3f);
    let matches = |paths| GlobLookup::Matches {
        paths,
        blocked: false,
    };
    let cwd_bytes: Option<&[u8]> = if ctrl & 8 != 0 {
        match ctrl & 3 {
            0 => Some(b"/tmp/\xff"),
            1 => Some(b"/app/\xff"),
            2 => Some(b"/tmp/\xfe/sub"),
            _ => Some(b"/app/public/\xff"),
        }
    } else {
        match ctrl & 3 {
            0 => None,
            1 => Some(b"/app"),
            2 => Some(b"/app/public"),
            _ => Some(b"/tmp"),
        }
    };
    let follow = ctrl & 4 != 0;

    // Exercise all byte-slice VFS APIs on both UTF-8 and non-UTF-8 inputs and cwds.
    let lookup_b = vfs.lookup_bytes(body, cwd_bytes, follow);
    let lookup_b_follow = vfs.lookup_bytes(body, cwd_bytes, true);
    let under_b = vfs.is_under_mount_bytes(body, cwd_bytes);
    assert_eq!(
        under_b,
        !matches!(vfs.lookup_bytes(body, cwd_bytes, false), VfsLookup::Outside),
        "is_under_mount_bytes disagrees with lookup_bytes(follow=false)"
    );
    if has_non_file_scheme_bytes(body) {
        assert!(
            matches!(lookup_b, VfsLookup::Outside),
            "non-file scheme must stay outside VFS: {body:?}"
        );
        assert!(
            !under_b,
            "non-file scheme must not be under mount: {body:?}"
        );
    }
    let has_parent_seg = |p: &[u8]| p.split(|&b| b == b'/').any(|s| s == b"..");
    if body.starts_with(b"/app/") && !has_parent_seg(body) {
        assert!(
            under_b && !matches!(lookup_b, VfsLookup::Outside),
            "path under /app without .. escaped mount: {body:?}"
        );
    }
    if body
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"file://"))
    {
        let rest = &body[7..];
        let local = if rest.starts_with(b"/") {
            Some(rest)
        } else if rest
            .get(..10)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"localhost/"))
        {
            Some(&rest[9..])
        } else {
            None
        };
        if let Some(local) = local
            && local.starts_with(b"/app/")
            && !has_parent_seg(local)
        {
            assert!(
                under_b && !matches!(lookup_b, VfsLookup::Outside),
                "file:// path under /app without .. escaped mount: {body:?}"
            );
        }
    }
    if let VfsLookup::Found { canonical, node } = lookup_b {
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
    match (
        &lookup_b_follow,
        vfs.list_dir_with_canonical_bytes(body, cwd_bytes),
    ) {
        (VfsLookup::Outside, Ok(None))
        | (VfsLookup::NotFound, Err(VfsDirError::NotFound))
        | (VfsLookup::Loop, Err(VfsDirError::Loop)) => {}
        (
            VfsLookup::Found {
                canonical,
                node: VfsNode::Dir { .. },
            },
            Ok(Some((c2, _))),
        ) => assert_eq!(c2, *canonical),
        (VfsLookup::Found { node, .. }, Err(VfsDirError::NotDir))
            if !matches!(node, VfsNode::Dir { .. }) => {}
        (l, d) => panic!("list_dir_with_canonical_bytes mismatch for {body:?}: {l:?} vs {d:?}"),
    }
    let io_expected = vfs.lookup_bytes(body, None, true);
    match (
        &io_expected,
        vfs.lookup_io(Path::new(OsStr::from_bytes(body))),
    ) {
        (VfsLookup::Outside, None) => {}
        (VfsLookup::NotFound, Some(Err(e))) if e.kind() == ErrorKind::NotFound => {}
        (VfsLookup::Loop, Some(Err(_))) => {}
        (VfsLookup::Found { canonical, .. }, Some(Ok((c2, _)))) => {
            assert_eq!(c2, *canonical);
        }
        (l, io_res) => panic!("lookup_io mismatch for {body:?}: {l:?} vs {io_res:?}"),
    }
    assert!(
        vfs.check_open_basedir_bytes(body, b"", cwd_bytes),
        "empty open_basedir must allow all byte paths"
    );
    let obd_public_bytes = vfs.check_open_basedir_bytes(body, b"/app/public", cwd_bytes);
    let obd_mixed_bytes = vfs.check_open_basedir_bytes(body, b"/tmp/\xff:/app/public", cwd_bytes);
    if let VfsLookup::Found { canonical, .. } = lookup_b_follow {
        let want_public = canonical == "/app/public" || canonical.starts_with("/app/public/");
        assert_eq!(
            obd_public_bytes, want_public,
            "check_open_basedir_bytes(/app/public) mismatch for {body:?} -> {canonical:?}"
        );
        assert_eq!(
            obd_mixed_bytes, want_public,
            "non-UTF-8 host open_basedir entry broke /app/public check for {body:?} -> {canonical:?}"
        );
    }

    let Ok(raw) = std::str::from_utf8(body) else {
        if body.len() < 4096 && !body.contains(&0) {
            if !body.starts_with(b"/")
                && !body
                    .get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case(b"glob://"))
                && let Some(pos) = body.windows(3).position(|w| w == b"://")
                && pos > 1
                && &body[..pos] != b".."
                && body[..pos]
                    .iter()
                    .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            {
                assert_eq!(
                    vfs.glob(
                        body,
                        Some("/app"),
                        glob_flags,
                        b"",
                        &mut GlobLimits::new(4096)
                    ),
                    GlobLookup::Outside,
                    "non-UTF-8 stream scheme must stay outside VFS"
                );
            } else if body.starts_with(b"/app/public/") {
                let result = vfs.glob(body, None, glob_flags, b"", &mut GlobLimits::new(4096));
                if !body.contains(&b'{') && !body.contains(&b'\\') && !body[12..].contains(&b'/') {
                    assert_eq!(
                        result,
                        matches(vec![GlobItem::NativePattern(body.to_vec())])
                    );
                } else if body == b"/app/public/{caf\xc3?.php,index.php,caf?\xa9.php}"
                    && glob_flags == GLOB_BRACE
                {
                    assert_eq!(
                        result,
                        matches(vec![
                            GlobItem::NativePattern(b"/app/public/caf\xc3?.php".to_vec()),
                            "/app/public/index.php".into(),
                            GlobItem::NativePattern(b"/app/public/caf?\xa9.php".to_vec()),
                        ])
                    );
                }
            } else {
                let _ = vfs.glob(
                    body,
                    Some("/app"),
                    glob_flags,
                    b"",
                    &mut GlobLimits::new(4096),
                );
            }
        }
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

    let cwd = match ctrl & 3 {
        0 => None,
        1 => Some("/app"),
        2 => Some("/app/public"),
        _ => Some("/tmp"),
    };

    let lookup = vfs.lookup(raw, cwd, follow);
    if ctrl & 8 == 0 {
        match (&lookup, &lookup_b) {
            (VfsLookup::Outside, VfsLookup::Outside)
            | (VfsLookup::NotFound, VfsLookup::NotFound)
            | (VfsLookup::Loop, VfsLookup::Loop) => {}
            (VfsLookup::Found { canonical: a, .. }, VfsLookup::Found { canonical: b, .. }) => {
                assert_eq!(a, b, "lookup_bytes disagreed with lookup for {raw:?}");
            }
            (a, b) => panic!("lookup_bytes disagreed with lookup for {raw:?}: {a:?} vs {b:?}"),
        }
        assert_eq!(
            has_non_file_scheme_bytes(body),
            has_non_file_scheme(raw),
            "has_non_file_scheme_bytes disagreed with has_non_file_scheme"
        );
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
    if let Some(local) = raw.strip_prefix("/app/") {
        let relative = format!("./app/{local}");
        if let VfsLookup::Found { canonical, .. } = lookup {
            assert!(matches!(vfs.lookup(&relative, Some("/"), follow),
                VfsLookup::Found { canonical: path, .. } if path == canonical));
            let parent = format!("../app/{local}");
            assert!(matches!(vfs.lookup(&parent, Some("/usr"), follow),
                VfsLookup::Found { canonical: path, .. } if path == canonical));
        }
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

    let cwd_utf8 = cwd.map(str::as_bytes);
    assert!(
        vfs.check_open_basedir_bytes(raw.as_bytes(), b"", cwd_utf8),
        "empty open_basedir must allow all paths"
    );
    if let VfsLookup::Found { canonical, .. } = vfs.lookup(raw, cwd, true) {
        let want_public = canonical == "/app/public" || canonical.starts_with("/app/public/");
        assert_eq!(
            vfs.check_open_basedir_bytes(canonical.as_bytes(), b"/app/public", cwd_utf8),
            want_public,
            "open_basedir(/app/public) mismatch for {canonical:?}"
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
        if !raw.contains(':') {
            assert!(
                vfs.check_open_basedir_bytes(raw.as_bytes(), raw.as_bytes(), cwd_utf8),
                "raw self open_basedir must allow {raw:?} -> {canonical:?}"
            );
        }
    }
    assert!(
        !vfs.check_open_basedir_bytes(b"/app/public/dangling_out", b"/app/public", cwd_utf8),
        "dangling symlink escaping open_basedir must be rejected"
    );
    assert!(
        vfs.check_open_basedir_bytes(b"/app/public/dangling_in", b"/app/public", cwd_utf8),
        "dangling symlink staying inside open_basedir must be allowed"
    );

    if raw.len() >= 4096 || raw.contains('\0') {
        return;
    }
    let glob = |pattern: &str, flags| {
        vfs.glob(
            pattern.as_bytes(),
            cwd,
            flags,
            b"",
            &mut GlobLimits::new(4096),
        )
    };
    let result = glob(raw, glob_flags);
    // Nine parents and their directories require more than 16 visits per alternative.
    if cwd == Some("/app")
        && let Some(prefix) = raw.strip_suffix("public/7{,}{,}{,}{,}{,}{,}{,}{,}{,}{,}{,}{,}")
        && prefix.len() >= 9 * "public/../".len()
        && prefix.trim_start_matches("public/../").is_empty()
    {
        assert_eq!(glob(raw, GLOB_BRACE), GlobLookup::TooComplex);
    }
    if let Some(alternative) = raw
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix(",/app/public/7}"))
        && (alternative == "/app/public/7/."
            || alternative
                .strip_prefix("/app/public/dirlink/../")
                .is_some_and(|name| !name.contains(['{', '}', ',', '/', '\\', '['])))
    {
        // ZTS PHP selects its working directory callbacks before brace expansion.
        assert_eq!(
            glob(raw, GLOB_BRACE),
            matches(vec![
                GlobItem::NativePattern(alternative.into()),
                "/app/public/7".into()
            ]),
            "parent in a brace alternative: {raw:?}"
        );
    }
    if let Some(path) = match raw {
        "{/usr/../app/public/7,/usr/../app/public/7}" => Some("/usr/../app/public/7"),
        "/tmp/{.?,.?}/app/public/7" => Some("/tmp/.?/app/public/7"),
        _ => None,
    } {
        assert_eq!(
            glob(raw, GLOB_BRACE),
            matches(vec![
                GlobItem::NativePattern(path.into()),
                GlobItem::NativePattern(path.into())
            ])
        );
    }
    if cwd.is_none()
        && let Some(host) = raw
            .strip_prefix("{/app/public/7,")
            .and_then(|p| p.strip_suffix('}'))
        && !host.contains(['{', '}', '[', '\\', ','])
        && host.starts_with(&"./".repeat(257))
    {
        assert_eq!(glob(raw, GLOB_BRACE), GlobLookup::TooComplex);
    }
    if raw
        .strip_prefix("/usr/{bin,sbin}/")
        .is_some_and(|rest| rest.trim_start_matches("{,}") == "/./")
        || raw
            .strip_prefix("/tmp/{foo.bar,bar.baz}/v1.0/")
            .is_some_and(|rest| rest.trim_start_matches("{,}") == "example")
        || raw
            .strip_prefix("/tmp/{.cache,logs}/")
            .is_some_and(|rest| rest.trim_start_matches("{,}") == "x")
        || raw
            .strip_prefix("/tmp/")
            .is_some_and(|tail| tail.split('/').all(|s| s == "."))
        || raw
            .strip_suffix("{,}{,}{,}{,}{,}{,}{,}{,}{,}{,}{,}{,}{,}")
            .is_some_and(|prefix| {
                matches!(
                    prefix,
                    "/tmp/" | "/.//us[r]/" | "/usr/share/x.y/" | "/usr/bin/../"
                )
            })
    {
        assert_eq!(glob(raw, GLOB_BRACE), GlobLookup::Outside);
    }
    if matches!(
        raw,
        "/app/public/index.ph[[:alnum:]][[:bogus:]]" | "/[a]pp/[[:alnum:]][[:bogus:]]"
    ) {
        assert_eq!(glob(raw, 0), matches(Vec::new()));
    }
    if raw == "/ap[[:alnum:]]z/{x,x}" {
        let pattern = b"/ap[[:alnum:]]z/x";
        assert_eq!(
            glob(raw, GLOB_BRACE),
            matches(vec![
                GlobItem::NativePattern(pattern.into()),
                GlobItem::NativePattern(pattern.into())
            ])
        );
    }
    if raw == "/app/.?" {
        assert_eq!(
            result,
            matches(vec![GlobItem::NativePattern(raw.into())]),
            "PHP must include the host parent of the mount"
        );
    }
    if let Some(tail) = raw.strip_prefix("/app/p*/")
        && tail.len() >= 10
        && !tail.contains(['/', '{', '\\', '[', '?', '*', '\0'])
    {
        // "public" is longer than "p*". PHP checks the expanded length
        // before it checks whether the last component exists.
        let mut limit = GlobLimits::new(raw.len() + 1);
        assert_eq!(
            vfs.glob(body, cwd, GLOB_NOCHECK, b"", &mut limit),
            matches(vec![GlobItem::NativePattern(raw.into())]),
            "PHP must check the expanded suffix: {raw:?}"
        );
    }
    if let Some(suffix) = raw.strip_prefix("/app/public/*")
        && !suffix.contains(['/', '{', '\\', '[', '?', '*', '\0'])
        && raw.len() < 4096
    {
        let (_, entries) = vfs
            .list_dir_with_canonical("/app/public", None)
            .unwrap()
            .unwrap();
        let expected = entries
            .iter()
            .filter(|entry| !entry.name.starts_with('.') && entry.name.ends_with(suffix))
            .map(|entry| GlobItem::Path(format!("/app/public/{}", entry.name)))
            .collect();
        assert_eq!(
            glob(raw, 0),
            matches(expected),
            "a leading star matches visible names by suffix: {raw:?}"
        );
    }
    if let Some(path) = raw.strip_prefix("/app/")
        && !raw.contains(['*', '?', '[', '\\', '{', '\0'])
        && !raw.contains("..")
    {
        let expected = if path.split('/').filter(|s| !s.is_empty()).count() > 256 {
            GlobLookup::TooComplex
        } else if matches!(vfs.lookup(raw, None, false), VfsLookup::Found { .. }) {
            matches(vec![raw.into()])
        } else {
            matches(Vec::new())
        };
        assert_eq!(glob(raw, 0), expected, "literal path: {raw:?}");
    }
    if let Some(name) = raw.strip_prefix("/[a]pp/")
        && !name.contains(['{', '[', '\\', '\0'])
        && name.split('/').count() <= 256
    {
        assert_eq!(
            result,
            matches(vec![GlobItem::NativePattern(raw.into())]),
            "a root wildcard must search both the mount and its siblings: {raw:?}"
        );
    }
    if raw.starts_with('/') && raw.trim_start_matches('/') == "app" {
        // The extra slash from GLOB_MARK must fit before the NUL.
        let mut limit = GlobLimits::new(raw.len() + 1);
        assert_eq!(
            vfs.glob(body, cwd, GLOB_MARK, b"", &mut limit),
            GlobLookup::TooComplex,
            "a marked directory exceeds the path limit: {raw:?}"
        );
        let mut limit = GlobLimits::new(raw.len() + 2);
        assert_eq!(
            vfs.glob(body, cwd, GLOB_MARK, b"", &mut limit),
            matches(vec![GlobItem::Path(format!("{raw}/"))]),
            "a marked directory fits exactly: {raw:?}"
        );
    }
    if glob_flags & GLOB_NOESCAPE == 0
        && let Some(rest) = raw.strip_prefix(r"/a\pp/")
        // Brace expansion can exhaust the visit limit for only one spelling.
        && (glob_flags & GLOB_BRACE == 0 || !rest.contains('{'))
    {
        let mut expected = glob(&format!("/app/{rest}"), glob_flags);
        // PHP receives the original spelling of each host alternative.
        if let GlobLookup::Matches { paths, .. } = &mut expected {
            for item in paths {
                if let GlobItem::NativePattern(pattern) = item {
                    assert!(pattern.starts_with(b"/app/"));
                    pattern.insert(2, b'\\');
                }
            }
        }
        assert_eq!(result, expected, "quoted mount in {raw:?}");
    }
    if let Some(name) = raw.strip_prefix("/app/public//")
        && !name.contains(['/', '\\', '{', '}'])
        && let GlobLookup::Matches { mut paths, .. } =
            glob(&format!("/app/public/{name}"), glob_flags)
    {
        for item in &mut paths {
            if let GlobItem::Path(path) = item {
                path.insert("/app/public/".len(), '/');
            }
        }
        assert_eq!(result, matches(paths), "separators in {raw:?}");
    }
    if let Some(name) = raw.strip_prefix(r"/app/public\/")
        && !name.contains(['/', '\\', '{', '}'])
    {
        // The fixture has a directory named "public" but none named "public\".
        let expected = if glob_flags & GLOB_NOESCAPE == 0 {
            glob(&format!("/app/public/{name}"), glob_flags)
        } else if glob_flags & (GLOB_NOCHECK | GLOB_ONLYDIR) == GLOB_NOCHECK {
            matches(vec![raw.into()])
        } else {
            matches(Vec::new())
        };
        assert_eq!(result, expected, "quoted separator in {raw:?}");
    }
    if glob_flags & GLOB_ONLYDIR == 0
        && let GlobLookup::Matches { paths, .. } = &result
    {
        let blocked = paths.iter().any(|entry| {
            matches!(entry, GlobItem::Path(path) if !vfs.check_open_basedir_bytes(path.as_bytes(), b"/app/public", cwd_utf8))
        });
        let restricted: Vec<GlobItem> = paths
            .iter()
            .filter_map(|entry| match entry {
                GlobItem::Path(path)
                    if vfs.check_open_basedir_bytes(path.as_bytes(), b"/app/public", cwd_utf8) =>
                {
                    Some(GlobItem::Path(path.clone()))
                }
                GlobItem::Path(_) => None,
                GlobItem::NativePattern(pat) => Some(GlobItem::NativePattern(pat.clone())),
            })
            .collect();
        let obd_res = vfs.glob(
            body,
            cwd,
            glob_flags,
            b"/app/public",
            &mut GlobLimits::new(4096),
        );
        assert_eq!(
            obd_res,
            GlobLookup::Matches {
                paths: restricted,
                blocked,
            },
            "open_basedir filter without GLOB_ONLYDIR for {raw:?}"
        );
        assert_eq!(
            vfs.glob(
                body,
                cwd,
                glob_flags,
                b"/tmp/\xff:/app/public",
                &mut GlobLimits::new(4096)
            ),
            obd_res,
            "non-UTF-8 host open_basedir filter without GLOB_ONLYDIR for {raw:?}"
        );
    }
    if glob_flags & GLOB_ONLYDIR != 0
        && let GlobLookup::Matches { mut paths, .. } = glob(raw, glob_flags & !GLOB_ONLYDIR)
    {
        // A denied file or fallback counts even if only directories can reach PHP.
        let blocked = paths.iter().any(|entry| {
            matches!(entry, GlobItem::Path(path) if !vfs.check_open_basedir_bytes(path.as_bytes(), b"/app/public", cwd_utf8))
        });
        paths.retain(|entry| match entry {
            GlobItem::Path(path) => {
                // PHP calls VCWD_STAT on the marked path, including any final slash.
                let len = if path.starts_with('/') {
                    path.len()
                } else {
                    cwd.map_or(0, |base| base.len() + 1) + path.len()
                };
                len < 4095
                    && matches!(
                        vfs.lookup(path, cwd, true),
                        VfsLookup::Found {
                            node: VfsNode::Dir { .. },
                            ..
                        }
                    )
            }
            GlobItem::NativePattern(_) => true,
        });
        let GlobLookup::Matches { paths: dirs, .. } = &result else {
            panic!("onlydir changed the lookup for {raw:?}");
        };
        assert_eq!(dirs, &paths, "onlydir for {raw:?}");
        paths.retain(|entry| match entry {
            GlobItem::Path(path) => {
                vfs.check_open_basedir_bytes(path.as_bytes(), b"/app/public", cwd_utf8)
            }
            GlobItem::NativePattern(_) => true,
        });
        assert_eq!(
            vfs.glob(
                body,
                cwd,
                glob_flags,
                b"/app/public",
                &mut GlobLimits::new(4096)
            ),
            GlobLookup::Matches { paths, blocked },
            "restricted directories for {raw:?}"
        );
    }
    if raw == "/app/public/[[:bogus:]]" {
        let expected = if glob_flags & (GLOB_NOCHECK | GLOB_ONLYDIR) == GLOB_NOCHECK {
            vec!["/app/public/b]".into()]
        } else {
            Vec::new()
        };
        assert_eq!(result, matches(expected), "unknown class");
    }
    if glob_flags & GLOB_NOCHECK == 0
        && let Some(prefix) = raw.strip_suffix("[[:alnum:]]")
        && prefix.starts_with("/app/public/")
        && !prefix.contains(['[', '\\', '{'])
    {
        // Both sets exclude dots and use the same number of pattern bytes.
        let ranges = format!("{prefix}[0-9A-Za-z]");
        let mut expected = glob(&ranges, glob_flags);
        if let GlobLookup::Matches { paths, .. } = &mut expected
            && let [GlobItem::NativePattern(pattern)] = paths.as_mut_slice()
        {
            assert_eq!(pattern, ranges.as_bytes());
            *pattern = body.to_vec();
        }
        assert_eq!(result, expected, "alnum for {raw:?}");
    }
    if let GlobLookup::Matches { paths, blocked } = result {
        assert!(!blocked);
        if cwd == Some("/app/public") && raw == ".*" {
            let slash = if glob_flags & GLOB_MARK != 0 { "/" } else { "" };
            assert!(paths.contains(&GlobItem::Path(format!(".{slash}"))));
            assert!(paths.contains(&GlobItem::Path(format!("..{slash}"))));
        }
        if glob_flags & GLOB_BRACE != 0 && raw.contains('{') {
            // Compare a flat list of alternatives with separate calls in declaration order.
            if let Some(alternatives) = raw
                .strip_prefix("/app/public/{")
                .and_then(|s| s.strip_suffix('}'))
                && !alternatives.contains(['{', '}', '[', '\\', '/'])
            {
                let mut expected = Vec::new();
                for part in alternatives.split(',') {
                    let name = format!("/app/public/{part}");
                    let GlobLookup::Matches { paths: items, .. } =
                        glob(&name, glob_flags & !GLOB_BRACE)
                    else {
                        unreachable!("a single segment under /app/public stays in the mount");
                    };
                    expected.extend(items);
                }
                assert_eq!(paths, expected, "glob alternatives for {raw:?}");
            }
        } else if glob_flags & GLOB_NOSORT == 0 {
            assert!(
                paths.windows(2).all(|w| w[0] <= w[1]),
                "glob output is not sorted for {raw:?} flags={glob_flags:#x}: {paths:?}"
            );
        }
        for entry in &paths {
            let item = match entry {
                GlobItem::Path(path) => path,
                GlobItem::NativePattern(_) => continue,
            };
            assert!(item.len() < 4096, "path exceeds the PHP limit: {item:?}");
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
