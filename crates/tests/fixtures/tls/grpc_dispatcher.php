<?php

declare(strict_types=1);

$dispatcher = \Rapira\get_dispatcher();

while (true) {
    try {
        $call = $dispatcher->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }

    $ctx = $call->getContext();
    $tls = $ctx->tls === null ? null : [
        'version' => $ctx->tls->version,
        'cipher' => $ctx->tls->cipher,
        'negotiatedProtocol' => $ctx->tls->negotiatedProtocol,
        'requestedServerName' => $ctx->tls->requestedServerName,
        'certSerial' => $ctx->tls->certSerial,
        'certOrganization' => $ctx->tls->certOrganization,
        'certFingerprint' => $ctx->tls->certFingerprint,
    ];
    $json = json_encode([
        'protocol' => $ctx->protocol->value,
        'tls' => $tls,
    ], JSON_THROW_ON_ERROR);

    // Encode EchoResponse { string text = 1; } with a standard base-128 varint length.
    $len = strlen($json);
    $varint = '';
    while ($len >= 0x80) {
        $varint .= chr(($len & 0x7f) | 0x80);
        $len >>= 7;
    }
    $varint .= chr($len);
    $call->respond("\x0a" . $varint . $json);
}
