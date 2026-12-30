# Changelog

## [0.13.0](https://github.com/rapira-rs/rapira/compare/v0.12.0...v0.13.0) (2026-12-30)


### ⚠ BREAKING CHANGES

* **server:** remove server.pidfile

### Features

* **core:** size Tokio runtime for Temporal and OTel and refactor server startup ([d53df2e](https://github.com/rapira-rs/rapira/commit/d53df2e588bee8e2aa9f0be0ee99d94e2d1aad21))
* **http:** add experimental HTTP/3 over QUIC support ([d900a42](https://github.com/rapira-rs/rapira/commit/d900a4274eaffe867f4b11f5e740905f90ce65c0))
* **http:** add experimental HTTP/3 over QUIC support ([11ddbec](https://github.com/rapira-rs/rapira/commit/11ddbece92611198ad495a660c7de9b378565f79))
* **http:** add HTTP/2 support with direct h2 driver ([8b938bb](https://github.com/rapira-rs/rapira/commit/8b938bb1828c15954565412366dd9f6c23cf8d01))
* **http:** add HTTP/2 support with direct h2 driver ([fd73a1f](https://github.com/rapira-rs/rapira/commit/fd73a1f65d5f18122fecb3fc64bcda1228966cb0))
* **server:** remove server.pidfile ([d4740d4](https://github.com/rapira-rs/rapira/commit/d4740d478df27153bd4d011b10cac7477b238110))
* **tls:** add shared TLS core and Rapira\Tls SAPI builder ([2eb2bd4](https://github.com/rapira-rs/rapira/commit/2eb2bd4af061adee59045243fcc61129b28c3bd7))
* **tls:** add shared TLS core and Rapira\Tls SAPI builder ([bc67c66](https://github.com/rapira-rs/rapira/commit/bc67c66eb697945370ce15b878897d267a254902))
* **tls:** add TLS and mTLS support to HTTP and gRPC listeners ([24e7bce](https://github.com/rapira-rs/rapira/commit/24e7bce2914b302e17741f53a63cbfdae8133ed7))
* **tls:** add TLS and mTLS support to HTTP and gRPC listeners ([023da98](https://github.com/rapira-rs/rapira/commit/023da9881d98ef2b3464e433dfb230f59d03bef5))
* **tls:** widen TlsInfo and Rapira\Tls cipher to nullable ([145c1cc](https://github.com/rapira-rs/rapira/commit/145c1ccf90bbd386338639dd14936a78bbc78f6b))
* **tls:** widen TlsInfo and Rapira\Tls cipher to nullable ([9ddfc51](https://github.com/rapira-rs/rapira/commit/9ddfc517c5bfe6aeb13cb51a33332f86ba2bec1c))


### Bug Fixes

* avoid split CLI stderr writes and complete SAFETY comments ([19f6869](https://github.com/rapira-rs/rapira/commit/19f68693eacdfe301c6df05d5f2525fd83de68fb))
* **bundle:** clean read-only staging directories on drop and deduplicate resolve_inner ([f071cbd](https://github.com/rapira-rs/rapira/commit/f071cbdf8b4af9da313ccca5db51f187d07c258a))
* **bundle:** require an absolute cwd to join relative open_basedir paths ([bcab18b](https://github.com/rapira-rs/rapira/commit/bcab18b5996a7b6b2bf617e7bc6f8813af109f9c))
* **ci:** fail bench-dispatch on non-404/422 tag lookup errors ([a8b6979](https://github.com/rapira-rs/rapira/commit/a8b69790de9b0ceb6a6726c5d7ac4550e15a9dc2))
* **ci:** handle Nightly workflow_run, draft 404, and reuse fetch-pgo.py ([b2d279e](https://github.com/rapira-rs/rapira/commit/b2d279e9cecc6eff6ffcc8673787f7d4b8a429fa))
* **ci:** pipe gh api slurp to jq and wrap PGO index fetch errors ([b681fb7](https://github.com/rapira-rs/rapira/commit/b681fb7a5f0f79919b3aa860485a13fce2e8dcaf))
* **ci:** reject non-object JSON in fetch_index ([6aaf9e1](https://github.com/rapira-rs/rapira/commit/6aaf9e134ad0255c887ccd36434abbc4272a5f17))
* **compress:** bound zstd pool memory and simplify flush loop ([ca9e5db](https://github.com/rapira-rs/rapira/commit/ca9e5db7405375222f6ebbc7bd7cc0021a3dfe35))
* **core,sapi,vfs:** resolve soundness, memory safety, security, and CLI defects ([259250b](https://github.com/rapira-rs/rapira/commit/259250b2cf59221c78d7bb399c226f6e5ed9011b))
* **core:** enable mimalloc no_thp, declare tokio features, and reject FIFO entrypoints ([0da3169](https://github.com/rapira-rs/rapira/commit/0da31694dd3c8193437482a309c6f2ec106bfdcd))
* **docker:** address review findings for rustup install and workflow ([e689e35](https://github.com/rapira-rs/rapira/commit/e689e3511ce078684786ed77763ec4755d8c093c))
* **grpc-auth:** match exact health methods and reject empty bearer tokens ([3212261](https://github.com/rapira-rs/rapira/commit/32122612cd26b28eb9cc83494f7639cc607e2259))
* **grpc,otel:** bound descriptor download timeouts, tighten redirect check, and name pick_env result ([c24c5af](https://github.com/rapira-rs/rapira/commit/c24c5af41a9e227871c1e203d6a999d91742d9af))
* **grpc:** charge Any BTreeMap leaf and Vec initial capacity in JSON budget ([123e99a](https://github.com/rapira-rs/rapira/commit/123e99aca4a3aac557aec3def4ab092579791f2a))
* **grpc:** finish streaming spans on terminal frames and simplify CallSlot ([32a4842](https://github.com/rapira-rs/rapira/commit/32a48428f1997722a0a032d2b48e029d5dfe41d8))
* **http:** address HTTP/2 rev 2 review findings ([c325e29](https://github.com/rapira-rs/rapira/commit/c325e292338e611df3d0f79ed64cb4adc7cc3cf6))
* **http:** address HTTP/2 rev 3 review findings ([5d99eaf](https://github.com/rapira-rs/rapira/commit/5d99eaf2442146192370ebe9bf4acbdba37a122f))
* **http:** address HTTP/2 review findings ([3777e34](https://github.com/rapira-rs/rapira/commit/3777e34b063d9068722c5c4658a62e32c1753abb))
* **http:** address HTTP/3 review findings ([adf9580](https://github.com/rapira-rs/rapira/commit/adf9580ffe82d6d7c787c0a5584e5b4a21f042d7))
* **http:** address HTTP/3 revision 2 review findings ([ba5ed07](https://github.com/rapira-rs/rapira/commit/ba5ed07aea18fdf67f72e62a67dbefdde60bf7e0))
* **http:** address HTTP/3 revision 3 review findings ([321c2fc](https://github.com/rapira-rs/rapira/commit/321c2fcd8db6571fdf33a6a85a2a41a693364be1))
* **http:** address HTTP/3 revision 4 review findings ([1af8390](https://github.com/rapira-rs/rapira/commit/1af839012e848470ddfaec4d2e3390d7b37f1674))
* **http:** discard aborted spool buffers, offload post-file flush, and restore RawBodyBuf push ([c798faf](https://github.com/rapira-rs/rapira/commit/c798fafb540154c5d868afbea54758113e616f99))
* **http:** signal drain before logging and read passive EOF in idle drain test ([06e57b1](https://github.com/rapira-rs/rapira/commit/06e57b10b8a15ca2849fee72aca82aaba670fa5e))
* **kv:** bound cluster clear concurrency and rotate sentinel waves ([d769bdb](https://github.com/rapira-rs/rapira/commit/d769bdbc582d0b3662e15efb458600447d00cd0b))
* **kv:** box ConnectionInfo in SentinelLookupResult for clippy ([c2640bc](https://github.com/rapira-rs/rapira/commit/c2640bc70f8bd70c599e781defcd34ab559730e7))
* **kv:** coordinate memory sweeps with a three-state atomic flag ([b6e7761](https://github.com/rapira-rs/rapira/commit/b6e7761e152372c959facc2b590d1827f3f67399))
* **kv:** parallelize Sentinel ROLE checks and bound Redis batch concurrency ([0897dc1](https://github.com/rapira-rs/rapira/commit/0897dc166b8eaa75e58fa6d1332688597b1796ae))
* **kv:** poll Redis Sentinel lookups unordered during primary resolution ([09717af](https://github.com/rapira-rs/rapira/commit/09717af3b35a7405819bd1f07f7ce04449f7dcb6))
* **sapi,grpc:** wrap all streaming and response-seal FFI calls in deferred timer scopes ([d2f9d51](https://github.com/rapira-rs/rapira/commit/d2f9d51d739b39170f431cc78ce54b933437e2d7))
* **sapi,vfs:** preserve bailout timers and remove check_open_basedir wrapper ([4e28db5](https://github.com/rapira-rs/rapira/commit/4e28db5ef6e1f9a1ce864d15eaaed0ec6c219c94))
* **sapi:** bound bracket scans and allow dot-slash host globs ([8d1445d](https://github.com/rapira-rs/rapira/commit/8d1445d393eaa776b7a9e6a66c21c560b5869f0b))
* **sapi:** defer timer resume to C, align CLI signals and env, and fix teardown safety ([311c24e](https://github.com/rapira-rs/rapira/commit/311c24e6e52d09b958b4252e30df3f4eb5a53ee4))
* **sapi:** exclude cancelled units from active count and defer compaction ([0033c11](https://github.com/rapira-rs/rapira/commit/0033c11b0c5b60fe7212084863328229185e4f2e))
* **sapi:** fix log normalization, env and HTTP FFI guards, and watchdog drain ([cc0f756](https://github.com/rapira-rs/rapira/commit/cc0f756352e581d97310d7f9ef0fcbea40a1b4af))
* **sapi:** pin logged throwable chains, restore timer scopes, and simplify FFI shells ([2187d1e](https://github.com/rapira-rs/rapira/commit/2187d1ecfbda0eb94e9a55c146620f7daeba5117))
* simplify CLI stderr logging and complete cli SAFETY comment ([7b30bf8](https://github.com/rapira-rs/rapira/commit/7b30bf8a464a9bef1e007b05afed38d247977f12))
* **static:** compact evicted cache slots, avoid hot hit writes, and simplify path API ([4f2de69](https://github.com/rapira-rs/rapira/commit/4f2de6915f0c7520c39972ad0431eac7916aae13))
* **tls:** address review findings in HTTP and gRPC TLS listeners ([339a706](https://github.com/rapira-rs/rapira/commit/339a7061f889298fc173e6b66661ba74fbb81176))
* **tls:** address review findings in shared TLS core ([e0044bc](https://github.com/rapira-rs/rapira/commit/e0044bcf82891ce4e1611ad064b8384557b45fef))
* **tls:** disable stateful session cache and tighten TLS tests ([4526a75](https://github.com/rapira-rs/rapira/commit/4526a75bfed0f40a8a97b222008924ccb493324a))
* **vfs:** bound bracket-hidden GLOB_BRACE bombs with AM-GM upper limit ([58248ce](https://github.com/rapira-rs/rapira/commit/58248ced9ffbd97fd977a7601f4b2127ac43463b))
* **vfs:** bound glob brace expansion, normalize root checks, and fast-path host wildcards ([9cb65cb](https://github.com/rapira-rs/rapira/commit/9cb65cbc78b0e4317f49b299a0f6215877afef4e))
* **vfs:** close glob bracket brace bypasses and fast-path host paths ([2780162](https://github.com/rapira-rs/rapira/commit/278016269d9099b1e5124fe23b7a5e3a70c6282d))
* **vfs:** confine literal symlink paths and optimize byte-slice lookups ([8ef1e95](https://github.com/rapira-rs/rapira/commit/8ef1e95fbfd004a915ac0868bb26d01b5f5a18e6))
* **vfs:** confine missing-parent /app writes and fix OPcache opened_path and exception handling ([2416765](https://github.com/rapira-rs/rapira/commit/24167654df4f896d7febe4d9f83147b655de7931))
* **vfs:** confine non-UTF-8 paths to mount, reuse persistent streams, and keep symlink URLs literal ([12185a0](https://github.com/rapira-rs/rapira/commit/12185a08e3c744177bd9cdba1706ec890d1ef055))
* **vfs:** isolate OPcache misses, check open_basedir exits, and fast-path host lookups ([317ef01](https://github.com/rapira-rs/rapira/commit/317ef01c4dc8341435da336198c611c1a5817164))


### Performance Improvements

* **http-mw:** offload stream compression, pool zstd contexts, and improve static cache ([d7be789](https://github.com/rapira-rs/rapira/commit/d7be7899c4e90198b45cf4f57a8f8ecb2dc121e2))
* **http:** replace per-connection drain watch with shard-local signal ([649b303](https://github.com/rapira-rs/rapira/commit/649b303e96ac20bac3648dbf46a08ad0b5d9cb38))
* **kv:** remove primary_hint from ClusterLease ([74550e0](https://github.com/rapira-rs/rapira/commit/74550e08da612ac01753983aa1e7d854f8119181))
* limit bundle optimize(size) to offline packing ([1dc79c3](https://github.com/rapira-rs/rapira/commit/1dc79c377caaa206c0e8f9dd4449df98a061ca4c))
* optimize cold bundle functions for size ([e4e649a](https://github.com/rapira-rs/rapira/commit/e4e649a79069bb685d527d54c28ec9a0fee0e7aa))
* **sapi:** remove slots_avail, use atomic watchdog deadline, and unify activeCount ([27ed293](https://github.com/rapira-rs/rapira/commit/27ed2933c70d0e32caf68478a693db94ff829967))
* **static:** avoid duplicate cache lookup and atomic swap during eviction ([7559caa](https://github.com/rapira-rs/rapira/commit/7559caa95f1e0a5fb9aaa819b14781469afd2141))
* **vfs:** cache root identity and widen plain host glob fast path ([314320d](https://github.com/rapira-rs/rapira/commit/314320d5d0af323737b342159c31edbaa7d09204))
* **vfs:** fast-path plain relative and brace host globs ([cce5a0c](https://github.com/rapira-rs/rapira/commit/cce5a0cafdefb0bfd8eec299d8373fc53b84770a))

## [0.12.0](https://github.com/rapira-rs/rapira/compare/v0.11.0...v0.12.0) (2026-12-21)

### 🎯 Core

- ✨ **Built-in PHP CLI Subcommand (`rapira php`)**: Added `rapira php [-c PATH] [-n] [-d KEY=VAL] <SCRIPT> [ARGS...]` to run standalone CLI scripts in classic mode with `PHP_SAPI === "cli"` and standard CLI INI defaults without exposing server plugins, FR [#374](https://github.com/rapira-rs/rapira/issues/374), [#427](https://github.com/rapira-rs/rapira/pull/427), [#430](https://github.com/rapira-rs/rapira/pull/430).
- 🐛 **Startup `RLIMIT_NOFILE` Raise and `EMFILE` Logging**: Raised the soft file descriptor limit up to `min(rlim_max, 524288)` on Unix startup without lowering higher limits, and logged accept `EMFILE`/`ENFILE` exhaustion at `error` level with 5-second rate limiting and 100 ms backoff, BUG [#472](https://github.com/rapira-rs/rapira/issues/472) (thanks @klsoft-web), [#473](https://github.com/rapira-rs/rapira/pull/473).
- 🐛 **Pidfiles, Unix Sockets, SAPI Input Ownership, and Packed VFS**: Claimed pidfiles with locks and serialized Unix socket startup so a second instance cannot unlink an active socket, gave each `php://input` stream its own cursor and SAPI lifetime reference, aligned `/app` VFS path and `glob()` ordering with PHP, avoided `php_strlcat` in VFS `glob()` so Rocky Linux 9 dynamic binaries load on glibc 2.38+ `libphp.so`, and handled PHP 8.7 `E_UNWIND` fatal errors cleanly, [#440](https://github.com/rapira-rs/rapira/pull/440), [#441](https://github.com/rapira-rs/rapira/pull/441), [#444](https://github.com/rapira-rs/rapira/pull/444), [#450](https://github.com/rapira-rs/rapira/pull/450), [#458](https://github.com/rapira-rs/rapira/pull/458), [#470](https://github.com/rapira-rs/rapira/pull/470).
- ⚡ **Packed Bundle and SAPI Hot Paths**: Reduced packed archive copies and peak memory during `rapira pack`, cached `filter` and `imap` module pointers after PHP startup, and kept worker queue ownership local to each worker, [#451](https://github.com/rapira-rs/rapira/pull/451), [#454](https://github.com/rapira-rs/rapira/pull/454).

### 📦 `kv` plugin

- ✨ **Client Plugin Host API, `Rapira\Future`, and KV Plugin**: Added host-backed client plugin support, the shared `\Rapira\Future` handle (`isComplete()` and `await()`), and the `[kv.<name>]` key-value plugin (`\Rapira\Kv\get_client()`) with in-memory (`driver = "memory"`) and Redis/Valkey (`driver = "redis"`, standalone, Cluster, and Sentinel topologies) drivers across Classic, Worker, and Dispatcher modes, FR [#365](https://github.com/rapira-rs/rapira/issues/365), [#467](https://github.com/rapira-rs/rapira/pull/467), [#468](https://github.com/rapira-rs/rapira/pull/468).
- ✨ **Per-Handle KV Timeouts (`KvStorage::withTimeout()`)**: Added `KvStorage::withTimeout(?int $timeout)` (microseconds; `null` restores the configured timeout) to bound KV operations from invocation across connect, reconnect, and response, with multi-seed Redis Cluster validation and parallel full-seed connection recovery, FR [#477](https://github.com/rapira-rs/rapira/issues/477), [#478](https://github.com/rapira-rs/rapira/pull/478), [#479](https://github.com/rapira-rs/rapira/pull/479).

### 📦 `http` plugin

- ✨ **Streaming Output on `flush()`**: Streamed HTTP responses chunk by chunk on `\flush()` in Classic and Worker modes with 64 KiB write coalescing, `Content-Length` enforcement, and client-disconnect abort handling while keeping the zero-copy fast path for non-flushed responses, FR [#428](https://github.com/rapira-rs/rapira/issues/428) (thanks @roxblnfk), [#465](https://github.com/rapira-rs/rapira/pull/465).
- 🐛 **Uploads, Multipart Validation, and I/O Thread Failures**: Kept upload spool files alive until Dispatcher finalizes the exchange, rejected repeated multipart parameters before dispatch, supported multipart offsets above 4 GiB, and reported HTTP I/O thread exits before joining peer threads, [#440](https://github.com/rapira-rs/rapira/pull/440), [#442](https://github.com/rapira-rs/rapira/pull/442), [#445](https://github.com/rapira-rs/rapira/pull/445), [#447](https://github.com/rapira-rs/rapira/pull/447).
- ⚡ **Multipart Batching and Request State Sharing**: Batched multipart frame parsing and file operations (`+274%` batched multipart throughput in benchmarks), simplified HTTP I/O drain tracking and span allocation, and shared request state from middleware to PHP, [#438](https://github.com/rapira-rs/rapira/pull/438), [#452](https://github.com/rapira-rs/rapira/pull/452), [#454](https://github.com/rapira-rs/rapira/pull/454).

### 📦 `static_files` middleware

- ⚡ **Direct RFC 9110 Serving and Content-Hashed ETags**: Replaced `tower-http::ServeDir` with direct RFC 9110 static file handling, content-hashed strong ETags, reusable byte-range buffers, and response selection checks before serving compressed or conditional files, [#439](https://github.com/rapira-rs/rapira/pull/439), [#446](https://github.com/rapira-rs/rapira/pull/446), [#454](https://github.com/rapira-rs/rapira/pull/454).

### 📦 `grpc` plugin

- 🐛 **Message Limits and Response Deadlines**: Allowed the 5-byte gRPC frame prefix while keeping the 4 MiB decompressed message limit, enforced deadlines through response encoding, and hardened gRPC call handling, [#440](https://github.com/rapira-rs/rapira/pull/440), [#448](https://github.com/rapira-rs/rapira/pull/448).

### 📊 Observability

- 🐛 **Span Export Shutdown Flush and `aws-lc-rs` TLS**: Finished pending OpenTelemetry span exports within the stop deadline before server shutdown and switched `rustls` TLS from `ring` to `aws-lc-rs`, [#424](https://github.com/rapira-rs/rapira/pull/424), [#449](https://github.com/rapira-rs/rapira/pull/449).

### 📦 Packages and Docker Images

- ⚡ **Linux PGO Release Binaries and Docker Images**: Built Linux `x86_64` and `arm64` release binaries (dynamic and static) and Debian Trixie/Distroless Docker images with native Profile-Guided Optimization (`+1.3%` to `+7.2%` throughput and `-4.4%` binary size on Linux `x86_64` benchmarks), [#426](https://github.com/rapira-rs/rapira/issues/426), [#457](https://github.com/rapira-rs/rapira/pull/457), [#459](https://github.com/rapira-rs/rapira/pull/459), [#460](https://github.com/rapira-rs/rapira/pull/460), [#461](https://github.com/rapira-rs/rapira/pull/461).
- ✨ **Alpine musl Images, Docker Bake, and SLSA Provenance**: Added multi-arch (`amd64` and `arm64`) Alpine musl Docker images (`php8.4-alpine`, `php8.5-alpine`, `php8.6-alpine`) alongside Debian Trixie and Distroless via Docker Bake, with signed SLSA v1.0 provenance attestations pushed to GHCR, FR [#456](https://github.com/rapira-rs/rapira/issues/456), [#462](https://github.com/rapira-rs/rapira/pull/462), [#463](https://github.com/rapira-rs/rapira/pull/463), [#464](https://github.com/rapira-rs/rapira/pull/464).

## [0.11.0](https://github.com/rapira-rs/rapira/compare/v0.10.0...v0.11.0) (2026-12-07)

### ⚠️ Breaking Changes

- 🧹 **ZTS PHP Required (NTS Removed)**: Removed non-thread-safe (NTS) PHP support, single-worker fallback paths, and NTS build targets. Self-hosted builds must link ZTS PHP (`--enable-zts --disable-zend-signals`) and reject NTS headers at build time, [#414](https://github.com/rapira-rs/rapira/issues/414), [#416](https://github.com/rapira-rs/rapira/pull/416).
- 🧹 **mbregex and Oniguruma Removed**: Built `mbstring` with `--disable-mbregex` and dropped Oniguruma across Linux and macOS release archives, PHP build flags, and PHP 8.6 Docker images. Replace `mb_ereg*()` and `mb_split()` calls with PCRE functions using the `/u` modifier on UTF-8 input, [#423](https://github.com/rapira-rs/rapira/pull/423).
- 🧹 **C23 and libclang 18 Build Toolchain**: Compiled C SAPI sources and Bindgen headers with `-std=gnu23`. Building from source on Linux now requires GCC 14 or newer (or Clang 18 or newer) and `libclang` 18 or newer, [#423](https://github.com/rapira-rs/rapira/pull/423).

### 🎯 Core

- ✨ **Concurrent Dispatcher Units with PHP Fibers**: Allowed each HTTP and gRPC dispatcher worker thread to hold up to 128 unsettled units concurrently through `tryReceive()` and `receive()` so PHP Fibers can multiplex I/O-bound work. Added per-unit body budget leases, idle peer burst spreading, timeout and watchdog extension across open units, and leaked Fiber C-stack cleanup during unclean shutdown, FR [#364](https://github.com/rapira-rs/rapira/issues/364), [#413](https://github.com/rapira-rs/rapira/pull/413).
- 🐛 **VFS `open_basedir`, Unix Socket Permissions, and SAPI Stability**: Resolved dangling symlinks before `open_basedir` checks and enforced `open_basedir` before missing-file errors in `/app` VFS openers. Applied Unix socket permissions before `listen()`, yielded queued units to idle workers during blocking busy receives, stopped timed-out response writes early, and fixed a temporary zval leak when flattening `Throwable::previous`, [#421](https://github.com/rapira-rs/rapira/pull/421).
- ⚡ **SAPI and Bundle Hot Paths**: Skipped object store scans in `Rapira\get_objects()` when no filter class is loaded, reduced CGI header allocations, hashed packed bundle manifests once, and enforced payload size limits while packing directories, [#421](https://github.com/rapira-rs/rapira/pull/421).

### 📊 Observability

- ✨ **Native OpenTelemetry OTLP Tracing**: Added built-in OpenTelemetry trace export configured via `[otel]` or standard `OTEL_*` environment variables over OTLP `http/protobuf`, `http/json`, and `grpc` (with TLS automatically disabled on `unix:` socket endpoints) using a shared non-blocking `BatchSpanProcessor` and bounded shutdown flush, FR [#53](https://github.com/rapira-rs/rapira/issues/53) (thanks @rauanmayemir), [#417](https://github.com/rapira-rs/rapira/pull/417), [#422](https://github.com/rapira-rs/rapira/pull/422).
- ✨ **HTTP and gRPC Server Spans**: Added host server spans for HTTP, gRPC, gRPC-Web, and ConnectRPC dispatches with W3C `traceparent` extraction and replacement into PHP requests while preserving client `tracestate` and `baggage`, [#419](https://github.com/rapira-rs/rapira/pull/419).
- ✨ **PHP OpenTelemetry API and Drop Metric**: Added `Rapira\OpenTelemetry\export_span()` and value types (`Scope`, `Trace\Span`, `Event`, `Link`, `Status`, `SpanKind`, `StatusCode`) to export spans through the host `BatchSpanProcessor`, plus `rapira_otel_spans_dropped_total` on `/metrics` when OpenTelemetry is enabled, [#418](https://github.com/rapira-rs/rapira/pull/418).
- ⚡ **Tracing Hot Path**: Formatted W3C `traceparent` headers on the stack, normalized PHP span attribute arrays in one pass, used static header lookups, and waited for a free batch queue slot during shutdown flush, [#421](https://github.com/rapira-rs/rapira/pull/421), [#422](https://github.com/rapira-rs/rapira/pull/422).

### 📦 `http` plugin

- ⚡ **Dispatcher, `sendFile`, and OTel Overhead Reduction**: Released request buffers and metadata immediately after PHP reads them, reduced dispatcher small-body and `writeHead()` allocations, validated trailers in place, moved `sendFile()` pooled buffer acquisition and `pread` off the async runtime thread, and cached connection peer and `Host` span attributes, [#413](https://github.com/rapira-rs/rapira/pull/413), [#421](https://github.com/rapira-rs/rapira/pull/421).

### 📦 `grpc` plugin

- 🐛 **Connect JSON Float Precision and Decode Limits**: Enabled exact `serde_json` float round-tripping so 17-digit doubles and `FLT_MAX` transcode cleanly, and bounded Connect JSON decoding to 32 MiB per field and recursion depth 100 in one streaming pass, BUG [#167](https://github.com/rapira-rs/rapira/issues/167), BUG [#177](https://github.com/rapira-rs/rapira/issues/177), [#391](https://github.com/rapira-rs/rapira/pull/391).
- 🐛 **ErrorDetail Reflection Guard and Concurrent Stream Safety**: Blocked `ReflectionClass::newInstanceWithoutConstructor()` on `ErrorDetail` and guarded `ServerStreamingCall::respond()` against generators already running on another Fiber, [#413](https://github.com/rapira-rs/rapira/pull/413), [#421](https://github.com/rapira-rs/rapira/pull/421).
- ⚡ **Route and Request Memory Optimizations**: Released gRPC request message buffers immediately after memoization and cached route keys and server IP addresses across calls, [#413](https://github.com/rapira-rs/rapira/pull/413), [#421](https://github.com/rapira-rs/rapira/pull/421).

### 📦 `static_files` middleware

- ⚡ **Miss-Path Throughput**: Checked file metadata before canonicalizing paths, skipped write locks on cache misses, rejected trailing-slash requests early, and cached the canonical static root by inode identity and TTL, [#415](https://github.com/rapira-rs/rapira/pull/415).

## [0.10.0](https://github.com/rapira-rs/rapira/compare/v0.9.2...v0.10.0) (2026-12-03)

### ⚠️ Breaking Changes

- 🧹 **Single-Process ZTS Worker Threads**: Replaced forked NTS worker processes with ZTS PHP worker threads in one server process. Release packages and container images now ship ZTS PHP. Self-hosted builds that run more than one worker or more than one pool must link ZTS PHP (`--enable-zts --disable-zend-signals`); NTS builds allow one pool and clamp `workers` to `1`. Running more than one worker with OPcache enabled requires PHP 8.4.29, 8.5.14, 8.6.1, or later, [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🧹 **Server and Pool Configuration**: Renamed `[supervisor]` to `[server]`, `process_control_timeout_secs` to `stop_timeout_secs`, and `[<plugin>.pool].processes` to `workers`. Removed `[<plugin>.pool].max_memory_mb` and `[http].io_threads`. Update `rapira.toml` because unknown keys fail startup, [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🧹 **Relative Unix Socket Paths**: Relative `unix:` listen paths in `[http]`, `[grpc]`, and `[observability]` now resolve against the directory of `rapira.toml` instead of the current working directory. Update relative paths or use absolute socket paths, [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🧹 **Observability Metrics**: Removed `rapira_worker_exits_total`, `rapira_worker_rss_bytes`, and `rapira_worker_pss_bytes` because workers run as threads in one process. Remove these series from Prometheus dashboards and alerts, [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🧹 **Docker Images and Bundled Extensions**: `ghcr.io/rapira-rs/rapira:php8.x` is now a complete Debian Trixie image with ZTS PHP instead of a `scratch` payload for `COPY --from`. Removed the `redis` extension because it is unsafe under ZTS PHP. Update Dockerfiles to base on `ghcr.io/rapira-rs/rapira:php8.x` or `:php8.x-distroless`, [#321](https://github.com/rapira-rs/rapira/pull/321), [#334](https://github.com/rapira-rs/rapira/pull/334), [#346](https://github.com/rapira-rs/rapira/pull/346).
- 🧹 **gRPC Response Metadata Ownership**: `$call->getResponseMetadata()` now returns the call object itself (`UnaryCall` or `ServerStreamingCall`). Do not keep a reference to the returned object after finalizing the call, [#275](https://github.com/rapira-rs/rapira/pull/275).
- 🧹 **HTTP Content-Length Validation**: `Exchange::writeHead()` now throws `\ValueError` when `content-length` repeats or is not a non-negative integer, [#355](https://github.com/rapira-rs/rapira/pull/355).

### 🎯 Core

- ✨ **Pool Environment Variables**: Added `[http.pool.env]` and `[grpc.pool.env]` tables with thread-local `putenv()` isolation. Pool variables populate `$_SERVER`, `$_ENV`, `getenv()`, and `${NAME}` in `php.ini`, [#300](https://github.com/rapira-rs/rapira/pull/300), [#334](https://github.com/rapira-rs/rapira/pull/334).
- ✨ **Execution Timer Clock**: Added `[<plugin>.pool].execution_clock` with `"wall"` (default) and `"cpu"` modes. `"cpu"` measures per-thread CPU time on Linux ZTS builds so I/O waits do not consume `max_execution_time`, [#336](https://github.com/rapira-rs/rapira/pull/336).
- ✨ **Boot Failure Backoff**: Added `[<plugin>.pool].max_boot_failures` (default `5`, `0` disables the limit). Failed worker boots back off from 500 ms to 5 s and stop the server with exit code `70` if reached before the pool serves a request, [#299](https://github.com/rapira-rs/rapira/pull/299).
- ✨ **Object Inspection API**: Added `\Rapira\count_objects()` and `\Rapira\get_objects(array $classes = [])` to inspect live PHP objects without creating strong references, [#305](https://github.com/rapira-rs/rapira/pull/305).
- ✨ **Request Watchdog**: Reserved `SIGRTMAX` for the per-request watchdog and exited with code `124` only when every worker in a pool remains blocked past the five-second grace period, [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🐛 **Reloads and OPcache**: Coordinated `opcache_reset()` across worker threads on `SIGHUP`/`SIGUSR2`, resolved symlinked deployment entrypoints per app instance, and handled OPcache scheduled restarts without killing workers, [#288](https://github.com/rapira-rs/rapira/pull/288), [#289](https://github.com/rapira-rs/rapira/pull/289), [#290](https://github.com/rapira-rs/rapira/pull/290), [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🐛 **Session and Shutdown Handling**: Saved active PHP sessions before sending responses, reported uncaught exceptions from `register_shutdown_function()` in worker mode, entered the entrypoint directory per worker thread, and reported the loaded `libphp` version in `X-Powered-By`, [#286](https://github.com/rapira-rs/rapira/pull/286), [#287](https://github.com/rapira-rs/rapira/pull/287), [#296](https://github.com/rapira-rs/rapira/pull/296), [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🐛 **PHP 8.6 and 8.7 Compatibility**: Added support for PHP 8.6 and tracked `php-src` master changes, including zero-copy POST bodies via `pre_request_init`, [#322](https://github.com/rapira-rs/rapira/pull/322), [#343](https://github.com/rapira-rs/rapira/pull/343), [#355](https://github.com/rapira-rs/rapira/pull/355).
- ⚡ **Worker Scheduling and Boot**: Woke the most recently parked worker first for queued work and cached constant `$_SERVER` entries once per worker, [#303](https://github.com/rapira-rs/rapira/pull/303), [#334](https://github.com/rapira-rs/rapira/pull/334).

### 📦 `rapira pack` and VFS

- ✨ **Application Packing**: Added `rapira pack <APP_DIR> -o <PATH>` to embed a PHP application, `rapira.toml`, and optional `--php-ini` into a 64-bit ELF or Mach-O `rapira` executable with zstd compression and SHA-256 verification, [#351](https://github.com/rapira-rs/rapira/pull/351).
- ✨ **In-Memory `/app` VFS**: Packed executables on PHP 8.5+ mount the application read-only at `/app` in memory, supporting PHP stream wrappers, `stat`, `glob`, `SplFileInfo`/`SplFileObject`, `opcache.preload`, `open_basedir`, `StaticFiles`, `Exchange::sendFile()`, and gRPC schema/token files, [#351](https://github.com/rapira-rs/rapira/pull/351), [#355](https://github.com/rapira-rs/rapira/pull/355).
- ✨ **Extract Directory Mode**: Added `--extract-dir <DIR>` and `RAPIRA_EXTRACT_DIR` to extract a packed bundle atomically to disk for PHP 8.4 or disk-backed deployments, [#351](https://github.com/rapira-rs/rapira/pull/351).
- ⚡ **VFS Performance**: Dropped the compressed bundle before serving, eliminated per-lookup allocations in `Vfs::lookup` and `Vfs::glob`, and mixed the bundle digest into `zend_system_id` for `opcache.file_cache`, [#351](https://github.com/rapira-rs/rapira/pull/351).

### 📦 `http` plugin

- ✨ **HTTP Middleware and Compression**: Added a shared HTTP middleware interface and built-in `compress` middleware (`middleware = ["compress"]` and `[http.compress]`) supporting `zstd` and `gzip` content negotiation, [#334](https://github.com/rapira-rs/rapira/pull/334).
- ⚡ **Sharded I/O and Streaming Bodies**: Replaced multi-process accept loops with dedicated single-threaded `LocalSet` I/O shards, streamed multipart parsing and raw `php://input` bodies directly from transport chunks, and wrote large `writeBody()` chunks in place, [#271](https://github.com/rapira-rs/rapira/pull/271), [#272](https://github.com/rapira-rs/rapira/pull/272), [#274](https://github.com/rapira-rs/rapira/pull/274), [#334](https://github.com/rapira-rs/rapira/pull/334).
- 🐛 **Spool, Sendfile, and Connection Hardening**: Cleaned stale upload spool directories on startup, isolated `/app` VFS and host `sendFile()` roots, skipped queued classic units when clients disconnect, enforced Host/body limits, and hardened connection draining, [#260](https://github.com/rapira-rs/rapira/pull/260), [#285](https://github.com/rapira-rs/rapira/pull/285), [#332](https://github.com/rapira-rs/rapira/pull/332), [#351](https://github.com/rapira-rs/rapira/pull/351), [#355](https://github.com/rapira-rs/rapira/pull/355).

### 📦 `grpc` plugin

- ✨ **Server-Streaming RPCs**: Added server-streaming support via `ServerStreamingCall::respond(\Generator)` across gRPC, binary gRPC-Web, and Connect streaming, with `MethodKind`, `HeadersAlreadyCommittedError`, cancellation via `WorkDiscardedException`, and nested `respond()` protection, [#312](https://github.com/rapira-rs/rapira/pull/312), [#355](https://github.com/rapira-rs/rapira/pull/355).
- ✨ **Remote Descriptor Sets**: Loaded `[grpc].descriptor_set` from `http://` and `https://` URLs at startup with system CA verification, Basic auth redaction, proxy variables, and a 64 MiB limit, [#306](https://github.com/rapira-rs/rapira/pull/306).
- ✨ **Reserved REST Protocol Case**: Declared `Rapira\Grpc\Call\Protocol::Rest` as a reserved extension point on the protocol enum, [#304](https://github.com/rapira-rs/rapira/pull/304).
- 🐛 **Security and Deadlines**: Compared SHA-256 bearer token digests in constant time in `grpc.auth` and enforced call deadlines before accepting responses and across complete streams, [#312](https://github.com/rapira-rs/rapira/pull/312), [#355](https://github.com/rapira-rs/rapira/pull/355).

### 📦 `static_files` middleware

- 🐛 **Symlink Confinement and Rename Detection**: Confined static file symlinks to the configured root without traversing dot-prefixed or forbidden targets on both disk and `/app` VFS, and tracked inode and device IDs to detect atomic renames with identical mtime and length, [#284](https://github.com/rapira-rs/rapira/pull/284), [#355](https://github.com/rapira-rs/rapira/pull/355).
- ⚡ **Shared Cache**: Shared the file cache across the single server process with `RwLock`, dispatched the VFS backend once at construction, and matched forbidden suffixes without allocating, [#334](https://github.com/rapira-rs/rapira/pull/334), [#351](https://github.com/rapira-rs/rapira/pull/351).

### 📊 Observability

- ✨ **In-Process Observability**: Moved `/metrics`, `/livez`, and `/readyz` to a dedicated thread inside the server process and counted host-refused units in `rapira_requests_total` and `rapira_requests_failed_total`, [#334](https://github.com/rapira-rs/rapira/pull/334).

### 📦 Packages and Docker Images

- ✨ **Static Linux Binaries**: Added static single-binary Linux release archives (`-static.tar.gz`) for PHP 8.5 and PHP 8.6 (x86_64 and aarch64) linking `libphp.a`, exporting PHP symbols for `dlopen()` extensions, and probing host CA certificate bundles automatically, [#347](https://github.com/rapira-rs/rapira/pull/347), [#350](https://github.com/rapira-rs/rapira/pull/350).
- ✨ **Distroless Container Images**: Added non-root Distroless images (`php8.4-distroless`, `php8.5-distroless`, `php8.6-distroless`) built on `gcr.io/distroless/cc-debian13:nonroot`, [#346](https://github.com/rapira-rs/rapira/pull/346).
- ✨ **PHP 8.6 and Automatic Base Rebuilds**: Added PHP 8.6 release packages, tarballs, and container images, and automated image rebuilds when upstream PHP or Distroless base images update, [#321](https://github.com/rapira-rs/rapira/pull/321), [#322](https://github.com/rapira-rs/rapira/pull/322), [#346](https://github.com/rapira-rs/rapira/pull/346).
- 🐛 **Package Dependencies**: Updated RPM packages to depend on the `libssl.so.3` soname and required OpenSSL 3.3 and RHEL 9.7 glibc for PHP 8.6 packages, [#324](https://github.com/rapira-rs/rapira/pull/324), [#332](https://github.com/rapira-rs/rapira/pull/332).

## [0.9.2](https://github.com/rapira-rs/rapira/compare/v0.9.1...v0.9.2) (2026-11-01)

### ⚠️ Breaking Changes

- 🧹 **HTTP Configuration**: Removed `[http].unsafe_field_names`; configurations that contain it fail at startup. Classic and worker modes always drop header names that can conflict in the CGI variables, [#253](https://github.com/rapira-rs/rapira/pull/253).
- 🧹 **gRPC Protocol**: Removed `Rapira\Grpc\Call\Protocol::Rest`. The supported cases are `Grpc`, `GrpcWeb`, and `Connect`, [#253](https://github.com/rapira-rs/rapira/pull/253).
- 🧹 **PHP Body Memory**: Raw and URL-encoded request bodies now count toward PHP `memory_limit` in classic and worker modes. Check the limit for apps that accept large bodies, [#227](https://github.com/rapira-rs/rapira/pull/227).

### 🎯 Core

- ✨ **App Recycling**: App recycling preserves connections and queued requests at `max_requests` or on SIGHUP or SIGUSR2 to the master. Classic mode ignores these triggers, [#238](https://github.com/rapira-rs/rapira/pull/238), [#240](https://github.com/rapira-rs/rapira/pull/240).
- 🧹 **Reload Scope**: Reloads restart the apps with the current configuration and gRPC descriptors. Restart Rapira to load changed configuration or descriptor files, [#240](https://github.com/rapira-rs/rapira/pull/240).
- ✨ **Worker Memory Limits**: Added `max_memory_mb` to `[http.pool]` and `[grpc.pool]` as an RSS threshold in MiB. The master checks RSS once per second and replaces workers above the threshold after they drain, FR [#110](https://github.com/rapira-rs/rapira/issues/110).
- 🐛 **Request Failures**: PHP `max_execution_time` timeouts keep the worker process alive. In worker mode, a client disconnect ends the current request without recycling the app, [#225](https://github.com/rapira-rs/rapira/pull/225).
- 🐛 **Dispatcher Counts**: Cancelled units no longer count as active. Cancelled queued units do not consume `max_requests`, [#245](https://github.com/rapira-rs/rapira/pull/245).
- ⚡ **Request Processing**: Reduced body copies and waits, and added a budget for request bodies waiting for PHP. Idle workers release unused allocator memory after two seconds, [#226](https://github.com/rapira-rs/rapira/pull/226), [#227](https://github.com/rapira-rs/rapira/pull/227).

### 📦 `http` plugin

- ✨ **Server Identity**: Added `serverName()` and `serverPort()` to `HttpDispatcherInfo`. Both are available when the app starts, [#245](https://github.com/rapira-rs/rapira/pull/245).
- 🐛 **Connection Drain**: Stopping workers answer the next request on existing HTTP/1.1 connections with `Connection: close`, within the drain timeout, BUG [#236](https://github.com/rapira-rs/rapira/issues/236).
- 🐛 **Classic Responses**: Fixed incomplete streamed responses after `exit()` in exception handlers, including Yii2 error pages, BUG [#200](https://github.com/rapira-rs/rapira/issues/200).
- 🐛 **Uploads and File Responses**: Fixed upload spool retention, quoted multipart values, `sendFile()` length checks, and HEAD response lengths, [#226](https://github.com/rapira-rs/rapira/pull/226), [#251](https://github.com/rapira-rs/rapira/pull/251).
- ⚡ **Body and File Processing**: Multipart parsing uses a linear scan and sends bodies above 256 KiB to the blocking thread pool. `sendFile()` reads 256 KiB blocks, [#227](https://github.com/rapira-rs/rapira/pull/227), [#253](https://github.com/rapira-rs/rapira/pull/253).

### 📦 `grpc` plugin

- 🐛 **Connection Drain**: Connect and gRPC-Web calls on existing HTTP/1.1 connections receive a response before closure, within the drain timeout. HTTP/2 connections keep graceful GOAWAY, [#242](https://github.com/rapira-rs/rapira/pull/242).
- 🐛 **PHP Values**: `Status` and `Metadata` objects created without their constructors raise `ReflectionException` instead of crashing a worker, [#226](https://github.com/rapira-rs/rapira/pull/226).
- ⚡ **Response Compression**: gRPC and gRPC-Web responses use gzip only when the request used gzip. Connect responses can use gzip when the client accepts it, [#227](https://github.com/rapira-rs/rapira/pull/227).

### 📦 `static_files` middleware

- 🐛 **File Responses**: Fixed `If-Range` handling and serve the complete file for multi-range requests. Files with timestamps outside the HTTP date range remain available, [#226](https://github.com/rapira-rs/rapira/pull/226), [#251](https://github.com/rapira-rs/rapira/pull/251).

### 📦 PHP Packages

- ✨ **Sodium**: Added the Sodium extension to release builds and Docker images, FR [#220](https://github.com/rapira-rs/rapira/issues/220).
- 🐛 **Linux Archives**: Included the required shared libraries of `libphp.so`, BUG [#207](https://github.com/rapira-rs/rapira/issues/207).

## [0.9.1](https://github.com/rapira-rs/rapira/compare/v0.9.0...v0.9.1) (2026-10-07)

### 🎯 Core

- 🐛 **Work State Checks**: Fixed worker crashes after `isCancelled()` or `isFinalized()` calls in x86_64 release builds. The builds use Rust 1.98.1 until a Rust release fixes the compiler defect, BUG [#201](https://github.com/rapira-rs/rapira/issues/201) (thanks @roxblnfk).

### 📦 `http` plugin

- 🐛 **HTTP/1.1 Headers**: Responses with `Transfer-Encoding` no longer send `Content-Length`. A `close` token in any `Connection` request header closes the connection, even when a later one says `keep-alive`, [#202](https://github.com/rapira-rs/rapira/pull/202).

### 📦 PHP Packages

- 🧹 **Docker Images**: Updated the PHP base images to 8.5.11 and 8.4.26, [#202](https://github.com/rapira-rs/rapira/pull/202).
- 🧹 **macOS Archives**: The macOS archive requires macOS 26 or later. It bundles the Homebrew libraries of the `macos-latest` build runner, [#202](https://github.com/rapira-rs/rapira/pull/202).

## [0.9.0](https://github.com/rapira-rs/rapira/compare/v0.8.1...v0.9.0) (2026-10-05)

### 🎯 Core

- ✨ **Plugin Worker Pools**: Added independent worker pools under `[http.pool]` and `[grpc.pool]`, FR [#104](https://github.com/rapira-rs/rapira/issues/104).
- 🧹 **Pool Configuration**: Each pool runs a fixed `processes` count. The server command is `rapira serve <CONFIG>`, [#149](https://github.com/rapira-rs/rapira/issues/149), [#116](https://github.com/rapira-rs/rapira/pull/116).
- ✨ **Worker Boot Environment**: Added process environment values, script paths, `argv`, and `argc` to `$_SERVER` at worker and dispatcher boot, FR [#129](https://github.com/rapira-rs/rapira/issues/129) (thanks @FluffyDiscord).
- 🧹 **Plugin API**: Consolidated the PHP runtime in `rapira_sapi` and simplified the Rust plugin API. Each plugin owns its PHP classes and configuration, [#144](https://github.com/rapira-rs/rapira/pull/144), [#145](https://github.com/rapira-rs/rapira/pull/145), [#194](https://github.com/rapira-rs/rapira/pull/194).
- 🐛 **Worker Memory**: Disabled transparent huge pages on Linux to reduce worker memory use, [#151](https://github.com/rapira-rs/rapira/issues/151).
- 🐛 **Temporary Streams**: Kept retained `SplTempFileObject` streams usable across worker requests, [#111](https://github.com/rapira-rs/rapira/pull/111).
- 🐛 **Worker Lifecycle**: Workers can drain active requests after the master exits unexpectedly. The request watchdog stays active during pool reloads, [#130](https://github.com/rapira-rs/rapira/pull/130), [#116](https://github.com/rapira-rs/rapira/pull/116).

### 📦 `http` plugin

- ⚡ **Request Performance**: Reduced request copies, allocations, and system calls. On Linux, one waiting worker wakes for each new connection, [#127](https://github.com/rapira-rs/rapira/pull/127), [#130](https://github.com/rapira-rs/rapira/pull/130).
- 🧹 **Classic Working Directory**: Classic workers keep their working directory across requests, so a `chdir()` applies until the worker exits, [#127](https://github.com/rapira-rs/rapira/pull/127).
- 🐛 **Exchange Completion**: Fixed false cancellation after a complete response. Dispatchers can accept new work after client cancellation, [#113](https://github.com/rapira-rs/rapira/pull/113).

### 📦 `grpc` plugin

- ✨ **Unary RPCs**: Added PHP handlers for gRPC, binary gRPC-Web, and Connect with protobuf or JSON messages. Includes health checks and optional server reflection, FR [#132](https://github.com/rapira-rs/rapira/issues/132).
- ✨ **Authentication**: Added interceptor chains and a built-in bearer-token check before calls reach PHP, FR [#36](https://github.com/rapira-rs/rapira/issues/36).
- ✨ **HTTP/2 Keepalive**: Added `keepalive_interval_secs` and `keepalive_timeout_secs` to `[grpc]`, [#148](https://github.com/rapira-rs/rapira/pull/148).

### 📊 Observability

- ✨ **Prometheus Metrics**: Added `/metrics` for worker state, requests, queues, exits, and Linux memory use. Counters persist across worker respawns, FR [#83](https://github.com/rapira-rs/rapira/issues/83) (thanks @Zylius).
- ✨ **Health Probes**: Added `/livez` and `/readyz` for master liveness and PHP pool readiness, FR [#49](https://github.com/rapira-rs/rapira/issues/49) (thanks @rauanmayemir).
- 🧹 **Log Timestamps**: JSON logs include microseconds in `timestamp`, [#194](https://github.com/rapira-rs/rapira/pull/194).

### 📦 PHP Packages

- ✨ **Pre-built Extensions**: Added `pdo_pgsql`, `pgsql`, `bcmath`, `intl`, `igbinary`, and `redis` to release builds and Docker images, FR [#103](https://github.com/rapira-rs/rapira/issues/103) (thanks @FluffyDiscord).
- 🐛 **Release Bundles**: Included OPcache in PHP 8.4 packages and required shared libraries in macOS archives, [#117](https://github.com/rapira-rs/rapira/pull/117), [#130](https://github.com/rapira-rs/rapira/pull/130).
- 🐛 **PHP 8.7 Builds**: Fixed builds against PHP 8.7 development headers, [#156](https://github.com/rapira-rs/rapira/pull/156).

## [0.8.1](https://github.com/rapira-rs/rapira/compare/v0.8.0...v0.8.1) (2026-09-05)

### 🎯 Core

- 🐛 **Connection Distribution**: Improved distribution of new HTTP connections across workers on Linux for TCP and Unix sockets, BUG [#107](https://github.com/rapira-rs/rapira/issues/107) (thanks @FluffyDiscord).

## [0.8.0](https://github.com/rapira-rs/rapira/compare/v0.7.0...v0.8.0) (2026-09-02)

### 🎯 Core

- ✨ **Hyper HTTP Server**: Replaced the Pingora HTTP layer with a Hyper and Tower HTTP/1.1 server. Added a shared middleware interface, FR [#35](https://github.com/rapira-rs/rapira/issues/35).
- ✨ **Runtime Mode API**: Added `\Rapira\Mode` and `\Rapira\get_mode()` for Classic, Worker, and Dispatcher modes. Renamed `NotInWorkerModeError` to `NoDispatcherError`, FR [#77](https://github.com/rapira-rs/rapira/issues/77) (thanks @roxblnfk).
- ✨ **PHP Handler Lifetime**: Built one `PHPHandler` for each connection and separated per-request state, FR [#99](https://github.com/rapira-rs/rapira/issues/99).
- 🐛 **Worker Shutdown**: Stopped the per-request destructor sweep. Boot shutdown functions now run once when the worker exits. Long-lived boot objects remain usable across requests, BUG [#82](https://github.com/rapira-rs/rapira/issues/82) (thanks @Zylius).

### 📦 `static_files` middleware

- ✨ **Static File Serving**: Added configurable static file serving. File misses continue to PHP, FR [#76](https://github.com/rapira-rs/rapira/issues/76).
- ✨ **Static File Cache**: Added a per-worker memory cache with one-second revalidation, a 16 MiB capacity, and a 256 KiB limit for each file, FR [#98](https://github.com/rapira-rs/rapira/issues/98).
