<?php

use Rapira\Exception\ClosedException;
use Rapira\Grpc\ServerStreamingCall;
use Rapira\Grpc\Status;
use Rapira\Grpc\StatusCode;
use Rapira\Grpc\UnaryCall;

function decode_echo(string $raw): string
{
    if (strlen($raw) >= 2 && ord($raw[0]) === 0x0a) {
        $len = ord($raw[1]);
        return substr($raw, 2, $len);
    }
    return $raw;
}

function encode_echo(string $text): string
{
    return "\x0a" . chr(strlen($text)) . $text;
}

$d = \Rapira\get_dispatcher();

try {
    while (true) {
        $first = $d->receive();

        if ($first instanceof UnaryCall) {
            $msg = $first->getMessage();
            if (str_starts_with($msg, 'batch:')) {
                [, $expectStr, $id] = explode(':', $msg, 3);
                $expect = (int) $expectStr;
                $entries = [];

                $addUnary = static function (UnaryCall $call) use (&$entries): void {
                    $fiber = new \Fiber(static function () use ($call): void {
                        $m = $call->getMessage();
                        [, , $cid] = explode(':', $m, 3);
                        $call->getResponseMetadata()->addHeader('x-id', $cid);
                        $peak = \Fiber::suspend();
                        $call->respond("{$cid}:active={$peak}");
                    });
                    $fiber->start();
                    $entries[] = $fiber;
                };

                $addUnary($first);
                while (count($entries) < $expect) {
                    $next = $d->tryReceive();
                    if ($next instanceof UnaryCall) {
                        $addUnary($next);
                    } else {
                        usleep(1_000);
                    }
                }
                $peak = $d->getInfo()->activeCount();
                for ($i = count($entries) - 1; $i >= 0; $i--) {
                    $entries[$i]->resume($peak);
                }
                continue;
            }
            $first->respond($msg);
            continue;
        }

        if ($first instanceof ServerStreamingCall) {
            $cmd = decode_echo($first->getMessage());
            if ($cmd === 'stream-guard' || $cmd === 'yf-guard') {
                if ($cmd === 'stream-guard') {
                    $gen = (static function (): \Generator {
                        yield encode_echo('first');
                        \Fiber::suspend('mid-stream');
                        yield encode_echo('second');
                    })();
                } else {
                    $inner = (static function (): \Generator {
                        yield encode_echo('inner');
                        \Fiber::suspend('mid-yf');
                        yield encode_echo('tail');
                    })();
                    $gen = (static function () use ($inner): \Generator {
                        yield from $inner;
                    })();
                }

                $fiber = new \Fiber(static function () use ($first, $gen): void {
                    $first->respond($gen);
                });
                $fiber->start();
                \Rapira\log("guard-ready-{$cmd}");

                // Pull the second streaming call while the first generator is suspended inside $fiber.
                $second = $d->receive();
                if ($second instanceof ServerStreamingCall) {
                    try {
                        $second->respond($gen);
                        $second->fail(new Status(StatusCode::Internal, 'generator unexpectedly succeeded'));
                    } catch (\Error $e) {
                        \Rapira\log('gen-guard', context: ['cmd' => $cmd, 'error' => $e->getMessage()]);
                        $second->fail(new Status(StatusCode::FailedPrecondition, $e->getMessage()));
                    }
                }
                $fiber->resume();
                continue;
            }
            $first->fail(new Status(StatusCode::InvalidArgument, 'unknown stream probe'));
        }
    }
} catch (ClosedException) {
}
