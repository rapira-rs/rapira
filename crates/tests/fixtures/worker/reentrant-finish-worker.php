<?php

declare(strict_types=1);

while (\Rapira\handle_request(static function (): void {
    $innerResult = null;
    ob_start(static function (string $buffer) use (&$innerResult): string {
        $innerResult = rapira_finish_request();
        \Rapira\log('inner-finish', context: ['returned' => $innerResult]);
        throw new RuntimeException('outer-flush-fail');
    });
    echo 'buffered-payload';
    rapira_finish_request();
})) {
}
