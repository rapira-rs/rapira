<?php
// The boot opens a session whose save handler raises an E_UNWIND fatal error on the first write inside first-call rapira_request_teardown(). The persistent counter in TMPDIR reports "2" after the worker recycles and runs the bootstrap again.
$dir = sys_get_temp_dir();
$sentinel = $dir . '/sentinel';
$boot = $dir . '/boot';

$n = (file_exists($boot) ? (int) file_get_contents($boot) : 0) + 1;
file_put_contents($boot, (string) $n);

if (function_exists('zend_test_error_unwind')) {
    class BootUnwindOnce extends SessionHandler
    {
        public string $sentinel = '';

        public function write(string $id, string $data): bool
        {
            if (!file_exists($this->sentinel)) {
                @touch($this->sentinel);
                zend_test_error_unwind(E_COMPILE_ERROR, 'boot unwind');
            }
            return true;
        }
    }

    $save = new BootUnwindOnce();
    $save->sentinel = $sentinel;
    session_set_save_handler($save);
    session_start();
    $_SESSION['k'] = 'v';
}

$handler = static function () use ($boot): void {
    if (!function_exists('zend_test_error_unwind')) {
        echo 'skip';
        return;
    }
    echo (int) file_get_contents($boot);
};

while (\Rapira\handle_request($handler)) {
}
