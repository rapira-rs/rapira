# rapira_http

The http plugin of the `rapira` binary. It serves HTTP/1.1 (and optionally HTTP/2 via `[http.http2]` and experimental HTTP/3 over QUIC via `[http.http3]`) on the configured listener and answers every request from PHP. TCP listeners optionally terminate TLS and mTLS with `[http.tls]`. It has no upstream and proxies nothing.

## How it works

`Server` implements `rapira_sapi::plugin::Plugin`:

- `name()` returns `http`: the TOML table and the dispatcher name that PHP sees.
- `dispatcher()` returns the address of `rapira_http_plugin`, the C record of the dispatcher surface: the dispatcher classes and the busy error of `receive()`.
- `worker_init()` returns the function that binds the server name and port on each PHP thread before its first entrypoint.
- The crate exports `rapira_http_register_classes`. MINIT calls it after the base classes to register the `Rapira\Http` classes.
- `Server::from_settings` sets the server identity and `sendFile()` root, removes spool directories of dead server processes and binds the listener before PHP starts.
- `serve()` runs the accept loop on the control runtime and sends each new HTTP connection to the next HTTP IO thread (`rapira-io-{i}`, up to 16). Each thread runs its own single-threaded Tokio runtime with a `LocalSet`. It receives the HTTP pool's `Intake`, the stop flag and the connection drain timeout.

`PreparedListener::run` accepts connections and distributes them across the IO shards. Each request goes through head admission and the middleware chain in `intake`. `PendingIntake` reads the body (offloading multipart spooling to the blocking pool) and submits the unit to the pool: a `CgiExchange` in classic and worker modes, or an `ExchangeState` in dispatcher mode. Any available worker can serve it, including a later request on the same connection. PHP writes response handoffs (`Start::{Complete, File, Stream, Error}` and `Chunk::{Data, File, End}`), which the shard writes to the socket as they arrive.

`ExchangeState` in `src/php/mod.rs` is the dispatcher-mode unit. It implements `rapira_sapi::work::Held`:

- `cancelled()` returns true when the client is gone. `receive()` skips such a unit.
- The SAPI keeps the state in the `Rapira\Http\Exchange` object from `receive()`, answers `isFinalized()` and `isCancelled()` from it, and reclaims it when the object is freed.
- `lost()` sends a 500 head, or a truncated End after a sent head, when the object is freed before the unit is settled.
- `shed()` answers 503 during a boot retry if the pool has no ready worker.

The HTTP pool shares 1,024 intake slots and a 64 MiB budget for pending request bodies. If the pool cannot reserve the body bytes, the client gets 503 immediately. If no slot becomes free within 30 seconds, the client also gets 503. PHP does not see these requests.

## Crate layout

- `Cargo.toml`: depends on `rapira_bundle`, `rapira_sapi`, `rapira_net`, `rapira_config`, and `rapira_otel`. `rapira_php_build` is a build dependency.
- `build.rs`: compiles the C files with `rapira_php_build::compile` against the PHP headers. `rapira_http.h` includes `rapira_sapi.h` by its path in `crates/sapi`.
- `rapira_http.stub.php`: the PHP stub of the `Rapira\Http` and `Rapira\Internal\Http` classes.
- `rapira_http_arginfo.h`: generated from the stub by `make stubs`. Do not edit it.
- `rapira_http.h`: declarations of `rapira_http_register_classes`, `rapira_ce_http_multipart`, and the server identity callbacks.
- `rapira_http_classes.c`: the `rapira_http_plugin` record, `rapira_http_register_classes`, the object handlers, and the method shells of `serverName()` and `serverPort()` of the dispatcher info. MINIT calls `rapira_http_register_classes` after the base classes.
- `rapira_http.c`: the constructors of the value classes `Request`, `FormField`, `UploadedFile` and `Multipart`.
- `rapira_exchange.c`: the method shells of `Exchange`.
- `src/lib.rs`: `Config`, `Server` and its `Plugin` impl.
- `src/config.rs`: `Section` (the `[http]` table), `Settings`, `resolve` with the boot checks, and `Server::from_settings`.
- `src/serve.rs`: the accept loop, dedicated single-threaded `LocalSet` IO threads, optional TLS handshakes, and the drain.
- `src/drivers/h1/`: the HTTP/1.x driver running `hyper` 1.x (`mod.rs`), plus per-connection `TimedIo`, `ConnPhase`, `RequestScope`, `TrackBody`, keepalive/write timeouts, and flush completion (`io.rs`, `io_tests.rs`).
- `src/drivers/h2/`: the direct `h2::server` HTTP/2 driver (`mod.rs`). `io.rs` detects prior-knowledge `h2c` connections and enforces write timeouts. `stream.rs` handles flow control, `103` Early Hints, trailers, and `RST_STREAM` isolation. `tests.rs` holds unit tests.
- `src/drivers/h3/`: the experimental `quinn` and `h3` (`0.0.x`) HTTP/3 driver (`mod.rs`). `quic.rs` implements `h3::quic` over `quinn` with `stopped()` tracking for cancellation and drain FIN acknowledgements. `stream.rs` handles flow control, `103` Early Hints, trailers, timeouts, and stream resets. `tests.rs` holds unit tests.
- `src/intake/`: head admission checks (`Host`, field names, declared length), Phase-1 middleware execution, request body reading, SAPI `Request` construction, and multipart offload (`mod.rs`, `tests.rs`).
- `src/responder/`: the response normalizer (`mod.rs`), lock-free `ResponseSlot` and `HttpResponder` (`slot.rs`), unified `ResponseBody`/`StreamBody`, `sendFile` reads, and `BodyEncoder` framing (`body.rs`), plus unit tests (`tests.rs`).
- `src/multipart/`: the streaming multipart parser (`mod.rs`), MIME parameter parsing (`params.rs`), spool directories of dispatcher mode (`spool.rs`), and unit tests (`tests.rs`).
- `src/php/`: the Rust behind the PHP methods: the class entries, the declarations of `rapira_http_plugin` and `rapira_http_register_classes` and the write of the server identity (`mod.rs`), `getRequest()` (`request.rs`), the head, body and trailer writes (`respond.rs`, `headers.rs`), `sendFile()` (`sendfile.rs`), and the unit tests of these parts that need no PHP (`tests.rs`).
- `src/middleware/`: the push-based middleware contract (`mod.rs`, `coding.rs`) and built-in middlewares (`static_files/`, `compress/`).
- `src/otel.rs`: host HTTP server span lifecycle and W3C `traceparent` replacement.

## Middleware

`[http].middleware` lists the middleware names in chain order, the first listed outermost. `Config.middleware` holds `MiddlewareChain` from `crate::middleware`.

Each middleware implements `Middleware` and declares its active lifecycle stages via `phases()` (`Phases::REQUEST`, `Phases::RESPONSE_HEAD`, or both). `on_request(&self, req: &mut RequestCtx)` runs outer to inner and returns `RequestStep::Next`, `RequestStep::Respond(...)`, or `RequestStep::Async(...)`. `on_response_head(&self, is_head, extensions, head: &mut ResponseHead)` runs inner to outer before wire framing (only for middlewares strictly outside a short-circuiting stage) and can return a `Box<dyn BodyEncoder>` to transform response body bytes. `RequestCtx` provides `method`, `uri`, `version`, `headers`, `peer`, and per-request `extensions`.

The admission checks run before the chain. A request that fails them does not reach the middleware.

To add a built-in middleware:

- Put its `Middleware` implementation in a new submodule under `src/middleware/`, using `crate::middleware`.
- Export the submodule from `src/middleware/mod.rs`.
- In `src/config.rs`, add its table to `Section`, as `r#static` is for `[http.static]` and `compress` is for `[http.compress]`.
- Resolve the table in `settings` and store the result in `Settings`.
- In `settings` in `src/config.rs`, register its name in `rapira_config::check_stages` and enforce whether its config table is required or optional. Reject a configured table that the list does not name.
- Add any boot checks to `resolve`, as `check_dir_root` is for `static` and `sendfile`.
- Construct `Arc<dyn Middleware>` in `Server::from_settings`. Keep the configured list order when more than one middleware is available.
- Add cases for the new name to the tables of `middleware_list_and_tables_must_agree` and of a resolve test.
- Add an e2e test in `crates/tests/tests/e2e/` that starts `rapira` with the new `[http.<name>]` table through `Spawn::http_extra`, and add its `mod` line to `main.rs`.
- Add a commented example of the table to `examples/rapira.toml`, next to `[http.static]`.
- Add its boot errors to the error list in the Config section.

`middleware::static_files::StaticFiles` is the `static` middleware. It serves files from `[http.static].root`. A miss goes to the next middleware, and to PHP when `static` is the last middleware. A permission error or a bad file name is also a miss. Any other read failure answers 500. That request does not reach PHP.

`StaticFiles` holds served files in memory. All HTTP connections share one cache of up to 16 MiB with bounded CLOCK eviction. It stores files of at most 256 KiB. An entry stays fresh for one second. The next request checks the device, inode, length, modification time and status change time before opening the file. A permission change does not stop the cache from serving a file. To stop it, delete the file or replace it. A server restart empties the cache.

The cache computes a strong `ETag` from the SHA-256 digest of the bytes. A bundle file uses the bundle digest and inode. The server omits the tag for disk streams and files without a valid HTTP modification date. A `GET` with `If-Range` needs the current strong tag to receive a partial response. A `HEAD` request ignores `Range`, and an unknown `Range` unit returns the full file.

`middleware::compress::Compress` is the `compress` middleware. It negotiates `zstd` or `gzip` from `Accept-Encoding`. It encodes small complete bodies and small interactive chunks inline, and offloads file streams and large bodies to the blocking pool. Place `"compress"` before `"static"` in `http.middleware` (for example `middleware = ["compress", "static"]`) to compress static file responses as well as PHP responses. `[http.compress]` is optional when `"compress"` is listed and uses default settings when omitted.

Static `If-Match` and `If-Range` checks use the tag of the selected full response. A compressed response has only a weak tag. A static `206` sends uncompressed bytes. It includes `Vary: Accept-Encoding` if the full response can vary. `Compress` skips responses with `Content-Range`, `Content-Digest` or `Repr-Digest` and responses that start with a `sendFile()` slice. It compresses open Dispatcher streams incrementally. For `HEAD`, the size of the omitted body determines whether compression applies. If PHP discards the body with no known length, `Compress` omits `Content-Encoding`.

## Request handling

- The request body is buffered before dispatch and capped by `max_body_size_mb`: a declared `Content-Length` over the cap answers 413 before the body is read, an over-long streamed body answers 413 when the cap is crossed.
- In Dispatcher mode, the plugin parses `multipart/form-data` as it arrives. It holds fields in memory and writes files to `rapira-spool-<pid>`. It adds a numeric suffix if the name is in use. The server holds an exclusive lock on its directory. Each file stays available until its exchange ends. At startup, the server removes a directory only if its PID is absent or matches its own and the server can lock the directory.
- The plugin reads a connection in pieces of at most 64 KiB. A request head that does not fit into this read buffer answers 431.
- `Expect: 100-continue` is honored on HTTP/1.x (by hyper), HTTP/2 (by the `h2` driver), and HTTP/3 (by the `h3` driver). The server sends `100 Continue` when it first reads the body and skips it when it refuses the request first.
- A missing or empty `Host` on HTTP/1.1, and more than one `Host` line in any version, answer 400 (RFC 9112 §3.2); the `Host` value is the authority. https://www.rfc-editor.org/rfc/rfc9112#section-3.2
- In dispatcher mode, a multipart request with more than one `Content-Type` line answers 400: the plugin and a PHP consumer could split the body on different boundaries (RFC 9110 §8.3). When the body is non-empty, repeated or malformed parameters in request `Content-Type` or in part `Content-Disposition` and `Content-Type` also answer 400 before dispatch (RFC 9110 §5.6.6). https://www.rfc-editor.org/rfc/rfc9110#section-5.6.6
- An absolute-form request-target is accepted as it is: the authority comes from `Host`, PHP sees the origin-form path and query in `uri` and the full form in `target`.
- A request body that makes no read progress for `keepalive_timeout_secs` answers 408 and closes the connection.
- In the classic and worker modes a field name with a byte outside `A-Z`, `a-z`, `0-9` and `-` is dropped before dispatch: the CGI mapping rewrites `_` and `.` to `_`, so such a name would land on the `$_SERVER` entry of a `-` name. nginx does the same by default.
- Header field names reach PHP lowercased, one entry per field line, values in wire order per name.

## Response handling

- Responses stream; nothing is buffered beyond one frame per request plus the PHP-side frame channel.
- The plugin owns the framing. It strips PHP-supplied `Content-Length`, `Transfer-Encoding`, and hop-by-hop fields (RFC 9110 §7.6.1, including fields named by `Connection`). A PHP-declared length becomes `Content-Length`. Without a declared length, hyper writes chunked framing on HTTP/1.x, and the `h2` and `h3` drivers write `DATA` frames on HTTP/2 and HTTP/3. https://www.rfc-editor.org/rfc/rfc9110#section-7.6.1
- On a truncated reply (worker death or a body shorter than the declared length), HTTP/1.x drops the connection without a clean terminator. HTTP/2 and HTTP/3 reset the stream with `INTERNAL_ERROR` (`H3_INTERNAL_ERROR`). The client can detect the incomplete response.
- `sendFile` events stream the validated file slice in 256 KiB reads off the blocking pool.
- `writeHead(103, ...)` sends advisory `103 Early Hints` over HTTP/2 and HTTP/3. HTTP/1.x drops `103` heads. All protocols drop other interim `1xx` heads. `101` returns `502` on all protocols. HTTP/2 and HTTP/3 omit `Connection: close` on that response.
- `Exchange::writeTrailers()` sends trailing `HEADERS` frames over HTTP/2 and HTTP/3 and preserves the `Trailer` response header. HTTP/1.x drops trailers. All protocols drop trailers on bodiless `204`, `304`, and `HEAD` responses.
- When `[http.http3]` is enabled and `alt_svc_max_age_secs` is greater than `0`, HTTPS HTTP/1.1 and HTTP/2 responses include `Alt-Svc: h3=":<port>"; ma=<max_age>` unless the application or middleware already sets `Alt-Svc`. Plaintext and HTTP/3 responses omit automatic `Alt-Svc`.
- `write_timeout_secs` bounds one stalled write to the client. HTTP/1.x closes the connection. On HTTP/2, stalled data capacity resets that stream with `CANCEL`, and stalled socket writes close the connection. On HTTP/3, a stalled send resets that stream with `H3_REQUEST_CANCELLED`.

## Shutdown

On stop, the listener closes and every open connection enters graceful shutdown. Idle HTTP/1.1 keep-alive connections close immediately. In-flight HTTP/1.x requests finish during the drain and carry `Connection: close`. HTTP/2 and HTTP/3 connections send `GOAWAY` and finish in-flight streams without `Connection: close`. Draining HTTP/3 streams wait for peer FIN acknowledgement before closing the QUIC connection. At the deadline the plugin closes remaining connections and reports any incomplete requests.

## Config

The `[http]` table. Unknown keys fail the boot.

- `listen`: `host:port`, `:port` for all interfaces, or `unix:/path`. Default `127.0.0.1:8000`.
- `server_name`: what PHP sees as `SERVER_NAME`. Default `localhost`.
- `server_port`: what PHP sees as `SERVER_PORT`. Default: the listen port, or 80 on a unix socket.
- `max_body_size_mb`: the request body limit. Default 8. A larger body answers 413.
- `write_timeout_secs`: the limit for one stalled write to the client, not for the whole response. Default 30.
- `keepalive_timeout_secs`: closes an idle keepalive connection, and limits each head read and body-frame read. Default 60.
- `middleware`: the middleware names in chain order, the first listed outermost. Default: none.
- `[http.tls]`: optional TLS and mTLS termination for TCP listeners (ALPN `http/1.1`, or `h2` and `http/1.1` when `[http.http2]` is configured; rejected on `unix:` listeners): `cert` (required PEM certificate chain), `key` (required PEM private key), `client_ca` (PEM CA bundle for mTLS), `client_auth` (`"none"`, `"optional"`, or `"required"`, default `"none"`), `min_version` (`"1.2"` or `"1.3"`, default `"1.2"`), and `handshake_timeout_secs` (default `10`). On TLS connections, Rapira populates `Request::$tls`, sets `$_SERVER['HTTPS'] = "on"` and `$_SERVER['REQUEST_SCHEME'] = "https"`, and records OpenTelemetry `url.scheme = "https"`.
- `[http.http2]`: optional HTTP/2 support. Rapira disables HTTP/2 by default, even when `[http.tls]` is set. This table requires `[http.tls]` or `h2c = true`. It rejects `h2c = true` together with `[http.tls]`. `h2c` (default `false`) enables the plaintext prior-knowledge preface on TCP or `unix:` listeners. `concurrent_streams_limit` defaults to `100` (max `1024`). `header_list_limit_bytes` defaults to `65536` (max `16777216`). `keepalive_interval_secs` defaults to `10`. `keepalive_timeout_secs` defaults to `10`.
- `[http.http3]`: optional experimental HTTP/3 support over QUIC (`h3` `0.0.x`). Rapira disables HTTP/3 by default, even when `[http.tls]` is set. This table requires `[http.tls]`, forces TLS 1.3 and ALPN `h3` on QUIC, and disables 0-RTT. `listen` optionally overrides the UDP bind address (defaults to the bound TCP `[http].listen` address; rejects `unix:`). `alt_svc_port` optionally overrides the advertised `Alt-Svc` port (defaults to the bound UDP port). `alt_svc_max_age_secs` defaults to `86400` (`0` disables `Alt-Svc`, max `31536000`). `concurrent_streams_limit` defaults to `100` (max `1024`). `header_list_limit_bytes` defaults to `65536` (max `16777216`). `idle_timeout_secs` defaults to `60`.
- `[http.uploads]`: the multipart limits of dispatcher mode: `dir` (default: the system temp dir), `max_file_size_mb` (2), `max_field_size_kb` (256), `max_files` (20), `max_parts` (1024), `max_part_headers` (32). This table under another mode fails the boot.
- `[http.sendfile]`: `root`, the directory that must contain each `sendFile()` path (must exist and be searchable at boot). Default: the entrypoint directory. This table under another mode fails the boot.
- `[http.static]`: the settings of the `static` middleware: `root` (required, an existing directory) and `forbid` (the file-name suffixes it never serves, default `[".php"]`).
- `[http.compress]`: optional override settings of the `compress` middleware: `min_size` (default 1024 bytes), `gzip_level` (1..=9, default 4), and `zstd_level` (1..=19, default 3).
- `[http.pool]`: `entrypoint` (required), `mode`, `workers`, `max_requests`, `max_boot_failures`, `request_terminate_timeout_secs`, `execution_clock` and `env`. See the [example configuration](../../../examples/rapira.toml).

The connection drain lasts for `[server].stop_timeout_secs` minus five seconds, or half the stop timeout if it is below ten seconds. The remaining time is for PHP shutdown. See [configuration](https://rapira.rs/docs/configuration) for request timeouts and [CLI exit codes](https://rapira.rs/docs/cli#exit-codes) for exit codes.

`[http.pool.env]` supplies environment variables to PHP. `getenv()` first reads changes from `putenv()`, then the pool table, then the environment at server startup. `putenv('NAME')` hides a name. `putenv('NAME=')` sets an empty value. Changes last for one request in classic mode and for one app instance in worker and dispatcher modes. `${NAME}` in the text of `parse_ini_file()` and `parse_ini_string()` reads the same values. After `putenv('NAME')`, `${NAME}` reads the environment at server startup.

The boot `$_SERVER` and `$_ENV` (when `variables_order` contains `E`) import the PHP environment. [PHP checks `HTTP_PROXY` against the process environment](https://github.com/php/php-src/blob/php-8.6.0/main/php_variables.c#L885-L897) in both arrays. The `$_SERVER` of an HTTP request gets the pool entries and the request variables. A request variable with the same name wins.

Native libraries and child processes read the process environment, and `putenv()` does not change it. `exec()`, `shell_exec()`, `system()`, `passthru()`, `popen()` and `proc_open()` with no environment argument give the child the process environment. To give a child the pool values and the `putenv()` changes, pass `getenv()` as the environment argument of `proc_open()`. [PHP leaves a variable with an empty value out of that environment](https://github.com/php/php-src/blob/php-8.6.0/ext/standard/proc_open.c#L186-L192). A name that is empty or contains `=` or NUL, or a value that contains NUL, fails the boot.

Symfony Process can give a child only the variables whose names are also keys of `$_SERVER` or `$_ENV`. The `$_SERVER` of a request has no process variables, so such a child can have no `PATH` and no `HOME`. Add these names to `[http.pool.env]`, or put `E` into `variables_order`.

A pool `TMPDIR` or a `putenv()` call can change the value of `getenv('TMPDIR')`. To select the PHP temporary directory that `sys_get_temp_dir()` returns, set [`sys_temp_dir`](https://www.php.net/manual/en/filesystem.configuration.php#ini.sys-temp-dir) in `php.ini` or set `TMPDIR` before starting Rapira. The INI setting takes precedence. For dispatcher uploads, set `dir` in `[http.uploads]`.

GD reads `GDFONTPATH` from the process environment. `setlocale()` with an empty locale name reads `LC_ALL`, the `LC_*` variables and `LANG` from it. Set these variables before starting Rapira, or pass a full font path and a locale name.

Each of these errors in the middleware list fails the boot with exit code 1:

- `http.middleware lists "<name>" twice`
- `http.middleware entry "<name>" is unknown; known middleware: "static", "compress"`
- `http.middleware lists "static" but [http.static] is missing`
- `[http.static] is configured but http.middleware does not list "static"`
- `[http.compress] is configured but http.middleware does not list "compress"`
- `http.compress.gzip_level must be between 1 and 9 (got <n>)`
- `http.compress.zstd_level must be between 1 and 19 (got <n>)`

## Build

```sh
cargo build -p rapira_http
cargo clippy -p rapira_http --all-targets -- -D warnings
```

## License

MIT, see [LICENSE](../../../LICENSE).
