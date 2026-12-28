//! Standalone `rapira pack` executable tests: in-memory VFS, OPcache and JIT, static middleware,
//! `sendFile()`, gRPC embedded descriptors and auth, and `--extract-dir` / `RAPIRA_EXTRACT_DIR`.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use http::Method;
use serde_json::Value;
use tests::grpc::{Conn, ECHO_PATH, HI, Wire};
use tests::{StatusBody, echo_descriptor_set, fixture, poll};

use crate::harness::{
    Spawn, diagnostics, fixture_path, http_get, listen, php_extension, php_version, rapira_bin,
    scratch_dir, stop,
};

const REQ: Duration = Duration::from_secs(10);

fn vfs_supported() -> bool {
    !php_version().starts_with("8.4.")
}

fn run_pack(args: &[&str]) -> std::process::Output {
    Command::new(rapira_bin())
        .arg("pack")
        .args(args)
        .output()
        .expect("run rapira pack")
}

#[test]
fn packed_binary_serves_http_vfs_opcache_static_and_sendfile() {
    let work = scratch_dir();
    let app = work.join("app");
    let host_tmp = work.join("host-tmp");
    fs::create_dir_all(app.join("public/sub")).unwrap();
    fs::create_dir_all(app.join("downloads/sub")).unwrap();
    fs::create_dir_all(app.join("config/packages")).unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir_all(app.join("v1")).unwrap();
    fs::create_dir_all(app.join("v2")).unwrap();
    fs::create_dir_all(host_tmp.join("config")).unwrap();
    let host_tmp = host_tmp.canonicalize().unwrap();

    fs::write(
        app.join("rapira.toml"),
        r#"[http]
listen = "127.0.0.1:0"
middleware = ["static"]

[http.static]
root = "public"

[http.sendfile]
root = "downloads"

[http.pool]
entrypoint = "worker.php"
mode = "dispatcher"
workers = 1
"#,
    )
    .unwrap();

    let opcache_ext = php_extension("opcache.so")
        .map(|p| format!("zend_extension = \"{}\"\n", p.display()))
        .unwrap_or_default();
    // PHP requires a preload user when the server runs as root. https://www.php.net/manual/en/opcache.configuration.php#ini.opcache.preload-user
    // SAFETY: geteuid is a thread-safe read-only syscall.
    let preload_user = if unsafe { libc::geteuid() } == 0 {
        "opcache.preload_user = root\n"
    } else {
        ""
    };
    // A trailing [PATH=...] section verifies global VFS overrides do not fall into that section.
    fs::write(
        app.join("php.ini"),
        format!(
            "{opcache_ext}precision = 7\nopcache.enable = 1\nopcache.validate_timestamps = 1\nopcache.memory_consumption = 64\nopcache.jit = tracing\nopcache.jit_buffer_size = 16M\nopcache.preload = /app/preload.php\n{preload_user}[PATH=/app/admin]\nprecision = 12\n"
        ),
    )
    .unwrap();
    fs::write(
        app.join("preload.php"),
        r#"<?php
declare(strict_types=1);

$out = getenv('RAPIRA_TEST_HOST_DIR');
if (is_string($out) && $out !== '') {
    file_put_contents($out . '/preload.json', json_encode([
        'file_exists' => file_exists('/app/src/helper.php'),
        'realpath' => realpath('/app/downloads/sub/link.bin'),
        'glob' => glob('/app/config/packages/*.yaml'),
        'spl_realpath' => (new SplFileInfo('/app/downloads/sub/link.bin'))->getRealPath(),
        'glob_iter_count' => (new GlobIterator('/app/config/packages/*.yaml'))->count(),
    ], JSON_THROW_ON_ERROR));
}
"#,
    )
    .unwrap();

    fs::write(app.join("public/asset.txt"), "embedded-static-asset").unwrap();
    fs::copy(
        fixture_path("pack/secret.php"),
        app.join("public/sub/secret.php"),
    )
    .unwrap();
    std::os::unix::fs::symlink("asset.txt", app.join("public/in-root.css")).unwrap();
    std::os::unix::fs::symlink("../.env", app.join("public/escape.css")).unwrap();
    std::os::unix::fs::symlink("sub/secret.php", app.join("public/php-link.css")).unwrap();
    std::os::unix::fs::symlink("../config/missing", app.join("public/dangling-out")).unwrap();
    std::os::unix::fs::symlink("sub/missing", app.join("public/dangling-in")).unwrap();
    fs::write(app.join("downloads/report.bin"), "0123456789abcdef").unwrap();
    std::os::unix::fs::symlink("../report.bin", app.join("downloads/sub/link.bin")).unwrap();
    std::os::unix::fs::symlink("../../config/packages", app.join("downloads/sub/link")).unwrap();
    fs::write(app.join("config/packages/a.yaml"), "a: 1\n").unwrap();
    fs::write(app.join("config/packages/b.yml"), "b: 2\n").unwrap();
    fs::write(app.join("config/settings.ini"), "k = \"v\"\n").unwrap();
    fs::write(app.join(".env"), "APP_ENV=prod\n").unwrap();
    fs::copy(fixture_path("pack/helper.php"), app.join("src/helper.php")).unwrap();
    fs::copy(fixture_path("pack/inc.php"), app.join("src/inc.php")).unwrap();
    fs::write(app.join("src/config"), "include path file").unwrap();
    fs::write(app.join("src/café.php"), "").unwrap();
    fs::write(app.join("v1/cfg.php"), "<?php return 'v1';\n").unwrap();
    fs::write(app.join("v2/cfg.php"), "<?php return 'v2';\n").unwrap();
    fs::write(app.join("v2/both.txt"), "from-v2").unwrap();
    fs::write(app.join("both.txt"), "from-cwd").unwrap();
    fs::write(app.join("v2/inc_prio.php"), "<?php return 'from-vfs';\n").unwrap();
    fs::write(host_tmp.join("inc_prio.php"), "<?php return 'from-host';\n").unwrap();
    fs::write(host_tmp.join("outside-obd.txt"), "host-secret").unwrap();
    fs::write(host_tmp.join("asset.txt"), "host-shadow-secret").unwrap();
    fs::write(host_tmp.join("config/asset.txt"), "host include").unwrap();
    fs::copy(fixture_path("pack/vfs-worker.php"), app.join("worker.php")).unwrap();

    let packed_bin = work.join("my-app");
    let out = run_pack(&[
        app.to_str().unwrap(),
        "--output",
        packed_bin.to_str().unwrap(),
        "--php-ini",
        "php.ini",
    ]);
    assert!(
        out.status.success(),
        "rapira pack failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Delete source tree completely to prove zero runtime dependency on source files.
    fs::remove_dir_all(&app).unwrap();

    if !vfs_supported() {
        let out = Command::new(&packed_bin)
            .env_remove("RAPIRA_EXTRACT_DIR")
            .output()
            .expect("run packed binary on PHP 8.4");
        assert!(
            !out.status.success(),
            "in-memory VFS must reject PHP 8.4 builds"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("in-memory VFS requires PHP 8.5 or later"),
            "unexpected stderr on PHP 8.4: {stderr:?}"
        );
        return;
    }

    let run_dir = work.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    fs::copy(
        fixture_path("pack/host-cwd-only.php"),
        run_dir.join("host-cwd-only.php"),
    )
    .unwrap();

    let mut srv = Spawn::packed(&packed_bin, "http")
        .work_dir(&run_dir)
        .env("RAPIRA_TEST_HOST_DIR", host_tmp.to_str().unwrap())
        .spawn();

    // 1. Embedded static asset served directly by Rust StaticFiles middleware.
    let StatusBody { status, body } = http_get(srv.addr, "/asset.txt", REQ).expect("GET asset");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(body, b"embedded-static-asset");

    // 1b. opcache.preload ran with VFS function, glob://, and SPL hooks active.
    let preload_raw = fs::read_to_string(host_tmp.join("preload.json"))
        .unwrap_or_else(|e| panic!("preload.json missing: {e}\n{}", diagnostics(&srv)));
    let preload: Value = serde_json::from_str(&preload_raw).expect("valid preload.json");
    assert_eq!(preload["file_exists"], true, "{preload}");
    assert_eq!(
        preload["realpath"], "/app/downloads/report.bin",
        "{preload}"
    );
    assert_eq!(
        preload["glob"],
        serde_json::json!(["/app/config/packages/a.yaml"]),
        "{preload}"
    );
    assert_eq!(
        preload["spl_realpath"], "/app/downloads/report.bin",
        "{preload}"
    );
    assert_eq!(preload["glob_iter_count"], 1, "{preload}");

    // 2. Default static forbid (.php) and unsafe symlinks route through to PHP; intra-root symlink serves.
    let StatusBody { status, body } =
        http_get(srv.addr, "/in-root.css", REQ).expect("GET in-root.css");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(body, b"embedded-static-asset");

    struct BlockedCase {
        name: &'static str,
        path: &'static str,
    }
    let blocked_cases = [
        BlockedCase {
            name: "forbidden php extension",
            path: "/sub/secret.php",
        },
        BlockedCase {
            name: "symlink escaping static root",
            path: "/escape.css",
        },
        BlockedCase {
            name: "symlink targeting forbidden php file",
            path: "/php-link.css",
        },
    ];
    for case in blocked_cases {
        let StatusBody { status, body } = http_get(srv.addr, case.path, REQ).expect(case.name);
        assert_eq!(status, 200, "{}: {}", case.name, diagnostics(&srv));
        assert_eq!(body, b"routed-to-php", "{}", case.name);
    }

    // 3. Comprehensive VFS, SPL, OPcache, JIT, and embedded php.ini checks.
    let StatusBody { status, body } = http_get(srv.addr, "/vfs", REQ).expect("GET /vfs");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    let v: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|e| panic!("invalid JSON {e}: {}", String::from_utf8_lossy(&body)));

    assert_eq!(v["cwd"], "/app");
    assert_eq!(v["file_exists_hit"], true);
    assert_eq!(v["file_exists_miss"], false);
    assert_eq!(v["is_readable"], true);
    assert_eq!(v["is_writable"], false);
    assert_eq!(v["is_writeable"], false);
    assert_eq!(v["is_file"], true);
    assert_eq!(v["is_dir"], true);
    assert_eq!(v["is_link"], true);
    // SAFETY: getuid and getgid are thread-safe read-only syscalls.
    assert_eq!(v["uid"], unsafe { libc::getuid() });
    assert_eq!(v["gid"], unsafe { libc::getgid() });
    assert_eq!(v["realpath"], "/app/downloads/report.bin");
    assert_eq!(v["readlink"], "../report.bin");
    assert_eq!(v["link_contents"], "0123456789abcdef");
    assert_eq!(v["parse_ini"]["k"], "v");
    assert_eq!(
        v["scandir"],
        serde_json::json!([".", "..", "a.yaml", "b.yml"])
    );
    assert_eq!(
        v["glob_brace"],
        serde_json::json!([
            "/app/config/packages/b.yml",
            "/app/config/packages/*.none",
            "/app/config/packages/a.yaml"
        ])
    );
    assert_eq!(v["glob_invalid"], false);
    assert_eq!(
        v["glob_mixed"],
        serde_json::json!([
            "/app/src/helper.php",
            host_tmp.join("host-inc.txt"),
            "/app/src/inc.php",
            "/app/missing",
            host_tmp.join("missing")
        ])
    );
    assert_eq!(v["glob_long"], false);
    assert_eq!(
        v["glob_depth"],
        serde_json::json!([
            "/app/public/asset.txt",
            format!("{}app/public/asset.txt", "./".repeat(257)),
        ])
    );
    assert_eq!(v["glob_host_depth"], true);
    assert_eq!(v["glob_host_braces"], 8192);
    assert_eq!(
        v["glob_host_contents"],
        serde_json::json!(["embedded-static-asset"])
    );
    assert_eq!(v["glob_mount_name"], serde_json::json!([true, "//app"]));
    assert_eq!(v["literal_paths"], serde_json::json!([false, false]));
    assert_eq!(v["host_write"], true);
    assert_eq!(v["esc_hooks_ok"], true, "{v}");
    assert_eq!(v["spl_parent_no_host_leak"], true, "{v}");
    assert_eq!(v["only_dir_budget_ok"], true, "{v}");
    assert_eq!(v["glob_dotted"], 8192);
    assert_eq!(
        v["glob_parent_limit"].as_array().map(Vec::len),
        Some(4096),
        "got {:?}",
        v["glob_parent_limit"]
    );
    assert_eq!(v["glob_relative_parents"], serde_json::json!([]));
    assert_eq!(v["host_dir"], serde_json::json!([true, host_tmp, host_tmp]));
    assert_eq!(
        v["host_parent_read"],
        serde_json::json!(["host-shadow-secret", "host-shadow-secret"])
    );
    assert_eq!(
        v["host_include"],
        serde_json::json!(host_tmp.join("asset.txt"))
    );
    assert_eq!(v["host_parent_cwd"], "/");
    assert_eq!(
        v["host_missing"],
        format!(
            "SplFileInfo::getSize(): stat failed for /app/..{}/missing",
            host_tmp.display()
        )
    );
    assert_eq!(
        v["glob_relative_limit"],
        serde_json::json!({"accepted": true, "at_limit": [], "wildcard": [], "directory": [], "marked": []})
    );
    assert_eq!(
        v["glob_root"],
        serde_json::json!(["./app/public/asset.txt", "app/public/asset.txt"])
    );
    assert_eq!(
        v["glob_root_contents"],
        serde_json::json!(["embedded-static-asset", "embedded-static-asset"])
    );
    assert_eq!(
        v["glob_bytes"],
        serde_json::json!([
            "/app/src/café.php",
            "/app/src/helper.php",
            "/app/src/café.php"
        ])
    );
    assert_eq!(
        v["glob_return"],
        serde_json::json!([
            "/usr/../app/public/asset.txt",
            "/usr/../app/public/asset.txt"
        ])
    );
    assert_eq!(v["glob_missing_parent"], true);
    assert_eq!(
        v["glob_host_parents"],
        serde_json::json!(["/app/../usr/../app/public/asset.txt"])
    );
    assert_eq!(v["glob_invalid_class"], serde_json::json!([]));
    assert_eq!(
        v["spl_unknown_wrapper"],
        serde_json::json!({"warnings": [], "open": "RuntimeException", "stat": "RuntimeException"})
    );
    assert_eq!(
        v["glob_brace_dot"],
        serde_json::json!(["/app/public/asset.txt/.", "/app/public/asset.txt"])
    );
    assert_eq!(
        v["glob_mount"],
        serde_json::json!(["/app/public/asset.txt", "/app/public/asset.txt"])
    );
    assert_eq!(
        v["glob_parent"],
        serde_json::json!(["/app/public/../../app/config/packages/a.yaml"])
    );
    assert_eq!(v["glob_stream"], serde_json::json!(["b.yml"]));
    assert_eq!(
        v["glob_root_parent"],
        serde_json::json!(["/../app/public/asset.txt"])
    );
    assert_eq!(v["glob_dir_stream"], serde_json::json!([""]));
    assert_eq!(
        v["glob_dir_realpath"],
        serde_json::json!([false, true, "/app/config/packages"])
    );
    assert_eq!(v["glob_mount_parent"], serde_json::json!(["/app/.."]));
    assert_eq!(
        v["glob_dot_parent"],
        serde_json::json!(["/app/config/.", "/app/config/..", "/app/config/.."])
    );
    assert_eq!(
        v["glob_brace_parent"],
        serde_json::json!([
            "/app/downloads/sub/link/../*.ini",
            "/app/config/settings.ini"
        ])
    );
    assert_eq!(
        v["glob_absolute_parent"],
        serde_json::json!(["/app/downloads/sub/link/../settings.ini"])
    );
    assert_eq!(v["glob_expansion_limit"], false);
    assert_eq!(v["glob_mark_limit"], false);
    if !v["spl_archive"].is_null() {
        assert_eq!(v["spl_archive"], "archive entry");
    }
    assert_eq!(v["glob_iter_count"], 1);
    assert_eq!(
        v["glob_iter_items"][0]["pathname"],
        "/app/config/packages/a.yaml"
    );
    assert_eq!(
        v["glob_iter_items"][0]["realpath"],
        "/app/config/packages/a.yaml"
    );
    assert_eq!(v["glob_iter_items"][0]["readable"], true);
    assert_eq!(v["glob_iter_items"][0]["writable"], false);
    assert_eq!(v["glob_iter_items"][0]["is_file"], true);
    assert_eq!(v["glob_iter_items"][0]["size"], 5);
    assert_eq!(
        v["rec_paths"],
        serde_json::json!([
            "/app/config/packages/a.yaml",
            "/app/config/packages/b.yml",
            "/app/config/settings.ini"
        ])
    );
    assert_eq!(v["spl_link_readable"], true);
    assert_eq!(v["spl_link_writable"], false);
    assert_eq!(v["spl_link_realpath"], "/app/downloads/report.bin");
    assert_eq!(v["spl_link_target"], "../report.bin");
    assert_eq!(v["empty_spl_realpath"], "/app", "{v}");
    assert_eq!(v["spl_file_line"], "k = \"v\"");
    let paths = serde_json::json!({
        "pathname": "./downloads/sub/link.bin",
        "path": "./downloads/sub",
        "filename": "link.bin",
        "realpath": "/app/downloads/report.bin"
    });
    assert_eq!(v["spl_ctor"], paths);
    assert_eq!(v["spl_open"], paths);
    assert_eq!(
        v["spl_after_chdir"],
        serde_json::json!({
            "realpath": false,
            "included_path": "/app/src",
            "included_realpath": "/app/src/helper.php"
        })
    );
    assert_eq!(v["spl_dir_error"], "LogicException");
    assert_eq!(v["spl_dir_before_include"], "LogicException");
    assert_eq!(v["spl_host_dir_before_include"], "LogicException");
    assert_eq!(v["spl_host_dir_first"], true);
    assert_eq!(v["spl_host_after_dot"], "host include");
    assert_eq!(
        v["spl_parent_search"],
        serde_json::json!(["embedded-static-asset", "embedded-static-asset"])
    );
    assert_eq!(
        v["separate_paths"],
        serde_json::json!({"helper": "/app/src/helper.php", "asset": "/app/public/asset.txt"})
    );
    assert_eq!(v["spl_root_entry"], "/app/src/helper.php");
    assert_eq!(v["spl_dir_uri"], "/app/config");
    assert_eq!(
        v["spl_dir_read"],
        serde_json::json!({
            "eof_before": false,
            "data": false,
            "eof_after": true,
            "notice": "SplFileObject::fread(): Read of 8192 bytes failed with errno=21 Is a directory"
        })
    );
    assert_eq!(
        v["spl_url_paths"],
        serde_json::json!({
            "realpath": false,
            "included_path": "/app/src",
            "local": false,
            "stream": [false, false, false]
        })
    );
    assert_eq!(
        v["spl_missing_size"],
        "SplFileInfo::getSize(): stat failed for file://localhost/app/missing"
    );
    assert!(
        v["spl_dir_leak"].as_i64().unwrap() < 4096,
        "SPL DirectoryIterator entry checks leaked memory: {v}"
    );
    assert_eq!(v["lock_supported"], true, "{v}");
    assert_eq!(v["lock_sh"], true, "{v}");
    assert_eq!(v["lock_un"], true, "{v}");
    assert_eq!(v["lock_ex"], false, "{v}");
    assert_eq!(v["lock_ex_wouldblock"], 0, "{v}");
    assert_eq!(v["helper"], "from-helper");
    assert_eq!(v["inc"], "from-inc");
    assert_eq!(v["ro_fopen"], true);
    assert_eq!(v["ro_put"], true);
    assert_eq!(v["ro_unlink"], true);
    assert_eq!(v["ro_mkdir"], true);
    assert_eq!(v["ro_rename"], true);
    assert_eq!(v["ro_touch"], true, "{v}");
    assert_eq!(v["ro_chmod"], true, "{v}");
    assert_eq!(v["ro_chown"], true, "{v}");
    assert_eq!(v["ro_lchown"], true, "{v}");
    assert_eq!(v["ro_chgrp"], true, "{v}");
    assert_eq!(v["ro_lchgrp"], true, "{v}");
    assert_eq!(v["ro_symlink_dest"], true, "{v}");
    assert_eq!(v["ro_link_src"], true, "{v}");
    assert_eq!(v["ro_link_dest"], true, "{v}");
    assert_eq!(v["host_symlink_to_vfs"], true, "{v}");
    assert_eq!(v["host_write_ok"], true);
    assert_eq!(v["host_read"], "host-ok");
    assert_eq!(v["chdir_tmp_ok"], true);
    assert_eq!(v["cwd_after_tmp"], true);
    assert_eq!(v["chdir_config_ok"], true);
    assert_eq!(v["cwd_after_config"], "/app/config");
    assert_eq!(v["rel_read_from_config"], "k = \"v\"");
    assert_eq!(v["chdir_back_ok"], true);
    assert_eq!(v["exact_read"], "k = \"v\"");
    assert_eq!(v["feof_after_exact"], false);
    assert_eq!(v["extra_read"], "");
    assert_eq!(v["feof_after_extra"], true);
    assert_eq!(v["seek_beyond_ok"], true);
    assert_eq!(v["seek_beyond_pos"], 100);
    assert_eq!(v["read_beyond_eof"], "");
    assert_eq!(v["seek_neg_rejected"], true);
    assert_eq!(v["seek_pos_after_neg"], 100);
    assert_eq!(v["seek_cur_after_neg"], true);
    assert_eq!(v["host_cwd_include_leaked"], false);
    assert_eq!(v["host_inc_read"], "host-inc-ok");
    assert_eq!(v["host_spl_read"], "host-inc-ok");
    assert_eq!(v["precision"], "7");
    assert_eq!(
        v["opcache_validate_timestamps"], "0",
        "mandatory VFS override must apply globally even after trailing [PATH=...]: {v}"
    );
    assert_eq!(v["chdir_inc_1"], "v1", "{v}");
    assert_eq!(v["chdir_inc_2"], "v2", "{v}");
    assert_eq!(v["use_path_inc_wins"], "from-v2", "{v}");
    assert_eq!(v["inc_host_before_vfs"], "from-host", "{v}");
    assert_eq!(v["inc_empty_host_then_vfs"], "v2", "{v}");
    assert_eq!(v["op_enabled"], true, "OPcache must be enabled: {v}");
    assert_eq!(
        v["op_has_worker"], true,
        "OPcache must cache /app/worker.php: {v}"
    );
    assert_eq!(
        v["op_has_helper"], true,
        "OPcache must cache /app/src/helper.php: {v}"
    );
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            v["jit_supported"], true,
            "OPcache JIT must be built on Linux: {v}"
        );
        assert_eq!(
            v["jit_enabled"], true,
            "OPcache JIT must be active on Linux: {v}"
        );
    }

    // 4. sendFile() slice and relative symlink from VFS.
    let StatusBody { status, body } = http_get(srv.addr, "/sendfile", REQ).expect("GET sendfile");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(body, b"456789");

    let StatusBody { status, body } =
        http_get(srv.addr, "/sendfile-rel", REQ).expect("GET sendfile-rel");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(body, b"0123456789abcdef");

    let StatusBody { status, body } =
        http_get(srv.addr, "/sendfile-root-cwd", REQ).expect("GET sendfile-root-cwd");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    assert_eq!(body, b"0123456789abcdef");

    let StatusBody { status, body } =
        http_get(srv.addr, "/sendfile-file-scheme", REQ).expect("GET sendfile-file-scheme");
    assert_eq!(status, 404, "{}", diagnostics(&srv));
    assert_eq!(body, b"rejected-file-scheme");

    // 5. open_basedir enforcement in VFS dir_opener, glob(), and GlobIterator.
    let StatusBody { status, body } =
        http_get(srv.addr, "/open-basedir", REQ).expect("GET /open-basedir");
    assert_eq!(status, 200, "{}", diagnostics(&srv));
    let obd: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|e| panic!("invalid JSON {e}: {}", String::from_utf8_lossy(&body)));
    assert_eq!(obd["root_allows_vfs"], true, "{obd}");
    assert_eq!(obd["rel_is_file"], true, "{obd}");
    assert_eq!(obd["rel_filesize"], 21, "{obd}");
    assert_eq!(obd["rel_is_dir"], true, "{obd}");
    assert_eq!(obd["rel_stat_size"], 21, "{obd}");
    assert_eq!(obd["rel_copy_ok"], true, "{obd}");
    assert_eq!(obd["rel_spl_is_file"], true, "{obd}");
    assert_eq!(obd["rel_spl_size"], 21, "{obd}");
    assert_eq!(obd["rel_spl_fileobj"], "embedded-static-asset", "{obd}");
    assert_eq!(obd["rel_linkinfo_ok"], true, "{obd}");
    assert_eq!(obd["blocked_is_file"], true, "{obd}");
    assert_eq!(obd["blocked_copy_src"], true, "{obd}");
    assert_eq!(obd["blocked_linkinfo"], true, "{obd}");
    assert_eq!(obd["blocked_spl_fileobj"], true, "{obd}");
    assert_eq!(obd["blocked_url"], true, "{obd}");
    assert_eq!(obd["rel_open_file"], "embedded-static-asset");
    assert_eq!(obd["local_url"], "/app/public/asset.txt");
    assert_eq!(obd["blocked_readable"], true);
    assert_eq!(obd["host_stat"], serde_json::json!([true, true, true]));
    assert_eq!(obd["inc_wrapper_called"], true, "{obd}");
    assert_eq!(obd["inc_wrapper_leaked"], false, "{obd}");
    assert_eq!(obd["blocked_scandir"], true, "{obd}");
    assert_eq!(obd["allowed_scandir"], true, "{obd}");
    assert_eq!(obd["blocked_glob"], true, "{obd}");
    assert_eq!(obd["blocked_fallback"], false, "{obd}");
    assert_eq!(
        obd["allowed_glob"],
        serde_json::json!(["/app/public/asset.txt"]),
        "{obd}"
    );
    assert_eq!(obd["blocked_glob_iter"], 0, "{obd}");
    assert_eq!(obd["allowed_glob_iter"], 1, "{obd}");
    assert_eq!(obd["blocked_readlink"], true, "{obd}");
    assert_eq!(obd["blocked_spl_realpath"], true, "{obd}");
    assert_eq!(obd["dangling_out_readlink"], true, "{obd}");
    assert_eq!(obd["dangling_out_lstat"], true, "{obd}");
    assert_eq!(obd["dangling_out_is_link"], true, "{obd}");
    assert_eq!(obd["dangling_out_filetype"], true, "{obd}");
    assert_eq!(obd["dangling_out_stat"], true, "{obd}");
    assert_eq!(obd["dangling_in_readlink"], "sub/missing", "{obd}");
    assert_eq!(obd["dangling_in_is_link"], true, "{obd}");
    assert_eq!(obd["dangling_in_filetype"], "link", "{obd}");
    assert_eq!(obd["dangling_in_lstat"], true, "{obd}");
    assert_eq!(obd["dangling_in_stat"], true, "{obd}");
    assert_eq!(obd["missing_fopen_obd"], true, "{obd}");
    assert_eq!(obd["missing_opendir_obd"], true, "{obd}");
    assert_eq!(obd["shadow_line"], "embedded-static-asset", "{obd}");
    assert_eq!(obd["shadow_pathname"], "asset.txt", "{obd}");
    assert_eq!(obd["file_wrapper_called"], true, "{obd}");
    assert_eq!(obd["file_wrapper_leaked"], false, "{obd}");
    assert_eq!(obd["wrapper_readable"], false);

    srv.stop();
    drop(srv);

    // 6. Relative open_basedir='.' must not widen to host '/' when virtual cwd is /app.
    let mut srv_dot = Spawn::packed(&packed_bin, "http")
        .work_dir(&run_dir)
        .env("RAPIRA_TEST_HOST_DIR", host_tmp.to_str().unwrap())
        .spawn();
    let StatusBody { status, body } =
        http_get(srv_dot.addr, "/open-basedir-dot", REQ).expect("GET /open-basedir-dot");
    assert_eq!(status, 200, "{}", diagnostics(&srv_dot));
    let dot_obd: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|e| panic!("invalid JSON {e}: {}", String::from_utf8_lossy(&body)));
    assert_eq!(dot_obd["dot_set"], true, "{dot_obd}");
    assert_eq!(dot_obd["dot_leaked"], false, "{dot_obd}");
    srv_dot.stop();
}

#[test]
fn packed_binary_extract_dir_flag_and_env_are_idempotent() {
    let work = scratch_dir();
    let app = work.join("app");
    fs::create_dir_all(&app).unwrap();

    fs::write(
        app.join("rapira.toml"),
        "[http]\nlisten = \"127.0.0.1:0\"\n[http.pool]\nentrypoint = \"worker.php\"\nmode = \"dispatcher\"\nworkers = 1\n",
    )
    .unwrap();
    fs::write(app.join("php.ini"), "precision = 6\nopcache.enable = 0\n").unwrap();
    fs::write(app.join("unused.txt"), "original").unwrap();
    fs::copy(
        fixture_path("pack/extract-worker.php"),
        app.join("worker.php"),
    )
    .unwrap();

    let packed_bin = work.join("extract-app");
    let out = run_pack(&[
        app.to_str().unwrap(),
        "--output",
        packed_bin.to_str().unwrap(),
        "--php-ini",
        "php.ini",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::remove_dir_all(&app).unwrap();

    let extract_dir = work.join("extracted");
    let expected_parent = fs::canonicalize(&work)
        .unwrap_or_else(|_| work.to_path_buf())
        .join("extracted");
    let phprc_dir = work.join("phprc");
    fs::create_dir_all(&phprc_dir).unwrap();
    fs::write(
        phprc_dir.join("php.ini"),
        "precision = 9\nopcache.enable = 0\n",
    )
    .unwrap();

    // Run once with --extract-dir, then with RAPIRA_EXTRACT_DIR and PHPRC override.
    let mut first_dir: Option<PathBuf> = None;
    for run in 0..2 {
        let mut srv = if run == 0 {
            Spawn::packed(&packed_bin, "http")
                .args(["--extract-dir", extract_dir.to_str().unwrap()])
                .spawn()
        } else {
            Spawn::packed(&packed_bin, "http")
                .env("RAPIRA_EXTRACT_DIR", extract_dir.to_str().unwrap())
                .env("PHPRC", phprc_dir.to_str().unwrap())
                .env("PHP_INI_SCAN_DIR", "")
                .spawn()
        };
        let StatusBody { status, body } = http_get(srv.addr, "/", REQ).expect("GET /");
        assert_eq!(status, 200, "run {run}: {}", diagnostics(&srv));
        let v: Value = serde_json::from_slice(&body).unwrap();
        let dir = PathBuf::from(v["dir"].as_str().unwrap());
        assert_eq!(
            dir.parent(),
            Some(expected_parent.as_path()),
            "run {run}: {v}"
        );
        assert_eq!(v["writable"], true, "run {run}");
        let want_precision = if run == 0 { "6" } else { "9" };
        assert_eq!(v["precision"], want_precision, "run {run}: {v}");
        srv.stop();

        if run == 0 {
            assert_eq!(
                fs::read_to_string(dir.join("unused.txt")).unwrap(),
                "original",
                "first launch must extract unused.txt with original content"
            );
            fs::write(dir.join("unused.txt"), "sentinel").unwrap();
            first_dir = Some(dir);
        } else {
            assert_eq!(
                Some(&dir),
                first_dir.as_ref(),
                "second launch must reuse the same content-addressed directory"
            );
            assert_eq!(
                fs::read_to_string(dir.join("unused.txt")).unwrap(),
                "sentinel",
                "second launch must reuse extracted files without rewriting them"
            );
        }
    }

    // Packing a newer version into the same --extract-dir creates a separate hash directory.
    let app_v2 = work.join("app-v2");
    fs::create_dir_all(&app_v2).unwrap();
    fs::write(
        app_v2.join("rapira.toml"),
        "[http]\nlisten = \"127.0.0.1:0\"\n[http.pool]\nentrypoint = \"worker.php\"\nmode = \"dispatcher\"\nworkers = 1\n",
    )
    .unwrap();
    fs::copy(
        fixture_path("pack/extract-v2-worker.php"),
        app_v2.join("worker.php"),
    )
    .unwrap();
    let packed_v2 = work.join("extract-app-v2");
    let out_v2 = run_pack(&[
        app_v2.to_str().unwrap(),
        "--output",
        packed_v2.to_str().unwrap(),
    ]);
    assert!(
        out_v2.status.success(),
        "{}",
        String::from_utf8_lossy(&out_v2.stderr)
    );
    fs::remove_dir_all(&app_v2).unwrap();

    let mut srv_v2 = Spawn::packed(&packed_v2, "http")
        .args(["--extract-dir", extract_dir.to_str().unwrap()])
        .spawn();
    let StatusBody { status, body } = http_get(srv_v2.addr, "/", REQ).expect("GET / v2");
    assert_eq!(status, 200, "v2: {}", diagnostics(&srv_v2));
    let v2: Value = serde_json::from_slice(&body).unwrap();
    let dir_v2 = PathBuf::from(v2["dir"].as_str().unwrap());
    assert_eq!(dir_v2.parent(), Some(expected_parent.as_path()));
    assert_ne!(Some(&dir_v2), first_dir.as_ref());
    assert_eq!(v2["has_old_file"], false);
    srv_v2.stop();
}

#[tokio::test]
async fn packed_binary_serves_grpc_with_embedded_descriptor_and_auth() {
    let work = scratch_dir();
    let app = work.join("app");
    fs::create_dir_all(&app).unwrap();

    fs::copy(echo_descriptor_set(), app.join("echo.binpb")).unwrap();
    fs::copy(fixture("grpc/wire-worker.php"), app.join("worker.php")).unwrap();
    fs::write(app.join("tokens.txt"), "embedded-secret-token\n").unwrap();
    fs::write(
        app.join("rapira.toml"),
        r#"[grpc]
listen = "127.0.0.1:0"
descriptor_set = "echo.binpb"
interceptors = ["auth"]

[grpc.auth]
tokens_file = "tokens.txt"

[grpc.pool]
entrypoint = "worker.php"
workers = 1
"#,
    )
    .unwrap();

    let packed_bin = work.join("grpc-app");
    let out = run_pack(&[
        app.to_str().unwrap(),
        "--output",
        packed_bin.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::remove_dir_all(&app).unwrap();

    let extract_dir = work.join("grpc-extracted");
    let srv = if vfs_supported() {
        Spawn::packed(&packed_bin, "grpc").spawn()
    } else {
        Spawn::packed(&packed_bin, "grpc")
            .args(["--extract-dir", extract_dir.to_str().unwrap()])
            .spawn()
    };
    let grpc_addr = listen(&srv);

    let unauth = tokio::time::timeout(REQ, async {
        let mut conn = Conn::open(&grpc_addr, Wire::Http1).await.expect("connect");
        conn.send(
            Method::POST,
            ECHO_PATH,
            &[("content-type", "application/proto")],
            HI,
        )
        .await
        .expect("unauth request")
    })
    .await
    .expect("unauth RPC timed out");
    assert_eq!(unauth.status, 401, "{unauth:?}");

    let ok = tokio::time::timeout(REQ, async {
        let mut conn = Conn::open(&grpc_addr, Wire::Http1).await.expect("connect");
        conn.send(
            Method::POST,
            ECHO_PATH,
            &[
                ("content-type", "application/proto"),
                ("authorization", "Bearer embedded-secret-token"),
            ],
            HI,
        )
        .await
        .expect("auth request")
    })
    .await
    .expect("auth RPC timed out");
    assert_eq!(ok.status, 200, "{ok:?}");
    assert_eq!(ok.body.as_ref(), HI, "{ok:?}");

    let _srv = stop(srv).await;
}

#[test]
fn pack_cli_rejects_invalid_inputs_and_repacking() {
    let work = scratch_dir();

    let valid_app = work.join("valid");
    fs::create_dir_all(&valid_app).unwrap();
    fs::write(
        valid_app.join("rapira.toml"),
        "[http.pool]\nentrypoint = \"worker.php\"\n",
    )
    .unwrap();
    fs::copy(
        fixture_path("pack/noop-worker.php"),
        valid_app.join("worker.php"),
    )
    .unwrap();
    let packed_bin = work.join("already-packed");
    let out = run_pack(&[
        valid_app.to_str().unwrap(),
        "--output",
        packed_bin.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let empty_app = work.join("empty");
    fs::create_dir_all(&empty_app).unwrap();
    let no_plugin_app = work.join("no-plugin");
    fs::create_dir_all(&no_plugin_app).unwrap();
    fs::write(
        no_plugin_app.join("rapira.toml"),
        "[log]\nlevel = \"info\"\n",
    )
    .unwrap();

    struct Case {
        name: &'static str,
        bin: PathBuf,
        args: Vec<String>,
        want_err: &'static str,
    }
    let cases = [
        Case {
            name: "missing rapira.toml",
            bin: rapira_bin(),
            args: vec![
                "pack".into(),
                empty_app.display().to_string(),
                "--output".into(),
                work.join("out1").display().to_string(),
            ],
            want_err: "reading config file",
        },
        Case {
            name: "config without plugin",
            bin: rapira_bin(),
            args: vec![
                "pack".into(),
                no_plugin_app.display().to_string(),
                "--output".into(),
                work.join("out2").display().to_string(),
            ],
            want_err: "no plugin configured",
        },
        Case {
            name: "missing php.ini file",
            bin: rapira_bin(),
            args: vec![
                "pack".into(),
                valid_app.display().to_string(),
                "--output".into(),
                work.join("out3").display().to_string(),
                "--php-ini".into(),
                "absent.ini".into(),
            ],
            want_err: "does not exist",
        },
        Case {
            name: "extract-dir without embedded bundle",
            bin: rapira_bin(),
            args: vec![
                "--extract-dir".into(),
                work.join("ext").display().to_string(),
            ],
            want_err: "--extract-dir requires an embedded application bundle",
        },
        Case {
            name: "extract-dir combined with serve",
            bin: rapira_bin(),
            args: vec![
                "--extract-dir".into(),
                work.join("ext").display().to_string(),
                "serve".into(),
                valid_app.join("rapira.toml").display().to_string(),
            ],
            want_err: "--extract-dir applies only when running an embedded bundle",
        },
        Case {
            name: "extract-dir combined with pack",
            bin: rapira_bin(),
            args: vec![
                "--extract-dir".into(),
                work.join("ext").display().to_string(),
                "pack".into(),
                valid_app.display().to_string(),
                "--output".into(),
                work.join("out6").display().to_string(),
            ],
            want_err: "--extract-dir cannot be combined with `pack`",
        },
        Case {
            name: "repacking an already packed binary without --base",
            bin: packed_bin.clone(),
            args: vec![
                "pack".into(),
                valid_app.display().to_string(),
                "--output".into(),
                work.join("out4").display().to_string(),
            ],
            want_err: "already contains an embedded bundle",
        },
        Case {
            name: "repacking with --base pointing to an already packed binary",
            bin: rapira_bin(),
            args: vec![
                "pack".into(),
                valid_app.display().to_string(),
                "--base".into(),
                packed_bin.display().to_string(),
                "--output".into(),
                work.join("out5").display().to_string(),
            ],
            want_err: "already contains an embedded bundle",
        },
    ];

    for case in cases {
        let out = Command::new(&case.bin)
            .args(&case.args)
            .output()
            .unwrap_or_else(|e| panic!("{}: {e}", case.name));
        assert!(!out.status.success(), "{}: expected failure", case.name);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(case.want_err),
            "{}: expected {:?} in {stderr:?}",
            case.name,
            case.want_err
        );
    }
}

#[test]
fn pack_cli_terminates_on_sigterm() {
    let work = scratch_dir();
    let app = work.join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("rapira.toml"),
        "[http.pool]\nentrypoint = \"worker.php\"\n",
    )
    .unwrap();
    fs::copy(fixture_path("pack/noop-worker.php"), app.join("worker.php")).unwrap();

    // A FIFO with no writer blocks `fs::read(&base_path)` until a signal interrupts it.
    let fifo = work.join("base.fifo");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_fifo` is a NUL-terminated path for `mkfifo`.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let mut child = Command::new(rapira_bin())
        .args([
            "pack",
            app.to_str().unwrap(),
            "--base",
            fifo.to_str().unwrap(),
            "--output",
            work.join("out").to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn rapira pack");

    std::thread::sleep(Duration::from_millis(150));
    assert!(
        child.try_wait().unwrap().is_none(),
        "rapira pack exited before SIGTERM"
    );

    // SAFETY: `child.id()` is the live child process pid.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );

    let status = poll(Duration::from_secs(2), || child.try_wait().unwrap()).unwrap_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("rapira pack ignored SIGTERM");
    });

    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "expected SIGTERM termination, got {status:?}"
    );
}

#[test]
fn packed_binary_blocks_non_utf8_app_escape_and_keeps_symlink_file_url_literal() {
    if !vfs_supported() {
        return;
    }
    let work = scratch_dir();
    let app = work.join("app");
    let host_tmp = work.join("host-tmp");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(&host_tmp).unwrap();
    let host_tmp = host_tmp.canonicalize().unwrap();

    fs::write(
        app.join("rapira.toml"),
        "[http]\nlisten = \"127.0.0.1:0\"\n[http.pool]\nentrypoint = \"worker.php\"\nmode = \"dispatcher\"\nworkers = 1\n",
    )
    .unwrap();
    fs::write(
        app.join("worker.php"),
        r#"<?php
declare(strict_types=1);

$hostTmp = getenv('RAPIRA_TEST_HOST_DIR');
$d = \Rapira\get_dispatcher();
try {
    while (true) {
        $ex = $d->receive();
        $err = static function (callable $fn): array {
            $msg = '';
            set_error_handler(static function (int $no, string $str) use (&$msg): bool {
                $msg = $str;
                return true;
            });
            try {
                $ok = $fn();
            } finally {
                restore_error_handler();
            }
            return ['ok' => $ok, 'err' => $msg];
        };

        $nonUtf8Write = $err(static fn () => fopen("/app/\xff", 'wb'));
        $nonUtf8FileUrlWrite = $err(static fn () => fopen("file:///app/\xff", 'wb'));
        $nonUtf8Unlink = $err(static fn () => unlink("/app/\xff"));
        $nonUtf8Read = $err(static fn () => fopen("/app/\xff", 'rb'));
        $nonUtf8Exists = file_exists("/app/\xff");

        // Under virtual cwd /app, literal scheme-prefixed paths stay under /app and fail with EROFS
        // even when a matching directory exists in the host working directory.
        $symlinkVcwdScheme = $err(static fn () => symlink('x', 'a://bar'));
        $linkVcwdScheme = $err(static fn () => link($hostTmp . '/payload', 'a://bar'));
        $symlinkVcwdFileUrl = $err(static fn () => symlink('x', 'file:///app/foo'));

        // Switch to a host cwd with scheme-named directories.
        $chdirHost = chdir($hostTmp);
        $depth = count(array_filter(explode('/', $hostTmp), static fn (string $s): bool => $s !== ''));
        $up = str_repeat('../', $depth + 1);

        // Literal file:// host paths that do not exist still produce No such file or directory.
        $symlinkFileUrl = $err(static fn () => symlink('x', 'file:///app/foo'));
        $linkFileUrl = $err(static fn () => link('file:///app/worker.php', $hostTmp . '/hardlink'));

        // Literal scheme-prefixed paths traversing via .. into /app must fail with EROFS.
        $symlinkSchemeEscape = $err(static fn () => symlink('/etc/passwd', 'a://' . $up . 'app/evil'));
        $linkSchemeEscapeDst = $err(static fn () => link($hostTmp . '/payload', 'a://' . $up . 'app/evil'));
        $linkSchemeEscapeSrc = $err(static fn () => link('a://' . $up . 'app/worker.php', $hostTmp . '/stolen'));
        $symlinkFileSchemeEscape = $err(static fn () => symlink('/etc/passwd', 'file://' . $up . 'app/evil'));

        // open_basedir with a non-UTF-8 host entry must still allow /app entries.
        ini_set('open_basedir', "/tmp/\xff:/app");
        $obdAllowsApp = file_exists('/app/worker.php');

        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode([
            'non_utf8_write' => $nonUtf8Write,
            'non_utf8_file_url_write' => $nonUtf8FileUrlWrite,
            'non_utf8_unlink' => $nonUtf8Unlink,
            'non_utf8_read' => $nonUtf8Read,
            'non_utf8_exists' => $nonUtf8Exists,
            'obd_allows_app' => $obdAllowsApp,
            'chdir_host' => $chdirHost,
            'symlink_vcwd_scheme' => $symlinkVcwdScheme,
            'link_vcwd_scheme' => $linkVcwdScheme,
            'symlink_vcwd_file_url' => $symlinkVcwdFileUrl,
            'symlink_file_url' => $symlinkFileUrl,
            'link_file_url' => $linkFileUrl,
            'symlink_scheme_escape' => $symlinkSchemeEscape,
            'link_scheme_escape_dst' => $linkSchemeEscapeDst,
            'link_scheme_escape_src' => $linkSchemeEscapeSrc,
            'symlink_file_scheme_escape' => $symlinkFileSchemeEscape,
        ], JSON_THROW_ON_ERROR));
    }
} catch (\Rapira\Exception\ClosedException) {
}
"#,
    )
    .unwrap();

    let packed = work.join("packed-vfs-safety");
    let out = run_pack(&[app.to_str().unwrap(), "--output", packed.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "pack failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let run_dir = work.join("run");
    fs::create_dir_all(run_dir.join("a:")).unwrap();
    fs::create_dir_all(host_tmp.join("a:")).unwrap();
    fs::create_dir_all(host_tmp.join("file:")).unwrap();
    fs::write(host_tmp.join("payload"), b"payload").unwrap();
    let mut srv = Spawn::packed(&packed, "http")
        .work_dir(&run_dir)
        .env("RAPIRA_TEST_HOST_DIR", host_tmp.to_str().unwrap())
        .spawn();

    let StatusBody { status, body } = http_get(srv.addr, "/", REQ)
        .unwrap_or_else(|e| panic!("GET /: {e}\n{}", diagnostics(&srv)));
    srv.stop();

    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).expect("JSON response");

    assert_eq!(v["non_utf8_write"]["ok"], false, "{v}");
    assert!(
        v["non_utf8_write"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("Read-only file system"),
        "non-UTF-8 write under /app must fail with EROFS, got {v}"
    );
    assert_eq!(v["non_utf8_file_url_write"]["ok"], false, "{v}");
    assert!(
        v["non_utf8_file_url_write"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("Read-only file system"),
        "non-UTF-8 file:// write under /app must fail with EROFS, got {v}"
    );
    assert_eq!(v["non_utf8_unlink"]["ok"], false, "{v}");
    assert!(
        v["non_utf8_unlink"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("Read-only file system"),
        "non-UTF-8 unlink under /app must fail with EROFS, got {v}"
    );
    assert_eq!(v["non_utf8_read"]["ok"], false, "{v}");
    assert_eq!(v["non_utf8_exists"], false, "{v}");
    assert_eq!(
        v["obd_allows_app"], true,
        "non-UTF-8 host entry in open_basedir must not break /app access: {v}"
    );
    assert_eq!(v["chdir_host"], true, "{v}");

    for key in [
        "symlink_vcwd_scheme",
        "link_vcwd_scheme",
        "symlink_vcwd_file_url",
        "symlink_scheme_escape",
        "link_scheme_escape_dst",
        "link_scheme_escape_src",
        "symlink_file_scheme_escape",
    ] {
        assert_eq!(v[key]["ok"], false, "{key}: {v}");
        assert!(
            v[key]["err"]
                .as_str()
                .unwrap_or("")
                .contains("Read-only file system"),
            "{key} must fail with EROFS, got {v}"
        );
    }
    assert!(
        fs::symlink_metadata(run_dir.join("a:/bar")).is_err(),
        "virtual cwd /app must not leak symlink or link into host run_dir/a:/bar"
    );

    assert_eq!(v["symlink_file_url"]["ok"], false, "{v}");
    assert!(
        v["symlink_file_url"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("No such file or directory"),
        "symlink() with literal file:// host path must fail with ENOENT, got {v}"
    );
    assert_eq!(v["link_file_url"]["ok"], false, "{v}");
    assert!(
        v["link_file_url"]["err"]
            .as_str()
            .unwrap_or("")
            .contains("No such file or directory"),
        "link() with literal file:// host path must fail with ENOENT, got {v}"
    );
}

#[test]
fn packed_binary_opcache_fast_path_host_parent_resolution_and_dir_metadata() {
    if !vfs_supported() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, UNIX_EPOCH};

    let work = scratch_dir();
    let app = work.join("app");
    let host_tmp = work.join("host-tmp");
    fs::create_dir_all(app.join("v1")).unwrap();
    fs::create_dir_all(app.join("v2/v2_dir")).unwrap();
    fs::create_dir_all(app.join("public")).unwrap();
    fs::create_dir_all(app.join("restricted_dir")).unwrap();
    fs::create_dir_all(app.join("readonly_dir/sub")).unwrap();
    fs::create_dir_all(host_tmp.join("nested/deep")).unwrap();
    fs::create_dir_all(host_tmp.join("file:/example.com")).unwrap();
    fs::create_dir_all(host_tmp.join("plain-glob/sub")).unwrap();
    for i in 0..65 {
        let dir = host_tmp.join(format!("fanout/d{i:02}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f"), "x").unwrap();
    }
    let host_tmp = host_tmp.canonicalize().unwrap();
    fs::write(
        host_tmp.join("host_only.php"),
        "<?php return 'host-only';\n",
    )
    .unwrap();
    fs::write(host_tmp.join("v2_dir"), "<?php return 'host-dir-file';\n").unwrap();
    fs::write(host_tmp.join("plain-glob/a.php"), "<?php\n").unwrap();
    fs::write(host_tmp.join("plain-glob/b.txt"), "x\n").unwrap();
    fs::write(host_tmp.join("plain-glob/.env"), "k=v\n").unwrap();
    fs::write(host_tmp.join("plain-glob/.htaccess"), "deny\n").unwrap();

    // Set specific directory mode and mtime to test extract_to_dir preservation.
    let dir_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_123);
    fs::write(app.join("restricted_dir/item.txt"), "ok").unwrap();
    fs::write(app.join("readonly_dir/sub/item.txt"), "ro").unwrap();
    fs::File::open(app.join("restricted_dir"))
        .unwrap()
        .set_modified(dir_mtime)
        .unwrap();
    fs::set_permissions(
        app.join("restricted_dir"),
        fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    fs::set_permissions(
        app.join("readonly_dir/sub"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    fs::set_permissions(app.join("readonly_dir"), fs::Permissions::from_mode(0o555)).unwrap();

    fs::write(
        app.join("rapira.toml"),
        "[http]\nlisten = \"127.0.0.1:0\"\n[http.pool]\nentrypoint = \"worker.php\"\nmode = \"dispatcher\"\nworkers = 1\n",
    )
    .unwrap();
    let opcache_ext = php_extension("opcache.so")
        .map(|p| format!("zend_extension = \"{}\"\n", p.display()))
        .unwrap_or_default();
    fs::write(
        app.join("php.ini"),
        format!("{opcache_ext}opcache.enable = 1\nopcache.memory_consumption = 64\n"),
    )
    .unwrap();
    fs::write(app.join("v1/cfg.php"), "<?php return 'v1';\n").unwrap();
    fs::write(app.join("v2/cfg.php"), "<?php return 'v2';\n").unwrap();
    fs::write(app.join("v1/once.php"), "<?php return 'once-v1';\n").unwrap();
    fs::write(app.join("v2/once.php"), "<?php return 'once-v2';\n").unwrap();
    fs::write(app.join("v1/fresh.php"), "<?php return 'fresh-v1';\n").unwrap();
    fs::write(app.join("v2/fresh.php"), "<?php return 'fresh-v2';\n").unwrap();
    fs::write(app.join("public/inc.php"), "<?php return 'abs-inc';\n").unwrap();
    std::os::unix::fs::symlink("../v1/cfg.php", app.join("public/escape-link.php")).unwrap();

    // Host symlink whose parent is host_tmp/nested (not host_tmp or /).
    std::os::unix::fs::symlink(host_tmp.join("nested/deep"), host_tmp.join("deep-link")).unwrap();

    fs::write(
        app.join("worker.php"),
        r#"<?php
declare(strict_types=1);

final class ProbeFileWrapper {
    public static int $opens = 0;
    public $context;
    public function stream_open(string $path, string $mode, int $options, ?string &$opened): bool {
        self::$opens++;
        return false;
    }
    public function url_stat(string $path, int $flags): array|false {
        self::$opens++;
        return false;
    }
}

final class ThrowingIncludeWrapper {
    public $context;
    public function url_stat(string $path, int $flags): array|false {
        throw new \RuntimeException('wrapper-boom');
    }
}

final class StatIncludeWrapper {
    public $context;
    public function url_stat(string $path, int $flags): array|false {
        return str_ends_with($path, '/foo.php') ? ['mode' => 0100644, 'size' => 1] : false;
    }
}

$hostTmp = getenv('RAPIRA_TEST_HOST_DIR');
$d = \Rapira\get_dispatcher();
try {
    while (true) {
        $ex = $d->receive();

        // 1. opcache.revalidate_path stays at PHP default 0, virtual chdir relative includes stay isolated,
        // and cached absolute includes hit OPcache without calling the file stream wrapper.
        $revalidatePath = ini_get('opcache.revalidate_path');
        $absFirst = include '/app/public/inc.php';
        $absOnceFirst = include_once '/app/public/inc.php';

        chdir('/app/v1');
        $relV1 = include 'cfg.php';
        $relOnceV1 = include_once 'once.php';
        chdir('/app/v2');
        $relV2 = include 'cfg.php';
        $relOnceV2 = include_once 'once.php';
        chdir('/app/v1');
        $relV1Again = include 'cfg.php';
        chdir('/app');

        // 1b. include_once across virtual chdir() when include_path omits '.' must not collide in OPcache.
        $savedInc = get_include_path();
        set_include_path('/app/public');
        chdir('/app/v1');
        $freshV1 = include_once 'fresh.php';
        $freshV1Again = include_once 'fresh.php';
        chdir('/app/v2');
        $freshV2 = include_once 'fresh.php';
        $freshV2Again = include_once 'fresh.php';
        chdir('/app');

        // 1c. A throwing stream wrapper in include_path must abort include before calling OPcache.
        stream_wrapper_register('rapirathrow', ThrowingIncludeWrapper::class);
        set_include_path('rapirathrow://dir');
        chdir('/app/v1');
        $hitsBeforeThrow = opcache_get_status(false)['opcache_statistics']['hits'] ?? -1;
        $wrapperThrow = 'no-exception';
        try {
            $wrapperThrow = 'returned:' . (string) (include 'cfg.php');
        } catch (\RuntimeException $e) {
            $wrapperThrow = 'caught:' . $e->getMessage();
        } finally {
            set_include_path($savedInc);
            stream_wrapper_unregister('rapirathrow');
            chdir('/app');
        }
        $hitsAfterThrow = opcache_get_status(false)['opcache_statistics']['hits'] ?? -1;
        $wrapperThrowHitDelta = $hitsAfterThrow - $hitsBeforeThrow;

        // 1d. Unresolved relative VFS includes must not hit a previously cached host file in OPcache.
        $realHostTmp = (string) realpath($hostTmp);
        chdir($realHostTmp);
        $hostOnlyCached = include 'host_only.php';
        $hostDirCached = include 'v2_dir';
        set_include_path('/app/public');
        chdir('/app/v2');
        $vfsMissingInclude = @include 'host_only.php';
        $vfsDirInclude = @include 'v2_dir';
        set_include_path($savedInc);
        chdir('/app');

        // 1e. stream_resolve_include_path() must return the stream URL for wrapper include_path entries.
        stream_wrapper_register('rapirastat', StatIncludeWrapper::class);
        set_include_path('rapirastat://dir');
        $wrapperResolved = stream_resolve_include_path('foo.php');
        set_include_path($savedInc);
        stream_wrapper_unregister('rapirastat');

        ProbeFileWrapper::$opens = 0;
        stream_wrapper_unregister('file');
        stream_wrapper_register('file', ProbeFileWrapper::class);
        try {
            $absCached = include '/app/public/inc.php';
            $absOnceCached = include_once '/app/public/inc.php';
        } finally {
            stream_wrapper_restore('file');
        }
        $absFastPathOpens = ProbeFileWrapper::$opens;

        // 2. Host missing-parent and symlink-parent traversal into /app must match POSIX and glob(),
        // and write/mutate calls landing lexically under /app must fail with EROFS, never reach host /app.
        $missing = '/rapira-no-such-dir-' . getmypid() . '/../app/worker.php';
        $missingFromApp = '/app/../rapira-no-such-dir-' . getmypid() . '/../app/worker.php';
        $roErr = static function (callable $fn): string {
            error_clear_last();
            $ok = $fn();
            $msg = (string) (error_get_last()['message'] ?? '');
            return $ok === false ? $msg : 'UNEXPECTED_OK';
        };
        $missingChecks = [
            'file_exists' => file_exists($missing),
            'realpath' => realpath($missing),
            'stat' => @stat($missing) !== false,
            'fopen' => @fopen($missing, 'rb') !== false,
            'glob' => glob($missing),
            'from_app_exists' => file_exists($missingFromApp),
            'from_app_realpath' => realpath($missingFromApp),
            'fopen_write_err' => $roErr(static fn (): bool => @fopen('/rapira-no-such-dir-' . getmypid() . '/../app/pwn.txt', 'wb') !== false),
            'from_app_write_err' => $roErr(static fn (): bool => @fopen('/app/../rapira-no-such-dir-' . getmypid() . '/../app/pwn.txt', 'wb') !== false),
            'mkdir_err' => $roErr(static fn (): bool => @mkdir('/rapira-no-such-dir-' . getmypid() . '/../app/newdir')),
            'unlink_err' => $roErr(static fn (): bool => @unlink($missing)),
        ];

        $validHostParent = [
            'exists' => file_exists('/usr/../app/worker.php'),
            'realpath' => realpath('/usr/../app/worker.php'),
            'from_app_exists' => file_exists('/app/../usr/../app/worker.php'),
            'from_app_realpath' => realpath('/app/../usr/../app/worker.php'),
        ];

        // Host symlink parent traversal resolves against the symlink's real depth, not lexical depth.
        $depth = count(array_filter(explode('/', $realHostTmp), static fn (string $s): bool => $s !== ''));
        $symlinkLexicalHit = $realHostTmp . '/deep-link/' . str_repeat('../', $depth + 1) . 'app/worker.php';
        $symlinkRealHit = $realHostTmp . '/deep-link/' . str_repeat('../', $depth + 2) . 'app/worker.php';
        $symlinkParentChecks = [
            'lexical_only' => file_exists($symlinkLexicalHit),
            'real_depth' => file_exists($symlinkRealHit),
            'real_depth_realpath' => realpath($symlinkRealHit),
        ];

        // 2b. Remote file:// URLs with '..' must not join to host cwd and resolve into /app.
        chdir($realHostTmp);
        $remoteUrl = 'file://example.com/' . str_repeat('../', $depth + 2) . 'app/worker.php';
        $remoteCopy = @copy($remoteUrl, $realHostTmp . '/remote-copy.txt');
        $remoteChmodErr = $roErr(static fn (): bool => @chmod($remoteUrl, 0644));
        chdir('/app');

        // 3. Keep GLOB_ERR through php_glob, synthesize /app for non-canonical root globs,
        // keep plain host wildcard globs accurate, and enforce the VFS visit limit.
        $unreadable = $realHostTmp . '/unreadable';
        @mkdir($unreadable, 0755);
        chmod($unreadable, 0000);
        $globErrPattern = '/app/..' . $unreadable . '/*';
        $globWithoutErr = glob($globErrPattern);
        $globWithErr = glob($globErrPattern, GLOB_ERR);
        chmod($unreadable, 0755);
        $globVisitBomb = glob('/app/' . str_repeat('{,}', 14) . 'no-such-*', GLOB_BRACE);
        $globBraceBomb = glob('/app/' . str_repeat('{,}', 35), GLOB_BRACE);
        $globBracketBraceBomb = glob('/app/{a,[' . str_repeat('{,}', 35) . ']}', GLOB_BRACE);
        $globBracketUnclosedBomb = glob('/app/{a,[{b,' . str_repeat('{,}', 35) . ',x]}}', GLOB_BRACE);
        $globBracketSplitBomb = glob('/app/{a,[{b,' . str_repeat('{,}', 10) . ',x]}}' . str_repeat('{,}', 10), GLOB_BRACE);
        $globBracketDepthBomb = glob('/app/' . str_repeat('{[{][}]a},b}', 35), GLOB_BRACE);
        $globBracketCommaBomb = glob('/app/' . str_repeat('{[,,]}', 35), GLOB_BRACE);
        $globExitBracketCommaBomb = glob('/usr/../tmp/' . str_repeat('{[,,]}', 35), GLOB_BRACE);
        $globBracketSmallValid = glob('/app/{[a{b],public}/inc.php', GLOB_BRACE);
        $globExitBraceBomb = glob('/app/../tmp/' . str_repeat('{,}', 30) . '/*', GLOB_BRACE);
        $globExitFanoutBomb = glob('/app/..' . $realHostTmp . '/fanout/' . str_repeat('{,}', 10) . '*/*', GLOB_BRACE);
        $globRootUsrParent = glob('/usr/../[a]pp/public/inc.php');
        $globRootDot = glob('/./[a]pp/public/inc.php');
        $globRootDoubleSlash = glob('//[a]pp/public/inc.php');
        chdir('/usr');
        $globRootRelative = glob('../[a]pp/public/inc.php');
        chdir('/app');
        $globPlainHostPhp = glob($realHostTmp . '/plain-glob/*.php');
        $globPlainHostDirs = glob($realHostTmp . '/plain-glob/*', GLOB_ONLYDIR);
        $globPlainHostBrace = glob($realHostTmp . '/plain-glob/*.{php,txt}', GLOB_BRACE);
        $globPlainHostBraceExt = glob($realHostTmp . '/plain-glob/{a,missing}.php', GLOB_BRACE);
        $globPlainHostBraceDot = glob($realHostTmp . '/plain-glob/{.env,.htaccess}', GLOB_BRACE);
        $globPlainHostBraceDir = glob($realHostTmp . '/plain-glob/{sub,no-such}', GLOB_BRACE | GLOB_ONLYDIR);
        chdir($realHostTmp);
        $globRelHostDirBrace = glob('plain-glob/{a,missing}.php', GLOB_BRACE);
        chdir($realHostTmp . '/plain-glob');
        $globRelHostPhp = glob('*.php');
        $globRelHostDotSlash = glob('./*.php');
        $globRelHostBrace = glob('*.{php,txt}', GLOB_BRACE);
        $globRelHostBraceExt = glob('./{a,missing}.php', GLOB_BRACE);
        $globRelHostDotEnv = glob('./.env*');
        $globRelHostBareDotEnv = glob('.env*');
        $globRelHostBareDotBrace = glob('.env{,.local}', GLOB_BRACE);
        $globRelHostBraceDot = glob('./{.env,.htaccess}', GLOB_BRACE);
        $globRelHostDirs = glob('*', GLOB_ONLYDIR);
        $globRelBraceAbsApp = glob('{/app/public/inc.php,no-such}', GLOB_BRACE);
        $globRelBraceEmptySlashApp = glob('{,x}/app/public/inc.php', GLOB_BRACE);
        $globManyOpenBracketsHandle = @opendir('glob://' . $realHostTmp . '/' . str_repeat('[', 50000) . 'x');
        $globManyOpenBrackets = false;
        if (is_resource($globManyOpenBracketsHandle)) {
            $globManyOpenBrackets = [];
            while (($entry = readdir($globManyOpenBracketsHandle)) !== false) {
                $globManyOpenBrackets[] = $entry;
            }
            closedir($globManyOpenBracketsHandle);
        }
        chdir('/usr');
        $globBraceSplitsBrackets = count(glob($realHostTmp . '/plain-glob/sub/{[x,y]}', GLOB_BRACE | GLOB_NOCHECK)) > 1;
        $globRelDotSlashDotdotApp = glob('./../app/public/inc.php');
        $globRelDotSlashDotBracketApp = glob('./.[.]/app/public/inc.php');
        $globRelBareDotBracketApp = glob('.[.]/app/public/inc.php');
        $globRelBareDotBraceApp = glob('.{.,x}/app/public/inc.php', GLOB_BRACE);
        $globRelDotSlashBraceDotdotApp = glob('./{..}/app/public/inc.php', GLOB_BRACE);
        $globRelDotSlashBraceDotApp = glob('./{.}/../app/public/inc.php', GLOB_BRACE);
        $globRelDotSlashBraceEmptyDotApp = glob('./{,.}./app/public/inc.php', GLOB_BRACE);
        $globRelDotSlashBraceBracketDotdotApp = glob('./{[x,..,y]}/app/public/inc.php', GLOB_BRACE);
        $globRelBraceDotdotApp = glob('bin{/,}../../app/public/inc.php', GLOB_BRACE);
        $globRelBraceLeadingDotApp = glob('{,.}./app/public/inc.php', GLOB_BRACE);
        chdir('/');
        $globRootRelApp = glob('app/public/inc.php');
        $globRootDotSlashDoubleApp = glob('.//app/public/inc.php');
        chdir('/app');
        $globAbsBraceCloseDotApp = glob('/usr/{,a}../app/public/inc.php', GLOB_BRACE);
        $globAbsBraceOpenDotApp = glob('/usr/{.,a}./app/public/inc.php', GLOB_BRACE);
        $globAbsBraceSlashCloseDotApp = glob('/usr/bin{/,}../../app/public/inc.php', GLOB_BRACE);
        $globAbsBraceBracketDotdotApp = glob('/usr/{[x,..,y]}/app/public/inc.php', GLOB_BRACE);
        $globAbsBraceUnclosedBracketApp = glob('/usr/{a,[.,..}/app/public/inc.php', GLOB_BRACE);
        $globAbsBraceManyUnclosedBracketsApp = glob('/usr/{a,' . str_repeat('[', 800) . ',..}/app/public/inc.php', GLOB_BRACE);
        $globAbsBraceCrossSegmentBracketsApp = glob('/usr/{a,' . str_repeat('[', 700) . '/[x],..}/app/public/inc.php', GLOB_BRACE);
        $globAbsBraceEmptyDotApp = glob('/usr/{,x}.{,x}./app/public/inc.php', GLOB_BRACE);
        $globAbsDotBracketApp = glob('/usr/.[.]/app/public/inc.php');

        // 4. open_basedir warnings report the caller path for failed realpath and loop exits,
        // and cached host files stay blocked.
        chdir($realHostTmp);
        chdir('/app/public');
        ini_set('open_basedir', '/app/public');
        $captureWarns = static function (callable $fn): array {
            $warns = [];
            set_error_handler(static function (int $no, string $str) use (&$warns): bool {
                $warns[] = $str;
                return true;
            });
            try {
                $res = $fn();
            } finally {
                restore_error_handler();
            }
            return ['res' => $res, 'warn' => implode(' | ', $warns)];
        };
        $obdEsc = $captureWarns(static fn () => fopen('/app/public/escape-link.php', 'rb'));
        $obdFopen = $obdEsc['res'];
        $warnMsg = $obdEsc['warn'];
        $missingSecret = '/rapira-no-such-dir-' . getmypid() . '/../app/v1/cfg.php';
        $obdMissingGlob = glob($missingSecret, GLOB_NOCHECK);
        $obdMissingFopen = $captureWarns(static fn () => fopen($missingSecret, 'rb'));
        $loopBounce = str_repeat('/app/../usr/..', 35) . '/app/public/inc.php';
        $obdLoopGlob = glob($loopBounce, GLOB_NOCHECK);
        $obdLoopFopen = $captureWarns(static fn () => fopen($loopBounce, 'rb'));
        $obdHostCachedInclude = @include 'host_only.php';

        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode([
            'revalidate_path' => $revalidatePath,
            'abs_first' => $absFirst,
            'abs_once_first' => $absOnceFirst,
            'abs_cached' => $absCached,
            'abs_once_cached' => $absOnceCached,
            'abs_fast_path_opens' => $absFastPathOpens,
            'rel_v1' => $relV1,
            'rel_v2' => $relV2,
            'rel_v1_again' => $relV1Again,
            'rel_once_v1' => $relOnceV1,
            'rel_once_v2' => $relOnceV2,
            'fresh_v1' => $freshV1,
            'fresh_v1_again' => $freshV1Again,
            'fresh_v2' => $freshV2,
            'fresh_v2_again' => $freshV2Again,
            'wrapper_throw' => $wrapperThrow,
            'wrapper_throw_hit_delta' => $wrapperThrowHitDelta,
            'host_only_cached' => $hostOnlyCached,
            'host_dir_cached' => $hostDirCached,
            'vfs_missing_include' => $vfsMissingInclude,
            'vfs_dir_include' => $vfsDirInclude,
            'wrapper_resolved' => $wrapperResolved,
            'missing' => $missingChecks,
            'valid_host_parent' => $validHostParent,
            'symlink_parent' => $symlinkParentChecks,
            'remote_copy' => $remoteCopy,
            'remote_chmod_err' => $remoteChmodErr,
            'glob_without_err' => $globWithoutErr,
            'glob_with_err' => $globWithErr,
            'glob_visit_bomb' => $globVisitBomb,
            'glob_brace_bomb' => $globBraceBomb,
            'glob_bracket_brace_bomb' => $globBracketBraceBomb,
            'glob_bracket_unclosed_bomb' => $globBracketUnclosedBomb,
            'glob_bracket_split_bomb' => $globBracketSplitBomb,
            'glob_bracket_depth_bomb' => $globBracketDepthBomb,
            'glob_bracket_comma_bomb' => $globBracketCommaBomb,
            'glob_exit_bracket_comma_bomb' => $globExitBracketCommaBomb,
            'glob_bracket_small_valid' => $globBracketSmallValid,
            'glob_exit_brace_bomb' => $globExitBraceBomb,
            'glob_exit_fanout_bomb' => $globExitFanoutBomb,
            'glob_root_usr_parent' => $globRootUsrParent,
            'glob_root_dot' => $globRootDot,
            'glob_root_double_slash' => $globRootDoubleSlash,
            'glob_root_relative' => $globRootRelative,
            'glob_plain_host_php' => $globPlainHostPhp,
            'glob_plain_host_dirs' => $globPlainHostDirs,
            'glob_plain_host_brace' => $globPlainHostBrace,
            'glob_plain_host_brace_ext' => $globPlainHostBraceExt,
            'glob_plain_host_brace_dot' => $globPlainHostBraceDot,
            'glob_plain_host_brace_dir' => $globPlainHostBraceDir,
            'glob_rel_host_dir_brace' => $globRelHostDirBrace,
            'glob_rel_host_php' => $globRelHostPhp,
            'glob_rel_host_dot_slash' => $globRelHostDotSlash,
            'glob_rel_host_brace' => $globRelHostBrace,
            'glob_rel_host_brace_ext' => $globRelHostBraceExt,
            'glob_rel_host_dot_env' => $globRelHostDotEnv,
            'glob_rel_host_bare_dot_env' => $globRelHostBareDotEnv,
            'glob_rel_host_bare_dot_brace' => $globRelHostBareDotBrace,
            'glob_rel_host_brace_dot' => $globRelHostBraceDot,
            'glob_rel_host_dirs' => $globRelHostDirs,
            'glob_rel_brace_abs_app' => $globRelBraceAbsApp,
            'glob_rel_brace_empty_slash_app' => $globRelBraceEmptySlashApp,
            'glob_many_open_brackets' => $globManyOpenBrackets,
            'glob_brace_splits_brackets' => $globBraceSplitsBrackets,
            'glob_rel_dot_slash_dotdot_app' => $globRelDotSlashDotdotApp,
            'glob_rel_dot_slash_dot_bracket_app' => $globRelDotSlashDotBracketApp,
            'glob_rel_bare_dot_bracket_app' => $globRelBareDotBracketApp,
            'glob_rel_bare_dot_brace_app' => $globRelBareDotBraceApp,
            'glob_rel_dot_slash_brace_dotdot_app' => $globRelDotSlashBraceDotdotApp,
            'glob_rel_dot_slash_brace_dot_app' => $globRelDotSlashBraceDotApp,
            'glob_rel_dot_slash_brace_empty_dot_app' => $globRelDotSlashBraceEmptyDotApp,
            'glob_rel_dot_slash_brace_bracket_dotdot_app' => $globRelDotSlashBraceBracketDotdotApp,
            'glob_rel_brace_dotdot_app' => $globRelBraceDotdotApp,
            'glob_rel_brace_leading_dot_app' => $globRelBraceLeadingDotApp,
            'glob_root_rel_app' => $globRootRelApp,
            'glob_root_dot_slash_double_app' => $globRootDotSlashDoubleApp,
            'glob_abs_brace_close_dot_app' => $globAbsBraceCloseDotApp,
            'glob_abs_brace_open_dot_app' => $globAbsBraceOpenDotApp,
            'glob_abs_brace_slash_close_dot_app' => $globAbsBraceSlashCloseDotApp,
            'glob_abs_brace_bracket_dotdot_app' => $globAbsBraceBracketDotdotApp,
            'glob_abs_brace_unclosed_bracket_app' => $globAbsBraceUnclosedBracketApp,
            'glob_abs_brace_many_unclosed_brackets_app' => $globAbsBraceManyUnclosedBracketsApp,
            'glob_abs_brace_cross_segment_brackets_app' => $globAbsBraceCrossSegmentBracketsApp,
            'glob_abs_brace_empty_dot_app' => $globAbsBraceEmptyDotApp,
            'glob_abs_dot_bracket_app' => $globAbsDotBracketApp,
            'obd_fopen' => $obdFopen,
            'obd_warn' => $warnMsg,
            'obd_missing_glob' => $obdMissingGlob,
            'obd_missing_fopen' => $obdMissingFopen,
            'obd_loop_glob' => $obdLoopGlob,
            'obd_loop_fopen' => $obdLoopFopen,
            'obd_host_cached_include' => $obdHostCachedInclude,
        ], JSON_THROW_ON_ERROR));
    }
} catch (\Rapira\Exception\ClosedException) {
}
"#,
    )
    .unwrap();

    let packed = work.join("packed-vfs-layer2");
    let out = run_pack(&[
        app.to_str().unwrap(),
        "--output",
        packed.to_str().unwrap(),
        "--php-ini",
        "php.ini",
    ]);
    // Restore write permissions on the source fixtures so scratch_dir cleanup succeeds.
    fs::set_permissions(app.join("readonly_dir"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(
        app.join("readonly_dir/sub"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(
        out.status.success(),
        "pack failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Verify that extract_to_dir keeps directory mode and mtime and removes read-only staging directories on failure.
    let extract_dir = work.join("extracted");
    let extracted_srv_run = work.join("run-extract");
    fs::create_dir_all(&extracted_srv_run).unwrap();
    let hash_name = {
        let mut srv = Spawn::packed(&packed, "http")
            .work_dir(&extracted_srv_run)
            .args(["--extract-dir", extract_dir.to_str().unwrap()])
            .env("RAPIRA_TEST_HOST_DIR", host_tmp.to_str().unwrap())
            .spawn();
        srv.stop();
        let hash_dir = fs::read_dir(&extract_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let meta = fs::metadata(hash_dir.join("restricted_dir")).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o750,
            "extracted directory mode must be preserved"
        );
        assert_eq!(
            meta.modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_700_000_123,
            "extracted directory mtime must be preserved"
        );
        let ro_meta = fs::metadata(hash_dir.join("readonly_dir")).unwrap();
        assert_eq!(
            ro_meta.permissions().mode() & 0o777,
            0o555,
            "extracted read-only directory mode must be preserved"
        );
        fs::set_permissions(
            hash_dir.join("readonly_dir"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::set_permissions(
            hash_dir.join("readonly_dir/sub"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        hash_dir.file_name().unwrap().to_os_string()
    };

    // Trigger a rename failure on a bundle with 0o555 directories. Verify that TempPathGuard removes all .tmp-* directories.
    let extract_dir_fail = work.join("extracted-fail");
    fs::create_dir_all(extract_dir_fail.join(&hash_name)).unwrap();
    fs::write(extract_dir_fail.join(&hash_name).join("blocker"), b"busy").unwrap();
    let fail_out = Command::new(&packed)
        .args(["--extract-dir", extract_dir_fail.to_str().unwrap()])
        .output()
        .expect("run packed binary for extract cleanup check");
    let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        !fail_out.status.success() && fail_stderr.contains("publishing extracted bundle"),
        "expected extract rename failure when target dir is non-empty without config, stderr: {fail_stderr}"
    );
    let leftover_tmps: Vec<String> = fs::read_dir(&extract_dir_fail)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".tmp-"))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "TempPathGuard must remove read-only staging directories on drop, left {leftover_tmps:?}"
    );

    // Check in-memory VFS runtime behaviors.
    let run_dir = work.join("run-vfs");
    fs::create_dir_all(&run_dir).unwrap();
    let mut srv = Spawn::packed(&packed, "http")
        .work_dir(&run_dir)
        .env("RAPIRA_TEST_HOST_DIR", host_tmp.to_str().unwrap())
        .spawn();
    let StatusBody { status, body } = http_get(srv.addr, "/", REQ)
        .unwrap_or_else(|e| panic!("GET /: {e}\n{}", diagnostics(&srv)));
    srv.stop();

    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).expect("JSON response");
    assert_eq!(v["revalidate_path"], "0", "{v}");
    assert_eq!(v["abs_first"], "abs-inc", "{v}");
    assert_eq!(v["abs_cached"], "abs-inc", "{v}");
    assert_eq!(v["abs_once_cached"], true, "{v}");
    assert_eq!(
        v["abs_fast_path_opens"], 0,
        "cached absolute includes must hit OPcache without calling the file stream wrapper: {v}"
    );
    assert_eq!(v["rel_v1"], "v1", "{v}");
    assert_eq!(v["rel_v2"], "v2", "{v}");
    assert_eq!(v["rel_v1_again"], "v1", "{v}");
    assert_eq!(v["rel_once_v1"], "once-v1", "{v}");
    assert_eq!(v["rel_once_v2"], "once-v2", "{v}");
    assert_eq!(v["fresh_v1"], "fresh-v1", "{v}");
    assert_eq!(v["fresh_v1_again"], true, "{v}");
    assert_eq!(v["fresh_v2"], "fresh-v2", "{v}");
    assert_eq!(v["fresh_v2_again"], true, "{v}");
    assert_eq!(v["wrapper_throw"], "caught:wrapper-boom", "{v}");
    assert_eq!(
        v["wrapper_throw_hit_delta"], 0,
        "throwing wrapper in include_path must not invoke OPcache: {v}"
    );
    assert_eq!(v["host_only_cached"], "host-only", "{v}");
    assert_eq!(v["host_dir_cached"], "host-dir-file", "{v}");
    assert_eq!(
        v["vfs_missing_include"], false,
        "missing relative VFS include must not hit cached host script in OPcache: {v}"
    );
    assert_eq!(
        v["vfs_dir_include"], false,
        "VFS directory relative include must not hit cached host script in OPcache: {v}"
    );
    assert_eq!(
        v["wrapper_resolved"], "rapirastat://dir/foo.php",
        "stream_resolve_include_path must return stream wrapper URL under OPcache: {v}"
    );

    assert_eq!(v["missing"]["file_exists"], false, "{v}");
    assert_eq!(v["missing"]["realpath"], false, "{v}");
    assert_eq!(v["missing"]["stat"], false, "{v}");
    assert_eq!(v["missing"]["fopen"], false, "{v}");
    assert_eq!(v["missing"]["glob"], serde_json::json!([]), "{v}");
    assert_eq!(v["missing"]["from_app_exists"], false, "{v}");
    assert_eq!(v["missing"]["from_app_realpath"], false, "{v}");
    for key in [
        "fopen_write_err",
        "from_app_write_err",
        "mkdir_err",
        "unlink_err",
    ] {
        assert!(
            v["missing"][key]
                .as_str()
                .unwrap_or("")
                .contains("Read-only file system"),
            "missing host parent {key} must fail with Read-only file system, got {v}"
        );
    }

    assert_eq!(v["valid_host_parent"]["exists"], true, "{v}");
    assert_eq!(v["valid_host_parent"]["realpath"], "/app/worker.php", "{v}");
    assert_eq!(v["valid_host_parent"]["from_app_exists"], true, "{v}");
    assert_eq!(
        v["valid_host_parent"]["from_app_realpath"], "/app/worker.php",
        "{v}"
    );
    assert_eq!(v["symlink_parent"]["lexical_only"], false, "{v}");
    assert_eq!(v["symlink_parent"]["real_depth"], true, "{v}");
    assert_eq!(
        v["symlink_parent"]["real_depth_realpath"], "/app/worker.php",
        "{v}"
    );
    assert_eq!(
        v["remote_copy"], false,
        "remote file:// URL with .. must not read VFS file: {v}"
    );
    assert!(
        !host_tmp.join("remote-copy.txt").exists(),
        "remote file:// copy must not create destination file"
    );
    assert!(
        !v["remote_chmod_err"]
            .as_str()
            .unwrap_or("")
            .contains("Read-only file system"),
        "remote file:// URL with .. must not classify under /app: {v}"
    );
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(v["glob_without_err"], serde_json::json!([]), "{v}");
        assert_eq!(v["glob_with_err"], false, "{v}");
    }
    assert_eq!(v["glob_visit_bomb"], false, "{v}");
    assert_eq!(
        v["glob_brace_bomb"], false,
        "literal GLOB_BRACE bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_bracket_brace_bomb"], false,
        "bracket-wrapped GLOB_BRACE bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_bracket_unclosed_bomb"], false,
        "bracket-hidden unclosed brace bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_bracket_split_bomb"], false,
        "split bracket-hidden brace bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_bracket_depth_bomb"], false,
        "bracket-shifted depth brace bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_bracket_comma_bomb"], false,
        "bracket-hidden comma brace bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_exit_bracket_comma_bomb"], false,
        "VFS-exiting bracket-hidden comma brace bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_bracket_small_valid"],
        serde_json::json!(["/app/public/inc.php"]),
        "small valid pattern with bracket-hidden brace must still match: {v}"
    );
    assert_eq!(
        v["glob_exit_brace_bomb"], false,
        "VFS-exiting GLOB_BRACE bomb must be rejected before php_glob expansion: {v}"
    );
    assert_eq!(
        v["glob_exit_fanout_bomb"], false,
        "VFS-exiting glob fanout must consume VFS visit budget: {v}"
    );
    assert_eq!(
        v["glob_root_usr_parent"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_root_dot"],
        serde_json::json!(["/./app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_root_double_slash"],
        serde_json::json!(["//app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_root_relative"],
        serde_json::json!(["../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_plain_host_php"],
        serde_json::json!([format!("{}/plain-glob/a.php", host_tmp.display())]),
        "{v}"
    );
    assert_eq!(
        v["glob_plain_host_dirs"],
        serde_json::json!([format!("{}/plain-glob/sub", host_tmp.display())]),
        "{v}"
    );
    assert_eq!(
        v["glob_plain_host_brace"],
        serde_json::json!([
            format!("{}/plain-glob/a.php", host_tmp.display()),
            format!("{}/plain-glob/b.txt", host_tmp.display()),
        ]),
        "{v}"
    );
    assert_eq!(
        v["glob_plain_host_brace_ext"],
        serde_json::json!([format!("{}/plain-glob/a.php", host_tmp.display())]),
        "{v}"
    );
    assert_eq!(
        v["glob_plain_host_brace_dot"],
        serde_json::json!([
            format!("{}/plain-glob/.env", host_tmp.display()),
            format!("{}/plain-glob/.htaccess", host_tmp.display()),
        ]),
        "{v}"
    );
    assert_eq!(
        v["glob_plain_host_brace_dir"],
        serde_json::json!([format!("{}/plain-glob/sub", host_tmp.display())]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_host_dir_brace"],
        serde_json::json!(["plain-glob/a.php"]),
        "{v}"
    );
    assert_eq!(v["glob_rel_host_php"], serde_json::json!(["a.php"]), "{v}");
    assert_eq!(
        v["glob_rel_host_dot_slash"],
        serde_json::json!(["./a.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_host_brace"],
        serde_json::json!(["a.php", "b.txt"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_host_brace_ext"],
        serde_json::json!(["./a.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_host_dot_env"],
        serde_json::json!(["./.env"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_host_bare_dot_env"],
        serde_json::json!([".env"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_host_bare_dot_brace"],
        serde_json::json!([".env"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_host_brace_dot"],
        serde_json::json!(["./.env", "./.htaccess"]),
        "{v}"
    );
    assert_eq!(v["glob_rel_host_dirs"], serde_json::json!(["sub"]), "{v}");
    assert_eq!(
        v["glob_rel_brace_abs_app"],
        serde_json::json!(["/app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_brace_empty_slash_app"],
        serde_json::json!(["/app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(v["glob_many_open_brackets"], serde_json::json!([]), "{v}");
    assert_eq!(
        v["glob_rel_dot_slash_dotdot_app"],
        serde_json::json!(["./../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_dot_slash_dot_bracket_app"],
        serde_json::json!(["./../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_bare_dot_bracket_app"],
        serde_json::json!(["../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_bare_dot_brace_app"],
        serde_json::json!(["../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_dot_slash_brace_dotdot_app"],
        serde_json::json!(["./../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_dot_slash_brace_dot_app"],
        serde_json::json!(["././../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_dot_slash_brace_empty_dot_app"],
        serde_json::json!(["./../app/public/inc.php"]),
        "{v}"
    );
    let splits_brackets = v["glob_brace_splits_brackets"].as_bool().unwrap();
    assert_eq!(
        v["glob_rel_dot_slash_brace_bracket_dotdot_app"],
        if splits_brackets {
            serde_json::json!(["./../app/public/inc.php"])
        } else {
            serde_json::json!([])
        },
        "{v}"
    );
    assert_eq!(
        v["glob_rel_brace_dotdot_app"],
        serde_json::json!(["bin/../../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_rel_brace_leading_dot_app"],
        serde_json::json!(["../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_root_rel_app"],
        serde_json::json!(["app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_root_dot_slash_double_app"],
        serde_json::json!([".//app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_abs_brace_close_dot_app"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_abs_brace_open_dot_app"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_abs_brace_slash_close_dot_app"],
        serde_json::json!(["/usr/bin/../../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_abs_brace_bracket_dotdot_app"],
        if splits_brackets {
            serde_json::json!(["/usr/../app/public/inc.php"])
        } else {
            serde_json::json!([])
        },
        "{v}"
    );
    assert_eq!(
        v["glob_abs_brace_unclosed_bracket_app"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_abs_brace_many_unclosed_brackets_app"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );
    // Both OpenBSD php_glob and glibc expand the .. alternative to the VFS file.
    assert_eq!(
        v["glob_abs_brace_cross_segment_brackets_app"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_abs_brace_empty_dot_app"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );
    assert_eq!(
        v["glob_abs_dot_bracket_app"],
        serde_json::json!(["/usr/../app/public/inc.php"]),
        "{v}"
    );

    assert_eq!(v["obd_fopen"], false, "{v}");
    assert!(
        v["obd_warn"]
            .as_str()
            .unwrap_or("")
            .contains("File(/app/public/escape-link.php)"),
        "open_basedir warning must report caller raw path, got {v}"
    );
    assert_eq!(
        v["obd_missing_glob"], false,
        "open_basedir must block missing-parent lexical /app path in glob GLOB_NOCHECK: {v}"
    );
    assert_eq!(v["obd_missing_fopen"]["res"], false, "{v}");
    assert!(
        v["obd_missing_fopen"]["warn"]
            .as_str()
            .unwrap_or("")
            .contains("open_basedir restriction in effect"),
        "open_basedir warning expected for missing-parent lexical /app path, got {v}"
    );
    assert_eq!(
        v["obd_loop_glob"], false,
        "open_basedir must block >64-iteration loop exit in glob GLOB_NOCHECK: {v}"
    );
    assert_eq!(v["obd_loop_fopen"]["res"], false, "{v}");
    assert!(
        v["obd_loop_fopen"]["warn"]
            .as_str()
            .unwrap_or("")
            .contains("open_basedir restriction in effect"),
        "open_basedir warning expected for >64-iteration loop exit, got {v}"
    );
    assert_eq!(
        v["obd_host_cached_include"], false,
        "missing relative VFS include under open_basedir must not hit cached host script: {v}"
    );
}
