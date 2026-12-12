<?php
register_shutdown_function(static function (): void {
    $result = \Rapira\handle_request(static function (): void {
        echo 'shutdown';
    });
    \Rapira\log('shutdown-pull', context: ['result' => $result]);
});

\Rapira\handle_request(static function (): void {
    echo 'once';
});
\Rapira\log('one-turn-done');
