<?php

declare(strict_types=1);

use Rapira\OpenTelemetry\Scope;
use Rapira\OpenTelemetry\Trace\Span;
use Rapira\OpenTelemetry\Trace\SpanKind;
use Rapira\OpenTelemetry\Trace\Status;
use Rapira\OpenTelemetry\Trace\StatusCode;
use function Rapira\OpenTelemetry\export_span;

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
