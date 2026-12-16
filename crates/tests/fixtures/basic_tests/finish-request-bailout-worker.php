<?php

ini_set('display_errors', '0');

class Counter
{
    public static int $n = 0;
}

$handler = static function (): void {
    Counter::$n++;
    $failure = $_GET['boom'] ?? '';
    if ($failure !== '') {
        if ($failure === 'stream' || $failure === 'flushed' || $failure === 'flushed-implicit') {
            echo 'part';
            if ($failure === 'flushed' || $failure === 'flushed-implicit') {
                flush();
            }
        }
        ob_start(static function () use ($failure) {
            if ($failure === 'fatal') {
                trigger_error('fatal in flush', E_USER_ERROR);
            }
            if ($failure === 'exit') {
                exit(0);
            }
            throw new RuntimeException('exception in flush');
        });
        echo 'buffered';
        if ($failure === 'implicit' || $failure === 'flushed-implicit') {
            return;
        }
        try {
            \rapira_finish_request();
        } catch (Throwable) {
            // A failed flush must stop this handler even inside a try block.
        }
        \Rapira\log('resumed-after-fatal');
        return;
    }
    header('Content-Type: text/plain');
    echo 'ok counter=' . Counter::$n;
};

if (\Rapira\get_mode() === \Rapira\Mode::Classic) {
    $handler();
} else {
    while (\Rapira\handle_request($handler)) {
    }
}
