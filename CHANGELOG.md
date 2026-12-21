# Changelog

## [0.12.0](https://github.com/rapira-rs/rapira/compare/v0.11.0...v0.12.0) (2026-12-21)


### Features

* **ci:** add PGO profile fetcher and toolchain validator ([771f6c3](https://github.com/rapira-rs/rapira/commit/771f6c383aeef48c43b33d2435ab3c1545a52e06))
* **ci:** build Trixie, Alpine, and Distroless images with Bake and attestations ([ee1c18c](https://github.com/rapira-rs/rapira/commit/ee1c18ce695f7915c78d1d08c9c2c1e434e16ec3))
* **ci:** build Trixie, Alpine, and Distroless images with Bake and attestations ([ee1c18c](https://github.com/rapira-rs/rapira/commit/ee1c18ce695f7915c78d1d08c9c2c1e434e16ec3))
* **ci:** build Trixie, Alpine, and Distroless images with Bake and attestations ([7ffba54](https://github.com/rapira-rs/rapira/commit/7ffba54788d39163cf967eaa10a2933840fbfedb))
* **ci:** enable Linux arm64 PGO for binaries and Docker images ([04ced11](https://github.com/rapira-rs/rapira/commit/04ced1199d4a2672dfc5a2764e4df0514da83d05))
* **ci:** enable Linux arm64 PGO for binaries and Docker images ([04ced11](https://github.com/rapira-rs/rapira/commit/04ced1199d4a2672dfc5a2764e4df0514da83d05))
* **ci:** enable Linux arm64 PGO for binaries and Docker images ([c66978a](https://github.com/rapira-rs/rapira/commit/c66978a16a7fdf457c3b6baae77405c70aa9937f))
* **ci:** enable Linux x86_64 PGO for release binaries ([6e3ad2e](https://github.com/rapira-rs/rapira/commit/6e3ad2e27b0d48528ce5464d275f89fb00311b28))
* **ci:** enable Linux x86_64 PGO for release binaries ([6e3ad2e](https://github.com/rapira-rs/rapira/commit/6e3ad2e27b0d48528ce5464d275f89fb00311b28))
* **ci:** enable Linux x86_64 PGO in release binaries and guard against instrumentation ([1e897c9](https://github.com/rapira-rs/rapira/commit/1e897c973c6469fc92de1627b451ddb6587fcf4e))
* **docker:** add Alpine musl Dockerfile and Docker Bake configuration ([cbd7a7a](https://github.com/rapira-rs/rapira/commit/cbd7a7afe3d473f17ad952bf8fc6fcae9a627940))
* **docker:** add Alpine musl Dockerfile and Docker Bake configuration ([cbd7a7a](https://github.com/rapira-rs/rapira/commit/cbd7a7afe3d473f17ad952bf8fc6fcae9a627940))
* **docker:** add Alpine musl Dockerfile and Docker Bake configuration ([7ce82ca](https://github.com/rapira-rs/rapira/commit/7ce82ca127405aedd081dac568e5211125d9940b))
* **docker:** enable Linux amd64 PGO builds ([2d2d71a](https://github.com/rapira-rs/rapira/commit/2d2d71a2e3395088a8371042a8fdcff397fd0765))
* **docker:** enable Linux amd64 PGO builds ([2d2d71a](https://github.com/rapira-rs/rapira/commit/2d2d71a2e3395088a8371042a8fdcff397fd0765))
* **docker:** enable Linux amd64 PGO builds ([9ac1d23](https://github.com/rapira-rs/rapira/commit/9ac1d23e96787fb62912d3f959cab15a91d1ad3a))
* **kv:** add client plugin host support and KV plugin with memory and redis drivers ([10ceb42](https://github.com/rapira-rs/rapira/commit/10ceb425e70666fc9a25bcfad84cc8374fd7e171))
* **kv:** add client plugin host support and KV plugin with memory and redis drivers ([10ceb42](https://github.com/rapira-rs/rapira/commit/10ceb425e70666fc9a25bcfad84cc8374fd7e171))
* **kv:** add KV driver contract, KV plugin, and in-memory driver ([419d727](https://github.com/rapira-rs/rapira/commit/419d727e3faee7ee398155cc939b0eec148c3da3))
* **kv:** add per-handle timeouts via KvStorage::withTimeout() ([76102e1](https://github.com/rapira-rs/rapira/commit/76102e19b25c42cf626900664f545b8b1fab3a21))
* **kv:** add per-handle timeouts via KvStorage::withTimeout() ([76102e1](https://github.com/rapira-rs/rapira/commit/76102e19b25c42cf626900664f545b8b1fab3a21))
* **kv:** add Redis KV driver ([1df25d5](https://github.com/rapira-rs/rapira/commit/1df25d54f634be59fcef5e63c699251b1ce69f77))
* **kv:** expose KvStorage::withTimeout() to PHP ([6d236d8](https://github.com/rapira-rs/rapira/commit/6d236d88dd987a566dca915c151bf52bf4c778ff))
* **kv:** thread per-operation timeout through KvDriver and drivers ([2af8782](https://github.com/rapira-rs/rapira/commit/2af8782f9a87fae1fe4ad919a83944b10351dc72))
* **sapi,cli:** add rapira php CLI subcommand ([bdf8ec3](https://github.com/rapira-rs/rapira/commit/bdf8ec3b27d25223ba82fbc9e417791b79bbb4b8))
* **sapi,cli:** add rapira php CLI subcommand ([aaa586a](https://github.com/rapira-rs/rapira/commit/aaa586a11a5382c5bfce3d8b337756320c7463c0))
* **sapi,cli:** add server ZTS thread spawner and decouple rapira php ([54049e9](https://github.com/rapira-rs/rapira/commit/54049e9eab1841605a5ce4ee74c5f6395121d40e))
* **sapi,http:** stream classic and worker responses on flush() ([22f7803](https://github.com/rapira-rs/rapira/commit/22f7803e65b0e08136f70d62c5cbd28c77ba461e))
* **sapi,http:** stream output on flush() in classic and worker modes ([cb11fa9](https://github.com/rapira-rs/rapira/commit/cb11fa93b7d3093d026191f7e9bf4fa0d8ba308f))
* **sapi,http:** stream output on flush() in classic and worker modes ([cb11fa9](https://github.com/rapira-rs/rapira/commit/cb11fa93b7d3093d026191f7e9bf4fa0d8ba308f))
* **sapi:** add Future, NoClientError, and client plugin host hooks ([bf435b9](https://github.com/rapira-rs/rapira/commit/bf435b975d08b278425ec2351e020833cf7012de))
* **sapi:** add secondary ZTS PHP thread spawner ([3d71ff4](https://github.com/rapira-rs/rapira/commit/3d71ff4eba1851ee42744ca6a6207dbeee9f681b))
* **sapi:** support server mode, VFS, and untimed execution in spawn_php_thread ([9d3eadc](https://github.com/rapira-rs/rapira/commit/9d3eadc47a391d05e40236897c401c670f283e2e))
* **temporal:** add feature-gated bridge crate, exceptions, and Runtime ([b6e3c46](https://github.com/rapira-rs/rapira/commit/b6e3c469fda380fb0e1c71e4ab475206a3639aed))
* **temporal:** add feature-gated bridge crate, exceptions, and Runtime ([086b319](https://github.com/rapira-rs/rapira/commit/086b319708415732edb3f75e461f8176a4abf7ac))


### Bug Fixes

* **bundle:** accept localhost in local file URLs ([3a8524c](https://github.com/rapira-rs/rapira/commit/3a8524cef846d092ab43c49f93c15840ef35059f))
* **ci:** quote pgo choice options in build-binaries workflow ([507a6ac](https://github.com/rapira-rs/rapira/commit/507a6acad4695e5b5f8384952d14faf337fbe3a4))
* **ci:** quote pgo choice options in build-binaries workflow ([507a6ac](https://github.com/rapira-rs/rapira/commit/507a6acad4695e5b5f8384952d14faf337fbe3a4))
* **ci:** quote pgo choice options in build-binaries workflow ([f720736](https://github.com/rapira-rs/rapira/commit/f72073629dcef083e21d13dfd7e95acd6144c891))
* **ci:** skip PGO resolver when off and match immutable archive names ([c5bfc35](https://github.com/rapira-rs/rapira/commit/c5bfc354d88af41d4618dc3a375a423b31c02902))
* **grpc:** enforce deadlines through reply encoding and stream completion ([2acbbc6](https://github.com/rapira-rs/rapira/commit/2acbbc608655adbf0807601b1228ebf7b4178707))
* **grpc:** enforce message limits and deadlines through response encoding ([ff50b4d](https://github.com/rapira-rs/rapira/commit/ff50b4ddcb2a23c472951908cc1da696d6f1d10f))
* **grpc:** enforce message limits and deadlines through response encoding ([ff50b4d](https://github.com/rapira-rs/rapira/commit/ff50b4ddcb2a23c472951908cc1da696d6f1d10f))
* **grpc:** enforce stream deadlines and reject late metadata ([f66ccf2](https://github.com/rapira-rs/rapira/commit/f66ccf26b92fff6383d0dab69d488208a4f8162a))
* **grpc:** exclude the envelope from the message limit ([15ea694](https://github.com/rapira-rs/rapira/commit/15ea694320a631da71335238cf82ab4ca6da13d0))
* **grpc:** preserve metadata keys in PHP exceptions ([426c3c9](https://github.com/rapira-rs/rapira/commit/426c3c913dc8b096f680a5803b89eabe187742ea))
* **grpc:** read declared error detail slots without a Zend property call ([1ed156e](https://github.com/rapira-rs/rapira/commit/1ed156eb7209d9e75aa63ebcf50864fcd292645b))
* harden SAPI output, gRPC deadlines, bundle paths, uploads, and listeners ([35af0e3](https://github.com/rapira-rs/rapira/commit/35af0e31c5bffbe8a085aa3ed543f673b0575741))
* **http:** clear spool directories through the locked file descriptor ([1ada2c5](https://github.com/rapira-rs/rapira/commit/1ada2c5ae1f5553f9d4bc47381b6272203ab7c76))
* **http:** clear spool directories through the locked file descriptor ([cdcdfac](https://github.com/rapira-rs/rapira/commit/cdcdfac99e4ad0a5e2f5856ad6559d8b5e211ae9))
* **http:** close IO dispatch senders before scheduling blocking join ([5f174a2](https://github.com/rapira-rs/rapira/commit/5f174a20d9ba8f145b369f76909a752009fcb2ee))
* **http:** fix 304 HEAD compression, conditional date repeats, and suffix clamping ([e4a0508](https://github.com/rapira-rs/rapira/commit/e4a050802e93ed48431411022991c7d4b7fcfff3))
* **http:** isolate upload directories and simplify multipart and middleware setup ([762341b](https://github.com/rapira-rs/rapira/commit/762341bd894e0ccf48f3107c1830403e25ec41f7))
* **http:** keep multipart offsets above four GiB ([f9d9e4b](https://github.com/rapira-rs/rapira/commit/f9d9e4b2c178f2ec5f850bd5330a0e8c13e5c853))
* **http:** keep uploads until the Dispatcher releases the exchange ([bed48a6](https://github.com/rapira-rs/rapira/commit/bed48a6cc0e0bd70216b69a2cfb334870b54dbed))
* **http:** keep uploads until the Dispatcher releases the exchange ([bed48a6](https://github.com/rapira-rs/rapira/commit/bed48a6cc0e0bd70216b69a2cfb334870b54dbed))
* **http:** keep uploads until the Dispatcher releases the exchange ([d99bbad](https://github.com/rapira-rs/rapira/commit/d99bbad60ca41b4b6cf3dbc72ea5f9932c182189))
* **http:** keep uploads until the Dispatcher releases the exchange ([7eca068](https://github.com/rapira-rs/rapira/commit/7eca0689dc20427a2ed3b31ac8ccf07c5dedbf5e))
* **http:** reject repeated multipart parameters before dispatch ([d40ff80](https://github.com/rapira-rs/rapira/commit/d40ff8054d407b6dfdc9cff80d8cf16400020d5e))
* **http:** reject repeated multipart parameters before dispatch ([d40ff80](https://github.com/rapira-rs/rapira/commit/d40ff8054d407b6dfdc9cff80d8cf16400020d5e))
* **http:** reject repeated multipart parameters before dispatch ([43ce3d9](https://github.com/rapira-rs/rapira/commit/43ce3d9bc3c421fb4422f437e72366d2e7a208bf))
* **http:** report IO thread exits before joining the other threads ([e9e3d32](https://github.com/rapira-rs/rapira/commit/e9e3d32f30af4ab82f364a93992a002574efb4a5))
* **http:** report IO thread exits before joining the other threads ([e9e3d32](https://github.com/rapira-rs/rapira/commit/e9e3d32f30af4ab82f364a93992a002574efb4a5))
* **http:** report IO thread exits before joining the other threads ([aa08160](https://github.com/rapira-rs/rapira/commit/aa08160e3d4f727f72b166f61ded6739d33e6195))
* **http:** validate multipart parameter tokens, comments, and boundaries ([a960eef](https://github.com/rapira-rs/rapira/commit/a960eef929e04ef69b2ae0e74c2dc325e0f9ae01))
* **kv:** bound Cluster recovery, skip pre-expired polls, and prevent Sentinel churn ([a4fe40a](https://github.com/rapira-rs/rapira/commit/a4fe40a745e73a726ddce3e0c648e12d0896b825))
* **kv:** clamp Cluster TCP keepalive, harden Cluster/Sentinel recovery, and simplify run_bounded ([10a0b85](https://github.com/rapira-rs/rapira/commit/10a0b85e7e1aa4a409e2b260a8234df70f602309))
* **kv:** harden Cluster and Sentinel recovery, keepalive settings, and cooldown handling ([359bdb6](https://github.com/rapira-rs/rapira/commit/359bdb69bd4fa68b622c6d255d8835df367ddbfe))
* **kv:** harden future bailout, KV FFI, memory sweep, and Redis cluster/sentinel ([f0bbe89](https://github.com/rapira-rs/rapira/commit/f0bbe890ece91c1849bd61236a170bf673dd28e4))
* **kv:** reject asymmetric cluster seed credentials and simplify helpers ([e94bb80](https://github.com/rapira-rs/rapira/commit/e94bb80ed4f8b8cfbf08813f51881b11730b87f0))
* **kv:** validate cluster seed configs and race full seed connects ([212eae2](https://github.com/rapira-rs/rapira/commit/212eae2181dd397fb4deb37f6412e007727428df))
* **kv:** validate cluster seed configs and race full seed connects ([212eae2](https://github.com/rapira-rs/rapira/commit/212eae2181dd397fb4deb37f6412e007727428df))
* **kv:** validate cluster seed configs and race full seed connects ([f93b597](https://github.com/rapira-rs/rapira/commit/f93b59774b198959d872e67e74a1c1b1b124ebfb))
* **net:** hold Unix startup lock through listener lifetime ([9afcffb](https://github.com/rapira-rs/rapira/commit/9afcffb7fd89af4cb414944ec7c3d6ea7363ea43))
* **net:** log EMFILE and ENFILE accept errors at error level ([a6c2f44](https://github.com/rapira-rs/rapira/commit/a6c2f4427162c7126bef7d67b698ca9b2c0060b4))
* **net:** preserve existing files at Unix listener startup ([d067592](https://github.com/rapira-rs/rapira/commit/d067592e691a1f1b2b79082501a64ff4d4481e5d))
* **net:** rate-limit FD limit accept error logs and share retry delay ([41c714b](https://github.com/rapira-rs/rapira/commit/41c714bdcd94fc1cc7009460c11f11741e7beba7))
* **net:** serialize Unix socket startup through listen ([6484b7b](https://github.com/rapira-rs/rapira/commit/6484b7b5e0fc02fe018e75e13ff4a226ccc4e92e))
* **otel:** finish pending span exports before the server stops ([926d34c](https://github.com/rapira-rs/rapira/commit/926d34c82e58f6a9e9d904af542b4fbf384614ec))
* **otel:** finish pending span exports before the server stops ([926d34c](https://github.com/rapira-rs/rapira/commit/926d34c82e58f6a9e9d904af542b4fbf384614ec))
* **otel:** reserve one channel permit for shutdown ([3990550](https://github.com/rapira-rs/rapira/commit/39905509dcd967a24665ebb2adaca58432be0470))
* **otel:** switch rustls crypto provider from ring to aws-lc-rs ([d26800f](https://github.com/rapira-rs/rapira/commit/d26800fa8a8f27ee5a03c0f9662975484a315283))
* **otel:** switch rustls crypto provider from ring to aws-lc-rs ([117fec4](https://github.com/rapira-rs/rapira/commit/117fec4599a7a6014cd6700ce96061259913ef48))
* **otel:** wait for concurrent exports before runtime shutdown ([96ce565](https://github.com/rapira-rs/rapira/commit/96ce56547a520e5aaf28434c4b187d4507ad0ddf))
* **otel:** wait for queue capacity only on the shutdown thread ([a25fdd3](https://github.com/rapira-rs/rapira/commit/a25fdd33cfcfd5f7835f59359a4cfe33f6ef46fb))
* **sapi,ci:** handle PHP 8.7 E_UNWIND errors and restore 2-worker runtime checks ([c936954](https://github.com/rapira-rs/rapira/commit/c9369546e99b8ea2fb51d6e9d57324a29b62086f))
* **sapi,ci:** handle PHP 8.7 E_UNWIND errors and restore 2-worker runtime checks ([c936954](https://github.com/rapira-rs/rapira/commit/c9369546e99b8ea2fb51d6e9d57324a29b62086f))
* **sapi,tests:** guard full activation and harden E_UNWIND tests ([8996ed7](https://github.com/rapira-rs/rapira/commit/8996ed70764495396bd15db0fb01ae106089224b))
* **sapi:** apply one stat and realpath policy to PHP and SPL ([5086fdf](https://github.com/rapira-rs/rapira/commit/5086fdf1c3ddba0c74c9fa5a8ee07ca4c3a916d7))
* **sapi:** clear cached worker module pointers on process shutdown ([742604f](https://github.com/rapira-rs/rapira/commit/742604f25693de3fb07650a8d3b606ac8d004be5))
* **sapi:** handle PHP 8.7 E_UNWIND fatal errors in worker lifecycle ([859a4a0](https://github.com/rapira-rs/rapira/commit/859a4a0834c1159642b5d6608c3339c131648883))
* **sapi:** harden drain, shutdown fatal tracking, and shared timer guard ([a0fb9b9](https://github.com/rapira-rs/rapira/commit/a0fb9b97c0f17c1b61d6f696cdbf8e135fdc7d31))
* **sapi:** harden teardown body release and form reader parity ([3d7f1a3](https://github.com/rapira-rs/rapira/commit/3d7f1a3b1f158617d30920420329f23370de6256))
* **sapi:** keep Classic error headers unless an output handler bails out ([be30242](https://github.com/rapira-rs/rapira/commit/be3024258bee5c59e7102212958945dcc4eb02ed))
* **sapi:** keep glob post-filters off the visit budget and translate escaping host paths ([915b502](https://github.com/rapira-rs/rapira/commit/915b5027ac9da85ca5251af4d605cbb4b76f1b8b))
* **sapi:** keep InputBuffer snapshots free of empty frames and preserve cursor indices ([d1250ed](https://github.com/rapira-rs/rapira/commit/d1250edafe7398810df9df3e9abaa1d4c7d101d4))
* **sapi:** keep the CLI script handle valid across PHP bailouts ([cb5b698](https://github.com/rapira-rs/rapira/commit/cb5b6989fcc99c54843f899645cc8cc58ece001c))
* **sapi:** preserve request body stream ownership ([03ddaf8](https://github.com/rapira-rs/rapira/commit/03ddaf86dc5c91a229488feb7a7a8d3203b1f427))
* **sapi:** preserve request body stream ownership ([03ddaf8](https://github.com/rapira-rs/rapira/commit/03ddaf86dc5c91a229488feb7a7a8d3203b1f427))
* **sapi:** preserve request body stream ownership ([b03f3e6](https://github.com/rapira-rs/rapira/commit/b03f3e62eddaba6d0136fa1ea44c996bb13b4159))
* **sapi:** preserve SPL pathnames and include search order ([14576dc](https://github.com/rapira-rs/rapira/commit/14576dc1c4aeb97c491324fb2630ae7a29a46b9c))
* **sapi:** stop workers cleanly and report PHP output failures ([f6eb5cd](https://github.com/rapira-rs/rapira/commit/f6eb5cd9339e9b9c1eb460c708d33ecc1699288c))
* **server,net:** raise soft RLIMIT_NOFILE on startup and log EMFILE at error level ([cd04a64](https://github.com/rapira-rs/rapira/commit/cd04a642c884b4d33328e15954f43255d87fa96a))
* **server,net:** raise soft RLIMIT_NOFILE on startup and log EMFILE at error level ([cd04a64](https://github.com/rapira-rs/rapira/commit/cd04a642c884b4d33328e15954f43255d87fa96a))
* **server:** claim pidfiles and serialize Unix socket startup ([f0cfc19](https://github.com/rapira-rs/rapira/commit/f0cfc1958a2f2774ef1c73f8a2f7e27a9f013a44))
* **server:** claim pidfiles and serialize Unix socket startup ([f0cfc19](https://github.com/rapira-rs/rapira/commit/f0cfc1958a2f2774ef1c73f8a2f7e27a9f013a44))
* **server:** claim the pidfile before PHP starts ([396e8c0](https://github.com/rapira-rs/rapira/commit/396e8c0091da18e81aa869f9f45b1a348a31e4de))
* **server:** harden pidfile claim retry and single-write publish ([7e331bc](https://github.com/rapira-rs/rapira/commit/7e331bc4ca2d8d4c814258f16fd4b6e90fde86ef))
* **server:** raise soft RLIMIT_NOFILE toward hard limit on startup ([aed4243](https://github.com/rapira-rs/rapira/commit/aed4243708984619695f7a6c7a8356dede455f1c))
* **signals:** wrap libc::pthread_t for musl compatibility ([eb708cf](https://github.com/rapira-rs/rapira/commit/eb708cf0b5ab2b89cff75b2863efce7d1fc15c5f))
* **signals:** wrap libc::pthread_t for musl compatibility ([eb708cf](https://github.com/rapira-rs/rapira/commit/eb708cf0b5ab2b89cff75b2863efce7d1fc15c5f))
* **signals:** wrap libc::pthread_t for musl compatibility ([1f869ce](https://github.com/rapira-rs/rapira/commit/1f869cef8431866664cba98a3d68f56684b6d30e))
* **static:** account for the stored path when replacing cache entries ([abb3076](https://github.com/rapira-rs/rapira/commit/abb30762709a226166380cc04d06028a63e901d1))
* **static:** check for file growth before sending the last chunk ([400fdd8](https://github.com/rapira-rs/rapira/commit/400fdd836f20d49e12d07b93d07a80cb4eba5baf))
* **static:** check the selected response before serving a file ([1ffcdaa](https://github.com/rapira-rs/rapira/commit/1ffcdaa90f6bfa59642cf5afb97a9496a1a402a6))
* **static:** check the selected response before serving a file ([1ffcdaa](https://github.com/rapira-rs/rapira/commit/1ffcdaa90f6bfa59642cf5afb97a9496a1a402a6))
* **static:** enforce RFC 9110 multi-range and singleton If-Range rules ([add0680](https://github.com/rapira-rs/rapira/commit/add06809d3305ab8b46ec66b5edce3327f707716))
* **static:** select validators and ranges for the negotiated response ([6e4d52b](https://github.com/rapira-rs/rapira/commit/6e4d52bd9808af5ef7e6003cb1205e07239d5767))
* **temporal:** reject Runtime init before server IO context and simplify FFI ([5107708](https://github.com/rapira-rs/rapira/commit/51077080d8c21bdadbbe1e523c709280b97e4d76))
* **vfs:** avoid php_strlcat symbol in glob parent lookup ([6ed112a](https://github.com/rapira-rs/rapira/commit/6ed112ab4715b20908b3c43ddd21ecbf5e74a481))
* **vfs:** avoid php_strlcat symbol in glob parent lookup ([6ed112a](https://github.com/rapira-rs/rapira/commit/6ed112ab4715b20908b3c43ddd21ecbf5e74a481))
* **vfs:** avoid php_strlcat symbol in glob parent lookup ([5ac2017](https://github.com/rapira-rs/rapira/commit/5ac2017cd730a4c909efd39f6ad707cba8f1c2e6))
* **vfs:** bound brace bracket scans, handle raw non-UTF-8 schemes, and avoid host glob alloc ([39c35cc](https://github.com/rapira-rs/rapira/commit/39c35cc3915a346085e21a9a30de23299b1a3e4e))
* **vfs:** match and sort each packed glob alternative with PHP rules ([c370c78](https://github.com/rapira-rs/rapira/commit/c370c78e1874dcd9b28a19c2961746fdfc94c579))
* **vfs:** match PHP path and glob results in packed applications ([0e4b788](https://github.com/rapira-rs/rapira/commit/0e4b7883420103e1ade0ab89fdf75e6d6b9f7a9f))
* **vfs:** match PHP path and glob results in packed applications ([0e4b788](https://github.com/rapira-rs/rapira/commit/0e4b7883420103e1ade0ab89fdf75e6d6b9f7a9f))


### Performance Improvements

* **bundle:** look up canonical packed paths in the manifest index ([6b7bd59](https://github.com/rapira-rs/rapira/commit/6b7bd594c25d9bb07cf4b0d797a8fd7f6bdb5d39))
* **bundle:** read files into the payload and compress into the archive ([d15526a](https://github.com/rapira-rs/rapira/commit/d15526af79ff85a477be8fd845044e2bba1bc635))
* **core:** reduce archive copies and multipart file operations ([8199b56](https://github.com/rapira-rs/rapira/commit/8199b564f267c8e1da5b94074b41cdf760b13080))
* **core:** reduce archive copies and multipart file operations ([8199b56](https://github.com/rapira-rs/rapira/commit/8199b564f267c8e1da5b94074b41cdf760b13080))
* **grpc:** move the boxed unary state into the dispatch future ([9385a01](https://github.com/rapira-rs/rapira/commit/9385a01e48bebecad9215ba277f0caf802c39dc3))
* **grpc:** skip the message lookup for heads without a status ([a9975b0](https://github.com/rapira-rs/rapira/commit/a9975b00321a9d8978f20c597d68f0e211d353d4))
* **http:** parse multipart frames in batches and preserve error order ([b9f7068](https://github.com/rapira-rs/rapira/commit/b9f7068d9736c66678e846374bd62746f5f539c9))
* **http:** serve static files directly with content ETags and fix validator rules ([9ca263d](https://github.com/rapira-rs/rapira/commit/9ca263d72a53fd9735243af31490f36d4f7feda4))
* **http:** serve static files directly with content ETags and fix validator rules ([59135de](https://github.com/rapira-rs/rapira/commit/59135dee249bdcd30927b72b952f12f441d6dbc4))
* **kv:** inline small keys and values, borrow single-key args, and reduce memory contention ([0d663be](https://github.com/rapira-rs/rapira/commit/0d663be3c75a4fc1d51680d29214ffb475d6ba6b))
* **otel:** keep the shutdown future off the span submission stack ([103d92a](https://github.com/rapira-rs/rapira/commit/103d92ade24946c3a107eb798ab39ce13f15d6d3))
* **sapi:** cache filter and imap module pointers after PHP startup ([7d7dc3e](https://github.com/rapira-rs/rapira/commit/7d7dc3e6f21e06e873fe7fd3d2c13b27d7e4549b))
* **static:** reuse range buffers and skip dates when mtime is unknown ([75cacdc](https://github.com/rapira-rs/rapira/commit/75cacdc01783d0dfd146386e6fdea78ae3c13f70))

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
