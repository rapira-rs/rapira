#!/bin/sh
# Run in the PHP source directory. Requires PHP_PREFIX and STATIC_PREFIX.
set -eu

minor=${1:?usage: build-php-static.sh <8.5|8.6>}
: "${PHP_PREFIX:?PHP_PREFIX must be set}"
: "${STATIC_PREFIX:?STATIC_PREFIX must be set}"

OS=$(uname -s)
ARCH=$(uname -m)
NPROC=$(getconf _NPROCESSORS_ONLN)
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)

if [ "$OS" = Darwin ]; then
    BASE_FLAGS="-O2 -fPIC"
else
    case "$ARCH" in
        x86_64) BASE_FLAGS="-O2 -fPIC -march=x86-64" ;;
        aarch64) BASE_FLAGS="-O2 -fPIC -march=armv8-a" ;;
        *) echo "Unsupported Linux architecture: $ARCH" >&2; exit 1 ;;
    esac
fi

set -- \
    --prefix="$PHP_PREFIX" \
    --with-config-file-path=/etc/rapira/php \
    --with-config-file-scan-dir=/etc/rapira/php/conf.d

while IFS= read -r flag; do
    case "$flag" in
        --enable-embed=shared) flag=--enable-embed=static ;;
        --enable-opcache) continue ;;
    esac
    set -- "$@" "$flag"
done < "$SCRIPT_DIR/php-configure-flags.txt"

case "$minor" in
    8.5)
        set -- "$@" --with-pic
        url=https://pecl.php.net/get/igbinary-3.2.17RC1.tgz
        sha=91da821443db125282a6aea039f24588dd28ff5d71e8187f6ecc41165bceafbc
        ;;
    8.6)
        set -- "$@" --enable-pic
        url=
        ;;
    *)
        echo "Unsupported PHP minor for static builds: $minor (expected 8.5 or 8.6)" >&2
        exit 1
        ;;
esac

if [ -n "$url" ]; then
    curl -fsSL --retry 3 "$url" -o igbinary.tgz
    if [ "$OS" = Darwin ]; then
        printf '%s  igbinary.tgz\n' "$sha" | shasum -a 256 -c -
    else
        printf '%s  igbinary.tgz\n' "$sha" | sha256sum -c -
    fi
    mkdir -p ext/igbinary
    tar -xzf igbinary.tgz -C ext/igbinary --strip-components=1
    set -- "$@" --enable-igbinary
fi

export PKG_CONFIG="pkg-config --static"
export PKG_CONFIG_PATH="$STATIC_PREFIX/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="$STATIC_PREFIX/lib/pkgconfig"
export CFLAGS="$BASE_FLAGS"
export CXXFLAGS="$BASE_FLAGS -std=c++17"
export CPPFLAGS="$BASE_FLAGS -I$STATIC_PREFIX/include"
export LDFLAGS="-L$STATIC_PREFIX/lib"

if [ "$OS" = Darwin ]; then
    bison_prefix=$(brew --prefix bison)
    PATH="$bison_prefix/bin:$PATH"
    export PATH
    # PHP_EVAL_LIBLINE drops -framework flags from pkg-config output, so pass the macOS frameworks required by static libcurl and libintl here.
    export LIBS="-liconv -framework CoreFoundation -framework CoreServices -framework SystemConfiguration"
    set -- "$@" --with-iconv="$(xcrun --show-sdk-path)/usr" --with-gettext="$STATIC_PREFIX"
else
    # Keep the Linux symbol ceiling at GLIBC_2.34 on Rocky 9, which backports epoll_pwait2 under GLIBC_2.35.
    export ac_cv_func_epoll_pwait2=no
    export ac_cv_have_decl_epoll_pwait2=no
fi

./buildconf --force
./configure "$@"
make -j"$NPROC"
make install

test -f "$PHP_PREFIX/lib/libphp.a"
test ! -f "$PHP_PREFIX/lib/libphp.so"
test ! -f "$PHP_PREFIX/lib/libphp.dylib"

mkdir -p "$PHP_PREFIX/share/licenses"
{
    printf '========================================================================\n'
    printf 'PHP %s\n' "$("$PHP_PREFIX/bin/php-config" --version)"
    printf '========================================================================\n\n'
    cat LICENSE
    printf '\n\n'
    if [ -f ext/igbinary/COPYING ]; then
        printf '========================================================================\n'
        printf 'igbinary 3.2.17RC1\n'
        printf '========================================================================\n\n'
        cat ext/igbinary/COPYING
        printf '\n\n'
    fi
} > "$PHP_PREFIX/share/licenses/PHP_LICENSES.txt"

"$PHP_PREFIX/bin/php" -n -r 'exit((bool) PHP_ZTS && extension_loaded("Zend OPcache") ? 0 : 1);'
