# rapira_grpc

The grpc plugin of the `rapira` binary. It serves unary and server-streaming RPCs from PHP over gRPC, gRPC-Web and Connect on one listener. PHP gets each request message as binary protobuf and answers with binary protobuf messages.

## How it works

`Server` implements `rapira_sapi::plugin::Plugin`:

- `name()` returns `grpc`: the TOML table and the dispatcher name that PHP sees.
- `dispatcher()` returns the address of `rapira_grpc_plugin`. This C record points to the dispatcher and dispatcher info classes.
- `worker_init()` returns the function that binds the schema on each PHP thread before its first entrypoint. `getServices()` reads it.
- The crate exports `rapira_grpc_register_classes`. MINIT calls it after the base classes to register the `Rapira\Grpc` classes.
- `Server::from_settings` sets the service list, binds the listener and prepares the health and reflection routes before PHP starts.
- `serve()` runs on the shared IO runtime. It receives the gRPC pool's `Intake`, the stop flag and the connection drain timeout.

`PreparedListener::run` accepts connections. `PhpDispatcher` submits a `CallState` to the pool for each unary or server-streaming call of a configured service. PHP finalizes the call with `respond()` or `fail()`. For a server-streaming method, `respond()` takes a generator and the plugin sends each message when the generator yields it.

`CallState` in `src/call/mod.rs` is the dispatcher-mode unit. Its `rapira_sapi::work::Held` impl lives in `src/php/call.rs`:

- `cancelled()` returns true when the call is closed: the client cancelled it, closed the connection, or the deadline passed. `receive()` skips such a unit.
- The SAPI keeps the `CallState` in the call object from `receive()`, answers `isFinalized()` and `isCancelled()` from it, and reclaims it when the object is freed. When the object is freed before the call is settled, the drop of the reply reports INTERNAL to the client.
- `shed()` answers UNAVAILABLE during a boot retry if the pool has no ready worker.
- `class()` gives `receive()` the class of the call object, by the kind of its reply: unary or stream.

`respond()` of a server-streaming call runs its generator in `grpc_run_generator` in `rapira_grpc.c`. The loop passes each yielded value to `grpc_stream_send`, which checks that the value is a string and passes its bytes to Rust.

## Crate layout

- `Cargo.toml`: depends on `rapira_bundle`, `rapira_sapi`, `rapira_net`, `rapira_config`, `rapira_otel`, and the connect-rust crates. `rapira_php_build` is a build dependency.
- `build.rs`: compiles the C files with `rapira_php_build::compile` against the PHP headers. `rapira_grpc.h` includes `rapira_sapi.h` by its path in `crates/sapi`.
- `rapira_grpc.stub.php`: the PHP stub of the `Rapira\Grpc` and `Rapira\Internal\Grpc` classes.
- `rapira_grpc_arginfo.h`: generated from the stub by `make stubs`. Do not edit it.
- `rapira_grpc.h`: includes `rapira_sapi.h`, declares the class entries that `rapira_grpc.c` reads, and declares `rapira_grpc_register_classes`. The call classes share `rapira_unit_obj` from `rapira_sapi.h`, and each call object is also its own response metadata.
- `rapira_grpc_classes.c`: defines the `rapira_grpc_plugin` record and `rapira_grpc_register_classes`, and wires the shared dispatcher and unit object handlers from `crates/sapi/rapira_dispatcher.c`. MINIT calls `rapira_grpc_register_classes` after the base classes. The stub aliases the constructors of the internal classes, `name()`, `receive()`, `tryReceive()`, `getInfo()` and the dispatcher info counters to the shared shells in `crates/sapi/rapira_dispatcher.c`.
- `rapira_grpc.c`: the constructors of the value classes (including `Metadata`), the `MethodKind` predicates, the method shell of `getServices()` of the dispatcher, and the method shells of the call, with its `ResponseMetadata` methods.
- `src/lib.rs`: `Server` and its `Plugin` impl.
- `src/config.rs`: `Section` (the `[grpc]` table), `Settings`, `resolve` with the boot checks (using `rapira_config::check_stages`), and `Server::from_settings`, which loads the descriptor set, builds the interceptors and binds the listener.
- `src/serve.rs`: the accept loop, one connect-rust connection per accepted socket, and the drain.
- `src/health.rs`: gRPC health checking (`grpc.health.v1.Health`) service state and shutdown transitions.
- `src/otel.rs`: host RPC server span lifecycle and W3C `traceparent` replacement.
- `src/dispatch.rs`: `PhpDispatcher`: the route to PHP, the JSON transcoding, the PHP outcome as a connectrpc response or error, and the body of a streaming response.
- `src/schema.rs`: the descriptor set and its `Source` (a file or a URL), the download, the method routes, the JSON transcoding, and the service list of `getServices()`.
- `src/json_budget.rs`: single-pass memory and recursion budget wrapper (`decode_json_bounded`) for Connect JSON decoding.
- `src/call/`: call state, response writes, metadata validation and unit tests (`mod.rs`, `tests.rs`).
- `src/php/`: the Rust behind the PHP methods: the class entries and the declarations of `rapira_grpc_plugin` and `rapira_grpc_register_classes` (`mod.rs`), and the PHP method bindings over `CallState` (`call.rs`).
- `src/interceptors/`: built-in interceptors (`auth/` implements the `auth` bearer-token interceptor).

## Protocols

Each connection goes to `serve_connection` of [connect-rust](https://github.com/connectrpc/connect-rust). A connection can use HTTP/1.1 or HTTP/2 over TCP or a unix socket. TCP listeners can terminate TLS and mTLS with `[grpc.tls]` (ALPN `h2` and `http/1.1`). One listener serves these protocols:

- gRPC over HTTP/2. https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-HTTP2.md
- Binary gRPC-Web (`application/grpc-web+proto`). https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-WEB.md
- Connect with proto or JSON messages. https://connectrpc.com/docs/protocol/

connect-rust handles the framing, the compression, the timeout headers and the error encoding. PHP always gets the binary protobuf encoding of the input message. The plugin transcodes a Connect JSON request to binary protobuf before dispatch, and transcodes each reply message back to JSON. The JSON decoder ignores unknown fields, but not an unknown enum value name. A JSON body that does not decode, also one with an enum value name that the descriptor set does not declare, answers INVALID_ARGUMENT, and PHP does not see the call. In binary protobuf, PHP gets an unknown enum value as its number.

- The boot logs a warning for each client-streaming and bidi-streaming method of a configured service.
- A client-streaming or bidi-streaming method, a method of a service the pool does not serve, and an unknown method answer UNIMPLEMENTED. A Connect unary request (`application/proto` or `application/json`) gets the HTTP status 404. A Connect streaming request (`application/connect+proto` or `application/connect+json`) gets the HTTP status 200 with the error in the end-of-stream message.
- A server-streaming method takes a gRPC, gRPC-Web or Connect streaming request. A Connect unary request to it answers UNIMPLEMENTED with the HTTP status 501, and PHP does not see the call.
- A method with `option idempotency_level = NO_SIDE_EFFECTS;` also accepts a Connect GET request. A GET to any other method answers 405.
- A request can use gzip compression. A request with a different message encoding answers UNIMPLEMENTED.
- A reply from PHP of 1 KiB or more uses gzip when the client accepts gzip. A gRPC or gRPC-Web reply from PHP uses gzip only when its request did, also for each message of a streaming response. A successful Connect unary reply from PHP carries `Vary: Accept-Encoding`. Health and reflection replies use the connect-rust default: gzip from 1 KiB when the client accepts gzip.

## Remote address

The remote address is in the request extensions as `rapira_sapi::Addr`. PHP gets it as `Context::$remote`.

## Interceptors

`[grpc].interceptors` lists the interceptor names in chain order. The only supported name is `"auth"`. The plugin builds each interceptor at boot and adds it to `ConnectRpcService` with `with_interceptor_arc`. The first listed interceptor runs first.

The interceptor chain covers PHP methods, health, reflection and unknown RPC paths. ConnectRPC checks the HTTP method and protocol first. It can reject a POST with an unsupported content type before any interceptor runs. For an RPC, ConnectRPC calls `intercept_head` before it reads the request body. If the interceptor rejects the call, the client gets an error in its protocol and PHP does not see the call. To change the metadata that PHP sees, use `intercept_unary`. The headers in `intercept_head` are read-only.

`interceptors::auth::Auth` is the `auth` interceptor. It reads the bearer tokens from `[grpc.auth].tokens_file` at server boot. Each call needs exactly one `authorization: Bearer <token>` value with a configured token. https://www.rfc-editor.org/rfc/rfc6750#section-2.1 `grpc.health.v1.Health` `Check` and `Watch` need no token, because Kubernetes gRPC probes cannot send metadata. A call without a valid token gets UNAUTHENTICATED with `www-authenticate: Bearer`: the gRPC status 16, or the HTTP status 401 for a Connect unary request. PHP still sees the `authorization` metadata of a call that passes. On a plaintext listener, a token crosses the network in clear text, so enable `[grpc.tls]` or put a TLS proxy in front of the listener on untrusted networks. https://www.rfc-editor.org/rfc/rfc6750#section-5.3 A changed tokens file needs a stop and a start of rapira.

To add a built-in interceptor:

- Put it in a new submodule under `src/interceptors/`, with its `Section`, `Settings`, `resolve` and a type that implements `connectrpc::Interceptor`.
- Export the submodule from `src/interceptors/mod.rs`.
- In `src/config.rs`, add its table to `Section`, as `auth` is for `[grpc.auth]`, and store its resolved settings on `Settings`.
- In `settings` in `src/config.rs`, register its name in `rapira_config::check_stages` and enforce whether its table is required or optional. Reject a configured table that the list does not name.
- Build its `Arc<dyn connectrpc::Interceptor>` in `Server::from_settings`, keeping list order.
- In the `src/config.rs` tests, update `interceptor_list_and_tables_must_agree` with cases for the new name and its position in the list.
- Add an e2e test in `crates/tests/tests/e2e/` that starts `rapira` with the new `[grpc.<name>]` table through `Spawn::grpc_extra`, and add its `mod` line to `main.rs`.
- Add a commented example of the table to `examples/rapira.toml`, next to `[grpc.auth]`.
- Add its boot errors to the error list in the Config section.

## Schemas

The server reads one descriptor set at boot: a binary `google.protobuf.FileDescriptorSet` that contains every imported file. The plugin routes and transcodes with these descriptors. Restart the server to load a changed descriptor set. A reload (SIGHUP or SIGUSR2) recycles the app in each worker and keeps the loaded descriptor set.

Build the set with `buf build`. https://buf.build/docs/reference/cli/buf/build/

```sh
buf build --as-file-descriptor-set -o api.binpb
```

Or build it with `protoc`:

```sh
protoc --include_imports --descriptor_set_out=api.binpb -I proto proto/billing/v1/invoice.proto
```

`buf build` includes the imported files by default. `protoc` includes them only with `--include_imports`.

`descriptor_set` is a path or a URL. A value that starts with `http://` or `https://` is a URL, as for a Buf image input: https://buf.build/docs/reference/inputs/#image-formats. The server downloads the set with a GET request at boot. A reload does not download it again.

- The download follows up to 10 redirects. It refuses a redirect from an `https://` URL to any non-`https` URL. Any non-2xx response status fails the boot.
- HTTPS trusts the certificate store of the system. On Linux, `SSL_CERT_FILE` and `SSL_CERT_DIR` replace that store. On macOS, the store is the keychain, and the two variables have no effect.
- The userinfo of the URL (`https://user:password@host/api.binpb`) goes out as HTTP Basic credentials. The log shows the URL without its userinfo and its query.
- The download uses the proxy that `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY` names. `NO_PROXY` lists the hosts that need no proxy.
- The connection, redirects, and the response head share one time limit of 30 s. The response body has a separate time limit of 30 s. The set has a size limit of 64 MiB.
- The response body is the binary set. A compressed or JSON image does not decode.

By default, the pool serves the services of the files that no other file of the set imports, in descriptor order. A file that another file imports is a dependency, for example `google/longrunning/operations.proto`, so its services are not served. The plugin answers `grpc.health.v1.Health` and the reflection services itself. `services` sets the list of fully qualified names, for example `["billing.v1.InvoiceService"]`. Use it when several Rapira instances share one set, or to serve a service of an imported file. The server exits with code 1 at boot for any of these errors:

- a set that rapira cannot read, download or decode;
- a set without its imports, for example with `unresolved type name ".google.protobuf.Timestamp"`;
- a set that declares no service to serve;
- a `services` entry that is not in the set, or one listed twice, also when one entry has a leading dot;
- a `services` entry that names `grpc.health.v1.Health` or a reflection service.

## The PHP side

The pool runs in dispatcher mode only. `\Rapira\get_dispatcher()` returns a `Rapira\Grpc\GrpcDispatcher`, and `receive()` returns a `Rapira\Grpc\UnaryCall` for a unary method and a `Rapira\Grpc\ServerStreamingCall` for a server-streaming method. The other two call kinds do not occur, because the plugin serves no method with a request stream. The PHP contract is in [rapira-rs/contract](https://github.com/rapira-rs/contract/tree/master/src/Grpc).

- `getMessage()` returns the request message. On a `UnaryCall`, `respond($bytes)` sends the response message. On a `ServerStreamingCall`, `respond()` takes a generator (see Streaming responses). `fail(new Status(StatusCode::NotFound, 'no invoice', $details))` sends an error status.
- `getServices()` lists each configured service with all its methods, streaming methods included.
- A worker can hold up to 128 calls that still need a result. At this limit, `tryReceive()` returns null, `receive(0)` throws `Rapira\Exception\TimeoutException` and a blocking `receive()` throws `\Error`. Finalize a call to make room for another one.
- `getContext()` returns a `Rapira\Grpc\Call\Context`. `$method` is `package.Service/Method`. `$protocol` is `Grpc`, `GrpcWeb` or `Connect`. `$remote` is an `InetAddress`, or a `UnixAddress` on a unix socket. `$receivedAt` is the time when the plugin has read the whole request message, before it queues the call. `$tls` is a `Rapira\Tls` instance on TLS connections and `null` on plaintext connections.

### Metadata

- `Context::$metadata` holds the application metadata. Names are lower case. The values of a name keep their arrival order.
- The plugin removes the transport names from it: the prefixes `grpc-`, `connect-`, `content-` and `trailer-`, and the names `te`, `trailer`, `connection`, `keep-alive`, `proxy-connection`, `transfer-encoding`, `upgrade`, `host` and `accept-encoding`.
- A text value that is not printable ASCII is dropped. A `-bin` value is split on `,`, then each piece is base64-decoded, with or without padding, and PHP gets the raw bytes. A piece that does not decode is dropped. An empty piece is an empty value.
- `getResponseMetadata()` returns the call object. If the app drops the last reference to an open call, the client gets INTERNAL. After finalization, all four methods that add metadata throw `Rapira\Exception\AlreadyFinalizedError` for a valid field. This also applies when the deadline passes or the client disconnects.
- `addHeader()` and `addTrailer()` accept printable ASCII text (0x20 to 0x7E). An empty value is permitted. The plugin removes leading and trailing spaces before it sends the value. [HTTP/2 field values](https://www.rfc-editor.org/rfc/rfc9113#section-8.2.1) must not start or end with whitespace.
- `addBinaryHeader()` and `addBinaryTrailer()` take raw bytes and need a name with the `-bin` suffix. The text methods refuse a name with this suffix. The plugin sends a `-bin` value as base64 without padding.
- A metadata name uses only `0-9`, `a-z`, `_`, `-` and `.`. A reserved name, an invalid name or a bad value throws `\ValueError`. A repeated name adds a value.
- On a unary call, `respond()` and `fail()` send both halves. For gRPC, the trailers are HTTP/2 trailers. For gRPC-Web, they are in the trailer frame. For Connect, each trailer is a header with the `trailer-` prefix.

### Streaming responses

- `ServerStreamingCall::respond()` takes a `\Generator`. The plugin sends each yielded string as one response message. `respond()` returns when the generator ends, and the client then gets the status OK.
- The generator runs inside `respond()`. A worker that handles calls in sequence waits for the stream to end before it receives the next call.
- The plugin queues one message. When the client reads slowly, the buffers of the connection fill, and the `yield` then waits until the connection takes the message before it. A `yield` that returns does not mean that the client has the message.
- The first `yield` sends the response headers. After it, `addHeader()` and `addBinaryHeader()` throw `Rapira\Grpc\Exception\HeadersAlreadyCommittedError`.
- The first `yield` also sets the trailers of a stream that ends with OK. A trailer that the app adds after the first `yield` goes out only with `fail()`, which sends every trailer. A generator that ends with no `yield` sends the headers and every trailer. For Connect, the trailers of a stream are in the end-of-stream message.
- `fail()` ends the stream with an error status. The client keeps the messages that it got before.
- A throwable from the generator leaves `respond()`, and the call stays open. Catch it and call `fail()`. A yielded value that is not a string throws `\TypeError` in the same way.
- When the client cancels the call, the connection closes or the deadline passes, the plugin throws `Rapira\Exception\WorkDiscardedException` into the generator at its `yield`, and again at each later `yield`. This also ends a `yield` that waits for a slow client. The `finally` blocks of the generator run. When the generator catches the exception and ends, `respond()` returns normally. When the generator does not catch it, `respond()` throws it. When the call closes after the last `yield`, `respond()` returns normally and sends no outcome, and `isCancelled()` returns true.
- `respond()` on a call that is already closed throws `WorkDiscardedException` and does not start the generator.

### Outcomes

- `fail()` takes the `google.rpc.Status` triple: a code, a message and a list of `ErrorDetail`. For gRPC and gRPC-Web, the plugin sends `grpc-status`, `grpc-message` and `grpc-status-details-bin`. For a unary Connect call, the plugin sends the HTTP status of the code and a JSON error body. A Connect stream has the HTTP status 200, and its end-of-stream message holds the error and the trailers. A Connect detail has the bare type name, for example `google.rpc.ErrorInfo`, and an unpadded base64 value.
- `fail()` is the only way to send an error status. The plugin does not catch `Rapira\Grpc\Exception\GrpcException`. Catch it and call `$call->fail($e->status)`.
- A call that PHP does not finalize is lost. The client gets INTERNAL with the message `internal error`, and the plugin logs a warning under the `grpc` target. A lost stream ends with this status after the messages that the client already got. An uncaught throwable also loses the call. The client does not see the message of the throwable.
- The gRPC pool shares 1,024 intake slots and a 64 MiB budget for pending message bytes. The client gets UNAVAILABLE if the pool cannot reserve those bytes, no slot becomes free within 30 seconds, or a worker sheds the call during a boot retry.

## Deadlines

A client sets a timeout with `grpc-timeout` (gRPC and gRPC-Web) or `connect-timeout-ms` (Connect). `default_timeout_secs` sets the timeout of a call that has none. `max_timeout_secs` reduces a longer client timeout to this value. Both keys are unset by default, so a call without a client timeout has no deadline. The deadline applies to the full response stream, including health watches and reflection calls.

`Context::$deadline` is the deadline as a Unix timestamp, or null when the call has no deadline. When the deadline passes, the client gets DEADLINE_EXCEEDED and `isCancelled()` returns true. A client that cancels the call or closes the connection has the same effect on PHP.

The plugin cannot stop PHP code, so PHP continues to run the call. A later `respond()` or `fail()` throws `Rapira\Exception\WorkDiscardedException`, and the generator of a streaming response gets it at its next `yield`. Check `isCancelled()` during long work. Set `default_timeout_secs` so that each call has a deadline.

## Health and reflection

The plugin serves the [gRPC health checking protocol](https://github.com/grpc/grpc/blob/master/doc/health-checking.md) (`grpc.health.v1.Health`) on the IO runtime. `Check` and `Watch` report SERVING for the empty name `""` and for each configured service while the listener is serving. These routes do not check PHP. Enable `[observability.probes]` and use `/readyz` to check that every pool has a ready worker.

With `reflection = true`, the plugin also serves server reflection, `grpc.reflection.v1` and `grpc.reflection.v1alpha`. `ListServices` returns the configured services. Each file and symbol of the descriptor set stays resolvable. Reflection is off by default. When it is on, each client can read the full descriptor set. `ListServices` does not list the plugin's own `grpc.health.v1.Health` service, and the descriptor set does not describe it unless it includes `health.proto`, so a reflection tool needs a protoset (https://github.com/fullstorydev/grpcurl#protoset-files) for `Health/Check`. A Connect JSON `POST` to `/grpc.health.v1.Health/Check` works without one. https://github.com/grpc/grpc/blob/master/doc/server-reflection.md

```sh
grpcurl -plaintext 127.0.0.1:50051 list
```

## Shutdown

On the stop signal, the accept loop ends. Health reports NOT_SERVING and open `Watch` streams end. The plugin waits for connections to close within the drain window (see Config). It counts a call until the transport releases its response body. At the end of the window, the plugin closes the remaining connections. It reports an error if a call is still in progress. This includes an open reflection stream. An idle connection alone does not cause an error.

The listener sends an HTTP/2 keepalive PING to a connection that sends no request, no request data and no PING answer for `keepalive_interval_secs`, and closes the connection when the peer does not answer within `keepalive_timeout_secs`. Both keys are 10 seconds by default. An HTTP/2 peer that is gone without a FIN keeps its connection open for at most the sum of both keys after its last frame. HTTP/1.1 has no PING, so these keys do not apply to a gRPC-Web or Connect client on HTTP/1.1.

## Limits

- Concurrent calls on one HTTP/2 connection can use different workers in the same pool. A worker runs PHP on one thread. PHP fibers can interleave calls on that thread. Calls wait in the pool intake until a worker receives them.
- The message size limit is 4 MiB, and no key changes it. A larger request answers RESOURCE_EXHAUSTED.
- `[grpc.tls]` terminates TLS 1.2 or later and optional or required mTLS on TCP listeners (rejected on `unix:` listeners) and populates `Context::$tls`. Plaintext listeners leave `Context::$tls` null.
- The JSON decoder (`decode_json_bounded`) bounds decoded `DynamicMessage` memory to `buffa::DEFAULT_ELEMENT_MEMORY_LIMIT` (32 MiB) and protobuf nesting depth to `buffa::RECURSION_LIMIT` (100). A Connect JSON request that exceeds either limit fails decoding and answers INVALID_ARGUMENT before PHP sees the call. The 4 MiB limit applies after decompression, so a proxy between untrusted clients and the listener must limit the decompressed request size.
- A JSON reply decodes the payload of each `google.protobuf.Any` again, under the default element memory limit of buffa (32 MiB). This limit holds about 524,000 repeated elements or 381,000 map entries in one payload. A larger payload answers INTERNAL to a JSON client, and the log names the limit. A proto client is not affected.

## Config

The `[grpc]` table. Unknown keys fail the boot.

- `listen`: `host:port`, `:port` for all interfaces, or `unix:/path`. Default `127.0.0.1:50051`.
- `descriptor_set`: the binary descriptor set: a path relative to the directory of `rapira.toml`, or an `http://` or `https://` URL. Required.
- `services`: the fully qualified names of the services to serve. Default: the services of the files that no other file imports. An empty list fails the boot.
- `reflection`: serve server reflection. Default `false`.
- `default_timeout_secs`: the timeout of a call that has none. Default: unset, no deadline.
- `max_timeout_secs`: the upper limit for a client timeout. Default: unset, no limit. `default_timeout_secs` must not be larger.
- `keepalive_interval_secs`: the time without a new request, request data or a PING answer after which the listener sends an HTTP/2 keepalive PING. Default `10`. It must be at least 1.
- `keepalive_timeout_secs`: the time the listener waits for the PING answer before it closes the connection. Default `10`. It must be at least 1.
- `interceptors`: the interceptor names, in chain order. Default: empty. The only name is `"auth"`.
- `[grpc.tls]`: optional TLS and mTLS termination for TCP listeners (ALPN `h2`, `http/1.1`; rejected on `unix:` listeners): `cert` (required PEM certificate chain), `key` (required PEM private key), `client_ca` (PEM CA bundle for mTLS), `client_auth` (`"none"`, `"optional"`, or `"required"`, default `"none"`), `min_version` (`"1.2"` or `"1.3"`, default `"1.2"`), and `handshake_timeout_secs` (default `10`).
- `[grpc.auth]`: the `auth` interceptor. `tokens_file`: the file of bearer tokens, relative to the directory of `rapira.toml`. Required. One token per line. Blank lines and lines that start with `#` are skipped. Rapira removes the whitespace at the start and end of each line.
- `[grpc.pool]`: the worker pool. It takes the keys of `[http.pool]`, and its `mode` must be `"dispatcher"`.

The connection drain lasts for `[server].stop_timeout_secs` minus five seconds, or half the stop timeout if it is below ten seconds. The remaining time is for PHP shutdown. See [configuration](https://rapira.rs/docs/configuration#grpc-pool) for the separate pool request timeout.

These interceptor errors fail the boot with exit code 1:

- `grpc.interceptors lists "<name>" twice`
- `grpc.interceptors entry "<name>" is unknown; known interceptors: "auth"`
- `grpc.interceptors lists "auth" but [grpc.auth] is missing`
- `[grpc.auth] is configured but grpc.interceptors does not list "auth"`
- `grpc.auth.tokens_file is required`
- `reading grpc.auth.tokens_file`: the file cannot be read.
- `line <n> is not a valid bearer token`, and `the file has no token`. The error never shows the text of the line.

## Build

```sh
cargo build -p rapira_grpc
cargo clippy -p rapira_grpc --all-targets
```

The tests that need PHP or a socket live in `crates/tests/tests/e2e/` and run the `rapira` binary: `grpc_server.rs`, `grpc_stream.rs` and `grpc_schema.rs` drive this crate over the wire with PHP fixtures in the role of the application, `grpc_dispatcher.rs` and `grpc_values.rs` cover the PHP side, `grpc.rs` covers the `[grpc]` pool of `rapira.toml`, and `grpc_auth.rs` covers the `auth` interceptor. `crates/tests/src/grpc.rs` holds the gRPC, gRPC-Web and Connect clients. `make grpc_fixtures` rebuilds the descriptor sets in `crates/tests/fixtures/grpc/` with a pinned `buf`.

## License

MIT, see [LICENSE](../../../LICENSE).
