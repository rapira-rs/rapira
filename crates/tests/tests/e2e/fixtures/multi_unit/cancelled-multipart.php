<?php

use Rapira\Exception\ClosedException;

$d = \Rapira\get_dispatcher();

try {
    while (true) {
        $ex1 = $d->receive();
        $req1 = $ex1->getRequest();
        $spool = $req1->body->files[0]->tmpPath;

        $ex1->writeHead(200);
        $ex1->writeBody("started\n", eos: false);
        \Rapira\log('started');

        $deadline = microtime(true) + 15.0;
        while (!$ex1->isCancelled() && microtime(true) < $deadline) {
            usleep(1_000);
        }

        $activeWhileCancelled = $d->getInfo()->activeCount();
        $beforePull = file_exists($spool) ? file_get_contents($spool) : 'MISSING';

        // Pull unit #2 while cancelled unit #1 is still in scope.
        $ex2 = $d->receive();
        $afterPull = file_exists($spool) ? file_get_contents($spool) : 'MISSING';
        $activeWithTwo = $d->getInfo()->activeCount();

        // Dropping unit #1 discards it once and unlinks its spool file.
        unset($ex1);
        $existsAfterUnset = file_exists($spool) ? 'yes' : 'no';

        $ex2->writeBody(
            "active0={$activeWhileCancelled};before={$beforePull};after={$afterPull};active1={$activeWithTwo};exists={$existsAfterUnset}"
        );
    }
} catch (ClosedException) {
}
