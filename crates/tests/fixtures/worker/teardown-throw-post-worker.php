<?php

declare(strict_types=1);

final class ThrowingDestructor
{
    public static int $teardownDrops = 0;
    public static bool $inHandler = false;

    public function __destruct()
    {
        if (!self::$inHandler) {
            self::$teardownDrops++;
        }
        throw new RuntimeException('teardown-header-callback-throw');
    }
}

$count = 0;
$callbacksOk = true;
while (\Rapira\handle_request(static function () use (&$count, &$callbacksOk): void {
    ThrowingDestructor::$inHandler = true;
    $count++;
    if (($_SERVER['REQUEST_METHOD'] ?? '') === 'POST') {
        $guard = new ThrowingDestructor();
        $innerOk = false;
        // Register the outer callback before headers send, then register the inner
        // callback holding $guard while SG(headers_sent) is still false so
        // rapira_release_header_callback() destroys $guard in rapira_request_teardown().
        $outerOk = header_register_callback(static function () use ($guard, &$innerOk): void {
            $innerOk = header_register_callback(static function () use ($guard): void {
                $_ = $guard;
            });
        });
        unset($guard);
        echo "ok:{$count}:" . ($_POST['k'] ?? 'none');
        rapira_finish_request();
        if (!$outerOk || !$innerOk) {
            $callbacksOk = false;
        }
        ThrowingDestructor::$inHandler = false;
        return;
    }
    $prefix = $callbacksOk ? 'ok' : 'bad-cb';
    echo "{$prefix}:{$count}:none:drops=" . ThrowingDestructor::$teardownDrops;
    ThrowingDestructor::$inHandler = false;
})) {
}
