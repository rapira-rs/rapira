<?php

declare(strict_types=1);

require_once __DIR__ . '/trace_helper.php';

use Rapira\Exception\ClosedException;
use Rapira\Grpc\ServerStreamingCall;
use Rapira\Grpc\Status;
use Rapira\Grpc\StatusCode;
use Rapira\Grpc\UnaryCall;

function encodeEchoText(string $text): string
{
    $len = strlen($text);
    $varint = '';
    while ($len >= 0x80) {
        $varint .= chr(($len & 0x7f) | 0x80);
        $len >>= 7;
    }
    $varint .= chr($len);
    return "\x0a" . $varint . $text;
}

$d = \Rapira\get_dispatcher();
try {
    while (true) {
        $call = $d->receive();
        $ctx = $call->getContext();
        $entries = $ctx->metadata->entries;
        $tp = $entries['traceparent'][0] ?? null;

        $raw = $call->getMessage();
        $reqLen = strlen($raw) >= 2 ? ord($raw[1]) : 0;
        $text = substr($raw, 2, $reqLen);

        if ($call instanceof UnaryCall) {
            exportChildIfSampled('php.grpc.unary', $tp);
            if ($text === 'fail-internal') {
                $call->fail(new Status(StatusCode::Internal, 'boom'));
                continue;
            }
            if ($text === 'fail-not-found') {
                $call->fail(new Status(StatusCode::NotFound, 'missing'));
                continue;
            }
            $payload = json_encode([
                'traceparent' => $entries['traceparent'] ?? [],
                'tracestate' => $entries['tracestate'] ?? [],
                'baggage' => $entries['baggage'] ?? [],
            ], JSON_THROW_ON_ERROR);
            $call->respond(encodeEchoText($payload));
            continue;
        }

        if ($call instanceof ServerStreamingCall) {
            exportChildIfSampled('php.grpc.stream', $tp);
            $payload = json_encode([
                'traceparent' => $entries['traceparent'] ?? [],
                'tracestate' => $entries['tracestate'] ?? [],
                'baggage' => $entries['baggage'] ?? [],
            ], JSON_THROW_ON_ERROR);
            $call->respond((static function () use ($payload) {
                yield encodeEchoText($payload);
                yield encodeEchoText('second');
            })());
        }
    }
} catch (ClosedException) {
}
