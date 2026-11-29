#!/bin/sh
# Verify a Distroless Rapira image under a read-only rootfs as nonroot PID 1.
set -eu

image=${1:?usage: test-distroless.sh <image> <php-minor>}
minor=${2:?usage: test-distroless.sh <image> <php-minor>}

if [ -n "${CONTAINER_CLI:-}" ]; then
    ctr=$CONTAINER_CLI
elif command -v docker >/dev/null 2>&1; then
    ctr=docker
elif command -v podman >/dev/null 2>&1; then
    ctr=podman
else
    echo "Neither docker nor podman is available." >&2
    exit 1
fi

case "$(basename "$ctr")" in
    podman) mount_opt=ro,z ;;
    *) mount_opt=ro ;;
esac

dir=$(mktemp -d)
cid=
cleanup() {
    if [ -n "$cid" ]; then
        "$ctr" logs "$cid" >&2 || :
        "$ctr" rm -f "$cid" >/dev/null 2>&1 || :
    fi
    rm -rf "$dir"
}
trap cleanup EXIT

mkdir -p "$dir/public"
printf 'static-ok' > "$dir/public/hello.txt"
printf 'upload-payload' > "$dir/upload.txt"

cat > "$dir/rapira.toml" <<'EOF'
[http]
listen = "0.0.0.0:8000"
middleware = ["static"]

[http.static]
root = "public"

[http.pool]
entrypoint = "worker.php"
mode = "dispatcher"
workers = 1
EOF

# Run 1 worker until PHP 8.4.29, 8.5.14, and 8.6.1 ship (https://github.com/rapira-rs/rapira/issues/341).
cat > "$dir/worker.php" <<'PHP'
<?php
use Rapira\Exception\ClosedException;
use Rapira\Exception\RapiraThrowable;

$d = \Rapira\get_dispatcher();
while (true) {
    try {
        $ex = $d->receive();
    } catch (ClosedException) {
        break;
    } catch (RapiraThrowable) {
        continue;
    }

    $req = $ex->getRequest();
    if ($req->target === '/upload') {
        $body = $req->body;
        $ok = $body instanceof \Rapira\Http\Multipart
            && isset($body->files[0])
            && $body->files[0]->name === 'f'
            && file_get_contents($body->files[0]->tmpPath) === 'upload-payload';
        $ex->writeHead($ok ? 200 : 500, ['content-type' => ['text/plain']]);
        $ex->writeBody($ok ? 'upload-ok' : 'upload-fail');
        continue;
    }
    if ($req->target === '/sendfile') {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->sendFile('/app/public/hello.txt');
        continue;
    }
    if ($req->target === '/tls') {
        $url = 'https://github.com/robots.txt';
        $cnf = '/tmp/untrusted-openssl.cnf';
        $ca = '/tmp/untrusted-ca.pem';
        $capath = '/tmp/empty-capath';
        if (!is_dir($capath)) {
            mkdir($capath, 0700);
        }
        if (!is_file($ca)) {
            file_put_contents($cnf, "[req]\ndistinguished_name=dn\n[dn]\n");
            $opts = ['config' => $cnf, 'private_key_type' => OPENSSL_KEYTYPE_EC, 'curve_name' => 'prime256v1'];
            $key = openssl_pkey_new($opts);
            $csr = $key !== false ? openssl_csr_new(['commonName' => 'rapira-untrusted-test'], $key, $opts) : false;
            $cert = $csr !== false ? openssl_csr_sign($csr, null, $key, 1, $opts) : false;
            if ($cert === false || !openssl_x509_export_to_file($cert, $ca)) {
                $msg = 'tls-fail: unable to generate untrusted CA';
                error_log($msg);
                $ex->writeHead(500, ['content-type' => ['text/plain']]);
                $ex->writeBody($msg);
                continue;
            }
        }

        $ch = curl_init($url);
        curl_setopt_array($ch, [
            CURLOPT_RETURNTRANSFER => true,
            CURLOPT_SSL_VERIFYPEER => true,
            CURLOPT_SSL_VERIFYHOST => 2,
            CURLOPT_CONNECTTIMEOUT => 5,
            CURLOPT_TIMEOUT => 10,
            CURLOPT_USERAGENT => 'rapira-distroless-test',
        ]);
        $curlTrustedOk = curl_exec($ch) !== false && curl_getinfo($ch, CURLINFO_RESPONSE_CODE) === 200;
        $curlTrustedErr = curl_errno($ch) . ':' . curl_error($ch);

        $streamTrusted = @file_get_contents($url, false, stream_context_create([
            'http' => ['timeout' => 10, 'user_agent' => 'rapira-distroless-test'],
            'ssl' => ['verify_peer' => true, 'verify_peer_name' => true],
        ]));
        $streamTrustedOk = $streamTrusted !== false;

        $chBad = curl_init($url);
        curl_setopt_array($chBad, [
            CURLOPT_RETURNTRANSFER => true,
            CURLOPT_SSL_VERIFYPEER => true,
            CURLOPT_SSL_VERIFYHOST => 2,
            CURLOPT_CAINFO => $ca,
            CURLOPT_CAPATH => $capath,
            CURLOPT_CONNECTTIMEOUT => 5,
            CURLOPT_TIMEOUT => 10,
            CURLOPT_USERAGENT => 'rapira-distroless-test',
        ]);
        $curlBadRes = curl_exec($chBad);
        $curlBadErr = curl_errno($chBad);
        $curlUntrustedRejected = $curlBadRes === false && $curlBadErr === CURLE_SSL_CACERT;

        $streamBad = @file_get_contents($url, false, stream_context_create([
            'http' => ['timeout' => 10, 'user_agent' => 'rapira-distroless-test'],
            'ssl' => ['verify_peer' => true, 'verify_peer_name' => true, 'cafile' => $ca, 'capath' => $capath],
        ]));
        $streamUntrustedRejected = $streamBad === false;

        $tlsChecks = [
            'curl_trusted' => $curlTrustedOk,
            'stream_trusted' => $streamTrustedOk,
            'curl_untrusted_rejected' => $curlUntrustedRejected,
            'stream_untrusted_rejected' => $streamUntrustedRejected,
        ];
        $tlsFailed = array_keys(array_filter($tlsChecks, static fn (bool $v): bool => !$v));
        if ($tlsFailed === []) {
            $ex->writeHead(200, ['content-type' => ['text/plain']]);
            $ex->writeBody('tls-ok');
        } else {
            $msg = 'tls-failed: ' . implode(',', $tlsFailed) . " (curl=$curlTrustedErr bad_errno=$curlBadErr)";
            error_log($msg);
            $ex->writeHead(500, ['content-type' => ['text/plain']]);
            $ex->writeBody($msg);
        }
        continue;
    }

    $checks = [
        'uid' => posix_getuid() === 65532,
        'ro_app' => @file_put_contents('/app/ro-probe', 'x') === false,
        'rw_tmp' => is_writable('/tmp'),
        'zts' => (bool) PHP_ZTS,
        'opcache' => (opcache_get_status(false)['opcache_enabled'] ?? false) === true,
        'bcmath' => bcadd('1.23', '4.56', 2) === '5.79',
        'intl' => (new NumberFormatter('en_US', NumberFormatter::DECIMAL))->format(1234.5) === '1,234.5',
        'pdo_pgsql' => extension_loaded('pdo_pgsql') && in_array('pgsql', PDO::getAvailableDrivers(), true),
        'pgsql' => extension_loaded('pgsql'),
        'sodium' => strlen(sodium_crypto_generichash('rapira')) === SODIUM_CRYPTO_GENERICHASH_BYTES,
        'mbstring' => mb_strlen('привет', 'UTF-8') === 6,
        'curl_ssl' => extension_loaded('curl') && ((curl_version()['features'] & CURL_VERSION_SSL) !== 0),
        'openssl_ca' => extension_loaded('openssl')
            && getenv('SSL_CERT_FILE') === '/etc/ssl/certs/ca-certificates.crt'
            && is_readable('/etc/ssl/certs/ca-certificates.crt')
            && openssl_x509_parse(file_get_contents('/etc/ssl/certs/ca-certificates.crt')) !== false,
        'dom' => (new DOMDocument())->loadXML('<ok/>') === true,
        'sqlite' => (string) (new PDO('sqlite::memory:'))->query('SELECT 1')->fetchColumn() === '1',
        'iconv' => iconv('UTF-8', 'ISO-8859-1', 'café') === "caf\xE9",
        'tz_legacy' => (new DateTimeZone('Europe/Kiev'))->getName() === 'Europe/Kiev',
    ];
    if (PHP_VERSION_ID < 80600) {
        $checks['igbinary'] = extension_loaded('igbinary')
            && igbinary_unserialize(igbinary_serialize(['ok' => 1])) === ['ok' => 1];
    }

    $failed = array_keys(array_filter($checks, static fn (bool $v): bool => !$v));
    if ($failed === []) {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('distroless-ok');
    } else {
        $ex->writeHead(500, ['content-type' => ['text/plain']]);
        $ex->writeBody('failed: ' . implode(',', $failed));
    }
}
PHP

echo 'opcache.enable=1' > "$dir/php.ini"
if [ "$minor" = "8.4" ]; then
    echo 'zend_extension=opcache.so' >> "$dir/php.ini"
fi

chmod 0755 "$dir" "$dir/public"
chmod 0644 "$dir/rapira.toml" "$dir/worker.php" "$dir/php.ini" "$dir/public/hello.txt" "$dir/upload.txt"

"$ctr" run --rm "$image" rapira --version

cid=$("$ctr" run -d \
    --read-only \
    --tmpfs /tmp:rw,mode=1777 \
    -p 127.0.0.1::8000 \
    -v "$dir:/app:$mount_opt" \
    -e PHPRC=/app/php.ini \
    "$image")

addr=$("$ctr" port "$cid" 8000 | head -n 1)
if [ -z "$addr" ]; then
    echo "Failed to resolve published port for container $cid." >&2
    exit 1
fi

body=$(curl -fsS --retry 10 --retry-all-errors --retry-delay 1 --max-time 5 "http://$addr/")
if [ "$body" != "distroless-ok" ]; then
    echo "Expected 'distroless-ok'; received '$body'." >&2
    exit 1
fi

static_body=$(curl -fsS --max-time 5 "http://$addr/hello.txt")
if [ "$static_body" != "static-ok" ]; then
    echo "Expected static 'static-ok'; received '$static_body'." >&2
    exit 1
fi

upload_body=$(curl -fsS --max-time 5 -F "f=@$dir/upload.txt" "http://$addr/upload")
if [ "$upload_body" != "upload-ok" ]; then
    echo "Expected upload 'upload-ok'; received '$upload_body'." >&2
    exit 1
fi

sendfile_body=$(curl -fsS --max-time 5 "http://$addr/sendfile")
if [ "$sendfile_body" != "static-ok" ]; then
    echo "Expected sendfile 'static-ok'; received '$sendfile_body'." >&2
    exit 1
fi

tls_body=$(curl -fsS --retry 3 --retry-all-errors --retry-delay 1 --max-time 30 "http://$addr/tls")
if [ "$tls_body" != "tls-ok" ]; then
    echo "Expected tls 'tls-ok'; received '$tls_body'." >&2
    exit 1
fi

# Verify PID 1 handles SIGTERM and drains cleanly with exit code 0.
"$ctr" stop -t 10 "$cid" >/dev/null
code=$("$ctr" inspect --format '{{.State.ExitCode}}' "$cid")
if [ "$code" != "0" ]; then
    echo "Expected clean exit code 0 after SIGTERM; received '$code'." >&2
    exit 1
fi

"$ctr" rm "$cid" >/dev/null
cid=
