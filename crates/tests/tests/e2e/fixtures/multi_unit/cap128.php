<?php

use Rapira\Exception\ClosedException;
use Rapira\Exception\TimeoutException;

$d = \Rapira\get_dispatcher();
$held = [];

try {
    while (true) {
        if ($held === []) {
            $held[] = $d->receive();
        }
        $target = $held[0]->getRequest()->target;
        parse_str(parse_url($target, PHP_URL_QUERY) ?: '', $q);
        $phase = $q['phase'] ?? '';

        while (count($held) < 128) {
            $next = $d->tryReceive();
            if ($next !== null) {
                $held[] = $next;
            } else {
                usleep(1_000);
            }
        }

        if ($phase === 'close-at-128') {
            \Rapira\log('at-128', context: ['active' => $d->getInfo()->activeCount()]);
            while (true) {
                $d->tryReceive();
                usleep(2_000);
            }
        }

        // Wait until request #129 is queued so non-blocking polls at cap 128 prove capacity gating.
        $deadline = microtime(true) + 5.0;
        while ($d->getInfo()->pendingCount() < 1 && microtime(true) < $deadline) {
            usleep(1_000);
        }

        $activeAtCap = $d->getInfo()->activeCount();
        $tryAtCap = $d->tryReceive() === null ? 'null' : 'unit';

        try {
            $d->receive(0);
            $zeroAtCap = 'unit';
        } catch (TimeoutException) {
            $zeroAtCap = 'timeout';
        }

        try {
            $d->receive(100_000);
            $waitAtCap = 'unit';
        } catch (\Error $e) {
            $waitAtCap = 'error:' . $e->getMessage();
        }

        try {
            $d->receive(-1);
            $foreverAtCap = 'unit';
        } catch (\Error $e) {
            $foreverAtCap = 'error:' . $e->getMessage();
        }

        $first = array_shift($held);
        $first->writeBody(json_encode([
            'activeAtCap' => $activeAtCap,
            'tryAtCap' => $tryAtCap,
            'zeroAtCap' => $zeroAtCap,
            'waitAtCap' => $waitAtCap,
            'foreverAtCap' => $foreverAtCap,
        ]));

        $activeAfterOne = $d->getInfo()->activeCount();
        $extra = $d->tryReceive();
        if ($extra !== null) {
            $extra->writeBody("extra:after1={$activeAfterOne}:now=" . $d->getInfo()->activeCount());
        }

        foreach ($held as $ex) {
            $ex->writeBody('ok');
        }
        $held = [];
    }
} catch (ClosedException) {
    \Rapira\log('closed-at-128', context: ['held' => count($held)]);
    foreach ($held as $ex) {
        $ex->writeBody('closed-ok');
    }
}
