<?php

/** @generate-class-entries */

namespace Temporal\Internal\Bridge;

class BridgeException extends \RuntimeException {}

class RpcException extends BridgeException
{
    public readonly int $grpcCode;
    public readonly string $detailsBytes;

    public function __construct(
        int $grpcCode,
        string $message = '',
        string $detailsBytes = '',
        ?\Throwable $previous = null,
    ) {}
}

class DeadlockError extends \Error {}

/**
 * @strict-properties
 * @not-serializable
 */
final class Runtime
{
    /** @implementation-alias rapira_sapi_host_created */
    private function __construct() {}

    public static function default(): Runtime {}

    public static function create(): Runtime {}

    public function isShutdownRequested(): bool {}
}
