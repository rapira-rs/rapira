<?php

use Rapira\Http\FormField;
use Rapira\Http\Multipart;
use Rapira\Http\Request;
use Rapira\Http\UploadedFile;
use Rapira\InetAddress;
use Rapira\Tls;
use Rapira\UnixAddress;

$remote = new InetAddress('203.0.113.7', 44123);
$server = new UnixAddress(null);
$tls = new Tls('TLSv1.3', 'TLS_AES_128_GCM_SHA256', 'h2', 'example.test', null, null, null);
$tlsNullCipher = new Tls('TLSv1.3', null, 'h3', 'example.test', null, null, null);
echo 'tls-class: ', $tls::class, "\n";
echo 'tls-null-cipher: ', var_export($tlsNullCipher->cipher, true), ' ', $tlsNullCipher->negotiatedProtocol, "\n";
$field = new FormField('note', 'hello', ['content-type' => ['text/plain']]);
$file = new UploadedFile('avatar', 'me.png', 'image/png', [], '/tmp/spool-1', 512);
$untyped = new UploadedFile('blob', 'a.bin', null, [], '/tmp/spool-2', 0);
echo 'media-type=', var_export($untyped->clientMediaType, true), "\n";
$unix = new UnixAddress('/run/x.sock');
echo 'unix-path=', $unix->path, "\n";
$body = new Multipart([$field], [$file]);

$req = new Request(
    'POST',
    '/upload?x=1',
    '/upload?x=1',
    'example.test:8443',
    'HTTP/2',
    ['host' => ['example.test:8443']],
    $body,
    $remote,
    $server,
    $tls,
    1722700000.25,
);

echo $req->method, ' ', $req->target, ' ', $req->protocol, "\n";
echo $req->remote->ip, ':', $req->remote->port, "\n";
echo 'server-path=', var_export($req->server->path, true), "\n";
echo $req->body->fields[0]->name, '=', $req->body->fields[0]->value, "\n";
echo $req->body->files[0]->clientFilename, ' ', $req->body->files[0]->size, "\n";
echo $req->tls->negotiatedProtocol, ' ', var_export($req->tls->certSerial, true), "\n";
echo $req->authority, ' ', $req->receivedAt, "\n";

// A null tls is legal for a Request from a plain-HTTP listener, so the constructor must accept it and not crash.
$plain = new Request('GET', '/', '/', null, 'HTTP/1.1', [], '', $remote, $server, null, 1.0);
echo 'tls-null: ', var_export($plain->tls, true), "\n";

try {
    $req->method = 'GET';
    echo "reassigned\n";
} catch (\Error) {
    echo "readonly: enforced\n";
}

// the arity error proves that the constructor exists
try {
    new Request('GET');
    echo "partial accepted\n";
} catch (\ArgumentCountError) {
    echo "arity: enforced\n";
}

try {
    new Request('GET', '/', '/', null, 'HTTP/1.1', [], '', 'nope', $server, null, 0.0);
    echo "union accepted\n";
} catch (\TypeError $e) {
    echo 'union: ', $e->getMessage(), "\n";
}

$doubleOk = true;
foreach ([
    ['InetAddress', '$ip', static fn () => $remote->__construct('1.1.1.1', 80)],
    ['UnixAddress', '$path', static fn () => $unix->__construct('/run/other.sock')],
    ['UnixAddress(null)', '$path', static fn () => $server->__construct('/run/other.sock')],
    ['Tls', '$version', static fn () => $tls->__construct('TLSv1.2', 'X', null, null, null, null, null)],
] as [$label, $prop, $call]) {
    try {
        $call();
        echo "double-construct $label: allowed\n";
        $doubleOk = false;
    } catch (\Error $e) {
        if ($e->getPrevious() !== null) {
            echo "double-construct $label: chained\n";
            $doubleOk = false;
        }
        if (!str_contains($e->getMessage(), $prop)) {
            echo "double-construct $label: wrong prop: ", $e->getMessage(), "\n";
            $doubleOk = false;
        }
    }
}
if ($doubleOk) {
    echo "double-construct: enforced\n";
}

try {
    $tlsNullCipher->cipher = 'TLS_AES_128_GCM_SHA256';
    echo "tls-null-cipher-readonly: allowed\n";
} catch (\Error $e) {
    if (str_contains($e->getMessage(), '$cipher')) {
        echo "tls-null-cipher-readonly: enforced\n";
    } else {
        echo 'tls-null-cipher-readonly: wrong prop: ', $e->getMessage(), "\n";
    }
}

echo 'done';
