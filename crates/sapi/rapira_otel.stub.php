<?php

/** @generate-class-entries */

namespace Rapira\OpenTelemetry {
    /**
     * The instrumentation scope that produced a telemetry record.
     *
     * @strict-properties
     * @not-serializable
     */
    final readonly class Scope
    {
        public string $name;
        public ?string $version;
        public ?string $schemaUrl;
        /** @var array<array-key, mixed> */
        public array $attributes;

        public function __construct(
            string $name,
            ?string $version = null,
            ?string $schemaUrl = null,
            array $attributes = [],
        ) {}
    }
}

namespace Rapira\OpenTelemetry\Trace {
    /**
     * OpenTelemetry span kinds.
     */
    enum SpanKind
    {
        case Internal;
        case Server;
        case Client;
        case Producer;
        case Consumer;
    }

    /**
     * OpenTelemetry status codes.
     */
    enum StatusCode
    {
        case Unset;
        case Ok;
        case Error;
    }

    /**
     * Completion status of a span.
     *
     * @strict-properties
     * @not-serializable
     */
    final readonly class Status
    {
        public StatusCode $code;
        public string $description;

        public function __construct(
            StatusCode $code = StatusCode::Unset,
            string $description = '',
        ) {}
    }

    /**
     * Timestamped annotation on a span.
     *
     * @strict-properties
     * @not-serializable
     */
    final readonly class Event
    {
        public string $name;
        public int $time;
        /** @var array<array-key, mixed> */
        public array $attributes;
        public int $droppedAttributesCount;

        public function __construct(
            string $name,
            int $time,
            array $attributes = [],
            int $droppedAttributesCount = 0,
        ) {}
    }

    /**
     * Reference from a span to another span context.
     *
     * @strict-properties
     * @not-serializable
     */
    final readonly class Link
    {
        public string $traceId;
        public string $spanId;
        public int $traceFlags;
        public bool $isRemote;
        public string $traceState;
        /** @var array<array-key, mixed> */
        public array $attributes;
        public int $droppedAttributesCount;

        public function __construct(
            string $traceId,
            string $spanId,
            int $traceFlags = 0,
            bool $isRemote = false,
            string $traceState = '',
            array $attributes = [],
            int $droppedAttributesCount = 0,
        ) {}
    }

    /**
     * Finished, sampled span submitted to Rapira\OpenTelemetry\export_span().
     *
     * @strict-properties
     * @not-serializable
     */
    final readonly class Span
    {
        public string $traceId;
        public string $spanId;
        public ?string $parentSpanId;
        public string $name;
        public SpanKind $kind;
        public int $startTime;
        public int $endTime;
        public \Rapira\OpenTelemetry\Scope $scope;
        public Status $status;
        /** @var array<array-key, mixed> */
        public array $attributes;
        /** @var list<Event> */
        public array $events;
        /** @var list<Link> */
        public array $links;
        public bool $parentIsRemote;
        public string $traceState;
        public int $droppedAttributesCount;
        public int $droppedEventsCount;
        public int $droppedLinksCount;

        public function __construct(
            string $traceId,
            string $spanId,
            ?string $parentSpanId,
            string $name,
            SpanKind $kind,
            int $startTime,
            int $endTime,
            \Rapira\OpenTelemetry\Scope $scope,
            Status $status = new Status(),
            array $attributes = [],
            array $events = [],
            array $links = [],
            bool $parentIsRemote = false,
            string $traceState = '',
            int $droppedAttributesCount = 0,
            int $droppedEventsCount = 0,
            int $droppedLinksCount = 0,
        ) {}
    }
}
