# syntax=docker/dockerfile:1

# The official PHP Alpine image supplies ZTS and the embed library. https://hub.docker.com/_/php
# The workflows pass the PHP image of each minor by digest.
ARG PHP_IMAGE=docker.io/library/php:8.6-cli-alpine

# Install Rust from official static.rust-lang.org archives to match rust-toolchain.toml and CI.
# CI passes an exact release version so all targets share one toolchain and refresh the cache on new releases.
ARG RUST_VERSION=stable

FROM ${PHP_IMAGE} AS builder

ARG RUST_VERSION

# clang-dev provides clang and libclang headers for bindgen. clang-libclang provides libclang.so. gcc provides the linker and binutils.
RUN apk add --no-cache clang-dev clang-libclang gcc musl-dev

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH

# Install rustup-init from official static.rust-lang.org archives and verify its SHA-256 checksum. https://rust-lang.github.io/rustup/installation/other.html
RUN set -eux; \
    : "${RUST_VERSION:?RUST_VERSION must be set}"; \
    rustup_version='1.29.4'; \
    arch="$(apk --print-arch)"; \
    case "$arch" in \
        x86_64) rust_arch='x86_64-unknown-linux-musl'; rustup_sha256='a397e77f0ad7c5238e11a33ac1b3dfe93afe226fe58eea5193b137046c9e1fce' ;; \
        aarch64) rust_arch='aarch64-unknown-linux-musl'; rustup_sha256='d1a89ace81f633bc00a712e34a95fb4131609ac7f1f1719657742709b18116c7' ;; \
        *) echo "unsupported architecture: $arch" >&2; exit 1 ;; \
    esac; \
    curl -fsSL --retry 3 --proto '=https' --tlsv1.2 \
        "https://static.rust-lang.org/rustup/archive/${rustup_version}/${rust_arch}/rustup-init" \
        -o /tmp/rustup-init; \
    echo "${rustup_sha256}  /tmp/rustup-init" | sha256sum -c -; \
    chmod +x /tmp/rustup-init; \
    /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain "${RUST_VERSION}" --default-host "${rust_arch}"; \
    rm -f /tmp/rustup-init; \
    rustc --version --verbose; \
    cargo --version

ENV RUSTUP_AUTO_INSTALL=0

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
