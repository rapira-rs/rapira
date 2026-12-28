use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use serde_json::Value;

use crate::harness::{BOOT, php_extension, rapira_bin, scratch_dir, signal};

const SIG_WAIT: Duration = Duration::from_secs(3);

fn run_php(
    dir: &std::path::Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    envs: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(rapira_bin());
    cmd.arg("php")
        .args(args)
        .current_dir(dir)
        .env_remove("PHPRC")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Some(input) = stdin_bytes {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn rapira php");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(input)
            .expect("write stdin");
        child.wait_with_output().expect("wait rapira php")
    } else {
        cmd.stdin(Stdio::null());
        cmd.output().expect("run rapira php")
    }
}

#[test]
fn php_sapi_argv_server_env_cwd_and_symlink() {
    let work = scratch_dir();
    let sub = work.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let target = sub.join("real_script.php");
    let link = work.join("link_script.php");
    fs::write(
        &target,
        r#"<?php
echo json_encode([
    'sapi' => PHP_SAPI,
    'has_binary' => PHP_BINARY !== '',
    'cwd' => getcwd(),
    'mode' => \Rapira\get_mode()->name,
    'argc' => $argc,
    'argv' => $argv,
    'php_self' => $_SERVER['PHP_SELF'] ?? null,
    'script_name' => $_SERVER['SCRIPT_NAME'] ?? null,
    'script_filename' => $_SERVER['SCRIPT_FILENAME'] ?? null,
    'path_translated' => $_SERVER['PATH_TRANSLATED'] ?? null,
    'file' => __FILE__,
    'getenv' => getenv('TEST_CLI_VAR'),
    'server_env' => $_SERVER['TEST_CLI_VAR'] ?? null,
]);
"#,
    )
    .unwrap();
    symlink("sub/real_script.php", &link).unwrap();

    let out = run_php(
        &work,
        &["link_script.php", "--alpha", "--", "--beta"],
        None,
        &[("TEST_CLI_VAR", "cli-value-42")],
    );
    assert!(
        out.status.success(),
        "status={:?}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON output from script");
    let expected_cwd = fs::canonicalize(&work).unwrap();
    let expected_target = fs::canonicalize(&target).unwrap();
    assert_eq!(json["sapi"], "cli");
    assert_eq!(json["has_binary"], true);
    assert_eq!(json["cwd"], expected_cwd.to_string_lossy().as_ref());
    assert_eq!(json["mode"], "Classic");
    assert_eq!(json["argc"], 4);
    assert_eq!(
        json["argv"],
        serde_json::json!(["link_script.php", "--alpha", "--", "--beta"])
    );
    assert_eq!(json["php_self"], "link_script.php");
    assert_eq!(json["script_name"], "link_script.php");
    assert_eq!(json["script_filename"], "link_script.php");
    assert_eq!(json["path_translated"], "link_script.php");
    assert_eq!(json["file"], expected_target.to_string_lossy().as_ref());
    assert_eq!(json["getenv"], "cli-value-42");
    assert_eq!(json["server_env"], "cli-value-42");
}

#[test]
fn php_shebang_is_skipped() {
    let work = scratch_dir();
    let script = work.join("shebang.php");
    fs::write(
        &script,
        "#!/usr/bin/env rapira php\n<?php\necho \"ok-shebang\";\n",
    )
    .unwrap();

    let out = run_php(&work, &[script.to_str().unwrap()], None, &[]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"ok-shebang");
}

#[test]
fn php_stdio_dup_close_safety_and_binary_stdout() {
    let work = scratch_dir();
    let script = work.join("stdio.php");
    fs::write(
        &script,
        r#"<?php
$hIn = fopen('php://stdin', 'rb');
fclose($hIn);
$first = fread(STDIN, 4);
$rest = stream_get_contents(STDIN);

$hOut = fopen('php://stdout', 'wb');
fwrite($hOut, 'wrap-out|');
fclose($hOut);

$hErr = fopen('php://stderr', 'wb');
fwrite($hErr, 'wrap-err|');
fclose($hErr);

fwrite(STDOUT, "in={$first}:{$rest}|");
fwrite(STDERR, 'const-err');
echo "bin:\x00\xff\xfe:end";
"#,
    )
    .unwrap();

    let out = run_php(&work, &[script.to_str().unwrap()], Some(b"pingpong"), &[]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"wrap-out|in=ping:pong|bin:\x00\xff\xfe:end");
    assert_eq!(out.stderr, b"wrap-err|const-err");

    // Open php://stdin before reading STDIN so STDIN's 8 KiB read buffer has not drained the pipe.
    let wrapper_read_script = work.join("stdio_wrapper_read.php");
    fs::write(
        &wrapper_read_script,
        r#"<?php
$hIn = fopen('php://stdin', 'rb');
echo stream_get_contents($hIn);
fclose($hIn);
"#,
    )
    .unwrap();
    let wrapper_out = run_php(
        &work,
        &[wrapper_read_script.to_str().unwrap()],
        Some(b"pipe-wrapper-data"),
        &[],
    );
    assert!(
        wrapper_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&wrapper_out.stderr)
    );
    assert_eq!(wrapper_out.stdout, b"pipe-wrapper-data");
}

#[test]
fn php_exit_codes_and_shutdown_handlers() {
    struct Case {
        name: &'static str,
        code: &'static str,
        want_exit: i32,
        want_stdout: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "normal zero exit",
            code: "<?php echo 'ok';",
            want_exit: 0,
            want_stdout: Some("ok"),
        },
        Case {
            name: "explicit integer exit status",
            code: "<?php exit(42);",
            want_exit: 42,
            want_stdout: Some(""),
        },
        Case {
            name: "string exit writes message and exits zero",
            code: "<?php exit('bye');",
            want_exit: 0,
            want_stdout: Some("bye"),
        },
        Case {
            name: "uncaught exception exits 255",
            code: "<?php throw new RuntimeException('boom');",
            want_exit: 255,
            want_stdout: None,
        },
        Case {
            name: "parse error exits 255",
            code: "<?php function broken(",
            want_exit: 255,
            want_stdout: None,
        },
        Case {
            name: "shutdown function exit overrides exit status",
            code: "<?php register_shutdown_function(static function (): void { exit(7); });",
            want_exit: 7,
            want_stdout: Some(""),
        },
    ];

    let work = scratch_dir();
    for (idx, case) in cases.iter().enumerate() {
        let script = work.join(format!("exit_{idx}.php"));
        fs::write(&script, case.code).unwrap();
        let out = run_php(&work, &[script.to_str().unwrap()], None, &[]);
        assert_eq!(
            out.status.code(),
            Some(case.want_exit),
            "case={} stderr={}",
            case.name,
            String::from_utf8_lossy(&out.stderr)
        );
        if let Some(want_stdout) = case.want_stdout {
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                want_stdout,
                "case={}",
                case.name
            );
        }
    }
}

#[test]
fn php_ini_c_n_and_d_precedence() {
    let work = scratch_dir();
    let ini_path = work.join("custom.ini");
    let opcache_line = php_extension("opcache.so")
        .map(|p| format!("zend_extension={}\n", p.display()))
        .unwrap_or_default();
    fs::write(
        &ini_path,
        format!("{opcache_line}precision=7\nmax_execution_time=9\n"),
    )
    .unwrap();

    let script = work.join("ini.php");
    fs::write(
        &script,
        r#"<?php
echo json_encode([
    'precision' => ini_get('precision'),
    'max_execution_time' => ini_get('max_execution_time'),
    'html_errors' => ini_get('html_errors'),
    'memory_limit' => ini_get('memory_limit'),
    'log_errors' => ini_get('log_errors'),
    'error_prepend_string' => ini_get('error_prepend_string'),
    'error_append_string' => ini_get('error_append_string'),
    'arg_separator_output' => ini_get('arg_separator.output'),
    'opcache_enable_cli' => ini_get('opcache.enable_cli'),
    'opcache_loaded' => extension_loaded('Zend OPcache'),
]);
"#,
    )
    .unwrap();

    let out = run_php(
        &work,
        &[
            "-c",
            ini_path.to_str().unwrap(),
            "-d",
            "memory_limit=-1",
            "-d",
            "max_execution_time=12",
            "-d",
            "log_errors",
            "-d",
            "error_prepend_string=;bar",
            "-d",
            "error_append_string=!0",
            "-d",
            "arg_separator.output=&",
            script.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("ini JSON output");
    assert_eq!(json["precision"], "7");
    assert_eq!(json["max_execution_time"], "12");
    assert_eq!(json["html_errors"], "0");
    assert_eq!(json["memory_limit"], "-1");
    assert_eq!(json["log_errors"], "1");
    assert_eq!(json["error_prepend_string"], ";bar");
    assert_eq!(json["error_append_string"], "!0");
    assert_eq!(json["arg_separator_output"], "&");
    if json["opcache_loaded"] == true {
        assert_eq!(json["opcache_enable_cli"], "1");
    }

    let out_n = run_php(
        &work,
        &["-n", script.to_str().unwrap()],
        None,
        &[("PHPRC", ini_path.to_str().unwrap())],
    );
    assert!(out_n.status.success());
    let json_n: Value = serde_json::from_slice(&out_n.stdout).expect("-n JSON output");
    assert_ne!(json_n["precision"], "7");
}

#[test]
fn php_missing_script_returns_error() {
    let work = scratch_dir();
    let missing = work.join("does_not_exist.php");
    let out_missing = run_php(&work, &[missing.to_str().unwrap()], None, &[]);
    assert_eq!(out_missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_missing.stderr).contains("Could not open input file:"),
        "stderr={}",
        String::from_utf8_lossy(&out_missing.stderr)
    );
}

#[test]
fn php_ignores_shell_otel_env() {
    let work = scratch_dir();
    let otel_script = work.join("otel.php");
    fs::write(
        &otel_script,
        r#"<?php
use Rapira\OpenTelemetry\Scope;
use Rapira\OpenTelemetry\Trace\Span;
use Rapira\OpenTelemetry\Trace\SpanKind;
use Rapira\OpenTelemetry\Trace\Status;
use Rapira\OpenTelemetry\Trace\StatusCode;

$span = new Span(
    traceId: str_repeat('1', 32),
    spanId: str_repeat('2', 16),
    parentSpanId: null,
    name: 'cli-noop',
    kind: SpanKind::Internal,
    startTime: 100,
    endTime: 200,
    scope: new Scope('test'),
    status: new Status(StatusCode::Ok),
);
\Rapira\OpenTelemetry\export_span($span);
echo 'otel-ok';
"#,
    )
    .unwrap();
    let out_otel = run_php(
        &work,
        &[otel_script.to_str().unwrap()],
        None,
        &[("OTEL_TRACES_EXPORTER", "console")],
    );
    assert!(
        out_otel.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_otel.stderr)
    );
    assert_eq!(out_otel.stdout, b"otel-ok");
}

#[test]
fn php_broken_pipe_exits_255() {
    use std::io::Read as _;

    let work = scratch_dir();
    let script = work.join("pipe_flood.php");
    fs::write(
        &script,
        "<?php $chunk = str_repeat('A', 65536); for ($i = 0; $i < 256; $i++) { echo $chunk; }\n",
    )
    .unwrap();

    let mut child = Command::new(rapira_bin())
        .arg("php")
        .arg(&script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pipe flood rapira php");

    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut head = [0u8; 16];
    stdout.read_exact(&mut head).expect("read initial chunk");
    drop(stdout);

    let status = child.wait().expect("wait child after closing pipe reader");
    assert_eq!(status.code(), Some(255));
}

#[test]
fn php_sigint_and_sigterm_terminate_immediately() {
    struct Case {
        name: &'static str,
        sig: i32,
        want_code: i32,
    }
    let cases = [
        Case {
            name: "SIGINT terminates with 130",
            sig: libc::SIGINT,
            want_code: 128 + libc::SIGINT,
        },
        Case {
            name: "SIGTERM terminates with 143",
            sig: libc::SIGTERM,
            want_code: 128 + libc::SIGTERM,
        },
    ];

    let work = scratch_dir();
    let ready = work.join("ready");
    let script = work.join("sleep.php");
    fs::write(
        &script,
        format!(
            "<?php file_put_contents({:?}, 'ok'); sleep(30);\n",
            ready.to_string_lossy()
        ),
    )
    .unwrap();

    for case in cases {
        let _ = fs::remove_file(&ready);
        let mut child = Command::new(rapira_bin())
            .arg("php")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sleeping rapira php");

        let booted = tests::poll(SIG_WAIT, || ready.exists().then_some(())).is_some();
        assert!(booted, "case={}: script did not reach sleep", case.name);

        signal(child.id(), case.sig);
        let status = tests::poll(SIG_WAIT, || child.try_wait().expect("try_wait"))
            .expect("rapira php did not terminate promptly on signal");
        assert_eq!(status.code(), Some(case.want_code), "case={}", case.name);
    }
}

#[test]
fn php_putenv_is_inherited_by_child_processes() {
    let work = scratch_dir();
    let script = work.join("putenv_child.php");
    fs::write(
        &script,
        r#"<?php
putenv('RAPIRA_CLI_CHILD_VAR=inherited-ok');
echo getenv('RAPIRA_CLI_CHILD_VAR') . '|' . trim((string) shell_exec('sh -c \'printf %s "$RAPIRA_CLI_CHILD_VAR"\''));
"#,
    )
    .unwrap();

    let out = run_php(&work, &[script.to_str().unwrap()], None, &[]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "inherited-ok|inherited-ok"
    );
}

#[test]
fn php_sigusr1_keeps_default_os_disposition() {
    use std::os::unix::process::ExitStatusExt as _;

    let work = scratch_dir();
    let ready = work.join("ready_usr1");
    let script = work.join("sleep_usr1.php");
    fs::write(
        &script,
        format!(
            "<?php file_put_contents({:?}, 'ok'); sleep(30);\n",
            ready.to_string_lossy()
        ),
    )
    .unwrap();

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let mut guard = ChildGuard(
        Command::new(rapira_bin())
            .arg("php")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sleeping rapira php"),
    );

    let booted = tests::poll(BOOT, || ready.exists().then_some(())).is_some();
    assert!(booted, "script did not reach sleep");

    signal(guard.0.id(), libc::SIGUSR1);
    let status = tests::poll(SIG_WAIT, || guard.0.try_wait().expect("try_wait"));
    assert_eq!(
        status
            .expect("rapira php swallowed SIGUSR1 instead of keeping default OS disposition")
            .signal(),
        Some(libc::SIGUSR1)
    );
}

#[test]
fn php_finish_request_throws_error_in_cli_mode() {
    let work = scratch_dir();
    let script = work.join("finish_cli.php");
    fs::write(
        &script,
        r#"<?php
try {
    rapira_finish_request();
    echo 'returned';
} catch (\Error $e) {
    echo 'caught:' . $e->getMessage();
}
"#,
    )
    .unwrap();

    let out = run_php(&work, &[script.to_str().unwrap()], None, &[]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("caught:") && stdout.contains("CLI mode"),
        "expected Error in CLI mode, got {stdout:?}"
    );
}
