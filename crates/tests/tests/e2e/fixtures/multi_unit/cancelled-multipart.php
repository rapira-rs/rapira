<?php

use Rapira\Exception\ClosedException;

function uploadBytes(string $path): string
{
    if (!file_exists($path)) {
        return 'MISSING';
    }
    $bytes = file_get_contents($path);
    return $bytes === false ? 'MISSING' : $bytes;
}

$d = \Rapira\get_dispatcher();

try {
    while (true) {
        $ex1 = $d->receive();
        $req1 = $ex1->getRequest();
        $spool = $req1->body->files[0]->tmpPath;

        $ex1->writeHead(200);
        $ex1->writeBody("started\n", eos: false);

        $deadline = microtime(true) + 15.0;
        while (!$ex1->isCancelled() && microtime(true) < $deadline) {
            usleep(1_000);
        }

        $activeWhileCancelled = $d->getInfo()->activeCount();
        $beforePull = uploadBytes($spool);

        // Pull unit #2 while cancelled unit #1 is still in scope.
        $ex2 = $d->receive();
        $afterPull = uploadBytes($spool);
        $activeWithTwo = $d->getInfo()->activeCount();

        // Dropping unit #1 discards it once and unlinks its spool file.
        unset($ex1);
        $existsAfterUnset = file_exists($spool) ? 'yes' : 'no';

        $ex2->writeBody(
            "active0={$activeWhileCancelled};before={$beforePull};after={$afterPull};active1={$activeWithTwo};exists={$existsAfterUnset}"
        );
    }
} catch (ClosedException) {
    if (isset($ex1)) {
        // Wait until the HTTP listener drops its shared upload reference.
        while (!file_exists(__DIR__ . '/read')) {
            usleep(1_000);
        }
        $bytes = uploadBytes($spool);
        unset($ex1);
        \Rapira\log('after drain', context: ['bytes' => $bytes, 'removed' => !file_exists($spool)]);
        // Keep the worker alive for the final status report.
        while (!file_exists(__DIR__ . '/release')) {
            usleep(1_000);
        }
    }
}
