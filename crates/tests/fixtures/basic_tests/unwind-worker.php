<?php
// Exercises E_UNWIND fatal errors (PHP 8.7 and later, php/php-src#26200) across worker activation, handler execution, and teardown.

class Counter
{
    public static int $n = 0;
}

class UnwindSessionHandler extends SessionHandler
{
    public function write(string $id, string $data): bool
    {
        zend_test_error_unwind(E_COMPILE_ERROR, 'session unwind');
        return true;
    }
}

class UnwindOnDestruct
{
    public function __construct(private readonly string $label) {}

    public function __destruct()
    {
        zend_test_error_unwind(E_COMPILE_ERROR, $this->label);
    }
}

function ob_activate_probe(string $buf): string
{
    if ($buf === '') {
        return $buf;
    }
    return 'OB:' . $buf;
}

$handler = static function (): void {
    if (!function_exists('zend_test_error_unwind')) {
        echo 'skip';
        return;
    }

    $mode = $_GET['mode'] ?? 'ok';
    Counter::$n++;

    if ($mode === 'handler') {
        ini_set('display_errors', '0');
        zend_test_error_unwind(E_COMPILE_ERROR, 'handler unwind');
        echo 'never reached';
        return;
    }

    if ($mode === 'shutdown') {
        ini_set('display_errors', '0');
        register_shutdown_function(static function (): void {
            zend_test_error_unwind(E_COMPILE_ERROR, 'shutdown unwind');
        });
        echo 'part';
        return;
    }

    if ($mode === 'teardown-ob' || $mode === 'teardown-ob-streamed') {
        // display_errors=1 keeps php_error_cb from setting 500 itself, so the 500 head on the buffered case comes from Rapira's seal.
        ini_set('display_errors', '1');
        if ($mode === 'teardown-ob-streamed') {
            echo 'part';
        }
        ob_start(static function (string $buf): string {
            zend_test_error_unwind(E_COMPILE_ERROR, 'ob unwind');
            return $buf;
        });
        echo 'never flushes cleanly';
        return;
    }

    if ($mode === 'teardown-header') {
        ini_set('display_errors', '0');
        header_register_callback(static function (): void {
            zend_test_error_unwind(E_COMPILE_ERROR, 'header unwind');
        });
        return;
    }

    if ($mode === 'teardown-session') {
        ini_set('display_errors', '0');
        // Pass false so PHP keeps the session open until rapira_reset_session() flushes it inside rapira_request_teardown().
        session_set_save_handler(new UnwindSessionHandler(), false);
        session_start();
        $_SESSION['k'] = 'v';
        echo 'seeded';
        return;
    }

    if ($mode === 'teardown-late-dtor') {
        ini_set('display_errors', '0');
        $bomb = new UnwindOnDestruct('late dtor unwind');
        // Register a second header callback while headers are still unsent so SG(send_header_fcc) holds $bomb until rapira_release_header_callback() runs after sealing HTTP 200.
        header_register_callback(static function () use ($bomb): void {
            header_register_callback(static function () use ($bomb): void {
                $_ = $bomb;
            });
        });
        unset($bomb);
        echo 'ok';
        return;
    }

    if ($mode === 'arm-activate') {
        $_SESSION['bomb'] = new UnwindOnDestruct('activate unwind');
        echo 'armed';
        return;
    }

    header('Content-Type: text/plain');
    echo 'ok counter=' . Counter::$n . ' gc=' . (gc_status()['protected'] ? '1' : '0');
};

while (\Rapira\handle_request($handler)) {
    gc_collect_cycles();
}
