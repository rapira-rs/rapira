<?php

declare(strict_types=1);

require_once __DIR__ . '/trace_helper.php';

use Rapira\OpenTelemetry\Scope;
use Rapira\OpenTelemetry\Trace\Event;
use Rapira\OpenTelemetry\Trace\Link;
use Rapira\OpenTelemetry\Trace\Span;
use Rapira\OpenTelemetry\Trace\SpanKind;
use Rapira\OpenTelemetry\Trace\Status;
use Rapira\OpenTelemetry\Trace\StatusCode;
use function Rapira\OpenTelemetry\export_span;

function checkTypesAndNoop(): string
{
    $kinds = array_map(static fn (SpanKind $k) => $k->name, SpanKind::cases());
    if ($kinds !== ['Internal', 'Server', 'Client', 'Producer', 'Consumer']) {
        return 'bad SpanKind: ' . implode(',', $kinds);
    }

    $codes = array_map(static fn (StatusCode $c) => $c->name, StatusCode::cases());
    if ($codes !== ['Unset', 'Ok', 'Error']) {
        return 'bad StatusCode: ' . implode(',', $codes);
    }

    $scopeMin = new Scope('lib.default');
    if ($scopeMin->name !== 'lib.default' || $scopeMin->version !== null || $scopeMin->schemaUrl !== null || $scopeMin->attributes !== []) {
        return 'bad Scope defaults';
    }

    $scopeNamed = new Scope(name: 'lib.named', attributes: ['a' => 1]);
    if ($scopeNamed->version !== null || $scopeNamed->schemaUrl !== null || $scopeNamed->attributes !== ['a' => 1]) {
        return 'bad Scope named defaults';
    }

    $statusDefault = new Status();
    if ($statusDefault->code !== StatusCode::Unset || $statusDefault->description !== '') {
        return 'bad Status defaults';
    }

    $statusNamed = new Status(description: 'err');
    if ($statusNamed->code !== StatusCode::Unset || $statusNamed->description !== 'err') {
        return 'bad Status named defaults';
    }

    $eventNamed = new Event(name: 'evt', time: 42, droppedAttributesCount: 3);
    if ($eventNamed->attributes !== [] || $eventNamed->droppedAttributesCount !== 3) {
        return 'bad Event named defaults';
    }

    $linkNamed = new Link(
        traceId: '4bf92f3577b34da6a3ce929d0e0e4736',
        spanId: '00f067aa0ba902b7',
        droppedAttributesCount: 7,
    );
    if ($linkNamed->traceFlags !== 0 || $linkNamed->isRemote !== false || $linkNamed->traceState !== '' || $linkNamed->attributes !== [] || $linkNamed->droppedAttributesCount !== 7) {
        return 'bad Link named defaults';
    }

    $spanNamed = new Span(
        traceId: '4bf92f3577b34da6a3ce929d0e0e4736',
        spanId: '00f067aa0ba902b7',
        parentSpanId: null,
        name: 'op',
        kind: SpanKind::Server,
        startTime: 100,
        endTime: 200,
        scope: $scopeMin,
        parentIsRemote: true,
        droppedLinksCount: 2,
    );
    if ($spanNamed->status->code !== StatusCode::Unset || $spanNamed->status->description !== '') {
        return 'bad Span default status';
    }
    if ($spanNamed->attributes !== [] || $spanNamed->events !== [] || $spanNamed->links !== [] || $spanNamed->parentIsRemote !== true || $spanNamed->traceState !== '' || $spanNamed->droppedLinksCount !== 2) {
        return 'bad Span named defaults';
    }

    foreach ([Scope::class, Status::class, Event::class, Link::class, Span::class] as $cls) {
        $rc = new \ReflectionClass($cls);
        if (!$rc->isFinal() || !$rc->isReadOnly()) {
            return "not final readonly: $cls";
        }
    }

    $statusParams = (new \ReflectionMethod(Status::class, '__construct'))->getParameters();
    if ($statusParams[0]->getDefaultValue() !== StatusCode::Unset || $statusParams[1]->getDefaultValue() !== '') {
        return 'bad Status reflection defaults';
    }

    $spanParams = (new \ReflectionMethod(Span::class, '__construct'))->getParameters();
    $spanStatusDefault = $spanParams[8]->getDefaultValue();
    if (!$spanStatusDefault instanceof Status || $spanStatusDefault->code !== StatusCode::Unset) {
        return 'bad Span reflection default status';
    }

    try {
        $scopeMin->name = 'mutated';
        return 'readonly Scope allowed write';
    } catch (\Error) {
    }

    $doubleChecks = [
        ['Scope', '$name', static fn () => $scopeMin->__construct('again')],
        ['Status', '$code', static fn () => $statusDefault->__construct(StatusCode::Ok, 'x')],
        ['Event', '$name', static fn () => $eventNamed->__construct('again', 1)],
        ['Link', '$traceId', static fn () => $linkNamed->__construct('00000000000000000000000000000001', '0000000000000001')],
        ['Span', '$traceId', static fn () => $spanNamed->__construct(
            '00000000000000000000000000000001',
            '0000000000000001',
            null,
            'again',
            SpanKind::Internal,
            1,
            2,
            $scopeMin,
        )],
    ];
    foreach ($doubleChecks as [$label, $prop, $fn]) {
        try {
            $fn();
            return "double-construct $label allowed";
        } catch (\Error $e) {
            if ($e->getPrevious() !== null) {
                return "double-construct $label chained previous: " . $e->getMessage();
            }
            if (!str_contains($e->getMessage(), $prop)) {
                return "double-construct $label wrong prop: " . $e->getMessage();
            }
        }
    }

    try {
        serialize($spanNamed);
        return 'Span allowed serialize';
    } catch (\Exception) {
    }

    try {
        /** @phpstan-ignore-next-line */
        new Status(null);
        return 'Status accepted null code';
    } catch (\TypeError) {
    }

    try {
        /** @phpstan-ignore-next-line */
        new Span('4bf92f3577b34da6a3ce929d0e0e4736', '00f067aa0ba902b7', null, 'op', SpanKind::Internal, 1, 2, $scopeMin, null);
        return 'Span accepted null status';
    } catch (\TypeError) {
    }

    export_span($spanNamed);
    return 'types-ok';
}

function exportRich(): string
{
    $res = fopen('php://memory', 'rb');
    $cycle = [];
    $cycle['a'] = &$cycle;
    $cycle['b'] = &$cycle;

    $dag = [1];
    for ($i = 0; $i < 24; $i++) {
        $dag = [$dag, $dag];
    }

    $refVal = 'via-ref';
    $depthOk = 1;
    for ($i = 0; $i < 63; $i++) {
        $depthOk = [$depthOk];
    }
    $depthDrop = [$depthOk];

    $scope = new Scope(
        name: "scope\xff",
        version: "1.\xff0",
        schemaUrl: "https://example.com/\xffschema",
        attributes: [
            '' => 'drop-empty',
            7 => 'seven',
            'scope_obj' => new \stdClass(),
            'scope_nil' => null,
        ],
    );

    $ev = new Event(
        name: "ev\xff",
        time: 2_000_000_000,
        attributes: ['k' => 'v', 'drop_obj' => new \stdClass(), 'drop_nil' => null],
        droppedAttributesCount: 2,
    );

    $linkValid = new Link(
        traceId: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
        spanId: 'bbbbbbbbbbbbbbbb',
        traceFlags: 0x105,
        isRemote: true,
        traceState: 'congo=ucfJifl5GOE',
        attributes: ['lk' => 1, 'bad_res' => $res],
        droppedAttributesCount: 1,
    );
    $linkZero = new Link(
        traceId: str_repeat('0', 32),
        spanId: str_repeat('0', 16),
        traceFlags: 0,
        isRemote: false,
        traceState: 'not valid tracestate',
        attributes: [],
    );
    $linkBadHex = new Link('BAD', str_repeat('0', 16));

    $richSpan = new Span(
        traceId: '4bf92f3577b34da6a3ce929d0e0e4736',
        spanId: '00f067aa0ba902b7',
        parentSpanId: '1122334455667788',
        name: "span\xff",
        kind: SpanKind::Client,
        startTime: 5_000_000_000,
        endTime: 1_000_000_000,
        scope: $scope,
        status: new Status(StatusCode::Error, "boom\xff"),
        attributes: [
            'removed' => null,
            '' => 'drop-empty',
            42 => true,
            'ints' => [1, 2, 3],
            'floats' => [1, 2.5],
            'strs' => ['a', "b\xff"],
            'bools' => [true, false],
            'empty' => [],
            'meta' => [
                'url' => "https://rapira.rs/\xc3\xa9",
                'nan' => NAN,
                'inf' => INF,
                'ninf' => -INF,
                'mix' => [1, null, "x\xff"],
            ],
            'bad_obj' => new \stdClass(),
            'bad_res' => $res,
            'bad_cycle' => $cycle,
            'bad_dag' => $dag,
            'depth_ok' => $depthOk,
            'depth_drop' => $depthDrop,
            'ref' => &$refVal,
            "dup\x80" => 'first',
            "dup\x81" => 'second',
        ],
        events: [$ev, 'not-an-event', new \stdClass()],
        links: [$linkValid, $linkZero, $linkBadHex, 123, $scope],
        parentIsRemote: true,
        traceState: 'rojo=00f067aa0ba902b7',
        droppedAttributesCount: 10,
        droppedEventsCount: 1,
        droppedLinksCount: 3,
    );
    export_span($richSpan);
    if (is_resource($res)) {
        fclose($res);
    }

    $zeroParentSpan = new Span(
        traceId: '1234567890abcdef1234567890abcdef',
        spanId: 'fedcba0987654321',
        parentSpanId: str_repeat('0', 16),
        name: '',
        kind: SpanKind::Internal,
        startTime: -50,
        endTime: 100,
        scope: new Scope('zero-parent'),
        parentIsRemote: true,
    );
    export_span($zeroParentSpan);

    export_span(new Span(
        traceId: 'fedcba9876543210fedcba9876543210',
        spanId: '1111222233334444',
        parentSpanId: null,
        name: 'consumer.op',
        kind: SpanKind::Consumer,
        startTime: 100,
        endTime: 200,
        scope: new Scope('consumer.scope'),
        status: new Status(StatusCode::Ok, 'ignored-on-ok'),
    ));

    export_span(new Span(
        traceId: 'bad-trace-id',
        spanId: '1111111111111111',
        parentSpanId: null,
        name: 'dropped-trace',
        kind: SpanKind::Internal,
        startTime: 1,
        endTime: 2,
        scope: new Scope('bad'),
    ));
    export_span(new Span(
        traceId: '1234567890abcdef1234567890abcdef',
        spanId: str_repeat('0', 16),
        parentSpanId: null,
        name: 'dropped-span-id',
        kind: SpanKind::Internal,
        startTime: 1,
        endTime: 2,
        scope: new Scope('bad'),
    ));
    /** @var Span $uninit */
    $uninit = (new \ReflectionClass(Span::class))->newInstanceWithoutConstructor();
    export_span($uninit);

    return 'rich-ok';
}

function exportOne(): string
{
    $span = new Span(
        traceId: 'abcdef0123456789abcdef0123456789',
        spanId: '0123456789abcdef',
        parentSpanId: null,
        name: 'simple.op',
        kind: SpanKind::Producer,
        startTime: 1_000_000_000,
        endTime: 2_000_000_000,
        scope: new Scope('simple.scope', '0.1.0'),
        status: new Status(StatusCode::Ok),
        attributes: ['mode' => 'dispatcher'],
    );
    export_span($span);
    return 'one-ok';
}

function exportBurst(): string
{
    $scope = new Scope('burst.scope');
    for ($i = 0; $i < 5; $i++) {
        export_span(new Span(
            traceId: '0123456789abcdef0123456789abcdef',
            spanId: sprintf('%016x', $i + 1),
            parentSpanId: null,
            name: "burst.$i",
            kind: SpanKind::Internal,
            startTime: 100 + $i,
            endTime: 200 + $i,
            scope: $scope,
        ));
    }
    return 'burst-ok';
}

function traceReply(array $headers): string
{
    $tp = $headers['traceparent'][0] ?? null;
    exportChildIfSampled('dispatcher.trace', $tp);
    return json_encode([
        'traceparent' => $headers['traceparent'] ?? [],
        'tracestate' => $headers['tracestate'] ?? [],
        'baggage' => $headers['baggage'] ?? [],
    ], JSON_THROW_ON_ERROR);
}

$d = Rapira\get_dispatcher();
while (true) {
    try {
        $ex = $d->receive();
    } catch (Rapira\Exception\ClosedException) {
        break;
    }

    $req = $ex->getRequest();
    $path = parse_url($req->target, PHP_URL_PATH);
    if ($path === '/stream') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('part1-', false);
        $ex->writeBody('part2', true);
        continue;
    }
    if ($path === '/error500') {
        $ex->writeHead(500, ['content-type' => ['text/plain']]);
        $ex->writeBody('err500');
        continue;
    }
    $contentType = $path === '/trace' ? 'application/json' : 'text/plain';
    $body = match ($path) {
        '/types' => checkTypesAndNoop(),
        '/export-rich' => exportRich(),
        '/export-one' => exportOne(),
        '/export-burst' => exportBurst(),
        '/trace' => traceReply($req->headers),
        default => 'unknown',
    };
    $ex->writeHead(200, ['content-type' => [$contentType]]);
    $ex->writeBody($body);
}
