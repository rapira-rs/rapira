<?php

ini_set('display_errors', '0');

final class FlushState
{
    public static int $count = 0;
}

$handler = static function (): void {
    FlushState::$count++;
    $probe = $_GET['probe'] ?? '';

    switch ($probe) {
        case 'sse':
            header('Content-Type: text/event-stream');
            flush();
            usleep(400_000);
            echo "data: one\n\n";
            flush();
            usleep(100_000);
            echo "data: two\n\n";
            return;

        case 'echo-then-flush':
            header('Content-Type: text/plain');
            echo 'part1:';
            flush();
            usleep(400_000);
            echo 'part2';
            return;

        case 'headers-sent':
            header('X-Early: yes');
            flush();
            $sent = headers_sent();
            @header('X-Late: no');
            @http_response_code(404);
            echo $sent ? 'sent=1' : 'sent=0';
            return;

        case 'header-callback':
            header_register_callback(static function (): void {
                header('X-From-Callback: ok');
            });
            flush();
            echo 'body';
            return;

        case 'header-callback-throw':
            header_register_callback(static function (): void {
                throw new RuntimeException('header callback failed');
            });
            flush();
            echo 'unreachable';
            return;

        case 'header-callback-reentrant':
            header_register_callback(static function (): void {
                echo 'cb:';
                flush();
                throw new RuntimeException('reentrant callback failed');
            });
            try {
                flush();
            } catch (RuntimeException) {
                echo headers_sent() ? 'sent=1' : 'sent=0';
            }
            return;

        case 'implicit-flush':
            header('Content-Type: text/plain');
            ob_implicit_flush(true);
            echo 'first:';
            usleep(400_000);
            echo 'second';
            return;

        case 'ob-flush':
            header('Content-Type: text/plain');
            ob_start();
            echo 'buffered:';
            ob_flush();
            flush();
            usleep(400_000);
            echo 'after';
            return;

        case 'cl-exact':
            header('Content-Type: application/octet-stream');
            header('Content-Length: 10');
            echo '01234';
            flush();
            usleep(400_000);
            echo '56789';
            return;

        case 'cl-underrun':
            header('Content-Type: application/octet-stream');
            header('Content-Length: 10');
            echo '0123';
            flush();
            return;

        case 'cl-overrun':
            header('Content-Type: application/octet-stream');
            header('Content-Length: 5');
            echo '012';
            flush();
            echo '3456789';
            flush();
            return;

        case 'cl-overrun-initial':
            header('Content-Type: application/octet-stream');
            header('Content-Length: 5');
            echo '0123456789';
            flush();
            return;

        case 'cl-zero':
            header('Content-Length: 0');
            flush();
            flush();
            echo 'ignored';
            return;

        case 'cl-conflict':
            header('Content-Length: 5', false);
            header('Content-Length: 10', false);
            echo '012345';
            flush();
            return;

        case 'cl-invalid':
            header('Content-Length: nope');
            echo '012345';
            flush();
            return;

        case 'large-chunks':
            header('Content-Type: application/octet-stream');
            $count = (int) ($_GET['count'] ?? 16);
            $size = (int) ($_GET['size'] ?? 1048576);
            $chunk = str_repeat('a', $size);
            for ($i = 0; $i < $count; $i++) {
                echo $chunk;
                flush();
            }
            return;

        case 'throw-after-flush':
            header('Content-Type: text/plain');
            echo 'before';
            flush();
            throw new RuntimeException('boom after flush');

        case 'throw-after-head-flush':
            header('Content-Type: text/event-stream');
            flush();
            throw new RuntimeException('boom after head flush');

        case 'fatal-after-flush':
            header('Content-Type: text/plain');
            echo 'before';
            flush();
            trigger_error('fatal after flush', E_USER_ERROR);
            return;

        case 'shutdown-throw-after-flush':
            header('Content-Type: text/plain');
            echo 'before';
            flush();
            register_shutdown_function(static function (): void {
                throw new RuntimeException('shutdown boom after flush');
            });
            return;

        case 'implicit-flush-ob-clean':
            header('Content-Type: text/plain');
            ob_implicit_flush(true);
            ob_start();
            echo 'buffered';
            return;

        case 'throw-after-flush-ob':
            header('Content-Type: text/plain');
            echo 'before';
            flush();
            ob_start();
            echo str_repeat('X', 70_000);
            throw new RuntimeException('boom with open ob');

        case 'finish-after-flush':
            header('Content-Type: text/plain');
            echo 'one,';
            flush();
            echo 'two';
            rapira_finish_request();
            echo 'AFTER';
            flush();
            \Rapira\log('post-finish-after-flush');
            return;

        case 'disconnect':
            $ignore = ($_GET['ignore'] ?? '0') === '1';
            ignore_user_abort($ignore);
            header('Content-Type: text/plain');
            echo "ready\n";
            flush();
            \Rapira\log('flushed');
            usleep(400_000);
            echo "after\n";
            flush();
            \Rapira\log('survived', context: ['aborted' => (int) connection_aborted()]);
            return;

        case 'head-flush':
            header('Content-Length: 11');
            flush();
            usleep(400_000);
            return;

        case 'status-204':
            http_response_code(204);
            header('X-Test: yes');
            flush();
            usleep(400_000);
            echo 'ignored';
            return;

        case 'status-304':
            http_response_code(304);
            header('ETag: "v1"');
            flush();
            usleep(400_000);
            echo 'ignored';
            return;

        case 'compress':
            header('Content-Type: text/plain');
            echo str_repeat('hello world ', 200);
            flush();
            usleep(400_000);
            echo str_repeat('second chunk ', 200);
            return;

        case 'stall-write':
            header('Content-Type: application/octet-stream');
            $chunk = str_repeat('s', 65536);
            for ($i = 0; $i < 200; $i++) {
                echo $chunk;
                flush();
            }
            return;

        case 'watchdog-park':
            ignore_user_abort(true);
            header('Content-Type: application/octet-stream');
            $chunk = str_repeat('w', 256 << 10);
            for ($i = 0; $i < 128; $i++) {
                echo $chunk;
                flush();
            }
            echo 'done';
            return;

        case 'watchdog-park-unarmed':
            ignore_user_abort(true);
            header('Content-Type: application/octet-stream');
            flush();
            $chunk = str_repeat('w', 512 << 10);
            // Emit 80 comma-separated 512 KiB chunks in one echo statement: 8 MiB fills
            // the 16-slot channel and 32 MiB saturates loopback socket buffers without
            // loop or function-call VM interrupt checks between writes. If PausedTimer
            // skips rapira_mark_timed_out() when max_execution_time = 0, every write
            // returns without calling zend_timeout() and the log call below executes.
            echo $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk,
                $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk, $chunk;
            \Rapira\log('escaped-after-unarmed-watchdog');
            return;

        default:
            header('Content-Type: text/plain');
            echo 'ok count=', FlushState::$count, ' aborted=', (int) connection_aborted();
            return;
    }
};

if (\Rapira\get_mode() === \Rapira\Mode::Classic) {
    $handler();
} else {
    while (\Rapira\handle_request($handler)) {
    }
}
