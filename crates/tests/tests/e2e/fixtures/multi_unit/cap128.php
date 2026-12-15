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
        if ($phase === 'fill') {
            $held[0]->writeBody('started', eos: false);
        }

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

        $activeAtCap = $d->getInfo()->activeCount();
        \Rapira\log('cancel-first');
        $deadline = microtime(true) + 5;
        while (!$held[0]->isCancelled() && microtime(true) < $deadline) {
            usleep(1_000);
        }
        $activeAfterCancel = $d->getInfo()->activeCount();

        // The client leaves after two more requests enter the queue.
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

        unset($held[0]);
        $extra = $d->receive(5_000_000);
        $activeWithExtra = $d->getInfo()->activeCount();
        $extra->writeBody('ok');
        $activeAfterFinish = $d->getInfo()->activeCount();
        $last = $d->receive(5_000_000);
        $last->writeBody(json_encode([
            'activeAtCap' => $activeAtCap,
            'tryAtCap' => $tryAtCap,
            'zeroAtCap' => $zeroAtCap,
            'waitAtCap' => $waitAtCap,
            'foreverAtCap' => $foreverAtCap,
            'activeAfterCancel' => $activeAfterCancel,
            'activeWithExtra' => $activeWithExtra,
            'activeAfterFinish' => $activeAfterFinish,
            'activeWithLast' => $d->getInfo()->activeCount(),
        ]));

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
