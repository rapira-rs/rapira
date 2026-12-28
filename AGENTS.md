## Settled, do not reopen

- Unix only. One server process runs all pools. Every pool uses ZTS PHP with one PHP interpreter per worker thread.
- Each dispatcher pool has one intake. HTTP runs connections on its own `current_thread` shard threads (`rapira-io-{i}`). Control tasks, the HTTP accept loop, gRPC, client plugins (KV, Temporal), and OpenTelemetry share the `rapira-io` or `rapira-ctrl` Tokio runtime. Observability runs on a dedicated `rapira-obs` thread.
- Run MINIT once on the main thread. Join every PHP worker before module shutdown. A recycle starts a new app instance on the same worker.
- Foreground only, no daemonize. Pidfile stays.
- Allocator is mimalloc v3, without THP.
- Choose C or Rust for each piece of host logic by data ownership, FFI layout, `longjmp` origin, and boundary call count. Pick the smallest safe implementation.
- Pre-1.0 internals and docs: no backwards compatibility for internal Rust or C APIs, no migration framing, no old-to-new tables, and no deprecation notes. Public PHP APIs still follow `rapira-rs/contract`.

## PHP contract and stubs

- Read [rapira-rs/contract](https://github.com/rapira-rs/contract) (local checkout at `../contract` when present) before you design or change anything PHP can see: stubs, classes, functions, exceptions, messages, or behavior.
- Follow the contract. Ask before you change it or implement anything that differs from it.
- Never edit generated `*_arginfo.h` headers by hand. Edit `*.stub.php` and regenerate with `make stubs`.

## Build and CI invariants

- CI builds PHP 8.4, 8.5, and 8.6 from official `php.net` release tarballs in `.github/actions/php-embed` (and `php-src` `master` in `.github/workflows/master.yml`). Ask the owner before adding a third-party GitHub Action, setup tool, or build dependency.
- Keep `--enable-opcache` in `.github/php-configure-flags.txt` while PHP 8.4 is supported (PHP 8.5 and later include OPcache in the engine; build scripts do not strip `#` comments from that file).
- `rapira pack` (`crates/bundle` in-memory `/app` VFS) targets PHP 8.5 and later.
- `rapira_temporal` is gated behind `--features temporal` in the root crate and in `crates/tests`; default `make test` and `ci.yml` do not build or test it.
- `.cargo/config.toml` sets `--cfg tokio_unstable` and Linux `-C link-arg=-fuse-ld=mold`. Setting `RUSTFLAGS` in the environment overrides both, so include `--cfg tokio_unstable`.

## Tests and fuzz targets

- Do not add production functions, methods, constructors, accessors, `Default` impls, branches, traits, or feature flags only for tests or fuzz targets (even under `#[cfg(test)]` or `pub(crate)`). Widen visibility of an existing item instead (`pub` or `pub mod` for fuzz); helpers inside `#[cfg(test)] mod tests` are test code.
- Assert on results a client or operator sees (responses, log records, exit statuses, metrics, or status lines), not internal counters, queues, or join handles. If no external path reaches a behavior, test its pure logic in a unit test or leave it untested; delete tests of sequences production never runs.
- Unit tests live in each crate's `#[cfg(test)] mod tests` with in-memory inputs only (futures, writers, wakers, paused Tokio clocks, in-process `AF_UNIX` socketpair); no files, external sockets, child processes, signals, env vars, PHP, or copied rapira components.
- Fixture-based tests live in `crates/tests/tests/e2e/` (`--features e2e`) using `Spawn` or `Spawn::packed` (`crates/tests/tests/e2e/harness/spawn.rs`) with real PHP fixtures and `crates/tests/src/` helpers (`crates/tests/fixtures/` or `crates/tests/tests/e2e/fixtures/`). Do not add `testing.rs`, `testdata/`, harness `[dev-dependencies]` in plugin crates, or a root `tests/` directory.
- Keep `extension_loaded` skip guards and `crates/tests/fixtures/ini/shared/php.ini`. Prefer `worker` or `dispatcher` mode for new tests, rarely `classic`. Run `make test` (or `make test_unit` / `make test_e2e`) with `PHP_CONFIG` set to the PHP build.
- Fuzz targets in `crates/tests/tests/fuzz/` test parsers of client bytes and untrusted boundary inputs in process. Each target needs an oracle beyond "no panic", seeds in `seeds/<target>/`, a dictionary in `dict/<target>.dict`, and an entry in `.github/workflows/fuzz.yml` (`long` matrix). Extend or add targets when changing parsers; tolerate a known defect only with a one-line issue-link comment removed when fixed. Run each changed target for at least 60 s with its seeds and dictionary (`CONTRIBUTING.md`), and break the changed code on purpose to verify the target fails before committing.
