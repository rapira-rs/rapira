<?php

declare(strict_types=1);

while (\Rapira\handle_request(static function (): bool {
    try {
        \Rapira\Kv\get_client();
        echo 'unexpected';
    } catch (\Rapira\Exception\NoClientError $e) {
        echo ($e instanceof \Error ? 'error' : 'not-error') . ':'
            . ($e instanceof \Rapira\Exception\RapiraThrowable ? 'rapira' : 'other');
    }
    return true;
})) {
}
