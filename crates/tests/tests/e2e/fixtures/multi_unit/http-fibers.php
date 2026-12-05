<?php

use Rapira\Exception\ClosedException;

$d = \Rapira\get_dispatcher();
$fibers = [];
$draining = false;

$spawn = static function (\Rapira\Http\Exchange $ex) use ($d, &$fibers, &$draining): void {
    $fiber = new \Fiber(static function () use ($ex, $d): void {
        $req = $ex->getRequest();
        parse_str(parse_url($req->target, PHP_URL_QUERY) ?: '', $q);
        $id = $q['id'] ?? 'none';

        if (str_starts_with($req->target, '/drain')) {
            $ex->writeHead(200);
            $ex->writeBody("id={$id}:open:", eos: false);
            $reason = \Fiber::suspend('drain');
            $ex->writeBody((string) $reason, eos: true);
            return;
        }

        $ex->writeHead(200);
        $ex->writeBody("id={$id}:p1:", eos: false);
        $peak = \Fiber::suspend('batch');
        $ex->writeBody("peak={$peak}:p2", eos: true);
    });
    $fiber->start();
    $fibers[] = ['fiber' => $fiber, 'ex' => $ex];
};

try {
    while (true) {
        if ($fibers === []) {
            $spawn($d->receive());
            continue;
        }
        while (($next = $d->tryReceive()) !== null) {
            $spawn($next);
        }

        $firstTarget = $fibers[0]['ex']->getRequest()->target;
        parse_str(parse_url($firstTarget, PHP_URL_QUERY) ?: '', $q);

        if (str_starts_with($firstTarget, '/drain')) {
            $expect = (int) ($q['expect'] ?? 1);
            if (!$draining && count($fibers) >= $expect) {
                $draining = true;
                \Rapira\log('drain-ready', context: ['active' => $d->getInfo()->activeCount()]);
            }
            usleep(2_000);
            continue;
        }

        $batch = (int) ($q['batch'] ?? 1);
        if (count($fibers) < $batch) {
            usleep(1_000);
            continue;
        }

        $peak = $d->getInfo()->activeCount();
        // Resume in reverse order to prove out-of-order completion across Fibers.
        for ($i = count($fibers) - 1; $i >= 0; $i--) {
            $fibers[$i]['fiber']->resume($peak);
        }
        $fibers = [];
    }
} catch (ClosedException) {
    foreach ($fibers as $entry) {
        if ($entry['fiber']->isSuspended()) {
            $entry['fiber']->resume('drained');
        }
    }
    \Rapira\log('shutdown-drained', context: ['count' => count($fibers)]);
}
