<?php

declare(strict_types=1);

use Temporal\Internal\Bridge\Runtime;

$handler = static function (): void {
    $defaultRuntime = Runtime::default();
    $createdRuntime = Runtime::create();
    header('Content-Type: application/json');
    echo json_encode([
        'uri' => $_SERVER['REQUEST_URI'] ?? '',
        'default_shutdown' => $defaultRuntime->isShutdownRequested(),
        'create_shutdown' => $createdRuntime->isShutdownRequested(),
    ], JSON_THROW_ON_ERROR);
};

while (\Rapira\handle_request($handler)) {
    gc_collect_cycles();
}
