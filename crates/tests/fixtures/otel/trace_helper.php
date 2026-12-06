<?php

declare(strict_types=1);

use Rapira\OpenTelemetry\Scope;
use Rapira\OpenTelemetry\Trace\Span;
use Rapira\OpenTelemetry\Trace\SpanKind;
use Rapira\OpenTelemetry\Trace\Status;
use Rapira\OpenTelemetry\Trace\StatusCode;
use function Rapira\OpenTelemetry\export_span;

function exportChildIfSampled(string $name, ?string $traceparent): void
{
    if ($traceparent === null) {
        return;
    }
    $parts = explode('-', $traceparent);
    if (count($parts) !== 4 || ($parts[3] !== '01')) {
        return;
    }
    export_span(new Span(
        traceId: $parts[1],
        spanId: bin2hex(random_bytes(8)),
        parentSpanId: $parts[2],
        name: $name,
        kind: SpanKind::Internal,
        startTime: 1_000_000_000,
        endTime: 1_000_001_000,
        scope: new Scope('php.app', '1.0.0'),
        status: new Status(StatusCode::Ok),
    ));
}
