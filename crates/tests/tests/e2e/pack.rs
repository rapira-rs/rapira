//! Standalone `rapira pack` executable tests: zero-arg auto-extract, OPcache + JIT,
//! static files, `sendFile()`, embedded `php.ini`, `--extract-dir` / `RAPIRA_EXTRACT_DIR`,
//! and gRPC embedded descriptors and auth.

use std::fs::{self, File};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use http::Method;
use rapira_net::ListenAddr;
use serde_json::Value;
use tests::grpc::{Conn, ECHO_PATH, HI, Wire};
use tests::{StatusBody, echo_descriptor_set, fixture, poll};

use crate::harness::{
    BOOT, EXIT_OK, STOP_BUDGET, http_get, logged_tcp_addr_in, php_extension, rapira_bin,
    scratch_dir, signal,
};

const REQ: Duration = Duration::from_secs(10);

struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> Self {
        Self(scratch_dir())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PackedProc {
    child: Child,
    addr: SocketAddr,
    log_path: PathBuf,
}

impl PackedProc {
    fn spawn(bin: &Path, args: &[&str], pool: &str, run_dir: &Path, env: &[(&str, &str)]) -> Self {
        fs::create_dir_all(run_dir).expect("create packed run_dir");
        let log_path = run_dir.join("server.log");
        let log = File::create(&log_path).expect("create packed server.log");

        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(run_dir)
            .env("RUST_LOG", "info")
            .env_remove("PHPRC")
            .env_remove("RAPIRA_EXTRACT_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().expect("clone log fd")))
            .stderr(Stdio::from(log));
        for &(k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("spawn packed binary {}: {e}", bin.display()));

        let addr = match poll(BOOT, || {
            if let Some(status) = child.try_wait().expect("try_wait") {
                let text = fs::read_to_string(&log_path).unwrap_or_default();
                panic!("packed binary exited with {status} before boot:\n{text}");
            }
            let addr = logged_tcp_addr_in(&log_path, pool)?;
            TcpStream::connect_timeout(&addr, Duration::from_millis(200))
                .ok()
                .map(|_| addr)
        }) {
            Some(addr) => addr,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                let text = fs::read_to_string(&log_path).unwrap_or_default();
                panic!("packed binary did not bind within {BOOT:?}:\n{text}");
            }
        };

        Self {
            child,
            addr,
            log_path,
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    fn stop(mut self) {
        signal(self.child.id(), libc::SIGTERM);
        let status =
            poll(STOP_BUDGET, || self.child.try_wait().expect("try_wait")).unwrap_or_else(|| {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!(
                    "packed binary did not stop within {STOP_BUDGET:?}:\n{}",
                    self.log()
                );
            });
        assert_eq!(status.code(), Some(EXIT_OK), "{}", self.log());
    }
}

impl Drop for PackedProc {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn run_pack(args: &[&str]) -> std::process::Output {
    Command::new(rapira_bin())
        .arg("pack")
        .args(args)
        .output()
        .expect("run rapira pack")
}

#[test]
fn packed_binary_serves_http_opcache_static_and_sendfile() {
    let work = WorkDir::new();
    let app = work.path().join("app");
    fs::create_dir_all(app.join("public")).unwrap();
    fs::create_dir_all(app.join("config/packages")).unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir_all(app.join("downloads/sub")).unwrap();

    fs::write(app.join("public/asset.txt"), "static-asset-body").unwrap();
    fs::write(app.join("config/settings.ini"), "k = \"v\"\n").unwrap();
    fs::write(app.join("config/packages/a.yaml"), "a: 1\n").unwrap();
    fs::write(app.join("config/packages/b.yml"), "b: 2\n").unwrap();
    fs::write(app.join("downloads/data.bin"), b"0123456789abcdef").unwrap();
    std::os::unix::fs::symlink("../data.bin", app.join("downloads/sub/link.bin")).unwrap();
    fs::write(
        app.join("src/helper.php"),
        "<?php\nfunction helper_value(): string { return 'from-helper'; }\n",
    )
    .unwrap();

    let opcache_load = php_extension("opcache.so")
        .map(|p| format!("zend_extension = \"{}\"\n", p.display()))
        .unwrap_or_default();
    fs::write(
        app.join("php.ini"),
        format!(
            "{opcache_load}precision = 7\n\
             opcache.enable = 1\n\
             opcache.enable_cli = 1\n\
             opcache.file_update_protection = 0\n\
             opcache.jit = tracing\n\
             opcache.jit_buffer_size = 16M\n"
        ),
    )
    .unwrap();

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

    fs::write(
        app.join("worker.php"),
        r#"<?php
declare(strict_types=1);

require_once __DIR__ . '/src/helper.php';

$d = \Rapira\get_dispatcher();
while (true) {
    try {
        $ex = $d->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }

    $target = $ex->getRequest()->target;
    if ($target === '/sendfile') {
        $ex->writeHead(200, ['content-type' => ['application/octet-stream']]);
        $ex->sendFile(__DIR__ . '/downloads/data.bin', 4, 6);
        continue;
    }
    if ($target === '/sendfile-rel') {
        $ex->writeHead(200, ['content-type' => ['application/octet-stream']]);
        $ex->sendFile('downloads/sub/link.bin');
        continue;
    }

    $op = function_exists('opcache_get_status') ? opcache_get_status(true) : false;
    $opEnabled = is_array($op) && ($op['opcache_enabled'] ?? false) === true;
    $opScripts = is_array($op) && isset($op['scripts']) ? array_keys($op['scripts']) : [];
    $jitSupported = is_array($op) && isset($op['jit']) && is_array($op['jit']);
    $jitEnabled = $jitSupported && (($op['jit']['enabled'] ?? false) === true);
    $globIter = new GlobIterator(__DIR__ . '/config/packages/*.yaml');

    $payload = [
        'dir' => __DIR__,
        'helper' => helper_value(),
        'parse_ini' => parse_ini_file(__DIR__ . '/config/settings.ini'),
        'readlink' => readlink(__DIR__ . '/downloads/sub/link.bin'),
        'realpath_matches' => realpath(__DIR__ . '/downloads/sub/link.bin') === realpath(__DIR__ . '/downloads/data.bin'),
        'glob_brace_count' => count(glob(__DIR__ . '/config/packages/*.{yaml,yml}', GLOB_BRACE)),
        'glob_iter_count' => $globIter->count(),
        'precision' => ini_get('precision'),
        'op_enabled' => $opEnabled,
        'op_has_worker' => in_array(__FILE__, $opScripts, true),
        'op_has_helper' => in_array(__DIR__ . '/src/helper.php', $opScripts, true),
        'jit_supported' => $jitSupported,
        'jit_enabled' => $jitEnabled,
    ];

    $ex->writeHead(200, ['content-type' => ['application/json']]);
    $ex->writeBody(json_encode($payload, JSON_THROW_ON_ERROR));
}
"#,
    )
    .unwrap();

    let packed_bin = work.path().join("my-app");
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

    // Delete original source tree to prove the binary is self-contained.
    fs::remove_dir_all(&app).unwrap();

    let tmp_base = work.path().join("tmp");
    fs::create_dir_all(&tmp_base).unwrap();
    let srv = PackedProc::spawn(
        &packed_bin,
        &[],
        "http",
        &work.path().join("run"),
        &[("TMPDIR", tmp_base.to_str().unwrap())],
    );

    // 1. Static file middleware reads from the extracted bundle.
    let StatusBody { status, body } = http_get(srv.addr, "/asset.txt", REQ).expect("GET asset");
    assert_eq!(status, 200, "{}", srv.log());
    assert_eq!(body, b"static-asset-body");

    // 2. App executes PHP with symlinks, glob, embedded php.ini, OPcache, and JIT.
    let _ = http_get(srv.addr, "/", REQ).expect("first GET /");
    let StatusBody { status, body } = http_get(srv.addr, "/", REQ).expect("GET /");
    assert_eq!(status, 200, "{}", srv.log());
    let v: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|e| panic!("invalid JSON {e}: {}", String::from_utf8_lossy(&body)));
    let canon_tmp = fs::canonicalize(&tmp_base).unwrap_or(tmp_base);
    let extracted_dir = PathBuf::from(v["dir"].as_str().unwrap());
    assert!(
        extracted_dir.starts_with(&canon_tmp),
        "default extraction must live under TMPDIR: {extracted_dir:?} vs {canon_tmp:?}"
    );
    assert_eq!(v["helper"], "from-helper");
    assert_eq!(v["parse_ini"]["k"], "v");
    assert_eq!(v["readlink"], "../data.bin");
    assert_eq!(v["realpath_matches"], true);
    assert_eq!(v["glob_brace_count"], 2);
    assert_eq!(v["glob_iter_count"], 1);
    assert_eq!(v["precision"], "7");
    assert_eq!(v["op_enabled"], true, "OPcache must be enabled: {v}");
    assert_eq!(
        v["op_has_worker"], true,
        "OPcache must cache entrypoint: {v}"
    );
    assert_eq!(v["op_has_helper"], true, "OPcache must cache helper: {v}");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(v["jit_supported"], true, "OPcache JIT must be built: {v}");
        assert_eq!(v["jit_enabled"], true, "OPcache JIT must be active: {v}");
    }

    // 3. sendFile() slice + relative symlink from extracted bundle.
    let StatusBody { status, body } = http_get(srv.addr, "/sendfile", REQ).expect("GET sendfile");
    assert_eq!(status, 200, "{}", srv.log());
    assert_eq!(body, b"456789");

    let StatusBody { status, body } =
        http_get(srv.addr, "/sendfile-rel", REQ).expect("GET sendfile-rel");
    assert_eq!(status, 200, "{}", srv.log());
    assert_eq!(body, b"0123456789abcdef");

    srv.stop();
}

#[test]
fn packed_binary_extract_dir_flag_and_env_are_idempotent() {
    let work = WorkDir::new();
    let app = work.path().join("app");
    fs::create_dir_all(&app).unwrap();

    fs::write(
        app.join("rapira.toml"),
        "[http]\nlisten = \"127.0.0.1:0\"\n[http.pool]\nentrypoint = \"worker.php\"\nmode = \"dispatcher\"\nworkers = 1\n",
    )
    .unwrap();
    fs::write(app.join("php.ini"), "precision = 6\nopcache.enable = 0\n").unwrap();
    fs::write(app.join("unused.txt"), "original").unwrap();
    fs::write(
        app.join("worker.php"),
        r#"<?php
$d = \Rapira\get_dispatcher();
while (true) {
    try { $ex = $d->receive(); } catch (\Rapira\Exception\ClosedException) { break; }
    $ex->writeHead(200, ['content-type' => ['application/json']]);
    $ex->writeBody(json_encode([
        'dir' => __DIR__,
        'precision' => ini_get('precision'),
    ]));
}
"#,
    )
    .unwrap();

    let packed_bin = work.path().join("extract-app");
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

    let extract_dir = work.path().join("extracted");
    let expected_parent = fs::canonicalize(work.path())
        .unwrap_or_else(|_| work.path().to_path_buf())
        .join("extracted");
    let phprc_dir = work.path().join("phprc");
    fs::create_dir_all(&phprc_dir).unwrap();
    fs::write(
        phprc_dir.join("php.ini"),
        "precision = 9\nopcache.enable = 0\n",
    )
    .unwrap();

    // Run once with --extract-dir, then with RAPIRA_EXTRACT_DIR and PHPRC override.
    let mut first_dir: Option<PathBuf> = None;
    for run in 0..2 {
        let srv = if run == 0 {
            PackedProc::spawn(
                &packed_bin,
                &["--extract-dir", extract_dir.to_str().unwrap()],
                "http",
                &work.path().join("run-0"),
                &[],
            )
        } else {
            PackedProc::spawn(
                &packed_bin,
                &[],
                "http",
                &work.path().join("run-1"),
                &[
                    ("RAPIRA_EXTRACT_DIR", extract_dir.to_str().unwrap()),
                    ("PHPRC", phprc_dir.to_str().unwrap()),
                ],
            )
        };
        let StatusBody { status, body } = http_get(srv.addr, "/", REQ).expect("GET /");
        assert_eq!(status, 200, "run {run}: {}", srv.log());
        let v: Value = serde_json::from_slice(&body).unwrap();
        let dir = PathBuf::from(v["dir"].as_str().unwrap());
        assert_eq!(
            dir.parent(),
            Some(expected_parent.as_path()),
            "run {run}: {v}"
        );
        let want_precision = if run == 0 { "6" } else { "9" };
        assert_eq!(v["precision"], want_precision, "run {run}: {v}");
        srv.stop();

        if run == 0 {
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
    let app_v2 = work.path().join("app-v2");
    fs::create_dir_all(&app_v2).unwrap();
    fs::write(
        app_v2.join("rapira.toml"),
        "[http]\nlisten = \"127.0.0.1:0\"\n[http.pool]\nentrypoint = \"worker.php\"\nmode = \"dispatcher\"\nworkers = 1\n",
    )
    .unwrap();
    fs::write(
        app_v2.join("worker.php"),
        r#"<?php
$d = \Rapira\get_dispatcher();
while (true) {
    try { $ex = $d->receive(); } catch (\Rapira\Exception\ClosedException) { break; }
    $ex->writeHead(200, ['content-type' => ['application/json']]);
    $ex->writeBody(json_encode([
        'dir' => __DIR__,
        'has_old_file' => file_exists(__DIR__ . '/unused.txt'),
    ]));
}
"#,
    )
    .unwrap();
    let packed_v2 = work.path().join("extract-app-v2");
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

    let srv_v2 = PackedProc::spawn(
        &packed_v2,
        &["--extract-dir", extract_dir.to_str().unwrap()],
        "http",
        &work.path().join("run-v2"),
        &[],
    );
    let StatusBody { status, body } = http_get(srv_v2.addr, "/", REQ).expect("GET / v2");
    assert_eq!(status, 200, "v2: {}", srv_v2.log());
    let v2: Value = serde_json::from_slice(&body).unwrap();
    let dir_v2 = PathBuf::from(v2["dir"].as_str().unwrap());
    assert_eq!(dir_v2.parent(), Some(expected_parent.as_path()));
    assert_ne!(Some(&dir_v2), first_dir.as_ref());
    assert_eq!(v2["has_old_file"], false);
    srv_v2.stop();
}

#[tokio::test]
async fn packed_binary_serves_grpc_with_embedded_descriptor_and_auth() {
    let work = WorkDir::new();
    let app = work.path().join("app");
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

    let packed_bin = work.path().join("grpc-app");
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

    let tmp_base = work.path().join("tmp");
    fs::create_dir_all(&tmp_base).unwrap();
    let srv = PackedProc::spawn(
        &packed_bin,
        &[],
        "grpc",
        &work.path().join("run"),
        &[("TMPDIR", tmp_base.to_str().unwrap())],
    );
    let listen = ListenAddr::Tcp(srv.addr);

    let unauth = tokio::time::timeout(REQ, async {
        let mut conn = Conn::open(&listen, Wire::Http1).await.expect("connect");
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
        let mut conn = Conn::open(&listen, Wire::Http1).await.expect("connect");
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

    srv.stop();
}

#[test]
fn pack_cli_rejects_invalid_inputs_and_repacking() {
    let work = WorkDir::new();

    let valid_app = work.path().join("valid");
    fs::create_dir_all(&valid_app).unwrap();
    fs::write(
        valid_app.join("rapira.toml"),
        "[http.pool]\nentrypoint = \"worker.php\"\n",
    )
    .unwrap();
    fs::write(valid_app.join("worker.php"), "<?php\n").unwrap();
    let packed_bin = work.path().join("already-packed");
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

    let empty_app = work.path().join("empty");
    fs::create_dir_all(&empty_app).unwrap();
    let no_plugin_app = work.path().join("no-plugin");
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
                work.path().join("out1").display().to_string(),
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
                work.path().join("out2").display().to_string(),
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
                work.path().join("out3").display().to_string(),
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
                work.path().join("ext").display().to_string(),
            ],
            want_err: "--extract-dir requires an embedded application bundle",
        },
        Case {
            name: "repacking an already packed binary without --base",
            bin: packed_bin.clone(),
            args: vec![
                "pack".into(),
                valid_app.display().to_string(),
                "--output".into(),
                work.path().join("out4").display().to_string(),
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
                work.path().join("out5").display().to_string(),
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
