# syntax=docker/dockerfile:1

# The official PHP Alpine image supplies ZTS and the embed library. https://hub.docker.com/_/php
# The workflows pass the PHP image of each minor by digest.
ARG PHP_IMAGE=docker.io/library/php:8.6-cli-alpine

# The tag moves to each stable Rust release, as rust-toolchain.toml and the CI workflows do.
ARG RUST_IMAGE=docker.io/library/rust:1-alpine

FROM ${RUST_IMAGE} AS rust

FROM ${PHP_IMAGE} AS builder

COPY --from=rust /usr/local/rustup /usr/local/rustup
COPY --from=rust /usr/local/cargo /usr/local/cargo
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH

# clang-dev provides clang and libclang headers for bindgen. clang-libclang provides libclang.so. gcc provides the linker and binutils.
RUN apk add --no-cache clang-dev clang-libclang gcc musl-dev

WORKDIR /src
COPY . .

# Alpine Rust builds default to +crt-static, which disables dlopen() for bindgen and dynamic linking to libphp.so.
ENV RUSTFLAGS="--cfg tokio_unstable -C target-feature=-crt-static -C link-arg=-Wl,-rpath,/usr/local/lib -C link-arg=-Wl,--enable-new-dtags"

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    set -eux; \
    cargo build --release --locked --bin rapira; \
    cp target/release/rapira /usr/local/bin/rapira; \
    ldd_out="$(ldd /usr/local/bin/rapira)"; \
    if printf '%s\n' "$ldd_out" | grep -Eq 'not found|No such file'; then \
        printf '%s\n' "$ldd_out" >&2; \
        exit 1; \
    fi; \
    printf '%s\n' "$ldd_out" | grep -q '/usr/local/lib/libphp.so'

# igbinary 3.2.17RC1 supports PHP 8.4 and 8.5.
FROM ${PHP_IMAGE} AS php
RUN set -eux; \
    apk add --no-cache --virtual .build-deps $PHPIZE_DEPS icu-dev libpq-dev; \
    case "$PHP_VERSION" in \
        8.4.*|8.5.*) \
            docker-php-source extract; \
            curl -fsSL --retry 3 https://pecl.php.net/get/igbinary-3.2.17RC1.tgz -o /tmp/igbinary.tgz; \
            echo '91da821443db125282a6aea039f24588dd28ff5d71e8187f6ecc41165bceafbc  /tmp/igbinary.tgz' | sha256sum -c -; \
            mkdir -p /usr/src/php/ext/igbinary; \
            tar -xzf /tmp/igbinary.tgz -C /usr/src/php/ext/igbinary --strip-components=1; \
            docker-php-ext-install -j"$(nproc)" bcmath intl pdo_pgsql pgsql igbinary; \
            docker-php-source delete; \
            rm /tmp/igbinary.tgz; \
            ;; \
        8.6.*) \
            docker-php-ext-configure mbstring --disable-mbregex; \
            docker-php-ext-install -j"$(nproc)" bcmath intl mbstring pdo_pgsql pgsql; \
            ;; \
        *) \
            echo "no Rapira extension set for PHP $PHP_VERSION" >&2; \
            exit 1; \
            ;; \
    esac; \
    runDeps="$( \
        scanelf --needed --nobanner --format '%n#p' --recursive /usr/local \
            | tr ',' '\n' \
            | sort -u \
            | awk 'system("[ -e /usr/local/lib/" $1 " ]") == 0 { next } { print "so:" $1 }' \
    )"; \
    apk add --no-cache --virtual .phpexts-rundeps $runDeps; \
    apk del --no-network .build-deps

FROM php AS runtime

LABEL org.opencontainers.image.title="Rapira" \
      org.opencontainers.image.description="Rapira on Alpine Linux with ZTS PHP and PHP extensions" \
      org.opencontainers.image.url="https://rapira.rs" \
      org.opencontainers.image.source="https://github.com/rapira-rs/rapira" \
      org.opencontainers.image.licenses="MIT"

COPY --from=builder /usr/local/bin/rapira /usr/local/bin/rapira
RUN --mount=type=bind,source=.github/test-runtime.sh,target=/tmp/test-runtime.sh \
    sh /tmp/test-runtime.sh /usr/local/bin/rapira "$(php-config --extension-dir)"

CMD ["rapira", "serve", "/app/rapira.toml"]
