# Changelog

## [0.11.0](https://github.com/rapira-rs/rapira/compare/v0.10.0...v0.11.0) (2026-12-07)


### ⚠ BREAKING CHANGES

* remove NTS PHP support and require ZTS
* remove NTS PHP support and require ZTS

### Features

* **http,grpc:** add OpenTelemetry server spans and traceparent replacement ([36d63b6](https://github.com/rapira-rs/rapira/commit/36d63b6451b423ce2ba8b6a0230e79d5156535ff))
* **http,grpc:** add OpenTelemetry server spans and W3C traceparent propagation ([b1e3d9d](https://github.com/rapira-rs/rapira/commit/b1e3d9d20dfebe044181aa2addc931845ea9b356))
* **http,grpc:** add OpenTelemetry server spans and W3C traceparent propagation ([b1e3d9d](https://github.com/rapira-rs/rapira/commit/b1e3d9d20dfebe044181aa2addc931845ea9b356))
* **otel,observability,sapi:** count queue-full span drops and apply review fixes ([3de1aef](https://github.com/rapira-rs/rapira/commit/3de1aef6ee1ed71f6b550fe55a660ca6590b617f))
* **otel,sapi:** add W3C traceparent helpers and pass Otel to plugins ([32b6404](https://github.com/rapira-rs/rapira/commit/32b6404fd0de31d7b59240f20b1ae31d38187616))
* **otel:** add core OpenTelemetry crate and server lifecycle ([661124b](https://github.com/rapira-rs/rapira/commit/661124b6e37152bb165e1e07d9753ce69b3a3438))
* **otel:** add core OpenTelemetry crate and server lifecycle ([661124b](https://github.com/rapira-rs/rapira/commit/661124b6e37152bb165e1e07d9753ce69b3a3438))
* **otel:** add core OpenTelemetry crate and server lifecycle ([bc098f3](https://github.com/rapira-rs/rapira/commit/bc098f347e30f11be913d05ff429ab45b2b24722))
* **sapi,observability:** add PHP OpenTelemetry API and dropped-span metric ([3f7125f](https://github.com/rapira-rs/rapira/commit/3f7125f59882f834921114e76b21f518ce11ab1f))
* **sapi,observability:** add PHP OpenTelemetry API and dropped-span metric ([3f7125f](https://github.com/rapira-rs/rapira/commit/3f7125f59882f834921114e76b21f518ce11ab1f))
* **sapi,observability:** expose Rapira\OpenTelemetry API and drop metric ([3bf8fbc](https://github.com/rapira-rs/rapira/commit/3bf8fbc9fef84f9ec692aeb43a5bf0db49ba6ed8))
* **sapi:** add budget lease, control peek, fair busy recv, and watchdog refresh ([8a3fbb4](https://github.com/rapira-rs/rapira/commit/8a3fbb4b1d0d53e6a383ac4ec1875d22c31a3080))
* **sapi:** add timeout guards and leaked fiber stack cleanup ([698bf5a](https://github.com/rapira-rs/rapira/commit/698bf5adf5afb9ad0a15b1bc4474e6f5c603858b))
* **sapi:** allow up to 128 concurrent dispatcher units per worker ([60e4001](https://github.com/rapira-rs/rapira/commit/60e4001448027e2535daaf57e97d203b5ab2683f))
* **sapi:** allow up to 128 concurrent dispatcher units per worker ([28da836](https://github.com/rapira-rs/rapira/commit/28da8362a6ae9bfd811a16bfc065bc216dbea951))


### Bug Fixes

* **grpc:** block ReflectionClass::newInstanceWithoutConstructor on ErrorDetail ([d8ba6e9](https://github.com/rapira-rs/rapira/commit/d8ba6e95b7251fd04ce72d35773ba2cda3ea3692))
* **grpc:** enable float_roundtrip and bound Connect JSON decode memory ([9ecae4b](https://github.com/rapira-rs/rapira/commit/9ecae4be73e5d84f6e2ccf0e6ab44386bd6396ef))
* **grpc:** preserve Connect JSON float precision and bound decode memory ([eab7ffa](https://github.com/rapira-rs/rapira/commit/eab7ffaebd18b2fa8ee945f8df2dd823b6cd70d4))
* **grpc:** track per-field Connect JSON budget and recursion depth ([e881a37](https://github.com/rapira-rs/rapira/commit/e881a37a61af9261a297f740b1be76e1e778c7e1))
* **http,grpc:** release request buffers eagerly and guard concurrent streams ([9a92d1e](https://github.com/rapira-rs/rapira/commit/9a92d1eccd785e6c941e383ac6303c1e0f574b67))
* **http,grpc:** release request metadata eagerly and cover busy blocking receives ([42bf9c3](https://github.com/rapira-rs/rapira/commit/42bf9c3a5c364c2369aadf6f31b035c20e9c7633))
* **http:** preserve write timeout and write error span attribution during streaming ([70ba994](https://github.com/rapira-rs/rapira/commit/70ba994aeeee21dab270817adf498f1c5038be1b))
* **net,server:** chmod Unix socket before listen and tighten wording ([a5f5b04](https://github.com/rapira-rs/rapira/commit/a5f5b0443ad2eb2b50b9c1caeca2edcd9f94da30))
* **otel:** disable gRPC TLS for unix domain socket endpoints ([6b7406e](https://github.com/rapira-rs/rapira/commit/6b7406e292c31f2f5f9b0efa7a438f4b14caf122))
* **otel:** disable gRPC TLS for unix domain socket endpoints ([5796155](https://github.com/rapira-rs/rapira/commit/5796155d530f8b38871a33c48ed10932c903b685))
* **otel:** export unordered span timestamps as given per contract ([dbcea4c](https://github.com/rapira-rs/rapira/commit/dbcea4c2020ecb109047e973b90ae5eee6b4647b))
* **otel:** mask traceparent flags to SAMPLED and document stack formatter ([0f266bb](https://github.com/rapira-rs/rapira/commit/0f266bbd887a7f784144c4f50c5588d280e2de44))
* **otel:** match default User-Agent key in HTTP exporter ([9a030f3](https://github.com/rapira-rs/rapira/commit/9a030f3b14e7b0660b5f4179b33b79873b150437))
* **otel:** wait for a free batch queue slot during shutdown ([72fa52d](https://github.com/rapira-rs/rapira/commit/72fa52dfccda5f3a1ae5572e376b670f52a7dfa5))
* resolve whole-codebase critique findings across runtime, plugins, and tests ([f072e84](https://github.com/rapira-rs/rapira/commit/f072e842d48edd7258cee18fdcfceca29c63b724))
* resolve whole-codebase critique findings across runtime, plugins, and tests ([f072e84](https://github.com/rapira-rs/rapira/commit/f072e842d48edd7258cee18fdcfceca29c63b724))
* **sapi,tests:** harden timer refresh and fix macOS and NTS CI failures ([c7cdd96](https://github.com/rapira-rs/rapira/commit/c7cdd968250e205daa0c1a15b01d7f859f76476a))
* **sapi:** avoid hot-path retired map churn and close timer expiry races ([385a62d](https://github.com/rapira-rs/rapira/commit/385a62d499a5d05ac4a1cd49dc3a12a3afde4e3f))
* **sapi:** declare rapira_timeouts_disabled before rapira_extend_timeout ([710b54f](https://github.com/rapira-rs/rapira/commit/710b54f3243549238c532ca86b75a799cbc81cbd))
* **sapi:** enforce open_basedir before not-found errors in VFS openers ([963a93a](https://github.com/rapira-rs/rapira/commit/963a93a5d92deed2e27e20c4e267604e4e9e0f33))
* **sapi:** release temporary rv zval when flattening Throwable::previous ([0dfc192](https://github.com/rapira-rs/rapira/commit/0dfc1925cba45bec0f8357cf7e26d60d8247f87d))
* **sapi:** return early from stream::send when execution timer expired ([6e34b0d](https://github.com/rapira-rs/rapira/commit/6e34b0de110fa61b26749c836f0ff4aa280d29b4))
* **sapi:** yield queued units to idle peers during blocking busy receive ([341b9a9](https://github.com/rapira-rs/rapira/commit/341b9a90028fcb16086af4cd01d4c2296ab222c3))
* **vfs:** resolve dangling symlinks before open_basedir checks ([01da524](https://github.com/rapira-rs/rapira/commit/01da524e5f12124677eeeaebf051675ef98445b2))


### Performance Improvements

* **bundle:** hash manifest JSON once and enforce MAX_PAYLOAD_BYTES during pack_dir ([ff0225c](https://github.com/rapira-rs/rapira/commit/ff0225ca00c0274138a7a3fa3998bb3971cf7c45))
* **grpc:** reuse Arc&lt;str&gt; route keys, avoid second method lookup, and cache server IP ([3d82263](https://github.com/rapira-rs/rapira/commit/3d822637467b2d2fd79101fd676acbb052d0f4c6))
* **http:** cache connection OTel peer and Host attributes on ConnCtx ([8474ae9](https://github.com/rapira-rs/rapira/commit/8474ae94840dd3f6da2b89ad5e353bd43edc3b7b))
* **http:** intern root url.path and pre-size recording span attributes ([7cd8cdf](https://github.com/rapira-rs/rapira/commit/7cd8cdfe62c2b65b4ecadb9cf9360bf5840e0569))
* **http:** move pooled buffer acquisition and pread into spawn_blocking in ActiveFile ([4d6e062](https://github.com/rapira-rs/rapira/commit/4d6e06288c229e4bcebfec7674bcb863e1bc564b))
* **http:** parse plain Host headers without allocating Authority ([557293e](https://github.com/rapira-rs/rapira/commit/557293ef8808cbcc669f3d2d84e3756ed1d3c462))
* **http:** reduce dispatcher small-body, ResponseSlot, and writeHead allocations ([21dcf6b](https://github.com/rapira-rs/rapira/commit/21dcf6bb9105ac493a8dcd24a9895f3702f3c971))
* **http:** validate trailers in place without allocating HeaderMap ([8d42d6c](https://github.com/rapira-rs/rapira/commit/8d42d6cb2ccc67eb6eeda73ddc7af784a217d06c))
* **otel:** consume owned byte buffers and classify attribute arrays in one pass ([3f8c3fb](https://github.com/rapira-rs/rapira/commit/3f8c3fb7ff9264071e40d2076eb8f12f5daf3699))
* **otel:** format W3C traceparent on stack without propagator allocations ([b646620](https://github.com/rapira-rs/rapira/commit/b646620bd74e870e168c23d62941c0b8201db7a8))
* **otel:** use static HeaderName lookups and fast-exit in extract_parent ([55c33eb](https://github.com/rapira-rs/rapira/commit/55c33eb0fdbb0918ba9edbb4d5fa3513f5d1df99))
* **sapi:** match lowercase header names directly in ServerStrings::http_header ([a8017fc](https://github.com/rapira-rs/rapira/commit/a8017fc8bfa1f5e26ead2924a8935f12293352aa))
* **sapi:** pass known CGI header name slice without NUL scanning ([f9f0b81](https://github.com/rapira-rs/rapira/commit/f9f0b81afba0b41f73f19f95e107f1302f20271a))
* **sapi:** reuse compact_live result in Worker::receive_into ([905307b](https://github.com/rapira-rs/rapira/commit/905307b13a52a438b1664bd0c54b31bef228a670))
* **sapi:** skip empty-array ancestor allocation and pre-size OTel vectors ([bd67118](https://github.com/rapira-rs/rapira/commit/bd6711873ff3a8bdee51a618b48bf3f031d7b5e4))
* **sapi:** skip object store scan in Rapira_get_objects when no filter class is loaded ([ab522aa](https://github.com/rapira-rs/rapira/commit/ab522aa9bae6a7ff148345acc7678c663c210c81))
* **static-files:** cache canonical static root by inode identity and TTL ([deeeb00](https://github.com/rapira-rs/rapira/commit/deeeb002327fee0e294b788682c248dbcbd46d4e))
* **static-files:** check metadata before canonicalize and skip write lock on misses ([529c0c5](https://github.com/rapira-rs/rapira/commit/529c0c591dad8e4c809d8d5089b636c75c371d52))
* **static-files:** fast-reject trailing-slash URLs in StaticFiles::eligible ([8574dde](https://github.com/rapira-rs/rapira/commit/8574dde291ca85337dbe75917cfab62c17ae7d80))
* **static-files:** remove canonicalize and write lock overhead on misses ([59595da](https://github.com/rapira-rs/rapira/commit/59595daed5333c55d51f3be4ff24fe5a2b41b3ad))


### Miscellaneous Chores

* remove NTS PHP support and require ZTS ([7aa7926](https://github.com/rapira-rs/rapira/commit/7aa792684381da389705a90eaccb19a79aed8751))
* remove NTS PHP support and require ZTS ([dd8113f](https://github.com/rapira-rs/rapira/commit/dd8113fcf35e85f3cfe26fef17bf710a1a87bca5))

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
