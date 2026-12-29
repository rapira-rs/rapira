<?php

declare(strict_types=1);

while (\Rapira\handle_request(static function (): void {
    header('content-type: application/json');
    echo json_encode([
        'https' => $_SERVER['HTTPS'] ?? null,
        'request_scheme' => $_SERVER['REQUEST_SCHEME'] ?? null,
        'server_port' => $_SERVER['SERVER_PORT'] ?? null,
    ], JSON_THROW_ON_ERROR);
})) {
}
