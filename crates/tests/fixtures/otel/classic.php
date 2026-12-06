<?php

declare(strict_types=1);

require_once __DIR__ . '/trace_helper.php';

use Rapira\OpenTelemetry\Scope;
use Rapira\OpenTelemetry\Trace\Span;
use Rapira\OpenTelemetry\Trace\SpanKind;
use Rapira\OpenTelemetry\Trace\Status;
use Rapira\OpenTelemetry\Trace\StatusCode;
use function Rapira\OpenTelemetry\export_span;

$uri = $_SERVER['REQUEST_URI'] ?? '/';
$path = parse_url($uri, PHP_URL_PATH);

if ($path === '/trace') {
    $tp = $_SERVER['HTTP_TRACEPARENT'] ?? null;
    exportChildIfSampled('classic.trace', is_string($tp) ? $tp : null);
    header('content-type: application/json');
    echo json_encode([
        'traceparent' => is_string($tp) ? [$tp] : [],
        'tracestate' => isset($_SERVER['HTTP_TRACESTATE']) ? [$_SERVER['HTTP_TRACESTATE']] : [],
        'baggage' => isset($_SERVER['HTTP_BAGGAGE']) ? [$_SERVER['HTTP_BAGGAGE']] : [],
    ], JSON_THROW_ON_ERROR);
    return;
}

export_span(new Span(
    traceId: '99999999999999999999999999999999',
    spanId: '8888888888888888',
    parentSpanId: null,
    name: 'classic.op',
    kind: SpanKind::Server,
    startTime: 3_000_000_000,
    endTime: 4_000_000_000,
    scope: new Scope('classic.scope'),
    status: new Status(StatusCode::Ok),
    attributes: ['mode' => 'classic'],
));

echo 'ok';
