<?php

declare(strict_types=1);

use Temporal\Internal\Bridge\BridgeException;
use Temporal\Internal\Bridge\DeadlockError;
use Temporal\Internal\Bridge\RpcException;
use Temporal\Internal\Bridge\Runtime;

class CustomRpcException extends RpcException {}

$cycleToken = bin2hex(random_bytes(8));
$cycleReq = 0;
$firstCycleDefault = null;

$handler = static function () use ($cycleToken, &$cycleReq, &$firstCycleDefault): void {
    $cycleReq++;
    $prev = new \RuntimeException('root');
    $rpc = new RpcException(14, 'unavailable', "\x08\x0e", $prev);
    $rpcDefaults = new RpcException(4);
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

    $defaultRuntime = Runtime::default();
    $defaultRuntimeAgain = Runtime::default();
    if ($firstCycleDefault === null) {
        $firstCycleDefault = $defaultRuntime;
    }
    $createdRuntime = Runtime::create();
    $createdRuntimeAgain = Runtime::create();

    $privateCtorBlocked = false;
    try {
        new Runtime();
    } catch (\Error) {
        $privateCtorBlocked = true;
    }

    $cloneBlocked = false;
    try {
        clone $defaultRuntime;
    } catch (\Error) {
        $cloneBlocked = true;
    }

    $serializeBlocked = false;
    try {
        serialize($defaultRuntime);
    } catch (\Exception) {
        $serializeBlocked = true;
    }

    $reflectionBlocked = false;
    try {
        (new \ReflectionClass(Runtime::class))->newInstanceWithoutConstructor();
    } catch (\ReflectionException) {
        $reflectionBlocked = true;
    }

    header('Content-Type: application/json');
    echo json_encode([
        'uri' => $_SERVER['REQUEST_URI'] ?? '',
        'cycle_token' => $cycleToken,
        'cycle_req' => $cycleReq,
        'default_object_id' => spl_object_id($defaultRuntime),
        'default_same_as_first_in_cycle' => $defaultRuntime === $firstCycleDefault,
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
        'default_shutdown' => $defaultRuntime->isShutdownRequested(),
        'created_shutdown' => $createdRuntime->isShutdownRequested(),
        'default_memoized' => $defaultRuntime === $defaultRuntimeAgain,
        'created_distinct' => $createdRuntime !== $defaultRuntime && $createdRuntime !== $createdRuntimeAgain,
        'private_ctor_blocked' => $privateCtorBlocked,
        'clone_blocked' => $cloneBlocked,
        'serialize_blocked' => $serializeBlocked,
        'reflection_blocked' => $reflectionBlocked,
    ], JSON_THROW_ON_ERROR);
};

while (\Rapira\handle_request($handler)) {
    gc_collect_cycles();
}
