<?php

use Rapira\Exception\ClosedException;

$d = \Rapira\get_dispatcher();
$boot = bin2hex(random_bytes(8));
$held = [];

try {
    while (true) {
        if ($held === []) {
            $ex = $d->receive();
            if (str_contains($ex->getRequest()->target, 'single=1')) {
                $ex->writeBody("boot={$boot}:single");
                continue;
            }
            $held[] = $ex;
        }
        while (count($held) < 3) {
            $next = $d->tryReceive();
            if ($next !== null) {
                $held[] = $next;
            } else {
                usleep(1_000);
            }
        }
        // Signal readiness once all 3 quota units are held, then wait for request #4 to queue.
        \Rapira\log('held-3');
        $deadline = microtime(true) + 5.0;
        while ($d->getInfo()->pendingCount() < 1 && microtime(true) < $deadline) {
            usleep(1_000);
        }
        $d->tryReceive();
        // Unreachable when max_requests = 3 works.
        foreach ($held as $ex) {
            $ex->writeBody('quota-missed');
        }
        $held = [];
    }
} catch (ClosedException) {
    $count = count($held);
    foreach ($held as $ex) {
        $ex->writeBody("boot={$boot}:count={$count}");
    }
}
