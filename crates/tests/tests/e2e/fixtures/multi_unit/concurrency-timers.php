<?php

use Rapira\Exception\ClosedException;
use Rapira\Exception\WorkDiscardedException;

$d = \Rapira\get_dispatcher();
$shutdownProbe = false;

register_shutdown_function(static function () use ($d, &$shutdownProbe): void {
    if (!$shutdownProbe) {
        return;
    }
    $tryResult = 'other';
    try {
        $res = $d->tryReceive();
        $tryResult = $res === null ? 'null' : 'unit';
    } catch (ClosedException) {
        $tryResult = 'closed';
    }
    $zeroResult = 'other';
    try {
        $d->receive(0);
        $zeroResult = 'unit';
    } catch (ClosedException) {
        $zeroResult = 'closed';
    } catch (\Throwable $e) {
        $zeroResult = $e::class;
    }
    \Rapira\log('shutdown-pull', context: ['try' => $tryResult, 'zero' => $zeroResult]);
});

try {
    while (true) {
        $ex = $d->receive();
        $req = $ex->getRequest();
        parse_str(parse_url($req->target, PHP_URL_QUERY) ?: '', $q);
        $mode = $q['mode'] ?? 'ok';

        if ($mode === 'ok') {
            $ex->writeBody('ok');
            continue;
        }

        if ($mode === 'poll-spin') {
            // Polling tryReceive() while a unit is active must not reset max_execution_time.
            // Burn CPU between polls so wall-clock and CPU execution timers fire.
            $until = microtime(true) + 5.0;
            while (microtime(true) < $until) {
                $d->tryReceive();
                $burnEnd = hrtime(true) + 5_000_000;
                while (hrtime(true) < $burnEnd) {
                }
            }
            $ex->writeBody('survived');
            continue;
        }

        if ($mode === 'keepalive') {
            $ticks = (int) ($q['ticks'] ?? 8);
            $done = 0;
            while ($done < $ticks) {
                $sub = $d->tryReceive();
                if ($sub !== null) {
                    $sub->writeBody("tick-{$done}");
                    $done++;
                } else {
                    usleep(5_000);
                }
            }
            $ex->writeBody('long-ok');
            continue;
        }

        if ($mode === 'set-time-limit') {
            set_time_limit(4);
            \Rapira\log('limit-set');
            $sub = null;
            $deadline = microtime(true) + 5.0;
            while ($sub === null && microtime(true) < $deadline) {
                $sub = $d->tryReceive();
                if ($sub === null) {
                    usleep(5_000);
                }
            }
            if ($sub !== null) {
                $sub->writeBody('quick-ok');
            }
            // Sleep longer than pool max_execution_time=1 but shorter than set_time_limit(4).
            usleep(1_800_000);
            $ex->writeBody('limit-ok');
            continue;
        }

        if ($mode === 'busy-wait') {
            // Park in blocking receive() while $ex stays unsettled; timeout or watchdog must interrupt it.
            $d->receive();
            $ex->writeBody('unblocked');
            continue;
        }

        if ($mode === 'busy-drain') {
            \Rapira\log('busy-receive');
            try {
                $d->receive();
            } catch (ClosedException) {
                \Rapira\log('busy-closed');
            }
            return;
        }

        if ($mode === 'busy-timed-timeout') {
            $timedOut = false;
            try {
                $d->receive(150_000);
            } catch (\Rapira\Exception\TimeoutException) {
                $timedOut = true;
            }
            if (($q['spin'] ?? '0') === '1') {
                \Rapira\log('timed-out', context: ['timedOut' => $timedOut]);
                while (true) {
                }
            }
            $ex->writeBody($timedOut ? 'timeout-ok' : 'no-timeout');
            continue;
        }

        if ($mode === 'busy-timed-hit') {
            \Rapira\log('waiting-second');
            $second = $d->receive(5_000_000);
            $second->writeBody('hit-second');
            $ex->writeBody('hit-first');
            continue;
        }

        if ($mode === 'busy-reload') {
            \Rapira\log('parked-for-reload');
            try {
                $d->receive();
                $ex->writeBody('unexpected-unit');
            } catch (ClosedException) {
                \Rapira\log('busy-reloaded');
                $ex->writeBody('reloaded-ok');
                return;
            }
            continue;
        }

        if ($mode === 'watchdog-stream') {
            \Rapira\log('stream-waiting-second');
            $second = null;
            $deadline = microtime(true) + 5.0;
            while ($second === null && microtime(true) < $deadline) {
                $second = $d->tryReceive();
                if ($second === null) {
                    usleep(2_000);
                }
            }
            $ex->writeHead(200);
            $chunk = str_repeat('a', 65_536);
            try {
                for ($i = 0; $i < 2000; $i++) {
                    $ex->writeBody($chunk, eos: false);
                }
            } catch (WorkDiscardedException) {
                // Even if PHP catches the discard and settles $second, the pending watchdog timeout must still kill the cycle.
                if ($second !== null) {
                    $second->writeBody('second-after-discard');
                }
                while (true) {
                    usleep(10_000);
                }
            }
            $ex->writeBody('stream-finished');
            continue;
        }

        if ($mode === 'shutdown-pull') {
            $shutdownProbe = true;
            $deadline = microtime(true) + 5.0;
            while ($d->getInfo()->pendingCount() < 1 && microtime(true) < $deadline) {
                usleep(1_000);
            }
            $ex->writeBody('first');
            exit(0);
        }
    }
} catch (ClosedException) {
}
