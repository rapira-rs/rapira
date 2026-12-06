<?php

declare(strict_types=1);

require_once __DIR__ . '/trace_helper.php';

$handler = static function (): void {
    $uri = $_SERVER['REQUEST_URI'] ?? '/';
    $path = parse_url($uri, PHP_URL_PATH);
    if ($path === '/trace') {
        $tp = $_SERVER['HTTP_TRACEPARENT'] ?? null;
        exportChildIfSampled('worker.trace', is_string($tp) ? $tp : null);
        header('content-type: application/json');
        echo json_encode([
            'traceparent' => is_string($tp) ? [$tp] : [],
            'tracestate' => isset($_SERVER['HTTP_TRACESTATE']) ? [$_SERVER['HTTP_TRACESTATE']] : [],
            'baggage' => isset($_SERVER['HTTP_BAGGAGE']) ? [$_SERVER['HTTP_BAGGAGE']] : [],
        ], JSON_THROW_ON_ERROR);
        return;
    }
    header('content-type: text/plain');
    echo 'unknown';
};

while (\Rapira\handle_request($handler)) {
}
