#!/bin/sh
# Build static C dependencies for standalone PHP 8.5 and 8.6 builds into STATIC_PREFIX.
set -eu

STATIC_PREFIX=${1:-${STATIC_PREFIX:?set STATIC_PREFIX or pass prefix as first argument}}
mkdir -p "$STATIC_PREFIX/lib/pkgconfig" "$STATIC_PREFIX/share/licenses"
STATIC_PREFIX=$(cd "$STATIC_PREFIX" && pwd)

OS=$(uname -s)
ARCH=$(uname -m)
NPROC=$(getconf _NPROCESSORS_ONLN)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

LICENSE_FILE="$STATIC_PREFIX/share/licenses/THIRD_PARTY_LICENSES.txt"
: > "$LICENSE_FILE"

if [ "$OS" = Darwin ]; then
    BASE_FLAGS="-O2 -fPIC"
    SSL_TARGET=darwin64-arm64-cc
else
    case "$ARCH" in
        x86_64) BASE_FLAGS="-O2 -fPIC -march=x86-64"; SSL_TARGET=linux-x86_64 ;;
        aarch64) BASE_FLAGS="-O2 -fPIC -march=armv8-a"; SSL_TARGET=linux-aarch64 ;;
        *) echo "Unsupported Linux architecture: $ARCH" >&2; exit 1 ;;
    esac
fi

export PKG_CONFIG="pkg-config --static"
export PKG_CONFIG_PATH="$STATIC_PREFIX/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="$STATIC_PREFIX/lib/pkgconfig"

verify_sha256() {
    if [ "$OS" = Darwin ]; then
        printf '%s  %s\n' "$1" "$2" | shasum -a 256 -c -
    else
        printf '%s  %s\n' "$1" "$2" | sha256sum -c -
    fi
}

fetch_src() {
    rm -rf "${WORK:?}/$1" "${WORK:?}/$1.tar"
    curl -fsSL --retry 3 "$2" -o "$WORK/$1.tar"
    verify_sha256 "$3" "$WORK/$1.tar"
    mkdir -p "$WORK/$1"
    tar -xf "$WORK/$1.tar" -C "$WORK/$1" --strip-components=1
    rm -f "$WORK/$1.tar"
}

append_license() {
    {
        printf '========================================================================\n'
        printf '%s %s\n' "$1" "$2"
        printf '========================================================================\n\n'
        cat "$3"
        printf '\n\n'
    } >> "$LICENSE_FILE"
}

# 1. zlib
ZLIB_VER=1.4
fetch_src zlib "https://zlib.net/zlib-${ZLIB_VER}.tar.xz" \
    4f11c512053d7bab8d9e9b89bde3575add3e4c50a383b42ef6cb837035fc5a7c
(
    cd "$WORK/zlib"
    CFLAGS="$BASE_FLAGS" ./configure --static --prefix="$STATIC_PREFIX"
    make -j"$NPROC"
    make install
    append_license zlib "$ZLIB_VER" LICENSE
)
rm -rf "$WORK/zlib"

# 2. OpenSSL 3.5 LTS (no-autoload-config and isolated openssldir avoid distro openssl.cnf syntax conflicts)
OPENSSL_VER=3.5.9
fetch_src openssl "https://github.com/openssl/openssl/releases/download/openssl-${OPENSSL_VER}/openssl-${OPENSSL_VER}.tar.gz" \
    603f5602e2eef00d77fbd429d34dcd5822bb301757a1bc9cdb24c670f1eb859a
(
    cd "$WORK/openssl"
    CFLAGS="$BASE_FLAGS" ./Configure "$SSL_TARGET" \
        --prefix="$STATIC_PREFIX" \
        --libdir=lib \
        --openssldir=/etc/rapira-ssl \
        no-shared no-pinshared no-module no-dso no-apps no-tests no-docs no-autoload-config
    make -j"$NPROC"
    make install_sw
    append_license OpenSSL "$OPENSSL_VER" LICENSE.txt
)
rm -rf "$WORK/openssl"

# 3. nghttp2 (library only)
NGHTTP2_VER=1.71.0
fetch_src nghttp2 "https://github.com/nghttp2/nghttp2/releases/download/v${NGHTTP2_VER}/nghttp2-${NGHTTP2_VER}.tar.xz" \
    c0f55121d88650e4b9227aec28cebaf664d2417ca60fe70be0f8d38829f52116
(
    cd "$WORK/nghttp2"
    CFLAGS="$BASE_FLAGS" ./configure \
        --prefix="$STATIC_PREFIX" \
        --enable-lib-only --enable-static --disable-shared --with-pic
    make -j"$NPROC"
    make install
    append_license nghttp2 "$NGHTTP2_VER" COPYING
)
rm -rf "$WORK/nghttp2"

# 4. curl (--without-zstd prevents symbol collisions with Rust zstd-sys; --with-ca-fallback delegates CA lookup to OpenSSL)
CURL_VER=8.23.0
fetch_src curl "https://curl.se/download/curl-${CURL_VER}.tar.xz" \
    8dadd7d2536a314f982ad05a651b713f426bf7d02cc2c76cffb9796f2218e6c5
(
    cd "$WORK/curl"
    set -- \
        --prefix="$STATIC_PREFIX" \
        --disable-shared --enable-static --with-pic \
        --with-openssl="$STATIC_PREFIX" \
        --with-nghttp2="$STATIC_PREFIX" \
        --with-zlib="$STATIC_PREFIX" \
        --without-zstd --without-brotli --without-libpsl --without-libidn2 \
        --without-libssh2 --without-libssh --without-libgsasl \
        --without-ngtcp2 --without-nghttp3 --without-quiche --without-libuv \
        --without-ca-bundle --without-ca-path --with-ca-fallback \
        --disable-openssl-auto-load-config \
        --disable-ldap --disable-ldaps --disable-ares \
        --disable-docs --disable-manual
    if [ "$OS" = Darwin ]; then
        set -- "$@" --without-apple-idn
    fi
    CFLAGS="$BASE_FLAGS" CPPFLAGS="-I$STATIC_PREFIX/include" LDFLAGS="-L$STATIC_PREFIX/lib" ./configure "$@"
    make -j"$NPROC"
    make install
    append_license curl "$CURL_VER" COPYING
)
rm -rf "$WORK/curl"

# 5. libxml2
LIBXML2_VER=2.15.4
fetch_src libxml2 "https://download.gnome.org/sources/libxml2/2.15/libxml2-${LIBXML2_VER}.tar.xz" \
    98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821
(
    cd "$WORK/libxml2"
    set -- \
        --prefix="$STATIC_PREFIX" \
        --disable-shared --enable-static --with-pic \
        --with-zlib \
        --without-python --without-docs --without-history --without-readline
    if [ "$OS" = Darwin ]; then
        set -- "$@" --with-iconv="$(xcrun --show-sdk-path)/usr"
    fi
    CFLAGS="$BASE_FLAGS" CPPFLAGS="-I$STATIC_PREFIX/include" LDFLAGS="-L$STATIC_PREFIX/lib" ./configure "$@"
    make -j"$NPROC"
    make install
    append_license libxml2 "$LIBXML2_VER" Copyright
)
rm -rf "$WORK/libxml2"

# 6. oniguruma
ONIG_VER=6.9.10
fetch_src oniguruma "https://github.com/kkos/oniguruma/releases/download/v${ONIG_VER}/onig-${ONIG_VER}.tar.gz" \
    2a5cfc5ae259e4e97f86b68dfffc152cdaffe94e2060b770cb827238d769fc05
(
    cd "$WORK/oniguruma"
    CFLAGS="$BASE_FLAGS" ./configure \
        --prefix="$STATIC_PREFIX" \
        --disable-shared --enable-static --with-pic
    make -j"$NPROC"
    make install
    append_license oniguruma "$ONIG_VER" COPYING
)
rm -rf "$WORK/oniguruma"

# 7. sqlite3
SQLITE_VER=3.54.1
fetch_src sqlite "https://sqlite.org/2026/sqlite-autoconf-3540100.tar.gz" \
    926ef8d3eab93fbf6e06011901273eec076b25594a4e1cdadd50c987f4f6d64e
(
    cd "$WORK/sqlite"
    CFLAGS="$BASE_FLAGS" ./configure \
        --prefix="$STATIC_PREFIX" \
        --disable-shared --disable-readline \
        --column-metadata --fts5 --rtree
    make -j"$NPROC"
    make install
    {
        printf '========================================================================\n'
        printf 'SQLite %s\n' "$SQLITE_VER"
        printf '========================================================================\n\n'
        printf 'SQLite is in the public domain (https://sqlite.org/copyright.html).\n\n\n'
    } >> "$LICENSE_FILE"
)
rm -rf "$WORK/sqlite"

# 8. libffi (--without-gcc-arch prevents host CPU probing from emitting non-baseline instructions)
LIBFFI_VER=3.8.2
fetch_src libffi "https://github.com/libffi/libffi/releases/download/v${LIBFFI_VER}/libffi-${LIBFFI_VER}.tar.gz" \
    a699fda2b090c4b46cb79cf60c4dacfce480eb05742c0de66acf3af174a47f92
(
    cd "$WORK/libffi"
    CFLAGS="$BASE_FLAGS" ./configure \
        --prefix="$STATIC_PREFIX" \
        --disable-shared --enable-static --with-pic \
        --disable-multi-os-directory --without-gcc-arch --disable-docs
    make -j"$NPROC"
    make install
    append_license libffi "$LIBFFI_VER" LICENSE
)
rm -rf "$WORK/libffi"

# 9. libsodium
LIBSODIUM_VER=1.0.22
fetch_src libsodium "https://download.libsodium.org/libsodium/releases/libsodium-${LIBSODIUM_VER}.tar.gz" \
    adbdd8f16149e81ac6078a03aca6fc03b592b89ef7b5ed83841c086191be3349
(
    cd "$WORK/libsodium"
    CFLAGS="$BASE_FLAGS" ./configure \
        --prefix="$STATIC_PREFIX" \
        --disable-shared --enable-static --with-pic
    make -j"$NPROC"
    make install
    append_license libsodium "$LIBSODIUM_VER" LICENSE
)
rm -rf "$WORK/libsodium"

# 10. PostgreSQL client-only static libpq
PG_VER=18.7
fetch_src postgresql "https://ftp.postgresql.org/pub/source/v${PG_VER}/postgresql-${PG_VER}.tar.gz" \
    19c2dc7d8520e10532d082b43c36c4d2dcc6cd9e40506c6f598e7338f84bbde7
(
    cd "$WORK/postgresql"
    CFLAGS="$BASE_FLAGS" CPPFLAGS="-I$STATIC_PREFIX/include" LDFLAGS="-L$STATIC_PREFIX/lib" ./configure \
        --prefix="$STATIC_PREFIX" \
        --with-ssl=openssl \
        --without-icu --without-readline --without-zlib \
        --without-ldap --without-gssapi --without-pam \
        --without-libxml --without-libxslt --without-lz4 --without-zstd
    make -C src/backend generated-headers
    make -j"$NPROC" -C src/port all
    make -C src/port install
    make -j"$NPROC" -C src/common all
    make -C src/common install
    make -j"$NPROC" -C src/interfaces/libpq all-static-lib libpq.pc
    make -C src/interfaces/libpq installdirs install-lib-static install-lib-pc
    # libpq.a calls non-private encoding helpers defined in libpgcommon_shlib.a and libpgport_shlib.a.
    sed 's/-lpgcommon/-lpgcommon_shlib/g; s/-lpgport/-lpgport_shlib/g' \
        "$STATIC_PREFIX/lib/pkgconfig/libpq.pc" > "$STATIC_PREFIX/lib/pkgconfig/libpq.pc.tmp"
    mv "$STATIC_PREFIX/lib/pkgconfig/libpq.pc.tmp" "$STATIC_PREFIX/lib/pkgconfig/libpq.pc"
    cp src/interfaces/libpq/libpq-fe.h src/interfaces/libpq/libpq-events.h "$STATIC_PREFIX/include/"
    make -C src/include install
    append_license PostgreSQL "$PG_VER" COPYRIGHT
)
rm -rf "$WORK/postgresql"

# 11. ICU4C with statically packaged data
ICU_VER=79.1
fetch_src icu "https://github.com/unicode-org/icu/releases/download/release-${ICU_VER}/icu4c-${ICU_VER}-sources.tgz" \
    06fa63ecb521048f8082f12ad988f6b678d90cbd88aafce24cbc94902b191d99
(
    cd "$WORK/icu/source"
    CFLAGS="$BASE_FLAGS" CXXFLAGS="$BASE_FLAGS -std=c++17" ./configure \
        --prefix="$STATIC_PREFIX" \
        --enable-static --disable-shared \
        --with-data-packaging=static \
        --disable-dyload --disable-extras --disable-samples --disable-tests \
        --disable-layoutex
    make -j"$NPROC"
    make install
    append_license ICU4C "$ICU_VER" ../LICENSE
)
rm -rf "$WORK/icu"

# 12. gettext libintl on macOS (glibc provides gettext on Linux)
if [ "$OS" = Darwin ]; then
    GETTEXT_VER=1.0
    fetch_src gettext "https://ftp.gnu.org/gnu/gettext/gettext-${GETTEXT_VER}.tar.xz" \
        71132a3fb71e68245b8f2ac4e9e97137d3e5c02f415636eb508ae607bc01add7
    (
        cd "$WORK/gettext/gettext-runtime"
        CFLAGS="$BASE_FLAGS" ./configure \
            --prefix="$STATIC_PREFIX" \
            --disable-shared --enable-static --with-pic \
            --with-included-libintl \
            --disable-libasprintf --disable-java --disable-csharp
        make -j"$NPROC"
        make install
        append_license "GNU gettext-runtime (libintl)" "$GETTEXT_VER" intl/COPYING.LIB
    )
    rm -rf "$WORK/gettext"
fi

# Remove any shared libraries or libtool metadata so linkers resolve static archives only.
rm -f "$STATIC_PREFIX/lib"/*.so* "$STATIC_PREFIX/lib"/*.dylib "$STATIC_PREFIX/lib"/*.la
rm -f "$STATIC_PREFIX/lib64"/*.so* "$STATIC_PREFIX/lib64"/*.dylib "$STATIC_PREFIX/lib64"/*.la 2>/dev/null || :
if find "$STATIC_PREFIX/lib" -maxdepth 1 \( -name '*.so*' -o -name '*.dylib' \) | grep -q .; then
    echo "Unexpected shared libraries remain in $STATIC_PREFIX/lib" >&2
    exit 1
fi
