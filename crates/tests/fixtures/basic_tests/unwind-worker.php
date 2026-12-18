<?php
// Exercises E_UNWIND fatal errors (PHP 8.7 and later, php/php-src#26200) and redundant-type compile errors across worker activation, handler execution, and teardown.

class Counter
{
    public static int $n = 0;
}

class UnwindSessionHandler extends SessionHandler
{
    public function __construct(private readonly string $kind) {}

    public function write(string $id, string $data): bool
    {
        trigger_fatal($this->kind, 'session unwind');
        return true;
    }
}

class UnwindOnDestruct
{
    public function __construct(private readonly string $kind, private readonly string $label) {}

    public function __destruct()
    {
        trigger_fatal($this->kind, $this->label);
    }
}

function trigger_fatal(string $kind, string $msg): void
{
    if ($kind === 'unwind') {
        zend_test_error_unwind(E_COMPILE_ERROR, $msg);
        return;
    }
    eval('function rapira_redundant_type(): int|int {}');
}

function ob_activate_probe(string $buf): string
{
    if ($buf === '') {
        return $buf;
    }
    return 'OB:' . $buf;
}

$handler = static function (): void {
    $kind = $_GET['kind'] ?? 'unwind';
    if ($kind === 'unwind' && !function_exists('zend_test_error_unwind')) {
        echo 'skip';
        return;
    }

    $mode = $_GET['mode'] ?? 'ok';
    Counter::$n++;

    if ($mode === 'handler') {
        ini_set('display_errors', '0');
        trigger_fatal($kind, 'handler unwind');
        echo 'never reached';
        return;
    }

    if ($mode === 'shutdown') {
        ini_set('display_errors', '0');
        register_shutdown_function(static function () use ($kind): void {
            trigger_fatal($kind, 'shutdown unwind');
        });
        echo 'part';
        return;
    }

    if ($mode === 'teardown-ob' || $mode === 'teardown-ob-streamed') {
        // display_errors=1 keeps php_error_cb from setting 500 itself, so the
        // 500 head on the buffered case must come from Rapira's seal.
        ini_set('display_errors', '1');
        if ($mode === 'teardown-ob-streamed') {
            echo 'part';
        }
        ob_start(static function (string $buf) use ($kind): string {
            trigger_fatal($kind, 'ob unwind');
            return $buf;
        });
        echo 'never flushes cleanly';
        return;
    }

    if ($mode === 'teardown-header') {
        ini_set('display_errors', '0');
        header_register_callback(static function () use ($kind): void {
            trigger_fatal($kind, 'header unwind');
        });
        return;
    }

    if ($mode === 'teardown-session') {
        ini_set('display_errors', '0');
        session_set_save_handler(new UnwindSessionHandler($kind));
        session_start();
        $_SESSION['k'] = 'v';
        echo 'seeded';
        return;
    }

    if ($mode === 'teardown-late-dtor') {
        ini_set('display_errors', '0');
        $bomb = new UnwindOnDestruct($kind, 'late dtor unwind');
        header_register_callback(static function () use ($bomb): void {
            $_ = $bomb;
        });
        unset($bomb);
        // Throwing in ob_start skips php_header() so SG(send_header_fcc) stays
        // alive until rapira_release_header_callback() runs after sealing 500.
        ob_start(static function (string $buf): string {
            throw new \RuntimeException('skip header send');
        });
        echo 'buffered';
        return;
    }

    if ($mode === 'arm-activate') {
        $_SESSION['bomb'] = new UnwindOnDestruct($kind, 'activate unwind');
        echo 'armed';
        return;
    }

    header('Content-Type: text/plain');
    echo 'ok counter=' . Counter::$n . ' gc=' . (gc_status()['protected'] ? '1' : '0');
};

while (\Rapira\handle_request($handler)) {
    gc_collect_cycles();
}
