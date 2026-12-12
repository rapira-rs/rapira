<?php

$flag = __DIR__ . '/failed.flag';
if (!file_exists($flag)) {
    touch($flag);
    \Rapira\log('failed first boot');
    return;
}

while (\Rapira\handle_request(static function (): void {
    echo 'ready';
})) {
}
