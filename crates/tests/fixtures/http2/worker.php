<?php
declare(strict_types=1);

while (Rapira\handle_request(static function (): void {
    header('Content-Type: application/json');
    echo json_encode([
        'protocol' => $_SERVER['SERVER_PROTOCOL'] ?? null,
        'host' => $_SERVER['HTTP_HOST'] ?? null,
        'https' => $_SERVER['HTTPS'] ?? null,
        'scheme' => $_SERVER['REQUEST_SCHEME'] ?? null,
        'uri' => $_SERVER['REQUEST_URI'] ?? null,
    ], JSON_THROW_ON_ERROR);
})) {
}
