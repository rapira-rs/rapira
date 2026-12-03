<?php

$d = \Rapira\get_dispatcher();
try {
    while (true) {
        $ex = $d->receive();
        parse_str(parse_url($ex->getRequest()->target, PHP_URL_QUERY) ?: '', $q);
        $ex->writeBody('ok');
        unset($ex);
        $mode = $q['mode'] ?? '';
        if ($mode === 'try') {
            $next = $d->tryReceive();
            if ($next !== null) {
                $next->writeBody('unexpected');
                continue;
            }
        } elseif ($mode === 'timeout') {
            try {
                $next = $d->receive(50_000);
                $next->writeBody('unexpected');
                continue;
            } catch (\Rapira\Exception\TimeoutException) {
            }
        } else {
            continue;
        }
        \Rapira\log('spinning');
        $end = hrtime(true) + 2_500_000_000;
        while (hrtime(true) < $end) {
        }
        \Rapira\log('spun');
    }
} catch (\Rapira\Exception\ClosedException) {
}
