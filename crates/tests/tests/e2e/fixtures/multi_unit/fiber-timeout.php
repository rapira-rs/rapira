<?php

use Rapira\Exception\ClosedException;

$d = \Rapira\get_dispatcher();

try {
    while (true) {
        $first = $d->receive();
        $req = $first->getRequest();
        parse_str(parse_url($req->target, PHP_URL_QUERY) ?: '', $q);
        $mode = $q['mode'] ?? 'ok';

        if ($mode === 'ok') {
            $first->writeBody('ok');
            continue;
        }

        $n = (int) ($q['n'] ?? 3);
        $units = [$first];
        while (count($units) < $n) {
            $next = $d->tryReceive();
            if ($next !== null) {
                $units[] = $next;
            } else {
                usleep(1_000);
            }
        }

        $fibers = [];
        for ($i = 0; $i < $n - 1; $i++) {
            $u = $units[$i];
            $f = new \Fiber(static function () use ($u): void {
                $u->getRequest();
                \Fiber::suspend();
                $u->writeBody('unreachable');
            });
            $f->start();
            $fibers[] = $f;
        }

        $last = $units[$n - 1];
        $killer = new \Fiber(static function () use ($last, $mode): void {
            $last->getRequest();
            if ($mode === 'timeout') {
                while (true) {
                }
            }
            @trigger_error('boom', E_USER_ERROR);
        });
        $killer->start();
    }
} catch (ClosedException) {
}
