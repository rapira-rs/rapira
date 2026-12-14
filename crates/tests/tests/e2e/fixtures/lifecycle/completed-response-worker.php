<?php

use Rapira\Exception\ClosedException;
use Rapira\Exception\WorkDiscardedException;

$d = \Rapira\get_dispatcher();
$sequence = 0;
$result = null;
$acknowledgement = __DIR__ . '/client-read';
try {
    while (true) {
        $ex = $d->receive();
        ++$sequence;
        $path = $ex->getRequest()->target;
        if ($path === '/state') {
            $ex->writeBody("{$sequence}:{$result}");
            continue;
        }
        $length = match ($path) {
            '/body', '/retain' => 5,
            '/empty' => 0,
            '/file' => filesize(__DIR__ . '/payload.bin'),
            default => throw new RuntimeException("unexpected target {$path}"),
        };
        $ex->writeHead(200, ['content-length' => [(string) $length]]);
        if ($path === '/file') {
            $ex->sendFile(__DIR__ . '/payload.bin', eos: false);
        } elseif ($length > 0) {
            $ex->writeBody('01234', eos: false);
        } else {
            $ex->flush();
        }
        if ($path === '/retain') {
            $next = $d->receive(10_000_000);
            ++$sequence;
            $next->writeBody('started', eos: false);
            $deadline = microtime(true) + 5;
            while (!$next->isCancelled() && microtime(true) < $deadline) {
                usleep(1_000);
            }
            $ready = $next->isCancelled();
            unset($next);
        } else {
            $deadline = microtime(true) + 20;
            while (!file_exists($acknowledgement) && microtime(true) < $deadline) {
                usleep(1_000);
                clearstatcache(true, $acknowledgement);
            }
            $ready = file_exists($acknowledgement);
        }
        try {
            $ex->writeBody('', eos: true);
            $result = $ready ? 'finalized' : 'timeout';
        } catch (WorkDiscardedException) {
            $result = 'discarded';
        }
    }
} catch (ClosedException) {
}
