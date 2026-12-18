<?php
// The boot opens a session whose save handler raises a fatal error on cycle 1 inside first-call rapira_request_teardown(). RAPIRA_BOOT_FATAL selects "bailout" (E_USER_ERROR) or "unwind" (E_UNWIND via zend_test). The persistent counter in TMPDIR reports "2" after the worker recycles and runs the bootstrap again.
$dir = sys_get_temp_dir();
$boot = $dir . '/boot';
$mode = getenv('RAPIRA_BOOT_FATAL') ?: 'bailout';

if ($mode === 'unwind' && !function_exists('zend_test_error_unwind')) {
    while (\Rapira\handle_request(static function (): void {
        echo 'skip';
    })) {
    }
    return;
}

$n = (file_exists($boot) ? (int) file_get_contents($boot) : 0) + 1;
file_put_contents($boot, (string) $n);

class BoomOnce extends SessionHandler
{
    public function __construct(
        private readonly int $cycle,
        private readonly string $mode,
    ) {}

    public function write(string $id, string $data): bool
    {
        if ($this->cycle === 1) {
            if ($this->mode === 'unwind') {
                zend_test_error_unwind(E_COMPILE_ERROR, 'boot unwind');
            } else {
                trigger_error('boot bail', E_USER_ERROR);
            }
        }
        return true;
    }
}

session_set_save_handler(new BoomOnce($n, $mode), false);
session_start();
$_SESSION['k'] = 'v'; // change the session so that the flush writes it

$handler = static function () use ($boot): void {
    echo (int) file_get_contents($boot);
};
while (\Rapira\handle_request($handler)) {
}
