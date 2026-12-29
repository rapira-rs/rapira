<?php

declare(strict_types=1);

$dispatcher = \Rapira\get_dispatcher();

while (true) {
    try {
        $exchange = $dispatcher->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }

    $req = $exchange->getRequest();
    $tls = $req->tls === null ? null : [
        'version' => $req->tls->version,
        'cipher' => $req->tls->cipher,
        'negotiatedProtocol' => $req->tls->negotiatedProtocol,
        'requestedServerName' => $req->tls->requestedServerName,
        'certSerial' => $req->tls->certSerial,
        'certOrganization' => $req->tls->certOrganization,
        'certFingerprint' => $req->tls->certFingerprint,
    ];

    $body = json_encode([
        'uri' => $req->uri,
        'protocol' => $req->protocol,
        'tls' => $tls,
    ], JSON_THROW_ON_ERROR);

    $exchange->writeHead(200, ['content-type' => ['application/json']]);
    $exchange->writeBody($body, eos: true);
}
