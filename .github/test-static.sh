#!/bin/sh
# Verify dynamic dependencies, symbol version floors, PHP extensions, TLS, and optional dynamic extension loading of a static rapira binary.
set -eu

bin=${1:?usage: test-static.sh <rapira-bin> <php-minor> [ddtrace-so]}
minor=${2:?usage: test-static.sh <rapira-bin> <php-minor> [ddtrace-so]}
ddtrace=${3:-}

OS=$(uname -s)

if [ "$OS" = Darwin ]; then
    otool_out=$(otool -L "$bin")
    bad=$(printf '%s\n' "$otool_out" | awk 'NR>1 {print $1}' | grep -Ev '^(/usr/lib/|/System/Library/Frameworks/)' || true)
    if [ -n "$bad" ]; then
        echo "Unexpected macOS dynamic libraries in $bin:" >&2
        printf '%s\n' "$bad" >&2
        exit 1
    fi
else
    if command -v readelf >/dev/null 2>&1; then
        dyn=$(readelf -d "$bin")
        if printf '%s\n' "$dyn" | grep -q '(TEXTREL)'; then
            echo "Binary $bin contains TEXTREL relocations." >&2
            exit 1
        fi
        bad=$(printf '%s\n' "$dyn" \
            | awk '/\(NEEDED\)/ { gsub(/^\[|\]$/, "", $NF); print $NF }' \
            | grep -Ev '^(libc\.so\.6|libm\.so\.6|libdl\.so\.2|libpthread\.so\.0|librt\.so\.1|libresolv\.so\.2|libgcc_s\.so\.1|libstdc\+\+\.so\.6|ld-linux-x86-64\.so\.2|ld-linux-aarch64\.so\.1)$' || true)
        if [ -n "$bad" ]; then
            echo "Unexpected Linux NEEDED libraries in $bin:" >&2
            printf '%s\n' "$bad" >&2
            exit 1
        fi
        ver_out=$(readelf --version-info "$bin")
        bad_ver=$(printf '%s\n' "$ver_out" \
            | awk '
                /Name: (GLIBC_|GLIBCXX_)/ {
                    for (i = 1; i <= NF; i++) {
                        if ($i ~ /^GLIBC_[0-9]+\.[0-9]+/) {
                            sub(/^GLIBC_/, "", $i)
                            split($i, v, ".")
                            if (v[1] > 2 || (v[1] == 2 && v[2] > 34)) print "GLIBC_" $i
                        } else if ($i ~ /^GLIBCXX_[0-9]+\.[0-9]+\.[0-9]+/) {
                            sub(/^GLIBCXX_/, "", $i)
                            split($i, v, ".")
                            if (v[1] > 3 || (v[1] == 3 && v[2] > 4) || (v[1] == 3 && v[2] == 4 && v[3] > 29)) print "GLIBCXX_" $i
                        }
                    }
                }
            ' | sort -u || true)
        if [ -n "$bad_ver" ]; then
            echo "Symbol version ceiling exceeded in $bin:" >&2
            printf '%s\n' "$bad_ver" >&2
            exit 1
        fi
    fi
fi

"$bin" --version

dir=$(mktemp -d)
pid=
cleanup() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || :
        wait "$pid" || :
    fi
    if [ -f "$dir/server.log" ]; then
        cat "$dir/server.log" >&2
    fi
    rm -rf "$dir"
}
trap cleanup EXIT

cat > "$dir/rapira.toml" <<EOF
[http]
listen = "unix:$dir/http.sock"
[http.pool]
entrypoint = "worker.php"
mode = "dispatcher"
workers = 1
EOF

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
    if ($req->target === '/tls') {
        $url = 'https://github.com/robots.txt';
        $cnf = __DIR__ . '/untrusted.cnf';
        $ca = __DIR__ . '/untrusted-ca.pem';
        $capath = __DIR__ . '/empty-capath';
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
                $ex->writeHead(200, ['content-type' => ['text/plain']]);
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
            CURLOPT_USERAGENT => 'rapira-static-test',
        ]);
        $curlTrustedOk = curl_exec($ch) !== false && curl_getinfo($ch, CURLINFO_RESPONSE_CODE) === 200;
        $curlTrustedErr = curl_errno($ch) . ':' . curl_error($ch);

        $streamTrusted = @file_get_contents($url, false, stream_context_create([
            'http' => ['timeout' => 10, 'user_agent' => 'rapira-static-test'],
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
            CURLOPT_USERAGENT => 'rapira-static-test',
        ]);
        $curlBadRes = curl_exec($chBad);
        $curlBadErr = curl_errno($chBad);
        $curlUntrustedRejected = $curlBadRes === false && $curlBadErr === CURLE_SSL_CACERT;

        $streamBad = @file_get_contents($url, false, stream_context_create([
            'http' => ['timeout' => 10, 'user_agent' => 'rapira-static-test'],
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
            $ex->writeHead(200, ['content-type' => ['text/plain']]);
            $ex->writeBody($msg);
        }
        continue;
    }

    $checks = [
        'minor' => PHP_MAJOR_VERSION . '.' . PHP_MINOR_VERSION === getenv('RAPIRA_EXPECT_PHP_MINOR'),
        'zts' => (bool) PHP_ZTS,
        'opcache' => (opcache_get_status(false)['opcache_enabled'] ?? false) === true,
        'bcmath' => bcadd('1.23', '4.56', 2) === '5.79',
        'intl' => (new NumberFormatter('en_US', NumberFormatter::DECIMAL))->format(1234.5) === '1,234.5',
        'pdo_pgsql' => extension_loaded('pdo_pgsql') && in_array('pgsql', PDO::getAvailableDrivers(), true),
        'pgsql' => extension_loaded('pgsql'),
        'sodium' => strlen(sodium_crypto_generichash('rapira')) === SODIUM_CRYPTO_GENERICHASH_BYTES,
        'mbstring' => mb_strlen('привет', 'UTF-8') === 6,
        'curl_ssl' => extension_loaded('curl') && ((curl_version()['features'] & CURL_VERSION_SSL) !== 0),
        'openssl' => extension_loaded('openssl'),
        'dom' => (new DOMDocument())->loadXML('<ok/>') === true,
        'sqlite' => (string) (new PDO('sqlite::memory:'))->query('SELECT 1')->fetchColumn() === '1',
        'iconv' => iconv('UTF-8', 'ISO-8859-1', 'café') === "caf\xE9",
        'zlib' => gzuncompress(gzcompress('rapira')) === 'rapira',
        'phar' => extension_loaded('phar'),
        'ffi' => extension_loaded('ffi') && FFI::cdef('int abs(int x);')->abs(-7) === 7,
        'gettext' => function_exists('gettext'),
    ];
    if (PHP_VERSION_ID < 80600) {
        $checks['igbinary'] = extension_loaded('igbinary')
            && igbinary_unserialize(igbinary_serialize(['ok' => 1])) === ['ok' => 1];
    }
    if (getenv('RAPIRA_EXPECT_DDTRACE') === '1') {
        $checks['ddtrace'] = extension_loaded('ddtrace');
    }

    $failed = array_keys(array_filter($checks, static fn (bool $v): bool => !$v));
    if ($failed === []) {
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody('static-ok');
    } else {
        $msg = 'failed: ' . implode(',', $failed);
        error_log($msg);
        $ex->writeHead(200, ['content-type' => ['text/plain']]);
        $ex->writeBody($msg);
    }
}
PHP

{
    echo 'opcache.enable=1'
    echo 'ffi.enable=true'
    if [ -n "$ddtrace" ]; then
        echo "extension=$ddtrace"
    fi
} > "$dir/php.ini"
mkdir "$dir/scan"

export RAPIRA_EXPECT_PHP_MINOR="$minor"
if [ -n "$ddtrace" ]; then
    export RAPIRA_EXPECT_DDTRACE=1
    export DD_TRACE_ENABLED=0
    export DD_INSTRUMENTATION_TELEMETRY_ENABLED=0
fi

PHPRC="$dir/php.ini" PHP_INI_SCAN_DIR="$dir/scan" "$bin" serve "$dir/rapira.toml" > "$dir/server.log" 2>&1 &
pid=$!

body=$(curl -fsS --unix-socket "$dir/http.sock" --retry 10 --retry-all-errors --retry-delay 1 --max-time 5 http://localhost/)
if [ "$body" != static-ok ]; then
    echo "Expected 'static-ok'; received '$body'." >&2
    exit 1
fi

if [ "${SKIP_TLS_TEST:-0}" != 1 ]; then
    tls=$(curl -fsS --unix-socket "$dir/http.sock" --retry 3 --retry-all-errors --retry-delay 1 --max-time 45 http://localhost/tls)
    if [ "$tls" != tls-ok ]; then
        echo "Expected 'tls-ok'; received '$tls'." >&2
        exit 1
    fi
fi

kill -TERM "$pid"
wait "$pid"
pid=
