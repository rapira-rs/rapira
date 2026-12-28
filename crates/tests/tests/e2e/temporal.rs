use std::fs;
use std::process::{Command, Stdio};

use rapira_config::Mode;
use serde_json::Value;
use tests::wire::submit;
use tests::{StatusBody, drain, fixture, req};

use crate::harness::{Spawn, rapira_bin, scratch_dir};

#[test]
fn temporal_bridge_classes_are_absent_in_cli() {
    let dir = scratch_dir();
    let script = dir.join("bridge_absent.php");
    fs::write(
        &script,
        r#"<?php

declare(strict_types=1);

echo json_encode([
    'sapi' => PHP_SAPI,
    'bridge_exception' => class_exists(\Temporal\Internal\Bridge\BridgeException::class),
    'rpc_exception' => class_exists(\Temporal\Internal\Bridge\RpcException::class),
    'deadlock_error' => class_exists(\Temporal\Internal\Bridge\DeadlockError::class),
    'runtime' => class_exists(\Temporal\Internal\Bridge\Runtime::class),
], JSON_THROW_ON_ERROR);
"#,
    )
    .expect("write temporal CLI script");

    let out = Command::new(rapira_bin())
        .arg("php")
        .arg(&script)
        .current_dir(&dir)
        .env_remove("PHPRC")
        .stdin(Stdio::null())
        .output()
        .expect("run rapira php");

    assert!(
        out.status.success(),
        "rapira php exited {}: stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let data: Value = serde_json::from_slice(&out.stdout).expect("parse JSON stdout");
    assert_eq!(data["sapi"], "cli");
    assert_eq!(data["bridge_exception"], false);
    assert_eq!(data["rpc_exception"], false);
    assert_eq!(data["deadlock_error"], false);
    assert_eq!(data["runtime"], false);
}

#[test]
fn temporal_bridge_exceptions_and_runtime_in_serve_http() -> anyhow::Result<()> {
    // max_requests = 1 is a quota of 2, so requests 1 and 2 share cycle 1 and request 3 runs after RSHUTDOWN in cycle 2.
    let mut srv = Spawn::http(Mode::Worker, fixture("temporal/runtime_worker.php"))
        .http_pool("max_requests = 1")
        .spawn();

    let mut responses = Vec::new();
    for path in ["/", "/second", "/third"] {
        let StatusBody { status, body } = drain(submit(srv.addr, req(path))?);
        assert_eq!(status, 200, "path={path} body={body:?}");
        let data: Value = serde_json::from_str(&body)?;
        assert_eq!(data["uri"], path);
        assert_eq!(data["bridge_is_runtime"], true);
        assert_eq!(data["rpc_is_bridge"], true);
        assert_eq!(data["rpc_code"], 14);
        assert_eq!(data["rpc_get_code"], 14);
        assert_eq!(data["rpc_message"], "unavailable");
        assert_eq!(data["rpc_details_hex"], "080e");
        assert_eq!(data["rpc_prev"], true);
        assert_eq!(data["rpc_defaults_empty"], true);
        assert_eq!(data["sub_rpc_code"], 3);
        assert_eq!(data["readonly_blocked"], true);
        assert_eq!(data["reconstruct_single_error"], true);
        assert_eq!(data["deadlock_is_error"], true);
        assert_eq!(data["default_shutdown"], false);
        assert_eq!(data["created_shutdown"], false);
        assert_eq!(data["default_memoized"], true);
        assert_eq!(data["default_same_as_first_in_cycle"], true);
        assert_eq!(data["created_distinct"], true);
        assert_eq!(data["private_ctor_blocked"], true);
        assert_eq!(data["clone_blocked"], true);
        assert_eq!(data["serialize_blocked"], true);
        assert_eq!(data["reflection_blocked"], true);
        responses.push(data);
    }

    // Requests 1 and 2 run in cycle 1 and reuse the same memoized Runtime::default() instance.
    assert_eq!(responses[0]["cycle_req"], 1);
    assert_eq!(responses[1]["cycle_req"], 2);
    assert_eq!(responses[0]["cycle_token"], responses[1]["cycle_token"]);
    assert_eq!(
        responses[0]["default_object_id"],
        responses[1]["default_object_id"]
    );

    // Request 3 runs in cycle 2 after RSHUTDOWN resets the per-cycle Runtime::default() memo.
    assert_eq!(responses[2]["cycle_req"], 1);
    assert_ne!(responses[2]["cycle_token"], responses[0]["cycle_token"]);

    srv.stop();
    Ok(())
}
