# syntax=docker/dockerfile:1

# The official PHP image supplies ZTS and the embed library. https://hub.docker.com/_/php
# The workflows pass the PHP image of each minor by digest.
ARG PHP_IMAGE=docker.io/library/php:8.6-cli-trixie

# Distroless Debian 13 matches the Debian 13 PHP stage ABI and provides libc6, libgcc_s, libstdc++, OpenSSL 3.5, zlib, zstd, ca-certificates, and tzdata. https://github.com/GoogleContainerTools/distroless
ARG DISTROLESS_IMAGE=gcr.io/distroless/cc-debian13:nonroot

# Install Rust from official static.rust-lang.org archives to match rust-toolchain.toml and CI.
# CI passes an exact release version so all targets share one toolchain and refresh the cache on new releases.
ARG RUST_VERSION=stable

# Keep this stage empty by default so local builds pass without flags. CI replaces it with build-contexts: pgo=<dir>.
FROM scratch AS pgo

FROM ${PHP_IMAGE} AS builder

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends clang libclang-dev; \
    rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH

ARG RUST_VERSION

# Install rustup-init from official static.rust-lang.org archives and verify its SHA-256 checksum. https://rust-lang.github.io/rustup/installation/other.html
RUN set -eux; \
    : "${RUST_VERSION:?RUST_VERSION must be set}"; \
    rustup_version='1.29.4'; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
        amd64) rust_arch='x86_64-unknown-linux-gnu'; rustup_sha256='dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13' ;; \
        arm64) rust_arch='aarch64-unknown-linux-gnu'; rustup_sha256='62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125' ;; \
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

ENV RUSTFLAGS="--cfg tokio_unstable -C link-arg=-Wl,-rpath,/usr/local/lib -C link-arg=-Wl,--enable-new-dtags"

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=bind,from=pgo,target=/pgo \
    set -eux; \
    if [ -f /pgo/merged.profdata ]; then \
        triple="$(rustc -vV | awk '/^host:/ { print $2 }')"; \
        RUSTFLAGS="$RUSTFLAGS -Cprofile-use=/pgo/merged.profdata -Cllvm-args=-disable-vp" \
            cargo build --release --locked --bin rapira --target "$triple"; \
        cp "target/${triple}/release/rapira" /usr/local/bin/rapira; \
    else \
        cargo build --release --locked --bin rapira; \
        cp target/release/rapira /usr/local/bin/rapira; \
    fi; \
    sections="$(readelf -SW /usr/local/bin/rapira)"; \
    if printf '%s\n' "$sections" | grep -q '__llvm_prf_'; then \
        echo "Binary /usr/local/bin/rapira contains LLVM profile instrumentation sections." >&2; \
        exit 1; \
    fi; \
    ldd /usr/local/bin/rapira | grep -q '/usr/local/lib/libphp.so'

# igbinary 3.2.17RC1 supports PHP 8.4 and 8.5.
FROM ${PHP_IMAGE} AS php
RUN set -eux; \
    savedAptMark="$(apt-mark showmanual)"; \
    apt-get update; \
    case "$PHP_VERSION" in \
        8.4.*|8.5.*) \
            apt-get install -y --no-install-recommends libicu-dev libpq-dev; \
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
            apt-get install -y --no-install-recommends libicu-dev libpq-dev; \
            docker-php-ext-configure mbstring --disable-mbregex; \
            docker-php-ext-install -j"$(nproc)" bcmath intl mbstring pdo_pgsql pgsql; \
            ;; \
        *) \
            echo "no Rapira extension set for PHP $PHP_VERSION" >&2; \
            exit 1; \
            ;; \
    esac; \
    apt-mark auto '.*' > /dev/null; \
    apt-mark manual $savedAptMark > /dev/null; \
    find /usr/local -type f -executable -exec ldd '{}' ';' \
        | awk '/=>/ { so = $(NF-1); if (index(so, "/usr/local/") == 1) { next }; gsub("^/(usr/)?", "", so); printf "*%s\n", so }' \
        | sort -u \
        | xargs -rt dpkg-query --search \
        | awk 'sub(":$", "", $1) { print $1 }' \
        | sort -u \
        | xargs -r apt-mark manual; \
    apt-get purge -y --auto-remove -o APT::AutoRemove::RecommendsImportant=false; \
    apt-get dist-clean

FROM php AS distroless-stage
COPY --from=builder /usr/local/bin/rapira /usr/local/bin/rapira
# Copy shared libraries outside /usr/local that cc-debian13 does not provide. Normalize /lib to /usr/lib so COPY keeps the /lib -> usr/lib symlink in Distroless.
RUN set -eux; \
    ext_dir="$(php-config --extension-dir)"; \
    mkdir -p /rootfs/app /rootfs/usr/local/bin /rootfs/usr/local/lib "/rootfs${ext_dir}" /rootfs/usr/local/etc/php; \
    chmod 0755 /rootfs/app; \
    cp /usr/local/bin/rapira /rootfs/usr/local/bin/rapira; \
    cp /usr/local/lib/libphp.so /rootfs/usr/local/lib/libphp.so; \
    cp -a "${ext_dir}"/*.so "/rootfs${ext_dir}/"; \
    cp -a /usr/local/etc/php/conf.d /rootfs/usr/local/etc/php/conf.d; \
    ldd_out="$(ldd /usr/local/bin/rapira /usr/local/lib/libphp.so "${ext_dir}"/*.so)"; \
    if printf '%s\n' "$ldd_out" | grep -q 'not found'; then \
        printf '%s\n' "$ldd_out" >&2; \
        exit 1; \
    fi; \
    printf '%s\n' "$ldd_out" \
        | awk '$2 == "=>" && $3 ~ /^\// && $3 !~ /^\/usr\/local\// && $1 !~ /^(libc|libm|libmvec|libdl|libpthread|librt|libutil|libresolv|libnsl|libanl|libnss_|ld-linux|libgcc_s|libstdc\+\+|libgomp|libssl|libcrypto|libz|libzstd)\.so/ { print $1 " " $3 }' \
        | sort -u \
        | while read -r soname path; do \
            case "$path" in \
                /lib/*) dst="/rootfs/usr${path}" ;; \
                *) dst="/rootfs${path}" ;; \
            esac; \
            dir="$(dirname "$dst")"; \
            mkdir -p "$dir"; \
            cp -L "$path" "${dir}/${soname}"; \
            chmod 0644 "${dir}/${soname}"; \
          done; \
    chmod 0755 /rootfs/usr/local/bin/rapira; \
    chmod 0644 /rootfs/usr/local/lib/libphp.so "/rootfs${ext_dir}"/*.so /rootfs/usr/local/etc/php/conf.d/*.ini

FROM ${DISTROLESS_IMAGE} AS runtime-distroless

LABEL org.opencontainers.image.title="Rapira" \
      org.opencontainers.image.description="Distroless Rapira with ZTS PHP and PHP extensions" \
      org.opencontainers.image.url="https://rapira.rs" \
      org.opencontainers.image.source="https://github.com/rapira-rs/rapira" \
      org.opencontainers.image.licenses="MIT"

COPY --from=distroless-stage /rootfs/ /
WORKDIR /app

CMD ["rapira", "serve", "/app/rapira.toml"]

FROM php AS runtime

LABEL org.opencontainers.image.title="Rapira" \
      org.opencontainers.image.description="Rapira with ZTS PHP and PHP extensions" \
      org.opencontainers.image.url="https://rapira.rs" \
      org.opencontainers.image.source="https://github.com/rapira-rs/rapira" \
      org.opencontainers.image.licenses="MIT"

COPY --from=builder /usr/local/bin/rapira /usr/local/bin/rapira
RUN --mount=type=bind,source=.github/test-runtime.sh,target=/tmp/test-runtime.sh \
    sh /tmp/test-runtime.sh /usr/local/bin/rapira "$(php-config --extension-dir)"

CMD ["rapira", "serve", "/app/rapira.toml"]
