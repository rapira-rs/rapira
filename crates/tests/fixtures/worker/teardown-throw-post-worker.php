<?php

declare(strict_types=1);

final class ThrowingDestructor
{
    public function __destruct()
    {
        throw new RuntimeException('teardown-header-callback-throw');
    }
}

$count = 0;
while (\Rapira\handle_request(static function () use (&$count): void {
    $count++;
    echo "ok:{$count}:" . ($_POST['k'] ?? 'none');
    if (($_SERVER['REQUEST_METHOD'] ?? '') === 'POST') {
        rapira_finish_request();
        $guard = new ThrowingDestructor();
        header_register_callback(static function () use ($guard): void {
            // Keep $guard alive until rapira_release_header_callback() destroys it in teardown.
        });
    }
})) {
}
