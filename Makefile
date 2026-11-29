PHP_PREFIX ?= $(HOME)/.local/share/php-zts
PHP_DEBUG_PREFIX ?= $(HOME)/.local/share/php-zts-debug
PHP_CONFIG ?= $(if $(wildcard $(PHP_PREFIX)/bin/php-config),$(PHP_PREFIX)/bin/php-config,php-config)
PHP_DEBUG_CONFIG ?= $(PHP_DEBUG_PREFIX)/bin/php-config
CARGO_TARGET_DIR ?= target/zts
CARGO_DEBUG_TARGET_DIR ?= target/zts-debug
CONFIG ?= rapira.toml
GDB ?= rust-gdb
GDB_ARGS ?= -ex run
LOCATE_PHP = PREFIX=$$("$(PHP_CONFIG)" --prefix) || exit 1; LIBPHP=$$(find "$$PREFIX/lib64" "$$PREFIX/lib" -maxdepth 1 \( -name libphp.so -o -name libphp.dylib \) 2>/dev/null | head -1); test -n "$$LIBPHP" || LIBPHP=$$(find "$$PREFIX/lib64" "$$PREFIX/lib" -maxdepth 1 -name libphp.a 2>/dev/null | head -1); test -n "$$LIBPHP" || { echo "no embed library under $$PREFIX; build PHP with --enable-embed=shared or --enable-embed=static"; exit 1; }; LIBDIR=$$(dirname "$$LIBPHP")
PHP_ENV = PHP_CONFIG="$(PHP_CONFIG)" LD_LIBRARY_PATH="$$LIBDIR$${LD_LIBRARY_PATH:+:$$LD_LIBRARY_PATH}" DYLD_LIBRARY_PATH="$$LIBDIR$${DYLD_LIBRARY_PATH:+:$$DYLD_LIBRARY_PATH}"

DEBUG_RUSTFLAGS = --cfg tokio_unstable -C force-frame-pointers=yes

ifeq ($(shell uname -s),Linux)
GDB_SIGNAL_FLAGS = -ex "handle SIG34 nostop noprint pass" -ex "handle SIG64 nostop noprint pass"
else
GDB_SIGNAL_FLAGS = -ex "handle SIGALRM nostop noprint pass"
endif

GEN_STUB ?= $(firstword $(wildcard $(shell $(PHP_CONFIG) --prefix)/lib*/php/build/gen_stub.php))
PHP_BIN ?= $(shell $(PHP_CONFIG) --prefix)/bin/php

BUF_VERSION ?= v1.73.0
BUF ?= go run github.com/bufbuild/buf/cmd/buf@$(BUF_VERSION)

.PHONY: test test_unit test_e2e coverage stubs grpc_fixtures php php-debug run run-debug run-debug-gdb

stubs:
	@test -f "$(GEN_STUB)" || { echo "gen_stub.php not found at $(GEN_STUB); set GEN_STUB=/path/to/gen_stub.php"; exit 1; }
	@test -x "$(PHP_BIN)" || { echo "php not found at $(PHP_BIN); set PHP_BIN=/path/to/php"; exit 1; }
	@mkdir -p target/stubgen
	@cp "$(GEN_STUB)" target/stubgen/gen_stub.php
	@for stub in $$(find crates -name '*.stub.php' -not -path '*/target/*'); do \
		$(PHP_BIN) target/stubgen/gen_stub.php "$$stub" || exit 1; \
	done

grpc_fixtures:
	@cd crates/tests && \
	$(BUF) build fixtures/grpc --as-file-descriptor-set -o fixtures/grpc/echo.binpb && \
	$(BUF) build fixtures/grpc --as-file-descriptor-set --exclude-imports -o fixtures/grpc/echo-no-imports.binpb && \
	$(BUF) build fixtures/grpc_options --as-file-descriptor-set --path fixtures/grpc_options/ping.proto --exclude-imports -o fixtures/grpc_options/ping-no-imports.binpb

test:
	@$(MAKE) test_unit
	@$(MAKE) test_e2e

test_unit:
	@$(LOCATE_PHP); \
	RUSTFLAGS="$$RUSTFLAGS --cfg tokio_unstable" CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" $(PHP_ENV) cargo test --workspace

test_e2e:
	@$(LOCATE_PHP); \
	export RUSTFLAGS="$$RUSTFLAGS --cfg tokio_unstable" && \
	CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" $(PHP_ENV) cargo build -p rapira_core --bin rapira && \
	CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" $(PHP_ENV) cargo test -p tests --test e2e --features e2e -- --test-threads=1

PHP_SRC ?= ../../third-party/php-src
PHP_COMMON_FLAGS = \
	--enable-option-checking=fatal --enable-embed=shared --enable-zts --disable-zend-signals \
	--enable-mysqlnd --with-password-argon2 --with-sodium=shared --with-pdo-sqlite --with-sqlite3 \
	--with-curl --with-iconv --with-openssl --with-readline --with-zlib --enable-phpdbg --enable-phpdbg-readline

# Compiler flags from the official PHP CLI image. https://github.com/docker-library/php/blob/3b25f4162a9bd144d3f447d03cb8fe16c0d2c9cc/8.6/trixie/cli/Dockerfile#L53-L59
php: PHP_INSTALL_PREFIX = $(PHP_PREFIX)
php: PHP_EXTRA_FLAGS =
php: CFLAGS ?= -fstack-protector-strong -fpic -fpie -O2 -D_LARGEFILE_SOURCE -D_FILE_OFFSET_BITS=64
php: CPPFLAGS ?= $(CFLAGS)
ifeq ($(shell uname -s),Linux)
php: LDFLAGS ?= -Wl,-O1 -pie
endif

# PHP configure omits -g when CFLAGS is set. Keep CPPFLAGS free of -g3 so preprocessor checks stay clean.
php-debug: PHP_INSTALL_PREFIX = $(PHP_DEBUG_PREFIX)
php-debug: PHP_EXTRA_FLAGS = --enable-debug
php-debug: CFLAGS ?= -fstack-protector-strong -fpic -fpie -g3 -O0 -fno-omit-frame-pointer -D_LARGEFILE_SOURCE -D_FILE_OFFSET_BITS=64
php-debug: CPPFLAGS ?= -D_LARGEFILE_SOURCE -D_FILE_OFFSET_BITS=64
ifeq ($(shell uname -s),Linux)
php-debug: LDFLAGS ?= -pie
endif

php php-debug:
	@test -d "$(PHP_SRC)" || { echo "php-src not found at $(PHP_SRC); set PHP_SRC=/path/to/php-src"; exit 1; }
	@if [ -f "$(PHP_SRC)/Makefile" ]; then $(MAKE) -C "$(PHP_SRC)" distclean >/dev/null 2>&1 || true; fi
	@cd "$(PHP_SRC)" && \
		./buildconf --force && \
		CFLAGS="$(CFLAGS)" CPPFLAGS="$(CPPFLAGS)" LDFLAGS="$(LDFLAGS)" \
		./configure --prefix="$(PHP_INSTALL_PREFIX)" \
			--with-config-file-path="$(PHP_INSTALL_PREFIX)/etc/php" --with-config-file-scan-dir="$(PHP_INSTALL_PREFIX)/etc/php/conf.d" \
			$(PHP_COMMON_FLAGS) $(PHP_EXTRA_FLAGS)
	@$(MAKE) -C "$(PHP_SRC)" -j"$$(getconf _NPROCESSORS_ONLN)"
	@$(MAKE) -C "$(PHP_SRC)" install
	@mkdir -p "$(PHP_INSTALL_PREFIX)/etc/php/conf.d"
	@echo 'extension=sodium' > "$(PHP_INSTALL_PREFIX)/etc/php/conf.d/sodium.ini"

run:
	@test -f "$(CONFIG)" || { echo "config not found at $(CONFIG); set CONFIG=/path/to/rapira.toml"; exit 1; }
	@command -v "$(PHP_CONFIG)" >/dev/null 2>&1 || { echo "php-config not found at $(PHP_CONFIG); run 'make php' or set PHP_CONFIG=/path/to/php-config"; exit 1; }
	@$(LOCATE_PHP); \
	export $(PHP_ENV) && \
	RUSTFLAGS="$$RUSTFLAGS --cfg tokio_unstable" CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" \
		cargo build --release -p rapira_core --bin rapira && \
	exec "$(CARGO_TARGET_DIR)/release/rapira" serve "$(CONFIG)"

run-debug run-debug-gdb: PHP_CONFIG = $(PHP_DEBUG_CONFIG)
run-debug run-debug-gdb: CARGO_TARGET_DIR = $(CARGO_DEBUG_TARGET_DIR)

run-debug:
	@test -f "$(CONFIG)" || { echo "config not found at $(CONFIG); set CONFIG=/path/to/rapira.toml"; exit 1; }
	@command -v "$(PHP_CONFIG)" >/dev/null 2>&1 || { echo "debug php-config not found at $(PHP_CONFIG); run 'make php-debug' or set PHP_DEBUG_CONFIG=/path/to/php-config"; exit 1; }
	@$(LOCATE_PHP); \
	export $(PHP_ENV) && \
	RUSTFLAGS="$$RUSTFLAGS $(DEBUG_RUSTFLAGS)" CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" \
		cargo build -p rapira_core --bin rapira && \
	RUST_BACKTRACE="$${RUST_BACKTRACE:-1}" exec "$(CARGO_TARGET_DIR)/debug/rapira" serve "$(CONFIG)"

# Pass PHP execution-timer and watchdog signals to the process so GDB does not stop after breakpoint pauses.
run-debug-gdb:
	@test -f "$(CONFIG)" || { echo "config not found at $(CONFIG); set CONFIG=/path/to/rapira.toml"; exit 1; }
	@command -v "$(PHP_CONFIG)" >/dev/null 2>&1 || { echo "debug php-config not found at $(PHP_CONFIG); run 'make php-debug' or set PHP_DEBUG_CONFIG=/path/to/php-config"; exit 1; }
	@command -v "$(GDB)" >/dev/null 2>&1 || { echo "$(GDB) not found; install gdb or set GDB=/path/to/gdb"; exit 1; }
	@$(LOCATE_PHP); \
	export $(PHP_ENV) && \
	RUSTFLAGS="$$RUSTFLAGS $(DEBUG_RUSTFLAGS)" CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" \
		cargo build -p rapira_core --bin rapira && \
	RUST_BACKTRACE="$${RUST_BACKTRACE:-1}" exec "$(GDB)" \
		-iex "add-auto-load-safe-path $$PREFIX" \
		$(GDB_SIGNAL_FLAGS) \
		$(GDB_ARGS) \
		--args "$(CARGO_TARGET_DIR)/debug/rapira" serve "$(CONFIG)"

# A forced exit skips the profile write. Continuous mode (%c) keeps the counters in a mapped file.
# https://clang.llvm.org/docs/SourceBasedCodeCoverage.html#running-the-instrumented-program
coverage:
	@$(LOCATE_PHP); \
	export CARGO_TARGET_DIR=target/coverage $(PHP_ENV) && \
	export RUSTFLAGS="$$RUSTFLAGS --cfg tokio_unstable -Cllvm-args=-runtime-counter-relocation" && \
	eval "$$(cargo llvm-cov show-env --export-prefix)" && \
	export LLVM_PROFILE_FILE="$$CARGO_LLVM_COV_TARGET_DIR/rapira-%p%c.profraw" && \
	cargo llvm-cov clean --workspace && \
	cargo test --workspace && \
	cargo build -p rapira_core --bin rapira && \
	cargo test -p tests --test e2e --features e2e -- --test-threads=1 && \
	cargo llvm-cov report --workspace --lcov --output-path lcov.info \
		--ignore-filename-regex '(crates/tests/|bindings\.rs$$|/src/main\.rs$$)'
