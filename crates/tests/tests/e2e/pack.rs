//! Standalone `rapira pack` executable tests: in-memory VFS, OPcache + JIT, static middleware,
//! sendFile(), gRPC embedded descriptors/auth, and `--extract-dir` disk fallback.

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
        let log_path = run_dir.join("packed-server.log");
        let log = File::create(&log_path).expect("create packed-server.log");
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(run_dir)
            .env_remove("PHPRC")
            .env("RUST_LOG", "info")
            .stdout(Stdio::from(log.try_clone().expect("clone log fd")))
            .stderr(Stdio::from(log));
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn packed binary");

        let mut bound_addr: Option<SocketAddr> = None;
        let ready = poll(BOOT, || {
            if child.try_wait().expect("try_wait").is_some() {
                return Some(false);
            }
            if bound_addr.is_none() {
                bound_addr = logged_tcp_addr_in(&log_path, pool);
            }
            let addr = bound_addr?;
            TcpStream::connect_timeout(&addr, Duration::from_millis(200))
                .is_ok()
                .then_some(true)
        });
        let Some(addr) = bound_addr.filter(|_| ready == Some(true)) else {
            let _ = child.kill();
            let _ = child.wait();
            let log_text = fs::read_to_string(&log_path).unwrap_or_default();
            panic!("packed binary never listened on {pool}\n{log_text}");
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

    fn stop(&mut self) {
        signal(self.child.id(), libc::SIGQUIT);
        let status = poll(STOP_BUDGET, || self.child.try_wait().transpose()).and_then(Result::ok);
        let code = status.and_then(|s| s.code());
        assert_eq!(code, Some(EXIT_OK), "packed server exit\n{}", self.log());
    }
}

impl Drop for PackedProc {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            signal(self.child.id(), libc::SIGTERM);
            if poll(Duration::from_secs(5), || self.child.try_wait().transpose()).is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        if std::thread::panicking() {
            eprintln!("--- packed-server.log ---\n{}\n--- end ---", self.log());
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
fn packed_binary_serves_http_vfs_opcache_static_and_sendfile() {
    let work = WorkDir::new();
    let app = work.path().join("app");
    let host_tmp = work.path().join("host-tmp");
    fs::create_dir_all(app.join("public/sub")).unwrap();
    fs::create_dir_all(app.join("downloads/sub")).unwrap();
    fs::create_dir_all(app.join("config/packages")).unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir_all(&host_tmp).unwrap();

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
    // Trailing [PATH=...] section verifies mandatory global VFS overrides do not fall into it.
    fs::write(
        app.join("php.ini"),
        format!(
            "{opcache_ext}precision = 7\nopcache.enable = 1\nopcache.validate_timestamps = 1\nopcache.memory_consumption = 64\nopcache.jit = tracing\nopcache.jit_buffer_size = 16M\n[PATH=/app/admin]\nprecision = 12\n"
        ),
    )
    .unwrap();

    fs::write(app.join("public/asset.txt"), "embedded-static-asset").unwrap();
    fs::write(app.join("public/sub/secret.php"), "<?php echo 'secret';").unwrap();
    fs::write(app.join("downloads/report.bin"), "0123456789abcdef").unwrap();
    std::os::unix::fs::symlink("../report.bin", app.join("downloads/sub/link.bin")).unwrap();
    fs::write(app.join("config/packages/a.yaml"), "a: 1\n").unwrap();
    fs::write(app.join("config/packages/b.yml"), "b: 2\n").unwrap();
    fs::write(app.join("config/settings.ini"), "k = \"v\"\n").unwrap();
    fs::write(app.join(".env"), "APP_ENV=prod\n").unwrap();
    fs::write(
        app.join("src/helper.php"),
        "<?php function helper_value(): string { return 'from-helper'; }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/inc.php"),
        "<?php function inc_value(): string { return 'from-inc'; }\n",
    )
    .unwrap();

    let worker_php = r#"<?php
declare(strict_types=1);

require_once '/app/src/helper.php';
set_include_path('/app/src');
require_once 'inc.php';

$d = \Rapira\get_dispatcher();
while (true) {
    try {
        $ex = $d->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }
    $path = parse_url($ex->getRequest()->target, PHP_URL_PATH);
    if ($path === '/sendfile') {
        $ex->sendFile('/app/downloads/report.bin', 4, 6);
        continue;
    }
    if ($path === '/sendfile-rel') {
        $ex->sendFile('downloads/sub/link.bin');
        continue;
    }
    if ($path === '/sub/secret.php') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('routed-to-php');
        continue;
    }
    if ($path === '/open-basedir') {
        ini_set('open_basedir', '/');
        $rootAllowsVfs = is_array(@scandir('/app/public')) && file_exists('/app/worker.php');
        ini_set('open_basedir', '/app/public');
        $blockedScandir = @scandir('/app/config') === false;
        $allowedScandir = is_array(@scandir('/app/public'));
        $blockedGlob = @glob('/app/config/*') === false;
        $allowedGlob = glob('/app/public/*.txt');
        $blockedGlobIter = (new GlobIterator('/app/config/*'))->count();
        $allowedGlobIter = (new GlobIterator('/app/public/*.txt'))->count();
        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode([
            'root_allows_vfs' => $rootAllowsVfs,
            'blocked_scandir' => $blockedScandir,
            'allowed_scandir' => $allowedScandir,
            'blocked_glob' => $blockedGlob,
            'allowed_glob' => $allowedGlob,
            'blocked_glob_iter' => $blockedGlobIter,
            'allowed_glob_iter' => $allowedGlobIter,
        ], JSON_THROW_ON_ERROR));
        continue;
    }

    // Isolated host workspace write + chdir coexistence check.
    $tmpDir = realpath((string) getenv('RAPIRA_TEST_HOST_DIR'));
    $tmpFile = $tmpDir . '/host-probe.tmp';
    $hostWriteOk = file_put_contents($tmpFile, 'host-ok') === 7;
    $hostRead = file_get_contents($tmpFile);
    unlink($tmpFile);

    $origCwd = getcwd();
    $chdirTmpOk = chdir($tmpDir);
    $cwdAfterTmp = getcwd();
    $chdirConfigOk = chdir('/app/config');
    $cwdAfterConfig = getcwd();
    $relReadFromConfig = trim((string) file_get_contents('settings.ini'));
    $chdirBackOk = chdir('/app');

    // Read-only seek beyond EOF and failed-seek position preservation.
    $fh = fopen('/app/config/settings.ini', 'rb');
    $seekBeyondOk = fseek($fh, 100, SEEK_SET) === 0;
    $seekBeyondPos = ftell($fh);
    $readBeyondEof = fread($fh, 10);
    $seekNegRejected = fseek($fh, -1, SEEK_SET) === -1;
    $seekPosAfterNeg = ftell($fh);
    $seekCurAfterNeg = fseek($fh, 0, SEEK_CUR) === 0;
    fclose($fh);

    // USE_PATH fopen from VFS CWD falls back to host include_path entries.
    $hostIncFile = $tmpDir . '/host-inc.txt';
    file_put_contents($hostIncFile, 'host-inc-ok');
    $prevIncPath = get_include_path();
    set_include_path('.' . PATH_SEPARATOR . $tmpDir);
    $incFh = fopen('host-inc.txt', 'rb', true);
    $hostIncRead = is_resource($incFh) ? stream_get_contents($incFh) : false;
    if (is_resource($incFh)) { fclose($incFh); }
    set_include_path($prevIncPath);
    unlink($hostIncFile);

    // GlobIterator checks.
    $git = new GlobIterator('/app/config/packages/*.yaml');
    $globIterItems = [];
    foreach ($git as $fi) {
        $globIterItems[] = [
            'pathname' => $fi->getPathname(),
            'realpath' => $fi->getRealPath(),
            'readable' => $fi->isReadable(),
            'writable' => $fi->isWritable(),
            'is_file' => $fi->isFile(),
            'size' => $fi->getSize(),
        ];
    }

    // RecursiveDirectoryIterator check.
    $recPaths = [];
    $rit = new RecursiveIteratorIterator(
        new RecursiveDirectoryIterator('/app/config', FilesystemIterator::SKIP_DOTS)
    );
    foreach ($rit as $fi) {
        $recPaths[] = $fi->getPathname();
    }
    sort($recPaths);

    // SplFileInfo + SplFileObject checks.
    $linkInfo = new SplFileInfo('/app/downloads/sub/link.bin');
    $iniObj = new SplFileObject('/app/config/settings.ini', 'r');
    $firstIniLine = trim((string) $iniObj->fgets());

    // OPcache & JIT status (tracked independently).
    $op = function_exists('opcache_get_status') ? opcache_get_status(true) : false;
    $opEnabled = is_array($op) && ($op['opcache_enabled'] ?? false) === true;
    $opScripts = is_array($op) && isset($op['scripts']) ? array_keys($op['scripts']) : [];
    $opHits = is_array($op) ? ($op['opcache_statistics']['hits'] ?? 0) : -1;
    $jitSupported = is_array($op) && isset($op['jit']) && is_array($op['jit']);
    $jitEnabled = $jitSupported && (($op['jit']['enabled'] ?? false) === true);

    $payload = [
        'cwd' => $origCwd,
        'file_exists_hit' => file_exists('/app/worker.php'),
        'file_exists_miss' => file_exists('/app/missing.php'),
        'is_readable' => is_readable('/app/worker.php'),
        'is_writable' => is_writable('/app/worker.php'),
        'is_writeable' => is_writeable('/app/worker.php'),
        'is_file' => is_file('/app/worker.php'),
        'is_dir' => is_dir('/app/config'),
        'is_link' => is_link('/app/downloads/sub/link.bin'),
        'realpath' => realpath('/app/downloads/sub/link.bin'),
        'readlink' => readlink('/app/downloads/sub/link.bin'),
        'link_contents' => file_get_contents('/app/downloads/sub/link.bin'),
        'parse_ini' => parse_ini_file('/app/config/settings.ini'),
        'scandir' => scandir('/app/config/packages'),
        'glob_brace' => glob('/app/config/packages/*.{yaml,yml}', GLOB_BRACE),
        'glob_iter_count' => $git->count(),
        'glob_iter_items' => $globIterItems,
        'rec_paths' => $recPaths,
        'spl_link_readable' => $linkInfo->isReadable(),
        'spl_link_writable' => $linkInfo->isWritable(),
        'spl_link_realpath' => $linkInfo->getRealPath(),
        'spl_link_target' => $linkInfo->getLinkTarget(),
        'spl_file_line' => $firstIniLine,
        'helper' => helper_value(),
        'inc' => inc_value(),
        'ro_fopen' => @fopen('/app/new.txt', 'w') === false,
        'ro_put' => @file_put_contents('/app/worker.php', 'x') === false,
        'ro_unlink' => @unlink('/app/worker.php') === false,
        'ro_mkdir' => @mkdir('/app/newdir') === false,
        'ro_rename' => @rename('/app/worker.php', '/app/other.php') === false,
        'host_write_ok' => $hostWriteOk,
        'host_read' => $hostRead,
        'chdir_tmp_ok' => $chdirTmpOk,
        'cwd_after_tmp' => $cwdAfterTmp === $tmpDir,
        'chdir_config_ok' => $chdirConfigOk,
        'cwd_after_config' => $cwdAfterConfig,
        'rel_read_from_config' => $relReadFromConfig,
        'chdir_back_ok' => $chdirBackOk,
        'seek_beyond_ok' => $seekBeyondOk,
        'seek_beyond_pos' => $seekBeyondPos,
        'read_beyond_eof' => $readBeyondEof,
        'seek_neg_rejected' => $seekNegRejected,
        'seek_pos_after_neg' => $seekPosAfterNeg,
        'seek_cur_after_neg' => $seekCurAfterNeg,
        'host_inc_read' => $hostIncRead,
        'precision' => ini_get('precision'),
        'opcache_validate_timestamps' => ini_get('opcache.validate_timestamps'),
        'op_enabled' => $opEnabled,
        'op_has_worker' => in_array('/app/worker.php', $opScripts, true),
        'op_has_helper' => in_array('/app/src/helper.php', $opScripts, true),
        'op_hits' => $opHits,
        'jit_supported' => $jitSupported,
        'jit_enabled' => $jitEnabled,
    ];

    $ex->writeHead(200, ['content-type' => ['application/json']]);
    $ex->writeBody(json_encode($payload, JSON_THROW_ON_ERROR));
}
"#;
    fs::write(app.join("worker.php"), worker_php).unwrap();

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

    // Delete source tree completely to prove zero runtime dependency on source files.
    fs::remove_dir_all(&app).unwrap();

    let mut srv = PackedProc::spawn(
        &packed_bin,
        &[],
        "http",
        &work.path().join("run"),
        &[("RAPIRA_TEST_HOST_DIR", host_tmp.to_str().unwrap())],
    );

    // 1. Embedded static asset served directly by Rust StaticFiles middleware.
    let StatusBody { status, body } = http_get(srv.addr, "/asset.txt", REQ).expect("GET asset");
    assert_eq!(status, 200, "{}", srv.log());
    assert_eq!(body, b"embedded-static-asset");

    // 2. Default static forbid (.php) routes through to PHP.
    let StatusBody { status, body } =
        http_get(srv.addr, "/sub/secret.php", REQ).expect("GET secret.php");
    assert_eq!(status, 200, "{}", srv.log());
    assert_eq!(body, b"routed-to-php");

    // 3. Comprehensive VFS + SPL + OPcache + JIT + embedded php.ini checks.
    let StatusBody { status, body } = http_get(srv.addr, "/vfs", REQ).expect("GET /vfs");
    assert_eq!(status, 200, "{}", srv.log());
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
        serde_json::json!(["/app/config/packages/a.yaml", "/app/config/packages/b.yml"])
    );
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
    assert_eq!(v["spl_file_line"], "k = \"v\"");
    assert_eq!(v["helper"], "from-helper");
    assert_eq!(v["inc"], "from-inc");
    assert_eq!(v["ro_fopen"], true);
    assert_eq!(v["ro_put"], true);
    assert_eq!(v["ro_unlink"], true);
    assert_eq!(v["ro_mkdir"], true);
    assert_eq!(v["ro_rename"], true);
    assert_eq!(v["host_write_ok"], true);
    assert_eq!(v["host_read"], "host-ok");
    assert_eq!(v["chdir_tmp_ok"], true);
    assert_eq!(v["cwd_after_tmp"], true);
    assert_eq!(v["chdir_config_ok"], true);
    assert_eq!(v["cwd_after_config"], "/app/config");
    assert_eq!(v["rel_read_from_config"], "k = \"v\"");
    assert_eq!(v["chdir_back_ok"], true);
    assert_eq!(v["seek_beyond_ok"], true);
    assert_eq!(v["seek_beyond_pos"], 100);
    assert_eq!(v["read_beyond_eof"], "");
    assert_eq!(v["seek_neg_rejected"], true);
    assert_eq!(v["seek_pos_after_neg"], 100);
    assert_eq!(v["seek_cur_after_neg"], true);
    assert_eq!(v["host_inc_read"], "host-inc-ok");
    assert_eq!(v["precision"], "7");
    assert_eq!(
        v["opcache_validate_timestamps"], "0",
        "mandatory VFS override must apply globally even after trailing [PATH=...]: {v}"
    );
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

    // 4. sendFile() slice + relative symlink from VFS.
    let StatusBody { status, body } = http_get(srv.addr, "/sendfile", REQ).expect("GET sendfile");
    assert_eq!(status, 200, "{}", srv.log());
    assert_eq!(body, b"456789");

    let StatusBody { status, body } =
        http_get(srv.addr, "/sendfile-rel", REQ).expect("GET sendfile-rel");
    assert_eq!(status, 200, "{}", srv.log());
    assert_eq!(body, b"0123456789abcdef");

    // 5. open_basedir enforcement in VFS dir_opener, glob(), and GlobIterator.
    let StatusBody { status, body } =
        http_get(srv.addr, "/open-basedir", REQ).expect("GET /open-basedir");
    assert_eq!(status, 200, "{}", srv.log());
    let obd: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|e| panic!("invalid JSON {e}: {}", String::from_utf8_lossy(&body)));
    assert_eq!(obd["root_allows_vfs"], true, "{obd}");
    assert_eq!(obd["blocked_scandir"], true, "{obd}");
    assert_eq!(obd["allowed_scandir"], true, "{obd}");
    assert_eq!(obd["blocked_glob"], true, "{obd}");
    assert_eq!(
        obd["allowed_glob"],
        serde_json::json!(["/app/public/asset.txt"]),
        "{obd}"
    );
    assert_eq!(obd["blocked_glob_iter"], 0, "{obd}");
    assert_eq!(obd["allowed_glob_iter"], 1, "{obd}");

    srv.stop();
}

#[test]
fn packed_binary_extract_dir_runs_from_disk_and_is_idempotent() {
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
        'writable' => is_writable(__FILE__),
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
    let mut first_dir: Option<PathBuf> = None;

    // Run twice against the same --extract-dir to confirm idempotent reuse without rewriting files.
    for run in 0..2 {
        let mut srv = PackedProc::spawn(
            &packed_bin,
            &["--extract-dir", extract_dir.to_str().unwrap()],
            "http",
            &work.path().join(format!("run-{run}")),
            &[],
        );
        let StatusBody { status, body } = http_get(srv.addr, "/", REQ).expect("GET /");
        assert_eq!(status, 200, "run {run}: {}", srv.log());
        let v: Value = serde_json::from_slice(&body).unwrap();
        let dir = PathBuf::from(v["dir"].as_str().unwrap());
        assert_eq!(
            dir.parent(),
            Some(expected_parent.as_path()),
            "run {run}: {v}"
        );
        assert_eq!(v["writable"], true, "run {run}");
        assert_eq!(v["precision"], "6", "run {run}");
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

    let mut srv = PackedProc::spawn(&packed_bin, &[], "grpc", &work.path().join("run"), &[]);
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

    // Prepare a valid packed binary to test repacking rejection.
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
