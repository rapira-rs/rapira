use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
            "timed_name": "zeta",
            "reset_differs_timed": true,
            "reset_differs_base": true,
            "reset_name": "zeta",
            "max_differs": true,
        })
    );
    assert_eq!(
        json["wt_crud"],
        serde_json::json!({
            "timed_get": "v_timed",
            "reset_get": "v_timed",
            "max_get": "v_timed",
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

/// Minimal RESP2 server for exercising pending `Future` timeouts, repeat `StorageException` identity,
/// backend timeouts, and unawaited failure host logging without requiring an external Redis daemon.
struct MockRespServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    blackhole: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockRespServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock resp");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let blackhole = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let blackhole_flag = Arc::clone(&blackhole);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let flag = Arc::clone(&stop_flag);
                        let bh = Arc::clone(&blackhole_flag);
                        conns.push(thread::spawn(move || handle_resp_conn(stream, flag, bh)));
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
            blackhole,
            handle: Some(handle),
        }
    }
}

impl Drop for MockRespServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_resp_command<R: BufRead>(reader: &mut R) -> Option<Vec<String>> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let count: usize = line.trim().strip_prefix('*')?.parse().ok()?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let len: usize = line.trim().strip_prefix('$')?.parse().ok()?;
        let mut buf = vec![0u8; len + 2];
        reader.read_exact(&mut buf).ok()?;
        args.push(String::from_utf8_lossy(&buf[..len]).into_owned());
    }
    Some(args)
}

fn handle_resp_conn(
    stream: std::net::TcpStream,
    stop: Arc<AtomicBool>,
    blackhole: Arc<AtomicBool>,
) {
    if blackhole.load(Ordering::Acquire) {
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut writer = stream.try_clone().expect("clone stream");
    let mut reader = BufReader::new(stream);
    while !stop.load(Ordering::Relaxed) {
        let Some(args) = read_resp_command(&mut reader) else {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            continue;
        };
        let cmd = args
            .first()
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_default();
        let reply: &[u8] = match cmd.as_str() {
            "PING" => b"+PONG\r\n",
            "CLIENT" | "SELECT" | "AUTH" => b"+OK\r\n",
            "GET" => match args.get(1).map(String::as_str) {
                Some("slow-err") => {
                    thread::sleep(Duration::from_millis(80));
                    b"-ERR simulated backend failure\r\n"
                }
                Some("slow-ok") => {
                    thread::sleep(Duration::from_millis(180));
                    b"$7\r\nok-slow\r\n"
                }
                Some("drop-and-stall") => {
                    blackhole.store(true, Ordering::Release);
                    break;
                }
                Some("hang") => {
                    thread::sleep(Duration::from_millis(350));
                    break;
                }
                Some("unawaited-fail") => {
                    thread::sleep(Duration::from_millis(30));
                    b"-ERR unawaited boom\r\n"
                }
                Some("drain-hang") => {
                    while !stop.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(20));
                    }
                    break;
                }
                _ => b"$-1\r\n",
            },
            "SET" => match args.get(1).map(String::as_str) {
                Some("slow-write") => {
                    thread::sleep(Duration::from_millis(250));
                    b"+OK\r\n"
                }
                _ => b"+OK\r\n",
            },
            "UNLINK" => match args.get(1).map(String::as_str) {
                Some("slow-del") => {
                    thread::sleep(Duration::from_millis(250));
                    b":1\r\n"
                }
                _ => b":1\r\n",
            },
            _ => b"+OK\r\n",
        };
        if writer.write_all(reply).is_err() {
            break;
        }
    }
}

/// Exercises async pending `Future` semantics (await(0) TimeoutException, repeat StorageException
/// identity, backend timeout -> StorageException, and unawaited failure host logging) via Redis driver.
#[test]
fn pending_future_timeout_error_identity_and_unawaited_logging() -> anyhow::Result<()> {
    let mock = MockRespServer::start();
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
    let mock_long = MockRespServer::start();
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
    assert_eq!(long_json["long_val"], "ok-slow");
    assert_eq!(long_json["base_still_timed_out"], true);
    assert_eq!(long_json["reset_timed_out"], true);
    assert_eq!(long_json["max_val"], "ok-slow");
    assert_eq!(long_json["await_short_timed_out"], true);
    assert_eq!(long_json["await_after_short"], "ok-slow");
    srv_long.stop();

    let mock_short = MockRespServer::start();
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
    assert!(
        short_json["set_msg"]
            .as_str()
            .is_some_and(|m| m.contains("60ms")),
        "unexpected set_msg: {}",
        short_json["set_msg"]
    );
    assert!(
        short_json["del_msg"]
            .as_str()
            .is_some_and(|m| m.contains("60ms")),
        "unexpected del_msg: {}",
        short_json["del_msg"]
    );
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

    let mock_reconnect = MockRespServer::start();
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
    let mock = MockRespServer::start();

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
