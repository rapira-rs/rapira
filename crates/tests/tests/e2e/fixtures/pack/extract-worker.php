<?php
$d = \Rapira\get_dispatcher();
while (true) {
    try {
        $ex = $d->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }
    $ex->writeHead(200, ['content-type' => ['application/json']]);
    $ex->writeBody(json_encode([
        'dir' => __DIR__,
        'writable' => is_writable(__FILE__),
        'precision' => ini_get('precision'),
    ]));
}
