use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rapira_config::Mode;
use serde_json::Value;
use tests::wire::submit;
use tests::{StatusBody, drain, fixture, poll, req, server_log};

use crate::harness::{Spawn, rapira_bin, scratch_dir};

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
        serde_json::json!(["second", 42, "first"])
    );
    assert_eq!(json["many_key_42_is_int"], true);
    assert_eq!(json["many_vals"], serde_json::json!(["2", "answer", "1"]));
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
    assert_eq!(json["after_clear_zeta"], Value::Null);
    assert_eq!(json["after_clear_alpha"], "alive");
    assert_eq!(json["clone_blocked"], 3);

    for (label, val) in json["value_errors"].as_object().unwrap() {
        assert_eq!(val, "ValueError", "expected ValueError for {label}");
    }
    for (label, val) in json["type_errors"].as_object().unwrap() {
        assert_eq!(val, "TypeError", "expected TypeError for {label}");
    }

    // State written on one worker is readable from every other ZTS worker in the pool.
    let w = drain(submit(srv.addr, req("/write"))?);
    assert_eq!(w.status, 200);
    for _ in 0..8 {
        let r = drain(submit(srv.addr, req("/read"))?);
        assert_eq!(r.status, 200);
        assert_eq!(r.body, "from-worker");
    }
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
    assert_eq!(drain(submit(worker.addr, req("/put"))?).body, "stored");
    for _ in 0..6 {
        assert_eq!(
            drain(submit(worker.addr, req("/get"))?).body,
            "same:shared-worker-val"
        );
    }
    Ok(())
}

/// Minimal RESP2 server for exercising pending `Future` timeouts, repeat `StorageException` identity,
/// backend timeouts, and unawaited failure host logging without requiring an external Redis daemon.
struct MockRespServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockRespServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock resp");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let flag = Arc::clone(&stop_flag);
                        conns.push(thread::spawn(move || handle_resp_conn(stream, flag)));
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

fn handle_resp_conn(stream: std::net::TcpStream, stop: Arc<AtomicBool>) {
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
                Some("hang") => {
                    thread::sleep(Duration::from_millis(350));
                    break;
                }
                Some("unawaited-fail") => {
                    thread::sleep(Duration::from_millis(30));
                    b"-ERR unawaited boom\r\n"
                }
                _ => b"$-1\r\n",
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

/// Real Redis/Valkey end-to-end test. Runs when `RAPIRA_TEST_REDIS_URL` is set (for example `redis://127.0.0.1:6379`).
#[test]
fn redis_kv_end_to_end_when_configured() -> anyhow::Result<()> {
    let Ok(base_url) = std::env::var("RAPIRA_TEST_REDIS_URL") else {
        return Ok(());
    };
    let base_url = base_url.trim_end_matches('/');

    let srv = Spawn::http(Mode::Worker, fixture("kv/redis_full.php"))
        .toml(&format!(
            "[kv.s1]\ndriver = \"redis\"\nurl = \"{base_url}/1\"\nprefix = \"rapira_test_s1:\"\ntimeout_ms = 2000\n\
             [kv.s2]\ndriver = \"redis\"\nurl = \"{base_url}/1\"\nprefix = \"rapira_test_s2:\"\ntimeout_ms = 2000\n\
             [kv.raw]\ndriver = \"redis\"\nurl = \"{base_url}/2\"\ntimeout_ms = 2000\n"
        ))
        .spawn();

    let StatusBody { status, body } = drain(submit(srv.addr, req("/"))?);
    assert_eq!(status, 200, "body: {body:?}");
    let json: Value = serde_json::from_str(&body).expect("parse json");
    assert_eq!(json["names"], serde_json::json!(["s1", "s2", "raw"]));
    assert_eq!(
        json["overlap"],
        serde_json::json!(["v1", "v2", "", Value::Null])
    );
    assert_eq!(json["has"], serde_json::json!([true, false]));
    assert_eq!(json["many_keys"], serde_json::json!(["b", 42, "a"]));
    assert_eq!(json["many_42_int"], true);
    assert_eq!(
        json["many_vals"],
        serde_json::json!(["B", "forty-two", "A"])
    );
    assert_eq!(json["ttl_set_many"], "x");
    assert_eq!(json["ttl_expired"], Value::Null);
    assert_eq!(json["set_ttl_null_on_persistent"], true);
    assert_eq!(json["set_ttl_absent"], false);
    assert_eq!(json["set_ttl_null_on_volatile"], true);
    assert_eq!(json["volatile_survived"], "v");
    assert_eq!(json["after_del"], serde_json::json!([false, false, true]));
    assert_eq!(json["s1_cleared"], Value::Null);
    assert_eq!(json["s2_preserved"], "v2");
    assert_eq!(json["raw_cleared"], Value::Null);
    Ok(())
}
