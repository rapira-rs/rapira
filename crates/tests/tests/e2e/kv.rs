use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rapira_config::Mode;
use serde_json::Value;
use tests::wire::submit;
use tests::{StatusBody, drain, fixture, poll, req, server_log};

use crate::harness::{Spawn, assert_exit_code, rapira_bin, scratch_dir, signal};

/// CLI `rapira php` stays classic PHP only and never registers KV classes or functions.
#[test]
fn rapira_php_does_not_expose_kv_symbols() {
    let dir = scratch_dir();
    let script = dir.join("check_kv.php");
    std::fs::write(
        &script,
        r#"<?php
echo json_encode([
    'fn' => function_exists('Rapira\\Kv\\get_client'),
    'client' => interface_exists('Rapira\\Kv\\KvClient'),
    'storage' => interface_exists('Rapira\\Kv\\KvStorage'),
    'err' => class_exists('Rapira\\Kv\\Exception\\StorageException'),
]);
"#,
    )
    .unwrap();

    let out = Command::new(rapira_bin())
        .arg("php")
        .arg(&script)
        .env_remove("PHPRC")
        .stdin(Stdio::null())
        .output()
        .expect("run rapira php");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("parse json");
    assert_eq!(json["fn"], false);
    assert_eq!(json["client"], false);
    assert_eq!(json["storage"], false);
    assert_eq!(json["err"], false);
}

/// Calling `\Rapira\Kv\get_client()` without a `[kv]` section throws `NoClientError`.
#[test]
fn get_client_without_kv_config_throws_no_client_error() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("kv/no_client.php")).spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "error:rapira");
    Ok(())
}

/// Exercises the full `KvClient`, `KvStorage`, and `Future` contract with the in-memory driver
/// in dispatcher mode, including shared state across ZTS worker threads.
#[test]
fn memory_kv_contract_and_shared_state_in_dispatcher_mode() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Dispatcher, fixture("kv/memory_dispatcher.php"))
        .workers(2)
        .toml(
            "[kv.zeta]\ndriver = \"memory\"\nmemory_limit_mb = 1\nsweep_interval_sec = 0\n\
             [kv.alpha]\ndriver = \"memory\"\nmemory_limit_mb = 4\nsweep_interval_sec = 0\n",
        )
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/contract"))?);
    assert_eq!(status, 200, "body: {body:?}");
    let json: Value = serde_json::from_str(&body).expect("parse json");
    assert_eq!(json["same_client"], true);
    assert_eq!(json["same_storage"], true);
    assert_eq!(json["names"], serde_json::json!(["zeta", "alpha"]));
    assert_eq!(json["zeta_name"], "zeta");
    assert_eq!(json["alpha_name"], "alpha");
    assert_eq!(json["no_storage"], "ok");
    assert_eq!(json["absent_get"], Value::Null);
    assert_eq!(json["absent_has"], false);
    assert_eq!(json["inline_complete"], true);
    assert_eq!(json["set_ret"], Value::Null);
    assert_eq!(json["set_repeat"], Value::Null);
    assert_eq!(json["empty_get"], "");
    assert_eq!(json["empty_has"], true);
    assert_eq!(json["bin_roundtrip"], true);
    assert_eq!(
        json["many_keys"],
        serde_json::json!(["-", "second", 42, "first"])
    );
    assert_eq!(json["many_key_42_is_int"], true);
    assert_eq!(
        json["many_vals"],
        serde_json::json!(["dash", "2", "answer", "1"])
    );
    assert_eq!(json["empty_get_many"], serde_json::json!([]));
    assert_eq!(json["empty_set_many"], Value::Null);
    assert_eq!(json["empty_del_many"], Value::Null);
    assert_eq!(
        json["assoc_get_many"],
        serde_json::json!({"first": "1", "second": "2"})
    );
    assert_eq!(json["assoc_del_gone"], true);
    assert_eq!(json["after_del"], serde_json::json!([false, false, true]));
    assert_eq!(json["set_ttl_missing"], false);
    assert_eq!(json["set_ttl_clear"], true);
    assert_eq!(json["set_ttl_short"], true);
    assert_eq!(json["expired_get"], Value::Null);
    assert_eq!(json["expired_has"], false);
    assert_eq!(json["expired_set_ttl"], false);
    assert_eq!(json["expired_set_ttl_absent"], Value::Null);
    assert_eq!(json["after_clear_zeta"], Value::Null);
    assert_eq!(json["after_clear_alpha"], "alive");
    assert_eq!(
        json["wt_reflection"],
        serde_json::json!({
            "iface_param_count": 1,
            "iface_param_name": "timeout",
            "iface_param_type": "int",
            "iface_param_nullable": true,
            "iface_param_optional": false,
            "iface_return": "static",
            "iface_return_nullable": false,
            "impl_param_count": 1,
            "impl_param_name": "timeout",
            "impl_param_type": "int",
            "impl_param_nullable": true,
            "impl_param_optional": false,
            "impl_return": "static",
            "impl_return_nullable": false,
        })
    );
    assert_eq!(
        json["wt_immutability"],
        serde_json::json!({
            "timed_differs": true,
            "base_unchanged": true,
            "timed_name": "alpha",
            "chained_name": "alpha",
            "min_name": "alpha",
            "reset_differs_timed": true,
            "reset_differs_base": true,
            "reset_name": "alpha",
            "max_differs": true,
        })
    );
    assert_eq!(
        json["wt_crud"],
        serde_json::json!({
            "timed_get": "yes",
            "alpha_get": "yes",
            "reset_get": "yes",
            "max_get": "yes",
            "zeta_isolated": Value::Null,
            "timed_has": true,
            "timed_get_many": {"m1": "v1", "m2": "v2"},
            "timed_set_ttl": true,
        })
    );
    assert_eq!(
        json["wt_after_del"],
        serde_json::json!({
            "alpha_has_deleted": false,
            "alpha_get_many_deleted": [],
        })
    );
    assert_eq!(
        json["wt_after_clear"],
        serde_json::json!({
            "alpha_cleared": Value::Null,
            "zeta_preserved": "alive",
        })
    );
    assert_eq!(json["wt_missing_arg"], "ArgumentCountError");
    assert_eq!(json["clone_blocked"], 4);

    for (label, val) in json["value_errors"].as_object().unwrap() {
        assert_eq!(val, "ValueError", "expected ValueError for {label}");
    }
    for (label, val) in json["type_errors"].as_object().unwrap() {
        assert_eq!(val, "TypeError", "expected TypeError for {label}");
    }

    // Hold the writer worker busy while a second worker reads so LIFO wakeup cannot reuse one worker.
    let ready = srv.dir.join("disp_ready");
    let release = srv.dir.join("disp_release");
    let addr = srv.addr;
    let write_path = format!(
        "/write-hold?ready={}&release={}",
        ready.display(),
        release.display()
    );
    let writer =
        thread::spawn(move || drain(submit(addr, req(&write_path)).expect("submit write")));
    assert!(
        poll(Duration::from_secs(5), || ready.exists().then_some(())).is_some(),
        "writer did not signal ready"
    );
    let read = drain(submit(srv.addr, req("/read"))?);
    std::fs::write(&release, [])?;
    let written = writer.join().expect("join writer");
    assert_eq!(written.status, 200, "body: {:?}", written.body);
    assert_eq!(read.status, 200, "body: {:?}", read.body);
    let read_json: Value = serde_json::from_str(&read.body).expect("parse read json");
    assert_ne!(
        read_json["worker"].as_str(),
        Some(written.body.as_str()),
        "reader must run on a second ZTS worker while writer is held"
    );
    assert_eq!(read_json["val"], format!("from:{}", written.body));
    Ok(())
}

/// Client plugins work in classic and worker modes as well as dispatcher mode, keeping state across requests.
#[test]
fn memory_kv_works_in_classic_and_worker_modes() -> anyhow::Result<()> {
    let classic = Spawn::http(Mode::Classic, fixture("kv/memory_classic.php"))
        .toml("[kv.cache]\ndriver = \"memory\"\nmemory_limit_mb = 4\nsweep_interval_sec = 0\n")
        .spawn();
    assert_eq!(drain(submit(classic.addr, req("/put"))?).body, "stored");
    assert_eq!(
        drain(submit(classic.addr, req("/get"))?).body,
        "persisted-across-requests"
    );

    let worker = Spawn::http(Mode::Worker, fixture("kv/memory_worker.php"))
        .workers(2)
        .toml("[kv.cache]\ndriver = \"memory\"\nmemory_limit_mb = 4\nsweep_interval_sec = 0\n")
        .spawn();
    let ready = worker.dir.join("worker_ready");
    let release = worker.dir.join("worker_release");
    let addr = worker.addr;
    let put_path = format!(
        "/put-hold?ready={}&release={}",
        ready.display(),
        release.display()
    );
    let writer = thread::spawn(move || drain(submit(addr, req(&put_path)).expect("submit put")));
    assert!(
        poll(Duration::from_secs(5), || ready.exists().then_some(())).is_some(),
        "worker writer did not signal ready"
    );
    let read = drain(submit(worker.addr, req("/get"))?);
    std::fs::write(&release, [])?;
    let written = writer.join().expect("join worker writer");
    let writer_token = written
        .body
        .strip_prefix("stored:")
        .unwrap_or_else(|| panic!("unexpected writer body: {:?}", written.body));
    let reader_rest = read
        .body
        .strip_prefix("same:")
        .unwrap_or_else(|| panic!("unexpected reader body: {:?}", read.body));
    let (reader_token, val) = reader_rest
        .split_once(':')
        .unwrap_or_else(|| panic!("malformed reader body: {:?}", read.body));
    assert_ne!(
        reader_token, writer_token,
        "reader must run on a second worker while writer is held"
    );
    assert_eq!(val, format!("from:{writer_token}"));
    Ok(())
}

struct MockTcpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockTcpServer {
    fn start(
        label: &'static str,
        on_conn: impl Fn(std::net::TcpStream, &AtomicBool) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect(label);
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            let on_conn = Arc::new(on_conn);
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let flag = Arc::clone(&stop_flag);
                        let cb = Arc::clone(&on_conn);
                        conns.push(thread::spawn(move || cb(stream, &flag)));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockTcpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

enum RespRead {
    Command(Vec<String>),
    Timeout,
    Eof,
}

fn read_resp_command<R: BufRead>(reader: &mut R) -> RespRead {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return RespRead::Eof,
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return RespRead::Timeout;
        }
        Err(_) => return RespRead::Eof,
    }
    let Some(count) = line
        .trim()
        .strip_prefix('*')
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return RespRead::Eof;
    };
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return RespRead::Eof,
            Ok(_) => {}
        }
        let Some(len) = line
            .trim()
            .strip_prefix('$')
            .and_then(|s| s.parse::<usize>().ok())
        else {
            return RespRead::Eof;
        };
        let mut buf = vec![0u8; len + 2];
        if reader.read_exact(&mut buf).is_err() {
            return RespRead::Eof;
        }
        args.push(String::from_utf8_lossy(&buf[..len]).into_owned());
    }
    RespRead::Command(args)
}

fn serve_resp_conn(
    stream: std::net::TcpStream,
    stop: &AtomicBool,
    mut handle_cmd: impl FnMut(&str, &[String]) -> Option<Vec<u8>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut writer = stream.try_clone().expect("clone stream");
    let mut reader = BufReader::new(stream);
    while !stop.load(Ordering::Relaxed) {
        let args = match read_resp_command(&mut reader) {
            RespRead::Command(args) => args,
            RespRead::Timeout => continue,
            RespRead::Eof => break,
        };
        let cmd = args
            .first()
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_default();
        let Some(reply) = handle_cmd(&cmd, &args) else {
            break;
        };
        if writer.write_all(&reply).is_err() {
            break;
        }
    }
}

/// Minimal RESP2 server for exercising pending `Future` timeouts, repeat `StorageException` identity,
/// backend timeouts, and unawaited failure host logging without requiring an external Redis daemon.
fn start_mock_resp_server() -> MockTcpServer {
    let blackhole = AtomicBool::new(false);
    MockTcpServer::start("bind mock resp", move |stream, stop| {
        handle_resp_conn(stream, stop, &blackhole);
    })
}

fn has_px_500(args: &[String]) -> bool {
    args.get(3).is_some_and(|s| s.eq_ignore_ascii_case("PX"))
        && args.get(4).map(String::as_str) == Some("500")
}

fn sleep_while(flag: &AtomicBool, stop: &AtomicBool, step: Duration) {
    while flag.load(Ordering::Acquire) && !stop.load(Ordering::Relaxed) {
        thread::sleep(step);
    }
}

fn crc16_xmodem_slot(key: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &byte in key {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc % 16_384
}

fn handle_resp_conn(stream: std::net::TcpStream, stop: &AtomicBool, blackhole: &AtomicBool) {
    if blackhole.load(Ordering::Acquire) {
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    let mut in_multi = false;
    let mut saw_slow_persist = false;
    serve_resp_conn(stream, stop, |cmd, args| match cmd {
        "MULTI" => {
            in_multi = true;
            saw_slow_persist = false;
            Some(b"+OK\r\n".to_vec())
        }
        "EXEC" => {
            in_multi = false;
            if saw_slow_persist {
                thread::sleep(Duration::from_millis(250));
            }
            saw_slow_persist = false;
            Some(b"*2\r\n:1\r\n:1\r\n".to_vec())
        }
        _ if in_multi => {
            if cmd == "PERSIST" && args.get(1).map(String::as_str) == Some("slow-persist") {
                saw_slow_persist = true;
            }
            Some(b"+QUEUED\r\n".to_vec())
        }
        "PING" => Some(b"+PONG\r\n".to_vec()),
        "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
        "GET" => match args.get(1).map(String::as_str) {
            Some("sync") => Some(b"$4\r\nsync\r\n".to_vec()),
            Some("slow-err") => {
                thread::sleep(Duration::from_millis(80));
                Some(b"-ERR simulated backend failure\r\n".to_vec())
            }
            Some(key) if key.starts_with("slow-") => {
                thread::sleep(Duration::from_millis(180));
                let body = format!("reply:{key}");
                Some(format!("${}\r\n{body}\r\n", body.len()).into_bytes())
            }
            Some("drop-and-stall") => {
                blackhole.store(true, Ordering::Release);
                None
            }
            Some("hang") => {
                thread::sleep(Duration::from_millis(350));
                None
            }
            Some("unawaited-fail") => {
                thread::sleep(Duration::from_millis(30));
                Some(b"-ERR unawaited boom\r\n".to_vec())
            }
            Some("drain-hang") => {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(20));
                }
                None
            }
            _ => Some(b"$-1\r\n".to_vec()),
        },
        "MGET" => {
            thread::sleep(Duration::from_millis(250));
            Some(b"*1\r\n$-1\r\n".to_vec())
        }
        "EXISTS" => {
            if args.get(1).map(String::as_str) == Some("slow-has") {
                thread::sleep(Duration::from_millis(250));
            }
            Some(b":0\r\n".to_vec())
        }
        "MSET" => {
            if args.get(1).map(String::as_str) == Some("slow-mset-no-ttl") {
                thread::sleep(Duration::from_millis(250));
            }
            Some(b"+OK\r\n".to_vec())
        }
        "SET" => {
            match args.get(1).map(String::as_str) {
                Some("slow-mset" | "slow-set") => {
                    if !has_px_500(args) {
                        return Some(b"-ERR unexpected ttl\r\n".to_vec());
                    }
                    thread::sleep(Duration::from_millis(250));
                }
                Some("slow-set-no-ttl") => {
                    if args.len() != 3 {
                        return Some(b"-ERR unexpected ttl\r\n".to_vec());
                    }
                    thread::sleep(Duration::from_millis(250));
                }
                _ => {}
            }
            Some(b"+OK\r\n".to_vec())
        }
        "UNLINK" => {
            if matches!(
                args.get(1).map(String::as_str),
                Some("slow-del" | "slow-mdel")
            ) {
                thread::sleep(Duration::from_millis(250));
            }
            Some(b":1\r\n".to_vec())
        }
        "PEXPIRE" => {
            if args.get(1).map(String::as_str) == Some("slow-ttl") {
                if args.get(2).map(String::as_str) != Some("500") {
                    return Some(b"-ERR unexpected ttl\r\n".to_vec());
                }
                thread::sleep(Duration::from_millis(250));
            }
            Some(b":1\r\n".to_vec())
        }
        "FLUSHDB" => {
            thread::sleep(Duration::from_millis(250));
            Some(b"+OK\r\n".to_vec())
        }
        _ => Some(b"+OK\r\n".to_vec()),
    });
}

/// Exercises async pending `Future` semantics (await(0) TimeoutException, repeat StorageException
/// identity, backend timeout -> StorageException, and unawaited failure host logging) via Redis driver.
#[test]
fn pending_future_timeout_error_identity_and_unawaited_logging() -> anyhow::Result<()> {
    let mock = start_mock_resp_server();
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .json_log()
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{}\"\ntimeout_ms = 200\nconnect_timeout_ms = 1000\n",
            mock.addr
        ))
        .spawn();

    let slow = drain(submit(srv.addr, req("/slow-error"))?);
    assert_eq!(slow.status, 200, "body: {:?}", slow.body);
    let json: Value = serde_json::from_str(&slow.body).expect("parse json");
    assert_eq!(json["not_complete_initially"], true);
    assert_eq!(json["await_zero_timed_out"], true);
    assert_eq!(json["complete_after_await"], true);
    assert_eq!(json["got_storage_exception"], true);
    assert_eq!(json["same_exception_instance"], true);

    let unawaited = drain(submit(srv.addr, req("/unawaited-error"))?);
    assert_eq!(unawaited.status, 200);
    assert_eq!(unawaited.body, "dropped");

    let found = poll(Duration::from_secs(3), || {
        server_log::records(&srv.log_file())
            .into_iter()
            .any(|r| {
                r.message.contains("unawaited future failed")
                    && r.message.contains("unawaited boom")
            })
            .then_some(())
    });
    assert!(found.is_some(), "expected unawaited failure in host log");

    let timeout = drain(submit(srv.addr, req("/backend-timeout"))?);
    assert_eq!(timeout.status, 200, "body: {:?}", timeout.body);
    assert_eq!(timeout.body, "storage-timeout:yes");

    srv.stop();
    Ok(())
}

/// Verifies `KvStorage::withTimeout()` overrides (longer, shorter, sub-ms, null reset, PHP_INT_MAX),
/// call-time deadline start, `Future::await()` independence, and reconnect bounding.
#[test]
fn kv_with_timeout_overrides_call_time_await_and_reconnect() -> anyhow::Result<()> {
    let mock_long = start_mock_resp_server();
    let mut srv_long = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{}\"\ntimeout_ms = 80\nconnect_timeout_ms = 1000\n",
            mock_long.addr
        ))
        .spawn();
    let longer = drain(submit(srv_long.addr, req("/timeout-longer"))?);
    assert_eq!(longer.status, 200, "body: {:?}", longer.body);
    let long_json: Value = serde_json::from_str(&longer.body).expect("parse longer json");
    assert_eq!(long_json["base_timed_out"], true);
    assert_eq!(long_json["long_val"], "reply:slow-2");
    assert_eq!(long_json["base_still_timed_out"], true);
    assert_eq!(long_json["reset_timed_out"], true);
    assert_eq!(long_json["max_val"], "reply:slow-5");
    assert_eq!(long_json["await_short_timed_out"], true);
    assert_eq!(long_json["await_after_short"], "reply:slow-6");
    assert_eq!(long_json["chained_differs"], true);
    assert!(
        long_json["chained_short_msg"]
            .as_str()
            .is_some_and(|m| m.contains("60ms")),
        "unexpected chained_short_msg: {}",
        long_json["chained_short_msg"]
    );
    assert_eq!(long_json["long_after_chained"], "reply:slow-8");
    srv_long.stop();

    let mock_short = start_mock_resp_server();
    let mut srv_short = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{}\"\ntimeout_ms = 5000\nconnect_timeout_ms = 2000\n",
            mock_short.addr
        ))
        .spawn();
    let shorter = drain(submit(srv_short.addr, req("/timeout-shorter"))?);
    assert_eq!(shorter.status, 200, "body: {:?}", shorter.body);
    let short_json: Value = serde_json::from_str(&shorter.body).expect("parse shorter json");
    assert!(
        short_json["read_msg"]
            .as_str()
            .is_some_and(|m| m.contains("60ms")),
        "unexpected read_msg: {}",
        short_json["read_msg"]
    );
    assert!(
        short_json["read_ms"].as_f64().unwrap() < 1000.0,
        "read took {}ms",
        short_json["read_ms"]
    );
    let verbs = short_json["verbs"].as_object().expect("verbs object");
    assert_eq!(verbs.len(), 11, "expected 11 verbs, got {verbs:?}");
    for (verb, msg) in verbs {
        assert!(
            msg.as_str().is_some_and(|m| m.contains("60ms")),
            "unexpected {verb} timeout msg: {msg}"
        );
    }
    let sub_ms = short_json["sub_ms_msg"].as_str().unwrap_or("");
    assert!(
        sub_ms.contains("500us") && !sub_ms.contains("0ms"),
        "unexpected sub_ms_msg: {sub_ms}"
    );
    assert_eq!(short_json["call_time_complete"], true);
    assert!(
        short_json["call_time_await_zero"]
            .as_str()
            .is_some_and(|m| m.starts_with("StorageException:")),
        "unexpected call_time_await_zero: {}",
        short_json["call_time_await_zero"]
    );
    srv_short.stop();

    let mock_reconnect = start_mock_resp_server();
    let mut srv_reconnect = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{}\"\ntimeout_ms = 5000\nconnect_timeout_ms = 2000\n",
            mock_reconnect.addr
        ))
        .spawn();
    let reconnect = drain(submit(srv_reconnect.addr, req("/timeout-reconnect"))?);
    assert_eq!(reconnect.status, 200, "body: {:?}", reconnect.body);
    let rec_json: Value = serde_json::from_str(&reconnect.body).expect("parse reconnect json");
    assert_eq!(rec_json["dropped"], true);
    assert!(
        rec_json["reconnect_msg"]
            .as_str()
            .is_some_and(|m| m.contains("80ms")),
        "unexpected reconnect_msg: {}",
        rec_json["reconnect_msg"]
    );
    assert!(
        rec_json["reconnect_ms"].as_f64().unwrap() < 1000.0,
        "reconnect took {}ms",
        rec_json["reconnect_ms"]
    );
    srv_reconnect.stop();

    Ok(())
}

/// Minimal mock Redis primary and Sentinel servers for exercising Sentinel primary refresh and
/// same-address reconnect skipping on short `withTimeout()` overrides.
struct MockPrimaryServer {
    server: MockTcpServer,
    conns: Arc<AtomicUsize>,
    roles: Arc<AtomicUsize>,
    delay_role: Arc<AtomicBool>,
    stall_upto_conn: Arc<AtomicUsize>,
    demoted: Arc<AtomicBool>,
}

impl MockPrimaryServer {
    fn start(tag: &'static str) -> Self {
        let conns = Arc::new(AtomicUsize::new(0));
        let roles = Arc::new(AtomicUsize::new(0));
        let delay_role = Arc::new(AtomicBool::new(false));
        let stall_upto_conn = Arc::new(AtomicUsize::new(0));
        let demoted = Arc::new(AtomicBool::new(false));
        let conns_flag = Arc::clone(&conns);
        let roles_flag = Arc::clone(&roles);
        let delay_role_flag = Arc::clone(&delay_role);
        let stall_flag = Arc::clone(&stall_upto_conn);
        let demoted_flag = Arc::clone(&demoted);
        let server = MockTcpServer::start("bind mock primary", move |stream, stop| {
            let conn_id = conns_flag.fetch_add(1, Ordering::AcqRel) + 1;
            serve_resp_conn(stream, stop, |cmd, args| match cmd {
                "ROLE" => {
                    roles_flag.fetch_add(1, Ordering::AcqRel);
                    sleep_while(&delay_role_flag, stop, Duration::from_millis(10));
                    if demoted_flag.load(Ordering::Acquire) {
                        Some(
                            b"*5\r\n$5\r\nslave\r\n$9\r\n127.0.0.1\r\n:6379\r\n$9\r\nconnected\r\n:0\r\n"
                                .to_vec(),
                        )
                    } else {
                        Some(b"*3\r\n$6\r\nmaster\r\n:0\r\n*0\r\n".to_vec())
                    }
                }
                "PING" => {
                    while conn_id <= stall_flag.load(Ordering::Acquire)
                        && !stop.load(Ordering::Relaxed)
                    {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Some(b"+PONG\r\n".to_vec())
                }
                "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
                "GET" => {
                    while conn_id <= stall_flag.load(Ordering::Acquire)
                        && !stop.load(Ordering::Relaxed)
                    {
                        thread::sleep(Duration::from_millis(20));
                    }
                    if demoted_flag.load(Ordering::Acquire) {
                        return Some(
                            b"-READONLY You can't write against a read only replica.\r\n".to_vec(),
                        );
                    }
                    match args.get(1).map(String::as_str) {
                        Some("slow-same") => {
                            thread::sleep(Duration::from_millis(220));
                            Some(b"$4\r\nsame\r\n".to_vec())
                        }
                        Some("after-failover") => {
                            Some(format!("${}\r\n{tag}\r\n", tag.len()).into_bytes())
                        }
                        _ => Some(b"$-1\r\n".to_vec()),
                    }
                }
                _ => Some(b"+OK\r\n".to_vec()),
            });
        });
        Self {
            server,
            conns,
            roles,
            delay_role,
            stall_upto_conn,
            demoted,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.addr
    }
}

struct SentinelReplyTarget {
    addr: SocketAddr,
    delay: Option<Duration>,
}

fn sentinel_masters_reply(target: SocketAddr) -> Vec<u8> {
    let port = target.port().to_string();
    format!(
        "*1\r\n*8\r\n$4\r\nname\r\n$8\r\nmymaster\r\n\
         $2\r\nip\r\n$9\r\n127.0.0.1\r\n\
         $4\r\nport\r\n${}\r\n{port}\r\n\
         $5\r\nflags\r\n$6\r\nmaster\r\n",
        port.len()
    )
    .into_bytes()
}

fn start_silent_tcp_server(label: &'static str) -> MockTcpServer {
    MockTcpServer::start(label, |stream, stop| {
        let _keep = stream;
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(20));
        }
    })
}

fn start_stalled_role_primary() -> MockTcpServer {
    MockTcpServer::start("bind stalled role primary", |stream, stop| {
        serve_resp_conn(stream, stop, |cmd, _| match cmd {
            "ROLE" => {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(20));
                }
                None
            }
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        });
    })
}

struct MockSentinelServer {
    server: MockTcpServer,
    conns: Arc<AtomicUsize>,
    queries: Arc<AtomicUsize>,
    use_second: Arc<AtomicBool>,
    stall_upto_conn: Arc<AtomicUsize>,
}

impl MockSentinelServer {
    fn start(first: SocketAddr, second: SocketAddr) -> Self {
        Self::start_inner(
            SentinelReplyTarget {
                addr: first,
                delay: None,
            },
            SentinelReplyTarget {
                addr: second,
                delay: None,
            },
        )
    }

    fn start_delayed(target: SocketAddr, delay: Duration) -> Self {
        Self::start_inner(
            SentinelReplyTarget {
                addr: target,
                delay: Some(delay),
            },
            SentinelReplyTarget {
                addr: target,
                delay: Some(delay),
            },
        )
    }

    fn start_with_second_delay(first: SocketAddr, second: SocketAddr, delay: Duration) -> Self {
        Self::start_inner(
            SentinelReplyTarget {
                addr: first,
                delay: None,
            },
            SentinelReplyTarget {
                addr: second,
                delay: Some(delay),
            },
        )
    }

    fn start_inner(first: SentinelReplyTarget, second: SentinelReplyTarget) -> Self {
        let conns = Arc::new(AtomicUsize::new(0));
        let queries = Arc::new(AtomicUsize::new(0));
        let use_second = Arc::new(AtomicBool::new(false));
        let stall_upto_conn = Arc::new(AtomicUsize::new(0));
        let conns_flag = Arc::clone(&conns);
        let queries_flag = Arc::clone(&queries);
        let second_flag = Arc::clone(&use_second);
        let stall_flag = Arc::clone(&stall_upto_conn);
        let server = MockTcpServer::start("bind mock sentinel", move |stream, stop| {
            let conn_id = conns_flag.fetch_add(1, Ordering::AcqRel) + 1;
            serve_resp_conn(stream, stop, |cmd, _| match cmd {
                "ROLE" => Some(b"*2\r\n$8\r\nsentinel\r\n*1\r\n$8\r\nmymaster\r\n".to_vec()),
                "SENTINEL" => {
                    while conn_id <= stall_flag.load(Ordering::Acquire)
                        && !stop.load(Ordering::Relaxed)
                    {
                        thread::sleep(Duration::from_millis(20));
                    }
                    let reply_target = if second_flag.load(Ordering::Acquire) {
                        &second
                    } else {
                        &first
                    };
                    if let Some(delay) = reply_target.delay {
                        thread::sleep(delay);
                    }
                    queries_flag.fetch_add(1, Ordering::AcqRel);
                    Some(sentinel_masters_reply(reply_target.addr))
                }
                "PING" => Some(b"+PONG\r\n".to_vec()),
                "CLIENT" => Some(b"+OK\r\n".to_vec()),
                _ => Some(b"+OK\r\n".to_vec()),
            });
        });
        Self {
            server,
            conns,
            queries,
            use_second,
            stall_upto_conn,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.addr
    }
}

fn start_mock_cluster_node(
    tag: &'static str,
    selected_db: Option<Arc<AtomicUsize>>,
    slots_override: Option<Arc<std::sync::Mutex<String>>>,
    stall_all: Option<Arc<AtomicBool>>,
    stall_upto_conn: Option<Arc<AtomicUsize>>,
    delay_cluster: Option<Arc<AtomicBool>>,
    conn_counter: Option<Arc<AtomicUsize>>,
) -> MockTcpServer {
    MockTcpServer::start("bind mock cluster", move |stream, stop| {
        let port = stream.local_addr().expect("cluster local addr").port();
        let conn_id = conn_counter
            .as_ref()
            .map_or(0, |c| c.fetch_add(1, Ordering::AcqRel) + 1);
        let is_stalled = |cmd: &str| {
            let stalled = stall_all
                .as_ref()
                .is_some_and(|f| f.load(Ordering::Acquire))
                || (conn_id > 0
                    && stall_upto_conn
                        .as_ref()
                        .is_some_and(|u| conn_id <= u.load(Ordering::Acquire)));
            stalled && matches!(cmd, "GET" | "PING" | "CLUSTER")
        };
        serve_resp_conn(stream, stop, |cmd, args| {
            while is_stalled(cmd) && !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
            if cmd == "CLUSTER"
                && let Some(delay) = &delay_cluster
            {
                sleep_while(delay, stop, Duration::from_millis(10));
            }
            match cmd {
                "CLUSTER" => {
                    let reply = if let Some(ov) = &slots_override {
                        ov.lock().unwrap_or_else(|e| e.into_inner()).clone()
                    } else {
                        format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n")
                    };
                    Some(reply.into_bytes())
                }
                "SELECT" => {
                    if let (Some(dst), Some(raw)) = (&selected_db, args.get(1))
                        && let Ok(db) = raw.parse::<usize>()
                    {
                        dst.store(db, Ordering::Release);
                    }
                    Some(b"+OK\r\n".to_vec())
                }
                "PING" => Some(b"+PONG\r\n".to_vec()),
                "READONLY" | "CLIENT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
                "GET" => Some(format!("${}\r\n{tag}\r\n", tag.len()).into_bytes()),
                _ => Some(b"+OK\r\n".to_vec()),
            }
        });
    })
}

/// Verifies a short `withTimeout()` override triggers Sentinel lookup on timeout, skips rebuilding
/// `ConnectionManager` when the primary address is unchanged, and switches when Sentinel fails over.
#[test]
fn sentinel_with_timeout_refreshes_to_new_primary_and_skips_same_primary_churn()
-> anyhow::Result<()> {
    let p1 = MockPrimaryServer::start("from-p1");
    let p2 = MockPrimaryServer::start("from-p2");
    let sentinel = MockSentinelServer::start(p1.addr(), p2.addr());
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\"]\nservice_name = \"mymaster\"\ntimeout_ms = 5000\nconnect_timeout_ms = 1000\n",
            sentinel.addr()
        ))
        .spawn();

    assert!(
        poll(Duration::from_secs(5), || {
            (sentinel.queries.load(Ordering::Acquire) >= 1
                && p1.roles.load(Ordering::Acquire) >= 1
                && p1.conns.load(Ordering::Acquire) >= 2)
                .then_some(())
        })
        .is_some(),
        "expected Sentinel startup to resolve and connect to p1"
    );
    let queries_before = sentinel.queries.load(Ordering::Acquire);
    let p1_conns_before = p1.conns.load(Ordering::Acquire);
    let p1_roles_before = p1.roles.load(Ordering::Acquire);
    let same = drain(submit(srv.addr, req("/sentinel-timeout"))?);
    assert_eq!(same.status, 200, "body: {:?}", same.body);
    let same_json: Value = serde_json::from_str(&same.body).expect("parse sentinel same json");
    assert!(
        same_json["msg"]
            .as_str()
            .is_some_and(|m| m.contains("60ms")),
        "unexpected sentinel timeout msg: {}",
        same_json["msg"]
    );
    assert!(
        poll(Duration::from_secs(2), || {
            (sentinel.queries.load(Ordering::Acquire) > queries_before).then_some(())
        })
        .is_some(),
        "expected Sentinel lookup after overridden timeout"
    );
    // Wait for refresh_primary() to finish verifying ROLE on the unchanged primary address; it
    // opens exactly 1 ROLE check connection without opening a new ConnectionManager connection.
    assert!(
        poll(Duration::from_secs(2), || {
            (p1.roles.load(Ordering::Acquire) > p1_roles_before).then_some(())
        })
        .is_some(),
        "expected ROLE check on unchanged primary"
    );
    let p1_conns_after = p1.conns.load(Ordering::Acquire);
    assert_eq!(
        p1_conns_after,
        p1_conns_before + 1,
        "expected exactly 1 ROLE check connection on unchanged primary (before={p1_conns_before}, after={p1_conns_after})"
    );
    assert_eq!(
        drain(submit(srv.addr, req("/sentinel-get"))?).body,
        "from-p1"
    );

    thread::sleep(Duration::from_millis(550));
    sentinel.use_second.store(true, Ordering::Release);
    let fail = drain(submit(srv.addr, req("/sentinel-timeout"))?);
    assert_eq!(fail.status, 200, "body: {:?}", fail.body);
    assert!(
        poll(Duration::from_secs(3), || {
            (drain(submit(srv.addr, req("/sentinel-get")).ok()?).body == "from-p2").then_some(())
        })
        .is_some(),
        "expected Sentinel refresh to switch to replacement primary"
    );
    assert_eq!(
        p1.conns.load(Ordering::Acquire),
        p1_conns_before + 1,
        "expected no extra connections to p1 after failover to p2"
    );

    srv.stop();
    Ok(())
}

/// Verifies Cluster startup succeeds with both sub-second and maximum `connect_timeout_ms` values
/// so Linux `TCP_KEEPIDLE` clamping prevents `EINVAL` in `setsockopt`.
#[test]
fn cluster_startup_accepts_subsecond_and_max_connect_timeout_ms() -> anyhow::Result<()> {
    let cluster = start_mock_cluster_node("ok", None, None, None, None, None, None);
    for connect_timeout_ms in [300u64, 86_400_000u64] {
        let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
            .toml(&format!(
                "[kv.mock]\ndriver = \"redis\"\ncluster = [\"redis://{}\"]\nconnect_timeout_ms = {connect_timeout_ms}\ntimeout_ms = 2000\n",
                cluster.addr
            ))
            .spawn();
        let StatusBody { status, body } = drain(submit(srv.addr, req("/cluster-get"))?);
        assert_eq!(
            status, 200,
            "connect_timeout_ms={connect_timeout_ms} body: {body:?}"
        );
        assert_eq!(body, "ok", "connect_timeout_ms={connect_timeout_ms}");
        srv.stop();
    }
    Ok(())
}

/// Verifies a forced Sentinel reconnect queued during an active lookup runs without waiting for
/// the lookup cooldown, and that repeated short overrides replace a stalled primary data socket.
#[test]
fn sentinel_forced_reconnect_during_lookup_cooldown_and_stalled_socket() -> anyhow::Result<()> {
    let p1 = MockPrimaryServer::start("from-p1");
    let p2 = MockPrimaryServer::start("from-p2");
    let sentinel = MockSentinelServer::start(p1.addr(), p2.addr());
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\"]\nservice_name = \"mymaster\"\ntimeout_ms = 200\nconnect_timeout_ms = 1000\n",
            sentinel.addr()
        ))
        .spawn();

    assert!(
        poll(Duration::from_secs(5), || {
            (sentinel.queries.load(Ordering::Acquire) >= 1
                && p1.roles.load(Ordering::Acquire) >= 1
                && p1.conns.load(Ordering::Acquire) >= 2)
                .then_some(())
        })
        .is_some(),
        "expected Sentinel startup to resolve and connect to p1"
    );

    let roles_before = p1.roles.load(Ordering::Acquire);
    let conns_before = p1.conns.load(Ordering::Acquire);
    p1.delay_role.store(true, Ordering::Release);

    let short = drain(submit(
        srv.addr,
        req("/kv-get?key=slow-same&timeout=60000"),
    )?);
    assert!(short.body.starts_with("err:"), "body: {:?}", short.body);
    assert!(
        poll(Duration::from_secs(2), || {
            (p1.roles.load(Ordering::Acquire) > roles_before).then_some(())
        })
        .is_some(),
        "expected short override lookup to reach ROLE"
    );

    let forced = drain(submit(srv.addr, req("/kv-get?key=slow-same"))?);
    assert!(forced.body.starts_with("err:"), "body: {:?}", forced.body);
    p1.delay_role.store(false, Ordering::Release);

    assert!(
        poll(Duration::from_secs(3), || {
            (p1.conns.load(Ordering::Acquire) >= conns_before + 3).then_some(())
        })
        .is_some(),
        "expected forced reconnect after lookup (before={conns_before}, after={})",
        p1.conns.load(Ordering::Acquire)
    );

    // Stall all existing sockets on p1 while leaving fresh sockets healthy.
    p1.stall_upto_conn
        .store(p1.conns.load(Ordering::Acquire), Ordering::Release);
    assert!(
        poll(Duration::from_secs(4), || {
            let res =
                drain(submit(srv.addr, req("/kv-get?key=after-failover&timeout=60000")).ok()?);
            (res.body == "ok:from-p1").then_some(())
        })
        .is_some(),
        "expected short-only overrides to replace a stalled Sentinel primary socket"
    );

    srv.stop();
    Ok(())
}

/// Verifies Cluster startup bypasses a silent seed while keeping `database_id`, preserves healthy
/// shards when a rebuild times out, and recovers a stalled shard under short-only timeouts.
#[test]
fn cluster_startup_and_recovery_handles_silent_seed_database_id_and_partial_shard_stall()
-> anyhow::Result<()> {
    // Part 1: silent seed with /4 + healthy seed without DB path.
    let blackhole = TcpListener::bind("127.0.0.1:0").expect("bind silent seed");
    let blackhole_addr = blackhole.local_addr().unwrap();
    blackhole.set_nonblocking(true).unwrap();
    let bh_stop = Arc::new(AtomicBool::new(false));
    let bh_flag = Arc::clone(&bh_stop);
    let bh_accept = thread::spawn(move || {
        let mut held = Vec::new();
        while !bh_flag.load(Ordering::Relaxed) {
            match blackhole.accept() {
                Ok((stream, _)) => held.push(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    let selected_db = Arc::new(AtomicUsize::new(0));
    let healthy = start_mock_cluster_node(
        "ok",
        Some(Arc::clone(&selected_db)),
        None,
        None,
        None,
        None,
        None,
    );
    let mut srv_seed = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\ncluster = [\"redis://{blackhole_addr}/4\", \"redis://{}\"]\nconnect_timeout_ms = 500\ntimeout_ms = 2000\n",
            healthy.addr
        ))
        .spawn();
    let res = drain(submit(srv_seed.addr, req("/kv-get?key=k"))?);
    assert_eq!(res.body, "ok:ok");
    assert_eq!(selected_db.load(Ordering::Acquire), 4);
    srv_seed.stop();
    bh_stop.store(true, Ordering::Relaxed);
    let _ = bh_accept.join();

    // Part 2: 2-shard cluster with partial stall and short-only recovery.
    let key_a = (0..)
        .map(|i| format!("ka{i}"))
        .find(|k| crc16_xmodem_slot(k.as_bytes()) <= 8191)
        .unwrap();
    let key_b = (0..)
        .map(|i| format!("kb{i}"))
        .find(|k| crc16_xmodem_slot(k.as_bytes()) >= 8192)
        .unwrap();
    assert!(crc16_xmodem_slot(key_a.as_bytes()) <= 8191);
    assert!(crc16_xmodem_slot(key_b.as_bytes()) >= 8192);

    let slots = Arc::new(std::sync::Mutex::new(String::new()));
    let shard_a_stall_all = Arc::new(AtomicBool::new(false));
    let shard_a_stall_upto = Arc::new(AtomicUsize::new(0));
    let shard_a_conns = Arc::new(AtomicUsize::new(0));
    let shard_a = start_mock_cluster_node(
        "from-a",
        None,
        Some(Arc::clone(&slots)),
        Some(Arc::clone(&shard_a_stall_all)),
        Some(Arc::clone(&shard_a_stall_upto)),
        None,
        Some(Arc::clone(&shard_a_conns)),
    );
    let shard_b = start_mock_cluster_node(
        "from-b",
        None,
        Some(Arc::clone(&slots)),
        None,
        None,
        None,
        None,
    );
    *slots.lock().unwrap() = format!(
        "*2\r\n\
         *3\r\n:0\r\n:8191\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n\
         *3\r\n:8192\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n",
        shard_a.addr.port(),
        shard_b.addr.port()
    );

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\ncluster = [\"redis://{}\", \"redis://{}\"]\nconnect_timeout_ms = 300\ntimeout_ms = 250\n",
            shard_a.addr, shard_b.addr
        ))
        .spawn();
    assert_eq!(
        drain(submit(srv.addr, req(&format!("/kv-get?key={key_a}")))?).body,
        "ok:from-a"
    );
    assert_eq!(
        drain(submit(srv.addr, req(&format!("/kv-get?key={key_b}")))?).body,
        "ok:from-b"
    );

    // Stall all shard_a requests so rebuild fails, while shard_b stays healthy.
    shard_a_stall_all.store(true, Ordering::Release);
    let fail_a = drain(submit(srv.addr, req(&format!("/kv-get?key={key_a}")))?);
    assert!(
        fail_a.body.starts_with("err:") && fail_a.body.contains("250ms"),
        "unexpected fail_a: {:?}",
        fail_a.body
    );
    thread::sleep(Duration::from_millis(700));
    assert_eq!(
        drain(submit(srv.addr, req(&format!("/kv-get?key={key_b}")))?).body,
        "ok:from-b"
    );

    // Stall only existing shard_a sockets so fresh shard_a connections succeed.
    let current_a_conns = shard_a_conns.load(Ordering::Acquire);
    shard_a_stall_upto.store(current_a_conns, Ordering::Release);
    shard_a_stall_all.store(false, Ordering::Release);
    assert!(
        poll(Duration::from_secs(5), || {
            let b = drain(submit(srv.addr, req(&format!("/kv-get?key={key_b}"))).ok()?);
            if b.body != "ok:from-b" {
                return None;
            }
            let a =
                drain(submit(srv.addr, req(&format!("/kv-get?key={key_a}&timeout=60000"))).ok()?);
            (a.body == "ok:from-a").then_some(())
        })
        .is_some(),
        "expected shard_a recovery despite healthy shard_b traffic"
    );

    srv.stop();
    Ok(())
}

/// Verifies Cluster recovery still consults remaining configured seeds after the startup seed fails.
#[test]
fn cluster_recovery_uses_other_seed_after_initial_seed_fails() -> anyhow::Result<()> {
    let seed1 = start_mock_cluster_node("from-seed1", None, None, None, None, None, None);
    let seed2_delay = Arc::new(AtomicBool::new(true));
    let seed2 = start_mock_cluster_node(
        "from-seed2",
        None,
        None,
        None,
        None,
        Some(Arc::clone(&seed2_delay)),
        None,
    );

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\ncluster = [\"redis://{}\", \"redis://{}\"]\nconnect_timeout_ms = 500\ntimeout_ms = 1000\n",
            seed1.addr, seed2.addr
        ))
        .spawn();
    assert_eq!(
        drain(submit(srv.addr, req("/kv-get?key=k"))?).body,
        "ok:from-seed1"
    );

    drop(seed1);
    seed2_delay.store(false, Ordering::Release);
    assert!(
        poll(Duration::from_secs(5), || {
            let res = drain(submit(srv.addr, req("/kv-get?key=k")).ok()?);
            (res.body == "ok:from-seed2").then_some(())
        })
        .is_some(),
        "expected cluster recovery to switch to seed2 after seed1 stopped"
    );

    srv.stop();
    Ok(())
}

/// Verifies Cluster startup races full seed connections so a seed that answers `CLUSTER SLOTS`
/// with a stalled shard cannot block another healthy seed.
#[test]
fn cluster_startup_bypasses_seed_with_stalled_shard_topology() -> anyhow::Result<()> {
    let seed_good_delay = Arc::new(AtomicBool::new(true));
    let delay_clear = Arc::clone(&seed_good_delay);
    let blackhole = MockTcpServer::start("bind stalled shard", move |_stream, stop| {
        delay_clear.store(false, Ordering::Release);
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(10));
        }
    });
    let bad_slots = Arc::new(std::sync::Mutex::new(format!(
        "*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n",
        blackhole.addr.port()
    )));
    let seed_bad =
        start_mock_cluster_node("from-bad", None, Some(bad_slots), None, None, None, None);
    let seed_good = start_mock_cluster_node(
        "from-good",
        None,
        None,
        None,
        None,
        Some(seed_good_delay),
        None,
    );

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\ncluster = [\"redis://{}\", \"redis://{}\"]\nconnect_timeout_ms = 1000\ntimeout_ms = 2000\n",
            seed_bad.addr, seed_good.addr
        ))
        .spawn();
    let res = drain(submit(srv.addr, req("/kv-get?key=k"))?);
    assert_eq!(res.status, 200, "body: {:?}", res.body);
    assert_eq!(res.body, "ok:from-good");

    srv.stop();
    Ok(())
}

/// Eager Redis startup fails strictly within `connect_timeout_ms` even against a silent peer.
#[test]
fn redis_startup_fails_within_connect_timeout_ms() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind blackhole");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    listener.set_nonblocking(true).unwrap();
    let accept = thread::spawn(move || {
        let mut held = Vec::new();
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => held.push(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let start = Instant::now();
    let exited = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nurl = \"redis://{addr}\"\nconnect_timeout_ms = 300\ntimeout_ms = 2000\n"
        ))
        .boot_failure();
    let elapsed = start.elapsed();

    stop.store(true, Ordering::Relaxed);
    let _ = accept.join();

    assert!(!exited.status.success(), "expected startup failure");
    assert!(
        elapsed < Duration::from_secs(4),
        "startup took {elapsed:?} despite connect_timeout_ms = 300\n{}",
        exited.log
    );
    assert!(
        exited.log.contains("connecting Redis KV storage \"mock\"")
            && exited.log.contains("timed out"),
        "unexpected startup log:\n{}",
        exited.log
    );
}

/// Shutdown warns when the stop deadline expires during future drain, and a second SIGTERM exits 130.
#[test]
fn shutdown_future_drain_warns_on_deadline_and_exits_on_second_sigterm() -> anyhow::Result<()> {
    let mock = start_mock_resp_server();

    // Case 1: stop deadline expires while an unawaited future is still pending -> logs unfinished warning.
    let mut deadline_srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .json_log()
        .toml(&format!(
            "[server]\nstop_timeout_secs = 1\n\
             [kv.mock]\ndriver = \"redis\"\nurl = \"redis://{}\"\ntimeout_ms = 10000\nconnect_timeout_ms = 1000\n",
            mock.addr
        ))
        .spawn();
    let res = drain(submit(deadline_srv.addr, req("/unawaited-hang"))?);
    assert_eq!(res.status, 200);
    assert_eq!(res.body, "spawned");
    signal(deadline_srv.pid(), libc::SIGTERM);
    let status = deadline_srv.wait_exit(Duration::from_secs(10));
    assert_exit_code(status, 0, &deadline_srv);
    let warned = server_log::records(&deadline_srv.log_file())
        .into_iter()
        .any(|r| {
            r.message
                .contains("stop deadline reached with unfinished background futures")
        });
    assert!(
        warned,
        "expected unfinished background futures warning in log"
    );

    // Case 2: second SIGTERM during future drain exits immediately with code 130.
    let mut second_term = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .json_log()
        .toml(&format!(
            "[server]\nstop_timeout_secs = 30\n\
             [kv.mock]\ndriver = \"redis\"\nurl = \"redis://{}\"\ntimeout_ms = 10000\nconnect_timeout_ms = 1000\n",
            mock.addr
        ))
        .spawn();
    let res = drain(submit(second_term.addr, req("/unawaited-hang"))?);
    assert_eq!(res.status, 200);
    assert_eq!(res.body, "spawned");
    signal(second_term.pid(), libc::SIGTERM);
    assert!(
        poll(Duration::from_secs(5), || {
            server_log::records(&second_term.log_file())
                .into_iter()
                .any(|r| r.message.contains("stopping server"))
                .then_some(())
        })
        .is_some(),
        "server did not start stopping"
    );
    // Allow idle PHP workers to finish so the server is blocked in drain_futures before sending second TERM.
    thread::sleep(Duration::from_millis(200));
    signal(second_term.pid(), libc::SIGTERM);
    let status = second_term.wait_exit(Duration::from_secs(5));
    assert_exit_code(status, 130, &second_term);

    Ok(())
}

/// Verifies both verified `rediss://` and `rediss://.../#insecure` build a rustls client and start a TLS handshake.
#[test]
fn redis_tls_urls_start_handshake_for_verified_and_insecure_modes() {
    struct Case {
        label: &'static str,
        suffix: &'static str,
    }
    let cases = [
        Case {
            label: "verified",
            suffix: "",
        },
        Case {
            label: "insecure",
            suffix: "/#insecure",
        },
    ];
    for case in cases {
        let saw_client_hello = Arc::new(AtomicBool::new(false));
        let saw_flag = Arc::clone(&saw_client_hello);
        let server = MockTcpServer::start("bind plain tcp for tls", move |mut stream, _stop| {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut head = [0u8; 1];
            if std::io::Read::read_exact(&mut stream, &mut head).is_ok() && head[0] == 0x16 {
                saw_flag.store(true, Ordering::Release);
            }
            drop(stream);
        });
        let exited = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
            .toml(&format!(
                "[kv.mock]\ndriver = \"redis\"\nurl = \"rediss://{}{}\"\nconnect_timeout_ms = 2000\ntimeout_ms = 2000\n",
                server.addr, case.suffix
            ))
            .boot_failure();
        drop(server);
        assert!(
            !exited.status.success(),
            "case={}: expected TLS handshake failure",
            case.label
        );
        assert!(
            saw_client_hello.load(Ordering::Acquire),
            "case={}: expected rediss://{} to send a TLS ClientHello; log:\n{}",
            case.label,
            case.suffix,
            exited.log
        );
    }
}

/// Verifies Sentinel lookup honors `connect_timeout_ms` above 500ms instead of hitting redis-rs's hardcoded 500ms response timeout.
#[test]
fn sentinel_honors_connect_timeout_above_500ms() -> anyhow::Result<()> {
    let primary = MockPrimaryServer::start("from-slow-sentinel");
    let sentinel = MockSentinelServer::start_delayed(primary.addr(), Duration::from_millis(650));

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\"]\nservice_name = \"mymaster\"\nconnect_timeout_ms = 2000\ntimeout_ms = 2000\n",
            sentinel.addr()
        ))
        .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/sentinel-get"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "from-slow-sentinel");
    srv.stop();
    Ok(())
}

/// Verifies Sentinel boot succeeds quickly when the first configured Sentinel is silent and the second replies immediately.
#[test]
fn sentinel_bypasses_silent_first_sentinel_during_boot() -> anyhow::Result<()> {
    let primary = MockPrimaryServer::start("from-second-sentinel");
    let silent_sentinel = start_silent_tcp_server("bind silent mock sentinel");
    let live_sentinel = MockSentinelServer::start(primary.addr(), primary.addr());

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\", \"redis://{}\"]\nservice_name = \"mymaster\"\nconnect_timeout_ms = 500\ntimeout_ms = 2000\n",
            silent_sentinel.addr,
            live_sentinel.addr()
        ))
        .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/sentinel-get"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "from-second-sentinel");
    srv.stop();
    Ok(())
}

/// Verifies Sentinel boot succeeds when a lagging Sentinel replies first with a primary whose ROLE check stalls.
#[test]
fn sentinel_bypasses_stalled_primary_role_check_during_lookup() -> anyhow::Result<()> {
    let stalled_primary = start_stalled_role_primary();
    let healthy_primary = MockPrimaryServer::start("from-healthy-primary");

    let stale_sentinel = MockSentinelServer::start(stalled_primary.addr, stalled_primary.addr);
    // Reply after stale_sentinel so stale_sentinel wins SENTINEL MASTERS first.
    let healthy_sentinel =
        MockSentinelServer::start_delayed(healthy_primary.addr(), Duration::from_millis(100));

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\", \"redis://{}\"]\nservice_name = \"mymaster\"\nconnect_timeout_ms = 600\ntimeout_ms = 2000\n",
            stale_sentinel.addr(),
            healthy_sentinel.addr()
        ))
        .spawn();
    let StatusBody { status, body } = drain(submit(srv.addr, req("/sentinel-get"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "from-healthy-primary");
    srv.stop();
    Ok(())
}

/// Verifies timeout cancellation drops a stalled cached Sentinel connection so the next refresh opens a fresh socket.
#[test]
fn sentinel_drops_stalled_cached_connection_after_timeout() -> anyhow::Result<()> {
    let p1 = MockPrimaryServer::start("from-p1");
    let p2 = MockPrimaryServer::start("from-p2");
    let sentinel = MockSentinelServer::start(p1.addr(), p2.addr());
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .json_log()
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\"]\nservice_name = \"mymaster\"\nconnect_timeout_ms = 300\ntimeout_ms = 2000\n",
            sentinel.addr()
        ))
        .spawn();

    assert_eq!(
        drain(submit(srv.addr, req("/sentinel-get"))?).body,
        "from-p1"
    );
    let initial_sentinel_conns = sentinel.conns.load(Ordering::Acquire);
    assert!(
        initial_sentinel_conns >= 1,
        "expected cached Sentinel connection after boot"
    );

    // Stall the cached Sentinel socket while fresh connections report p2.
    sentinel
        .stall_upto_conn
        .store(initial_sentinel_conns, Ordering::Release);
    sentinel.use_second.store(true, Ordering::Release);
    p1.demoted.store(true, Ordering::Release);

    let first_err = drain(submit(srv.addr, req("/kv-get?key=after-failover"))?);
    assert!(
        first_err.body.starts_with("err:"),
        "expected READONLY error from demoted p1: {:?}",
        first_err.body
    );
    assert!(
        poll(Duration::from_secs(3), || {
            server_log::records(&srv.log_file())
                .into_iter()
                .any(|r| {
                    r.message.contains("redis sentinel primary refresh")
                        && r.message.contains("timed out")
                })
                .then_some(())
        })
        .is_some(),
        "expected first Sentinel refresh to time out on the stalled cached socket"
    );
    assert_eq!(
        sentinel.conns.load(Ordering::Acquire),
        initial_sentinel_conns,
        "expected timeout cancellation before opening a retry socket during the first refresh"
    );

    // Trigger a second refresh. It must open a fresh Sentinel connection and fail over to p2.
    let second_err = drain(submit(srv.addr, req("/kv-get?key=after-failover"))?);
    assert!(
        second_err.body.starts_with("err:"),
        "expected READONLY error before second refresh completes: {:?}",
        second_err.body
    );
    assert!(
        poll(Duration::from_secs(3), || {
            (drain(submit(srv.addr, req("/sentinel-get")).ok()?).body == "from-p2").then_some(())
        })
        .is_some(),
        "expected second refresh to drop the stalled Sentinel socket and switch to p2 (sentinel conns={})",
        sentinel.conns.load(Ordering::Acquire)
    );
    assert!(
        sentinel.conns.load(Ordering::Acquire) > initial_sentinel_conns,
        "expected a fresh Sentinel connection after timeout cancellation"
    );

    srv.stop();
    Ok(())
}

/// Verifies READONLY from a demoted primary triggers failover, rejects the demoted replica via ROLE, and switches to the promoted primary.
#[test]
fn sentinel_demotion_failover_rejects_replica_and_switches_primary() -> anyhow::Result<()> {
    let p1 = MockPrimaryServer::start("from-p1");
    let p2 = MockPrimaryServer::start("from-p2");
    let stale_sentinel = MockSentinelServer::start(p1.addr(), p1.addr());
    // Delay after failover so stale_sentinel's demoted p1 is verified and rejected first.
    let fresh_sentinel = MockSentinelServer::start_with_second_delay(
        p1.addr(),
        p2.addr(),
        Duration::from_millis(120),
    );
    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\", \"redis://{}\"]\nservice_name = \"mymaster\"\nconnect_timeout_ms = 1000\ntimeout_ms = 2000\n",
            stale_sentinel.addr(),
            fresh_sentinel.addr()
        ))
        .spawn();

    assert_eq!(
        drain(submit(srv.addr, req("/sentinel-get"))?).body,
        "from-p1"
    );
    let p1_roles_before = p1.roles.load(Ordering::Acquire);

    // Demote p1 to a read-only replica while stale_sentinel continues advertising p1.
    p1.demoted.store(true, Ordering::Release);
    fresh_sentinel.use_second.store(true, Ordering::Release);

    let err_res = drain(submit(srv.addr, req("/kv-get?key=after-failover"))?);
    assert!(
        err_res.body.starts_with("err:ReadOnly:"),
        "expected extracted ReadOnly error from demoted p1: {:?}",
        err_res.body
    );
    assert!(
        poll(Duration::from_secs(3), || {
            (drain(submit(srv.addr, req("/sentinel-get")).ok()?).body == "from-p2").then_some(())
        })
        .is_some(),
        "expected failover to p2 after p1 demotion"
    );
    assert!(
        p1.roles.load(Ordering::Acquire) > p1_roles_before,
        "expected ROLE check to inspect and reject demoted replica p1"
    );
    assert!(
        p2.roles.load(Ordering::Acquire) >= 1,
        "expected ROLE verification on promoted primary p2"
    );

    srv.stop();
    Ok(())
}

/// Verifies Cluster `clear()` with an empty prefix queries one primary for `CLUSTER SLOTS` and sends `FLUSHDB ASYNC` without `SCAN`.
#[test]
fn cluster_unprefixed_clear_uses_flushdb_and_single_slots_query() -> anyhow::Result<()> {
    let slots = Arc::new(std::sync::Mutex::new(String::new()));
    let slots_queries = Arc::new(AtomicUsize::new(0));
    let scan_calls = Arc::new(AtomicUsize::new(0));

    let start_shard = |flushdb_calls: Arc<AtomicUsize>| {
        let slots = Arc::clone(&slots);
        let slots_queries = Arc::clone(&slots_queries);
        let scan_calls = Arc::clone(&scan_calls);
        MockTcpServer::start("bind clear shard", move |stream, stop| {
            serve_resp_conn(stream, stop, |cmd, args| match cmd {
                "CLUSTER" => {
                    slots_queries.fetch_add(1, Ordering::AcqRel);
                    let reply = slots.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    Some(reply.into_bytes())
                }
                "FLUSHDB" => {
                    if !args.get(1).is_some_and(|a| a.eq_ignore_ascii_case("ASYNC")) {
                        return Some(b"-ERR expected FLUSHDB ASYNC\r\n".to_vec());
                    }
                    flushdb_calls.fetch_add(1, Ordering::AcqRel);
                    Some(b"+OK\r\n".to_vec())
                }
                "SCAN" => {
                    scan_calls.fetch_add(1, Ordering::AcqRel);
                    Some(b"*2\r\n$1\r\n0\r\n*0\r\n".to_vec())
                }
                "PING" => Some(b"+PONG\r\n".to_vec()),
                "GET" => Some(b"$2\r\nok\r\n".to_vec()),
                "READONLY" | "CLIENT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
                _ => Some(b"+OK\r\n".to_vec()),
            });
        })
    };

    let flushdb_a = Arc::new(AtomicUsize::new(0));
    let flushdb_b = Arc::new(AtomicUsize::new(0));
    let shard_a = start_shard(Arc::clone(&flushdb_a));
    let shard_b = start_shard(Arc::clone(&flushdb_b));
    *slots.lock().unwrap() = format!(
        "*2\r\n\
         *3\r\n:0\r\n:8191\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n\
         *3\r\n:8192\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n",
        shard_a.addr.port(),
        shard_b.addr.port()
    );

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\ncluster = [\"redis://{}\"]\nconnect_timeout_ms = 1000\ntimeout_ms = 2000\n",
            shard_a.addr
        ))
        .spawn();

    // Wait for KV startup and initial topology discovery before resetting counters.
    let warmup = drain(submit(srv.addr, req("/cluster-get"))?);
    assert_eq!(warmup.status, 200, "body: {:?}", warmup.body);
    assert_eq!(warmup.body, "ok");

    slots_queries.store(0, Ordering::Release);
    flushdb_a.store(0, Ordering::Release);
    flushdb_b.store(0, Ordering::Release);
    scan_calls.store(0, Ordering::Release);

    let StatusBody { status, body } = drain(submit(srv.addr, req("/cluster-clear"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "cleared");
    assert_eq!(
        slots_queries.load(Ordering::Acquire),
        1,
        "expected CLUSTER SLOTS to query one primary"
    );
    assert_eq!(
        flushdb_a.load(Ordering::Acquire),
        1,
        "expected FLUSHDB ASYNC on shard A"
    );
    assert_eq!(
        flushdb_b.load(Ordering::Acquire),
        1,
        "expected FLUSHDB ASYNC on shard B"
    );
    assert_eq!(
        scan_calls.load(Ordering::Acquire),
        0,
        "expected no SCAN during unprefixed cluster clear"
    );

    srv.stop();
    Ok(())
}

/// Verifies Sentinel lookup reaches a healthy Sentinel past index 2 when the first 3 stall on boot and failover.
#[test]
fn sentinel_reaches_fourth_sentinel_when_first_three_stall_on_boot_and_failover()
-> anyhow::Result<()> {
    let p1 = MockPrimaryServer::start("from-p1");
    let p2 = MockPrimaryServer::start("from-p2");
    let stalled_primary = start_stalled_role_primary();

    // Index 0 stalls on TCP/ROLE, index 1 stalls on SENTINEL MASTERS, and index 2 advertises a
    // primary whose ROLE verification stalls.
    let silent_sentinel = start_silent_tcp_server("bind silent mock sentinel");
    let stalled_query_sentinel = MockSentinelServer::start(p1.addr(), p1.addr());
    stalled_query_sentinel
        .stall_upto_conn
        .store(usize::MAX, Ordering::Release);
    let stale_primary_sentinel =
        MockSentinelServer::start(stalled_primary.addr, stalled_primary.addr);
    let healthy_sentinel = MockSentinelServer::start(p1.addr(), p2.addr());

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\nsentinel = [\"redis://{}\", \"redis://{}\", \"redis://{}\", \"redis://{}\"]\nservice_name = \"mymaster\"\nconnect_timeout_ms = 800\ntimeout_ms = 2000\n",
            silent_sentinel.addr,
            stalled_query_sentinel.addr(),
            stale_primary_sentinel.addr(),
            healthy_sentinel.addr()
        ))
        .spawn();

    assert_eq!(
        drain(submit(srv.addr, req("/sentinel-get"))?).body,
        "from-p1"
    );

    // Fail over from p1 to p2 while indices 0, 1, and 2 continue stalling.
    p1.demoted.store(true, Ordering::Release);
    healthy_sentinel.use_second.store(true, Ordering::Release);
    let err_res = drain(submit(srv.addr, req("/kv-get?key=after-failover"))?);
    assert!(
        err_res.body.starts_with("err:ReadOnly:"),
        "expected ReadOnly from demoted p1: {:?}",
        err_res.body
    );
    assert!(
        poll(Duration::from_secs(3), || {
            (drain(submit(srv.addr, req("/sentinel-get")).ok()?).body == "from-p2").then_some(())
        })
        .is_some(),
        "expected failover to p2 through fourth Sentinel"
    );

    // Fail back to p1 to verify subsequent refreshes keep reaching the healthy Sentinel.
    p1.demoted.store(false, Ordering::Release);
    p2.demoted.store(true, Ordering::Release);
    healthy_sentinel.use_second.store(false, Ordering::Release);
    let err_res2 = drain(submit(srv.addr, req("/kv-get?key=after-failover"))?);
    assert!(
        err_res2.body.starts_with("err:ReadOnly:"),
        "expected ReadOnly from demoted p2: {:?}",
        err_res2.body
    );
    assert!(
        poll(Duration::from_secs(3), || {
            (drain(submit(srv.addr, req("/sentinel-get")).ok()?).body == "from-p1").then_some(())
        })
        .is_some(),
        "expected second failover back to p1 through fourth Sentinel"
    );

    srv.stop();
    Ok(())
}

/// Verifies prefixed Cluster `clear()` shares one 32-command concurrency budget across all shards.
#[test]
fn cluster_prefixed_clear_bounds_total_in_flight_commands_across_shards() -> anyhow::Result<()> {
    fn encode_scan_reply(cursor: &str, keys: &[String]) -> Vec<u8> {
        let mut out = format!("*2\r\n${}\r\n{cursor}\r\n*{}\r\n", cursor.len(), keys.len());
        for key in keys {
            out.push_str(&format!("${}\r\n{key}\r\n", key.len()));
        }
        out.into_bytes()
    }

    #[derive(Clone, Copy)]
    struct SlotRange {
        start: u16,
        end: u16,
    }
    let shard_ranges = [
        SlotRange {
            start: 0,
            end: 4095,
        },
        SlotRange {
            start: 4096,
            end: 8191,
        },
        SlotRange {
            start: 8192,
            end: 12287,
        },
        SlotRange {
            start: 12288,
            end: 16383,
        },
    ];
    let mut page1_replies = Vec::with_capacity(4);
    let mut page2_replies = Vec::with_capacity(4);
    for (shard_idx, range) in shard_ranges.iter().copied().enumerate() {
        let mut seen_slots = std::collections::HashSet::new();
        let mut keys = Vec::with_capacity(44);
        let mut n = 0usize;
        while keys.len() < 44 {
            let key = format!("p:s{shard_idx}k{n}");
            n += 1;
            let slot = crc16_xmodem_slot(key.as_bytes());
            if slot >= range.start && slot <= range.end && seen_slots.insert(slot) {
                keys.push(key);
            }
        }
        page1_replies.push(Arc::new(encode_scan_reply("1", &keys[..40])));
        page2_replies.push(Arc::new(encode_scan_reply("0", &keys[40..])));
    }

    let slots = Arc::new(std::sync::Mutex::new(String::new()));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let unlinked_total = Arc::new(AtomicUsize::new(0));

    let mut shards = Vec::with_capacity(4);
    for idx in 0..4 {
        let slots = Arc::clone(&slots);
        let in_flight = Arc::clone(&in_flight);
        let peak_in_flight = Arc::clone(&peak_in_flight);
        let unlinked_total = Arc::clone(&unlinked_total);
        let page1 = Arc::clone(&page1_replies[idx]);
        let page2 = Arc::clone(&page2_replies[idx]);
        let shard = MockTcpServer::start("bind prefixed clear shard", move |stream, stop| {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
            let mut writer = stream.try_clone().expect("clone stream");
            let mut reader = BufReader::new(stream);
            let mut pending_replies: Vec<Vec<u8>> = Vec::new();
            let mut hold_until: Option<Instant> = None;

            while !stop.load(Ordering::Relaxed) {
                if hold_until.is_some_and(|deadline| Instant::now() >= deadline) {
                    let count = pending_replies.len();
                    in_flight.fetch_sub(count, Ordering::AcqRel);
                    let mut failed = false;
                    for reply in pending_replies.drain(..) {
                        if writer.write_all(&reply).is_err() {
                            failed = true;
                            break;
                        }
                    }
                    hold_until = None;
                    if failed {
                        break;
                    }
                }
                let args = match read_resp_command(&mut reader) {
                    RespRead::Command(args) => args,
                    RespRead::Timeout => continue,
                    RespRead::Eof => break,
                };
                let cmd = args
                    .first()
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_default();
                let immediate: Option<Vec<u8>> = match cmd.as_str() {
                    "CLUSTER" => {
                        let reply = slots.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        Some(reply.into_bytes())
                    }
                    "PING" => Some(b"+PONG\r\n".to_vec()),
                    "GET" => Some(b"$2\r\nok\r\n".to_vec()),
                    "READONLY" | "CLIENT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
                    "SCAN" => {
                        let cursor = args.get(1).map(String::as_str).unwrap_or("0");
                        if cursor == "0" {
                            Some((*page1).clone())
                        } else {
                            let cur = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                            peak_in_flight.fetch_max(cur, Ordering::AcqRel);
                            pending_replies.push((*page2).clone());
                            hold_until
                                .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
                            None
                        }
                    }
                    "UNLINK" => {
                        unlinked_total.fetch_add(args.len().saturating_sub(1), Ordering::AcqRel);
                        let cur = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                        peak_in_flight.fetch_max(cur, Ordering::AcqRel);
                        pending_replies.push(b":1\r\n".to_vec());
                        hold_until
                            .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
                        None
                    }
                    _ => Some(b"+OK\r\n".to_vec()),
                };
                if let Some(reply) = immediate
                    && writer.write_all(&reply).is_err()
                {
                    break;
                }
            }
            if !pending_replies.is_empty() {
                in_flight.fetch_sub(pending_replies.len(), Ordering::AcqRel);
            }
        });
        shards.push(shard);
    }

    let mut slots_reply = format!("*{}\r\n", shards.len());
    for (shard, range) in shards.iter().zip(shard_ranges) {
        slots_reply.push_str(&format!(
            "*3\r\n:{}\r\n:{}\r\n*2\r\n$9\r\n127.0.0.1\r\n:{}\r\n",
            range.start,
            range.end,
            shard.addr.port()
        ));
    }
    *slots.lock().unwrap() = slots_reply;

    let mut srv = Spawn::http(Mode::Worker, fixture("kv/async_future.php"))
        .toml(&format!(
            "[kv.mock]\ndriver = \"redis\"\ncluster = [\"redis://{}\"]\nprefix = \"p:\"\nconnect_timeout_ms = 1000\ntimeout_ms = 5000\n",
            shards[0].addr
        ))
        .spawn();

    let warmup = drain(submit(srv.addr, req("/cluster-get"))?);
    assert_eq!(warmup.status, 200, "body: {:?}", warmup.body);
    assert_eq!(warmup.body, "ok");

    let StatusBody { status, body } = drain(submit(srv.addr, req("/cluster-clear"))?);
    assert_eq!(status, 200, "body: {body:?}");
    assert_eq!(body, "cleared");
    assert_eq!(
        unlinked_total.load(Ordering::Acquire),
        176,
        "expected every scanned key across all 4 shards to be unlinked"
    );
    let peak = peak_in_flight.load(Ordering::Acquire);
    assert!(
        (1..=32).contains(&peak),
        "expected total in-flight clear commands across all shards to stay within 32, got {peak}"
    );

    srv.stop();
    Ok(())
}

/// Real Redis/Valkey end-to-end test. Runs when `RAPIRA_TEST_REDIS_URL` is set (for example `redis://127.0.0.1:6379`).
/// Set `RAPIRA_TEST_REDIS_ALLOW_FLUSHDB=1` to also exercise unprefixed `clear()` (`FLUSHDB ASYNC`) on DB 2.
#[test]
fn redis_kv_end_to_end_when_configured() -> anyhow::Result<()> {
    let Ok(base_url) = std::env::var("RAPIRA_TEST_REDIS_URL") else {
        return Ok(());
    };
    let allow_flushdb = std::env::var("RAPIRA_TEST_REDIS_ALLOW_FLUSHDB").as_deref() == Ok("1");
    let pid = std::process::id();
    let mut toml = format!(
        "[kv.s1]\ndriver = \"redis\"\nurl = \"{base_url}\"\ndb = 1\nprefix = \"rapira_test_{pid}_s1:\"\ntimeout_ms = 2000\n\
         [kv.s2]\ndriver = \"redis\"\nurl = \"{base_url}\"\ndb = 1\nprefix = \"rapira_test_{pid}_s2:\"\ntimeout_ms = 2000\n"
    );
    if allow_flushdb {
        toml.push_str(&format!(
            "[kv.raw]\ndriver = \"redis\"\nurl = \"{base_url}\"\ndb = 2\ntimeout_ms = 2000\n"
        ));
    }

    let srv = Spawn::http(Mode::Worker, fixture("kv/redis_full.php"))
        .toml(&toml)
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 200, "body: {body:?}");
    let json: Value = serde_json::from_str(&body).expect("parse json");
    let want_names = if allow_flushdb {
        serde_json::json!(["s1", "s2", "raw"])
    } else {
        serde_json::json!(["s1", "s2"])
    };
    assert_eq!(json["names"], want_names);
    assert_eq!(
        json["overlap"],
        serde_json::json!(["v1", "v2", "", Value::Null])
    );
    assert_eq!(json["has"], serde_json::json!([true, false]));
    assert_eq!(json["many_keys"], serde_json::json!(["-", "b", 42, "a"]));
    assert_eq!(json["many_42_int"], true);
    assert_eq!(
        json["many_vals"],
        serde_json::json!(["dash", "B", "forty-two", "A"])
    );
    assert_eq!(json["ttl_set_many"], "x");
    assert_eq!(json["ttl_expired"], Value::Null);
    assert_eq!(json["set_ttl_null_on_persistent"], true);
    assert_eq!(json["set_ttl_absent"], false);
    assert_eq!(json["set_ttl_null_on_volatile"], true);
    assert_eq!(json["volatile_survived"], "v");
    assert_eq!(json["after_del"], serde_json::json!([false, false, true]));
    assert_eq!(json["wt_get"], "ok");
    assert_eq!(json["wt_reset_get"], "ok");
    assert_eq!(json["s1_cleared"], Value::Null);
    assert_eq!(json["s2_preserved"], "v2");
    if allow_flushdb {
        assert_eq!(json["raw_cleared"], Value::Null);
    }
    Ok(())
}
