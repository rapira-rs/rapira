use std::fs;
use std::process::{Command, Stdio};

use rapira_config::Mode;
use serde_json::Value;
use tests::wire::submit;
use tests::{StatusBody, drain, fixture, req};

use crate::harness::{Spawn, rapira_bin, scratch_dir};

#[test]
fn temporal_bridge_exceptions_and_runtime_in_cli() {
    let dir = scratch_dir();
    let script = dir.join("bridge_smoke.php");
    fs::write(
        &script,
        r#"<?php

declare(strict_types=1);

use Temporal\Internal\Bridge\BridgeException;
use Temporal\Internal\Bridge\DeadlockError;
use Temporal\Internal\Bridge\RpcException;
use Temporal\Internal\Bridge\Runtime;

$prev = new \RuntimeException('root');
$rpc = new RpcException(14, 'unavailable', "\x08\x0e", $prev);
$rpcDefaults = new RpcException(4);

class CustomRpcException extends RpcException {}
$subRpc = new CustomRpcException(3, 'bad arg');

$readonlyBlocked = false;
try {
    $rpc->grpcCode = 0;
} catch (\Error) {
    $readonlyBlocked = true;
}

$reconstructSingleError = false;
try {
    $rpc->__construct(1, 'again');
} catch (\Error $e) {
    $reconstructSingleError = $e->getPrevious() === null;
}

$bridge = new BridgeException('bridge fail');
$deadlock = new DeadlockError('deadlock');

$rtDefault = Runtime::default();
$rtCreated = Runtime::create();

$privateCtorBlocked = false;
try {
    new Runtime();
} catch (\Error) {
    $privateCtorBlocked = true;
}

$cloneBlocked = false;
try {
    clone $rtDefault;
} catch (\Error) {
    $cloneBlocked = true;
}

$serializeBlocked = false;
try {
    serialize($rtDefault);
} catch (\Exception) {
    $serializeBlocked = true;
}

$reflectionBlocked = false;
try {
    (new \ReflectionClass(Runtime::class))->newInstanceWithoutConstructor();
} catch (\ReflectionException) {
    $reflectionBlocked = true;
}

echo json_encode([
    'bridge_is_runtime' => $bridge instanceof \RuntimeException,
    'rpc_is_bridge' => $rpc instanceof BridgeException,
    'rpc_code' => $rpc->grpcCode,
    'rpc_get_code' => $rpc->getCode(),
    'rpc_message' => $rpc->getMessage(),
    'rpc_details_hex' => bin2hex($rpc->detailsBytes),
    'rpc_prev' => $rpc->getPrevious() === $prev,
    'rpc_defaults_empty' => $rpcDefaults->grpcCode === 4
        && $rpcDefaults->getMessage() === ''
        && $rpcDefaults->detailsBytes === ''
        && $rpcDefaults->getPrevious() === null,
    'sub_rpc_code' => $subRpc->grpcCode,
    'readonly_blocked' => $readonlyBlocked,
    'reconstruct_single_error' => $reconstructSingleError,
    'deadlock_is_error' => $deadlock instanceof \Error && !($deadlock instanceof \Exception),
    'default_shutdown' => $rtDefault->isShutdownRequested(),
    'created_shutdown' => $rtCreated->isShutdownRequested(),
    'private_ctor_blocked' => $privateCtorBlocked,
    'clone_blocked' => $cloneBlocked,
    'serialize_blocked' => $serializeBlocked,
    'reflection_blocked' => $reflectionBlocked,
], JSON_THROW_ON_ERROR);
"#,
    )
    .expect("write temporal CLI smoke script");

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
    assert_eq!(data["private_ctor_blocked"], true);
    assert_eq!(data["clone_blocked"], true);
    assert_eq!(data["serialize_blocked"], true);
    assert_eq!(data["reflection_blocked"], true);
}

#[test]
fn temporal_bridge_runtime_in_serve_http() -> anyhow::Result<()> {
    let srv = Spawn::http(Mode::Worker, fixture("temporal/runtime_worker.php")).spawn();

    for path in ["/", "/second"] {
        let StatusBody { status, body } = drain(submit(srv.addr, req(path))?);
        assert_eq!(status, 200, "path={path} body={body:?}");
        let data: Value = serde_json::from_str(&body)?;
        assert_eq!(data["uri"], path);
        assert_eq!(data["default_shutdown"], false);
        assert_eq!(data["create_shutdown"], false);
    }

    Ok(())
}
