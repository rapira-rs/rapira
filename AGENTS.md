## Settled, do not reopen

- Unix only. One server process runs all pools. Every pool uses ZTS PHP with one PHP interpreter per worker thread.
- Each dispatcher pool has one intake. HTTP runs connections on its own `current_thread` shard threads (`rapira-io-{i}`). Control tasks, the HTTP accept loop, gRPC, client plugins (KV, Temporal), and OpenTelemetry share the `rapira-io` or `rapira-ctrl` Tokio runtime. Observability runs on a dedicated `rapira-obs` thread.
- Run MINIT once on the main thread. Join every PHP worker before module shutdown. A recycle starts a new app instance on the same worker.
- Foreground only, no daemonize. Pidfile stays.
- Allocator is mimalloc v3, without THP.
- Choose C or Rust for each piece of host logic case by case. Compare data ownership, pointers and layouts crossing the boundary, where a PHP bailout (`longjmp`) can start, and boundary call count. Pick the smallest safe implementation. Typical fits: Rust for Rust state, crates, shared rules, parsing, protocol state, and request/response handoff; C for ZPP shells, argument checks, `longjmp` isolation, Zend macro shims, and pure-Zend glue (zval memo checks, getter copies, and value constructor property writes).
- Pre-1.0 internals and docs: no backwards compatibility for internal Rust or C APIs, no migration framing, no old-to-new tables, and no deprecation notes. Break and rebuild internals when a rule asks for it. Public PHP APIs still follow `rapira-rs/contract`.

## PHP contract and stubs

- Read [rapira-rs/contract](https://github.com/rapira-rs/contract) (local checkout at `../contract` when present) before you design or change anything PHP can see: stubs, classes, functions, exceptions, messages, or behavior.
- Follow the contract. Ask before you change it or implement anything that differs from it.
- Never edit generated `*_arginfo.h` headers by hand. Edit `*.stub.php` and regenerate with `make stubs`.

## Build and CI invariants

- CI builds PHP 8.4, 8.5, and 8.6 from official `php.net` release tarballs in `.github/actions/php-embed` (and `php-src` `master` in `.github/workflows/master.yml`). Ask the owner before adding a third-party GitHub Action, setup tool, or build dependency.
- Keep `--enable-opcache` in `.github/php-configure-flags.txt` while PHP 8.4 is supported (PHP 8.5 and later include OPcache in the engine).
- `rapira pack` (`crates/bundle` in-memory `/app` VFS) targets PHP 8.5 and later.
- `rapira_temporal` is gated behind `--features temporal` in the root crate and in `crates/tests`; default `make test` and `ci.yml` do not build or test it.
- `.cargo/config.toml` sets `--cfg tokio_unstable` and Linux `-C link-arg=-fuse-ld=mold`. Setting `RUSTFLAGS` in the environment overrides both. Include `--cfg tokio_unstable` when you set `RUSTFLAGS`.

## Tests

- Assert on results a client or operator sees (responses, log records, exit statuses, metrics, or status lines), not internal counters, queues, or join handles.
- Do not add new production functions, methods, constructors, accessors, `Default` impls, branches, traits, or feature flags only for tests, even under `#[cfg(test)]` or `pub(crate)`. Widening visibility of an existing item is allowed; helpers inside `#[cfg(test)] mod tests` are test code.
- If no external path reaches a behavior, test its pure logic in a unit test or leave it untested. Delete tests of sequences that production never runs.
- Unit tests live in each crate's `#[cfg(test)] mod tests` and use no fixtures (no files, directories, external sockets, child processes, signals, environment variables, PHP, or copied rapira components as test doubles). In-memory inputs (futures, writers, wakers, paused Tokio clocks, and an in-process `AF_UNIX` socketpair) are allowed.
- Tests that need fixtures live in `crates/tests/tests/e2e/` behind the `e2e` feature. Use `Spawn` or `Spawn::packed` in `crates/tests/tests/e2e/harness/spawn.rs` to run the real `rapira` binary, and use PHP fixtures instead of fake plugins or fake PHP.
- Reuse `crates/tests/src/` (`wire`, `grpc`, `server_log`, `metrics`, and root helpers). Keep fixtures in `crates/tests/fixtures/` or `crates/tests/tests/e2e/fixtures/`. Do not add `testing.rs`, `testdata/`, harness `[dev-dependencies]` in plugin crates, or a root `tests/` directory.
- Keep the `extension_loaded` skip guards and `crates/tests/fixtures/ini/shared/php.ini` because PHP builds differ in optional extensions.
- Do not assert that a port refuses connections after a stop because another process can bind the freed port.
- Prefer `worker` or `dispatcher` mode for new tests, rarely `classic`.
- Run `make test` for unit and e2e suites (or `make test_unit` / `make test_e2e`). Use `PHP_CONFIG` to select the PHP build.

## Fuzz targets

- The libFuzzer targets in `crates/tests/tests/fuzz/` test parsers of client bytes in process. Each target needs an oracle beyond "no panic", seeds in `seeds/<target>/`, and a dictionary in `dict/<target>.dict`.
- When you change or add code that parses client bytes or untrusted boundary inputs, extend an existing fuzz target or add a new one. Add new targets to the `long` matrix in `.github/workflows/fuzz.yml`. Add seeds and dictionary entries for new inputs.
- Call existing functions only. Widen an existing item to `pub` or its module to `pub mod` if needed; do not add functions, methods, or types for a fuzz target.
- An oracle may tolerate a known defect only with a one-line comment linking its issue. Remove that tolerance in the change that fixes the issue.
- Run each changed target for at least 60 s with its seeds and dictionary (command in `CONTRIBUTING.md`). Break the changed code on purpose and verify that the target fails before you commit.
