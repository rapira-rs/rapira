<?php
error_reporting(E_ALL & ~E_DEPRECATED & ~E_USER_DEPRECATED);
ini_set('display_errors', '0');
ini_set('log_errors', '0');

while (\Rapira\handle_request(static function (): void {
    $step = $_GET['step'] ?? '';
    if ($step === 'logged') {
        error_reporting(E_ALL);
        ini_set('log_errors', '1');
        trigger_error('LOGGED-DEPRECATION', E_USER_DEPRECATED);
    } elseif ($step === 'after') {
        trigger_error('AFTER-DEPRECATION', E_USER_DEPRECATED);
    }
    $mask_name = match (error_reporting()) {
        E_ALL & ~E_DEPRECATED & ~E_USER_DEPRECATED => 'boot',
        E_ALL => 'all',
        default => (string) error_reporting(),
    };
    echo 'log_errors=', ini_get('log_errors'), ' mask=', $mask_name;
})) {
}
