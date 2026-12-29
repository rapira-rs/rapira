<?php
declare(strict_types=1);

use Rapira\Http\Exchange;

$dispatcher = Rapira\get_dispatcher();

// Hold /delay-slow until /fast arrives so multiplexing tests avoid wall-clock races.
/** @var list<Exchange> $heldSlow */
$heldSlow = [];
$lastCancelled = false;

while (true) {
    try {
        $ex = $dispatcher->receive(-1);
    } catch (Rapira\Exception\ClosedException) {
        break;
    }

    $req = $ex->getRequest();
    $path = parse_url($req->uri, PHP_URL_PATH) ?: '/';

    if ($path === '/inspect') {
        $tls = $req->tls;
        $payload = json_encode([
            'method' => $req->method,
            'uri' => $req->uri,
            'target' => $req->target,
            'authority' => $req->authority,
            'protocol' => $req->protocol,
            'headers' => $req->headers,
            'body_len' => is_string($req->body) ? strlen($req->body) : -1,
            'tls' => $tls === null ? null : [
                'version' => $tls->version,
                'cipher' => $tls->cipher,
                'negotiatedProtocol' => $tls->negotiatedProtocol,
                'requestedServerName' => $tls->requestedServerName,
                'certSerial' => $tls->certSerial,
                'certOrganization' => $tls->certOrganization,
                'certFingerprint' => $tls->certFingerprint,
            ],
        ], JSON_THROW_ON_ERROR);
        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody($payload, true);
        continue;
    }

    if ($path === '/delay-slow') {
        $heldSlow[] = $ex;
        continue;
    }

    if ($path === '/fast') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('fast', true);
        continue;
    }

    if ($path === '/custom-alt-svc') {
        $ex->writeHead(200, [
            'content-type' => ['text/plain'],
            'alt-svc' => ['h3=":9443"; ma=60'],
        ]);
        $ex->writeBody('custom', true);
        continue;
    }

    if ($path === '/release-slow') {
        foreach ($heldSlow as $slow) {
            if (!$slow->isCancelled()) {
                $slow->writeHead(200, ['content-type' => ['text/plain']]);
                $slow->writeBody('slow', true);
            }
        }
        $heldSlow = [];
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('released', true);
        continue;
    }

    if ($path === '/upload-size') {
        $size = 0;
        if ($req->body instanceof Rapira\Http\Multipart) {
            foreach ($req->body->files as $file) {
                $size += $file->size;
            }
        }
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody((string) $size, true);
        continue;
    }

    if ($path === '/hints') {
        $ex->writeHead(103, ['link' => ['</a.css>; rel=preload; as=style']]);
        $ex->writeHead(103, ['link' => ['</b.js>; rel=preload; as=script']]);
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('hints-ok', true);
        continue;
    }

    if ($path === '/trailers-stream') {
        $ex->writeHead(200, [
            'content-type' => ['text/plain'],
            'trailer' => ['x-digest'],
        ]);
        $ex->writeBody('part1-', false);
        $ex->writeBody('part2', false);
        $ex->writeTrailers(['x-digest' => ['sha256-ok']]);
        continue;
    }

    if ($path === '/trailers-only') {
        $ex->writeHead(200, ['trailer' => ['x-only']]);
        $ex->writeTrailers(['x-only' => ['yes']]);
        continue;
    }

    if ($path === '/trailers-compressed') {
        $ex->writeHead(200, [
            'content-type' => ['text/plain'],
            'trailer' => ['x-comp'],
        ]);
        $ex->writeBody(str_repeat('compressible-', 40), false);
        $ex->writeTrailers(['x-comp' => ['done']]);
        continue;
    }

    if ($path === '/trailers-204') {
        $ex->writeHead(204, ['trailer' => ['x-drop']]);
        $ex->writeTrailers(['x-drop' => ['nope']]);
        continue;
    }

    if ($path === '/trailers-head') {
        $ex->writeHead(200, ['content-length' => ['5'], 'trailer' => ['x-drop']]);
        $ex->writeTrailers(['x-drop' => ['nope']]);
        continue;
    }

    if ($path === '/status-101') {
        $ex->writeHead(101);
        $ex->writeBody('ignored', true);
        continue;
    }

    if ($path === '/abort-stream') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('partial', false);
        $ex->flush();
        // Drop exchange without sealing so the host resets only this stream.
        unset($ex);
        continue;
    }

    if ($path === '/cancel-wait') {
        $ex->writeHead(103, ['x-ready' => ['1']]);
        $deadline = microtime(true) + 5.0;
        while (!$ex->isCancelled() && microtime(true) < $deadline) {
            usleep(5_000);
        }
        $lastCancelled = $ex->isCancelled();
        unset($ex);
        continue;
    }

    if ($path === '/last-cancelled') {
        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode(['cancelled' => $lastCancelled], JSON_THROW_ON_ERROR), true);
        continue;
    }

    if ($path === '/drain-slow') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('start-', false);
        $ex->flush();
        usleep(200_000);
        $ex->writeBody('done', true);
        continue;
    }

    if ($path === '/partial-hang') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('start-', false);
        $ex->flush();
        sleep(3);
        continue;
    }

    $ex->writeHead(404);
    $ex->writeBody('not found', true);
}
