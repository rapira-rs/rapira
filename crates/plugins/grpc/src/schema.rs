//! The descriptor set: the method routes, the JSON transcoding and the service list of `getServices()`.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail};
use buffa_descriptor::generated::descriptor::method_options::IdempotencyLevel;
use buffa_descriptor::{
    DescriptorPool, DynamicMessage, MessageIndex, ServiceDescriptor, ServiceIndex,
};
use connectrpc::MethodKind;

use crate::json_budget::{JsonPlan, decode_json_bounded};

const MAX_DESCRIPTOR_SET_BYTES: usize = 64 << 20;

/// Where `grpc.descriptor_set` points.
#[derive(Debug, PartialEq)]
pub enum Source {
    File(PathBuf),
    /// An `http://` or `https://` URL.
    Url(String),
}

/// The form for messages. A URL shows no userinfo and no query, because both can hold credentials.
impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::File(path) => path.display().fmt(f),
            Source::Url(url) => {
                let url = url.split(['?', '#']).next().unwrap_or_default();
                let (scheme, rest) = url.split_once("://").unwrap_or_default();
                // The userinfo ends at the last at sign of the authority.
                let authority = rest.split('/').next().unwrap_or_default();
                let host = authority.rfind('@').map_or(0, |at| at + 1);
                write!(f, "{scheme}://{}", &rest[host..])
            }
        }
    }
}

fn is_https_downgrade(previous: &[reqwest::Url], next: &reqwest::Url) -> bool {
    next.scheme() != "https" && previous.iter().any(|u| u.scheme() == "https")
}

fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if is_https_downgrade(attempt.previous(), attempt.url()) {
            let scheme = attempt.url().scheme().to_owned();
            return attempt.error(format!("refusing redirect from https to {scheme}"));
        }
        reqwest::redirect::Policy::default().redirect(attempt)
    })
}

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

async fn read_body_bounded(mut response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > MAX_DESCRIPTOR_SET_BYTES as u64
    {
        bail!("response body exceeds 64 MiB limit");
    }
    let cap = response
        .content_length()
        .map_or(0, |len| (len as usize).min(MAX_DESCRIPTOR_SET_BYTES));
    let mut bytes = Vec::with_capacity(cap);
    tokio::time::timeout(DOWNLOAD_TIMEOUT, async {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| anyhow!("{}", e.without_url()))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_DESCRIPTOR_SET_BYTES {
                bail!("response body exceeds 64 MiB limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|_| {
        anyhow!(
            "response body timed out after {} s",
            DOWNLOAD_TIMEOUT.as_secs()
        )
    })??;
    Ok(bytes)
}

async fn download_async(url: &str) -> anyhow::Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .connect_timeout(DOWNLOAD_TIMEOUT)
        .read_timeout(DOWNLOAD_TIMEOUT)
        .redirect(redirect_policy())
        .build()
        .map_err(|e| anyhow!("{}", e.without_url()))?;
    // reqwest converts URL userinfo to a Basic Authorization header and removes it on cross-origin redirects.
    let response = tokio::time::timeout(DOWNLOAD_TIMEOUT, client.get(url).send())
        .await
        .map_err(|_| {
            anyhow!(
                "response head timed out after {} s",
                DOWNLOAD_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| anyhow!("{}", e.without_url()))?;
    let status = response.status();
    if !status.is_success() {
        bail!("http status: {}", status.as_u16());
    }
    read_body_bounded(response).await
}

/// Gets the descriptor set at boot.
fn download(url: &str) -> anyhow::Result<Vec<u8>> {
    let run = || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(download_async(url))
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| {
            let handle = s.spawn(run);
            handle
                .join()
                .map_err(|_| anyhow!("descriptor download thread panicked"))?
        })
    } else {
        run()
    }
}

/// The services of a FileDescriptorSet that rapira serves.
pub struct Schema {
    pub(crate) pool: Arc<DescriptorPool>,
    pub(crate) json_plan: JsonPlan,
    /// The key is `package.Service/Method`, the request path without its leading slash.
    pub(crate) methods: HashMap<Arc<str>, Method>,
    /// The configured services in configuration order.
    pub(crate) services: Vec<ServiceIndex>,
}

thread_local! {
    static SCHEMA: OnceCell<Arc<Schema>> = const { OnceCell::new() };
}

pub(crate) fn enter(schema: Arc<Schema>) {
    SCHEMA.with(|slot| assert!(slot.set(schema).is_ok()));
}

pub(crate) fn with<T>(f: impl FnOnce(&Schema) -> T) -> T {
    SCHEMA.with(|slot| f(slot.get().expect("the gRPC worker has its schema")))
}

/// A method that rapira routes to PHP: unary or server-streaming.
#[derive(Clone, Copy)]
pub struct Method {
    pub input: MessageIndex,
    pub(crate) output: MessageIndex,
    /// The method has `idempotency_level = NO_SIDE_EFFECTS`, so Connect GET can call it.
    pub(crate) idempotent: bool,
    pub(crate) kind: MethodKind,
}

/// The services that the plugin answers itself. The plugin never routes them to PHP.
const PLUGIN_SERVICES: [&str; 3] = [
    connectrpc_health::HEALTH_SERVICE_NAME,
    connectrpc_reflection::SERVER_REFLECTION_SERVICE_NAME,
    connectrpc_reflection::SERVER_REFLECTION_V1ALPHA_SERVICE_NAME,
];

impl Schema {
    /// Loads the set at `source` and keeps the unary and server-streaming methods of `services` as routes. `None` serves the services of the files that no other file of the set imports.
    pub fn load(source: &Source, services: Option<&[String]>) -> anyhow::Result<Schema> {
        let bytes = match source {
            Source::File(path) => rapira_bundle::read(path)
                .map_err(|e| anyhow!("reading grpc.descriptor_set {source}: {e}"))?,
            Source::Url(url) => download(url)
                .map_err(|e| anyhow!("downloading grpc.descriptor_set {source}: {e}"))?,
        };
        // The operator supplies the set, so the element memory limit for untrusted input does not apply.
        let opts = buffa::DecodeOptions::new().with_element_memory_limit(usize::MAX);
        let pool = DescriptorPool::decode_with_options(&bytes, &opts).map_err(|e| {
            anyhow!(
                "decoding grpc.descriptor_set {source}: {e}; build it with `buf build --as-file-descriptor-set` or `protoc --include_imports`"
            )
        })?;
        // The pool resolves types only, so a missing import that supplies only options still decodes. A reflection client needs every import. An edition 2024 import option goes to option_dependency and may be absent.
        for file in pool.files() {
            if let Some(import) = file
                .dependency
                .iter()
                .find(|name| pool.file_by_name(name).is_none())
            {
                return Err(anyhow!(
                    "grpc.descriptor_set {source}: {} imports {import}, which the set does not contain; build it with `buf build --as-file-descriptor-set` or `protoc --include_imports`",
                    file.name.as_deref().unwrap_or_default()
                ));
            }
        }

        let selected: Vec<&ServiceDescriptor> = match services {
            Some(names) => {
                let mut selected = Vec::with_capacity(names.len());
                for name in names {
                    if PLUGIN_SERVICES.contains(&name.trim_start_matches('.')) {
                        return Err(anyhow!(
                            "grpc.services entry `{name}` is served by the plugin"
                        ));
                    }
                    let service = pool.service_by_name(name).ok_or_else(|| {
                        anyhow!(
                            "grpc.services entry `{name}` is not in grpc.descriptor_set {source}"
                        )
                    })?;
                    if selected
                        .iter()
                        .any(|s: &&ServiceDescriptor| s.full_name() == service.full_name())
                    {
                        return Err(anyhow!(
                            "grpc.services lists `{}` twice",
                            service.full_name()
                        ));
                    }
                    selected.push(service);
                }
                selected
            }
            None => {
                // A file that another file imports is a dependency, such as google/longrunning/operations.proto.
                let mut imported = HashSet::new();
                for f in pool.files() {
                    for name in &f.dependency {
                        imported.insert(name.as_str());
                    }
                }
                let mut selected = Vec::new();
                for s in pool.services() {
                    let Some(file) = pool.file_containing_symbol(s.full_name()) else {
                        continue;
                    };
                    if imported.contains(file.name.as_deref().unwrap_or_default()) {
                        continue;
                    }
                    if PLUGIN_SERVICES.contains(&s.full_name()) {
                        tracing::debug!(target: "grpc", "{} is the plugin's own service; not routed to PHP", s.full_name());
                        continue;
                    }
                    selected.push(s);
                }
                if selected.is_empty() {
                    return Err(anyhow!(
                        "grpc.descriptor_set {source} declares no service to serve"
                    ));
                }
                selected
            }
        };

        let mut methods = HashMap::new();
        let mut listed = Vec::with_capacity(selected.len());
        for service in &selected {
            add_routes(service, &mut methods);
            let index = pool
                .service_index(service.full_name())
                .expect("the pool holds each selected service");
            listed.push(index);
        }

        let json_plan = JsonPlan::new(&pool);
        Ok(Schema {
            pool: Arc::new(pool),
            json_plan,
            methods,
            services: listed,
        })
    }

    /// The configured services in configuration order. A descriptor has every method of its service, streaming ones included, in descriptor order.
    pub(crate) fn services(&self) -> impl ExactSizeIterator<Item = &ServiceDescriptor> {
        self.services.iter().map(|&index| self.pool.service(index))
    }

    pub fn pool(&self) -> &Arc<DescriptorPool> {
        &self.pool
    }

    /// The route for `path` (`package.Service/Method`). Methods with a request stream and unlisted methods have none.
    pub fn method(&self, path: &str) -> Option<&Method> {
        self.methods.get(path)
    }

    /// Returns a cloned route key and its `Method` in one lookup.
    pub(crate) fn route(&self, path: &str) -> Option<(Arc<str>, Method)> {
        self.methods
            .get_key_value(path)
            .map(|(k, &m)| (Arc::clone(k), m))
    }

    /// Drops unknown fields, bounds decoded memory to `buffa::DEFAULT_ELEMENT_MEMORY_LIMIT`, and bounds nesting to `buffa::RECURSION_LIMIT`. An unknown enum value name fails the decode.
    pub fn json_to_proto(&self, m: &Method, json: &[u8]) -> anyhow::Result<Vec<u8>> {
        let json = std::str::from_utf8(json)?;
        let msg = decode_json_bounded(
            Arc::clone(&self.pool),
            &self.json_plan,
            m.input,
            json,
            buffa::DEFAULT_ELEMENT_MEMORY_LIMIT,
        )?;
        Ok(msg.encode_to_vec())
    }

    pub(crate) fn proto_to_json(&self, m: &Method, bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
        // The app produces the reply, so the element memory limit for untrusted input does not apply. to_json decodes an Any payload again under the default limit.
        let opts = buffa::DecodeOptions::new().with_element_memory_limit(usize::MAX);
        let msg =
            DynamicMessage::decode_with_options(Arc::clone(&self.pool), m.output, bytes, &opts)?;
        Ok(msg.to_json()?.into_bytes())
    }
}

/// Adds the unary and server-streaming methods of `service` to `methods` as routes.
fn add_routes(service: &ServiceDescriptor, methods: &mut HashMap<Arc<str>, Method>) {
    for m in service.methods() {
        let route: Arc<str> = format!("{}/{}", service.full_name(), m.name()).into();
        if m.is_client_streaming() {
            tracing::warn!(target: "grpc", "{route} takes a stream of requests; rapira answers it with UNIMPLEMENTED");
        } else {
            let idempotent = m.options().and_then(|o| o.idempotency_level)
                == Some(IdempotencyLevel::NO_SIDE_EFFECTS);
            let kind = if m.is_server_streaming() {
                MethodKind::ServerStreaming
            } else {
                MethodKind::Unary
            };
            let method = Method {
                input: m.input(),
                output: m.output(),
                idempotent,
                kind,
            };
            methods.insert(route, method);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values: a message shows the scheme, the host, the port and the path of `scheme://userinfo@host:port/path?query#fragment`. The userinfo and the query can hold credentials. https://www.rfc-editor.org/rfc/rfc3986#section-3
    #[test]
    fn a_message_shows_a_url_without_its_credential_parts() {
        struct Case {
            name: &'static str,
            source: Source,
            expected: &'static str,
        }
        let url = |url: &str| Source::Url(url.to_owned());
        let cases = [
            Case {
                name: "file",
                source: Source::File("/etc/rapira/api.binpb".into()),
                expected: "/etc/rapira/api.binpb",
            },
            Case {
                name: "URL without credentials",
                source: url("https://example.com/sets/api.binpb"),
                expected: "https://example.com/sets/api.binpb",
            },
            Case {
                name: "userinfo",
                source: url("https://user:pass@example.com/api.binpb"),
                expected: "https://example.com/api.binpb",
            },
            Case {
                name: "query",
                source: url("https://example.com/api.binpb?sig=abc"),
                expected: "https://example.com/api.binpb",
            },
            Case {
                name: "fragment",
                source: url("https://example.com/api.binpb#abc"),
                expected: "https://example.com/api.binpb",
            },
            Case {
                name: "userinfo, port and query",
                source: url("http://user:pass@127.0.0.1:8080/api.binpb?sig=abc"),
                expected: "http://127.0.0.1:8080/api.binpb",
            },
            Case {
                name: "userinfo without a path",
                source: url("https://user:pass@example.com"),
                expected: "https://example.com",
            },
            Case {
                name: "at sign in the path",
                source: url("https://example.com/sets@v1/api.binpb"),
                expected: "https://example.com/sets@v1/api.binpb",
            },
            Case {
                name: "at sign in the query",
                source: url("https://example.com/api.binpb?user=a@b"),
                expected: "https://example.com/api.binpb",
            },
        ];
        for case in cases {
            assert_eq!(case.source.to_string(), case.expected, "{}", case.name);
        }
    }

    fn schema_from_files(
        files: Vec<buffa_descriptor::generated::descriptor::FileDescriptorProto>,
    ) -> Schema {
        use buffa_descriptor::generated::descriptor::FileDescriptorSet;
        let pool = DescriptorPool::new(FileDescriptorSet {
            file: files,
            ..Default::default()
        })
        .expect("valid test descriptor set");
        let mut methods = HashMap::new();
        let mut services = Vec::new();
        for service in pool.services() {
            add_routes(service, &mut methods);
            services.push(
                pool.service_index(service.full_name())
                    .expect("service index"),
            );
        }
        let json_plan = JsonPlan::new(&pool);
        Schema {
            pool: Arc::new(pool),
            json_plan,
            methods,
            services,
        }
    }

    #[test]
    fn redirect_policy_rejects_https_to_http_downgrade() {
        struct Case {
            name: &'static str,
            previous: &'static [&'static str],
            next: &'static str,
            want_downgrade: bool,
        }
        let cases = [
            Case {
                name: "https to http is rejected",
                previous: &["https://example.com/a.binpb"],
                next: "http://example.com/b.binpb",
                want_downgrade: true,
            },
            Case {
                name: "https to non-https scheme is rejected",
                previous: &["https://example.com/a.binpb"],
                next: "ftp://example.com/b.binpb",
                want_downgrade: true,
            },
            Case {
                name: "http to https to http is rejected",
                previous: &["http://example.com/a", "https://example.com/b"],
                next: "http://example.com/c",
                want_downgrade: true,
            },
            Case {
                name: "https to https is allowed",
                previous: &["https://example.com/a.binpb"],
                next: "https://cdn.example.com/b.binpb",
                want_downgrade: false,
            },
            Case {
                name: "http to http is allowed",
                previous: &["http://example.com/a.binpb"],
                next: "http://example.com/b.binpb",
                want_downgrade: false,
            },
            Case {
                name: "http to https upgrade is allowed",
                previous: &["http://example.com/a.binpb"],
                next: "https://example.com/b.binpb",
                want_downgrade: false,
            },
        ];
        for case in cases {
            let prev: Vec<reqwest::Url> = case
                .previous
                .iter()
                .map(|u| reqwest::Url::parse(u).unwrap())
                .collect();
            let next = reqwest::Url::parse(case.next).unwrap();
            assert_eq!(
                is_https_downgrade(&prev, &next),
                case.want_downgrade,
                "{}",
                case.name
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn read_body_bounded_times_out_on_trickle_body() {
        use std::convert::Infallible;
        use std::future::Future as _;
        use std::pin::Pin;
        use std::sync::Mutex;
        use std::task::{Context, Poll};

        use bytes::Bytes;
        use connectrpc::http_body::{Body, Frame};

        struct TrickleBody {
            interval: Duration,
            sleep: Mutex<Pin<Box<tokio::time::Sleep>>>,
        }

        impl Body for TrickleBody {
            type Data = Bytes;
            type Error = Infallible;

            fn poll_frame(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                let mut sleep = self.sleep.lock().unwrap();
                match sleep.as_mut().poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(()) => {
                        *sleep = Box::pin(tokio::time::sleep(self.interval));
                        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"x")))))
                    }
                }
            }
        }

        let interval = Duration::from_secs(10);
        let body = reqwest::Body::wrap(TrickleBody {
            interval,
            sleep: Mutex::new(Box::pin(tokio::time::sleep(interval))),
        });
        let response = reqwest::Response::from(connectrpc::http::Response::new(body));
        let err = tokio::time::timeout(Duration::from_secs(45), read_body_bounded(response))
            .await
            .expect("trickle body must hit the 30 s body timeout before 45 s")
            .expect_err("trickle body must fail");
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
    }

    /// Expected values: IEEE-754 round-to-nearest-even for JSON numbers in proto3 JSON mapping.
    /// https://protobuf.dev/programming-guides/json/
    #[test]
    fn json_transcode_preserves_exact_float_and_double_bits() {
        use buffa_descriptor::generated::descriptor::field_descriptor_proto::{Label, Type};
        use buffa_descriptor::generated::descriptor::{
            DescriptorProto, FieldDescriptorProto, FileDescriptorProto, MethodDescriptorProto,
            ServiceDescriptorProto,
        };
        use buffa_descriptor::reflect::Value;

        let schema = schema_from_files(vec![FileDescriptorProto {
            name: Some("floats.proto".into()),
            package: Some("test.v1".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Floats".into()),
                field: vec![
                    FieldDescriptorProto {
                        name: Some("float_value".into()),
                        json_name: Some("floatValue".into()),
                        number: Some(1),
                        label: Some(Label::LABEL_OPTIONAL),
                        r#type: Some(Type::TYPE_FLOAT),
                        ..Default::default()
                    },
                    FieldDescriptorProto {
                        name: Some("double_value".into()),
                        json_name: Some("doubleValue".into()),
                        number: Some(2),
                        label: Some(Label::LABEL_OPTIONAL),
                        r#type: Some(Type::TYPE_DOUBLE),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            service: vec![ServiceDescriptorProto {
                name: Some("FloatService".into()),
                method: vec![MethodDescriptorProto {
                    name: Some("Echo".into()),
                    input_type: Some(".test.v1.Floats".into()),
                    output_type: Some(".test.v1.Floats".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }]);
        let method = *schema
            .method("test.v1.FloatService/Echo")
            .expect("Echo route");

        struct Case {
            name: &'static str,
            json: &'static [u8],
            want_f32: Option<u32>,
            want_f64: Option<u64>,
        }
        let cases = [
            Case {
                name: "17-digit double stays exact",
                json: br#"{"doubleValue":3.849739777176018e96}"#,
                want_f32: None,
                want_f64: Some((3.849739777176018e96_f64).to_bits()),
            },
            Case {
                name: "short double 7e-250 stays exact",
                json: br#"{"doubleValue":7e-250}"#,
                want_f32: None,
                want_f64: Some((7e-250_f64).to_bits()),
            },
            Case {
                name: "short double -9.854147004151705e-250 stays exact",
                json: br#"{"doubleValue":-9.854147004151705e-250}"#,
                want_f32: None,
                want_f64: Some((-9.854147004151705e-250_f64).to_bits()),
            },
            Case {
                name: "f64 max round trips",
                json: br#"{"doubleValue":1.7976931348623157e308}"#,
                want_f32: None,
                want_f64: Some(f64::MAX.to_bits()),
            },
            Case {
                name: "subnormal f64 round trips",
                json: br#"{"doubleValue":5e-324}"#,
                want_f32: None,
                want_f64: Some(f64::from_bits(1).to_bits()),
            },
            Case {
                name: "f32 max round trips through proto_to_json and json_to_proto",
                json: br#"{"floatValue":"3.4028235e38"}"#,
                want_f32: Some(f32::MAX.to_bits()),
                want_f64: None,
            },
            Case {
                name: "negative f32 max round trips through proto_to_json and json_to_proto",
                json: br#"{"floatValue":"-3.4028235e38"}"#,
                want_f32: Some((-f32::MAX).to_bits()),
                want_f64: None,
            },
            Case {
                name: "negative zero round trips",
                json: br#"{"floatValue":-0.0,"doubleValue":-0.0}"#,
                want_f32: Some((-0.0_f32).to_bits()),
                want_f64: Some((-0.0_f64).to_bits()),
            },
        ];

        for case in cases {
            let p1 = schema
                .json_to_proto(&method, case.json)
                .unwrap_or_else(|e| panic!("{}: first json_to_proto failed: {e}", case.name));
            let j1 = schema
                .proto_to_json(&method, &p1)
                .unwrap_or_else(|e| panic!("{}: proto_to_json failed: {e}", case.name));
            let p2 = schema.json_to_proto(&method, &j1).unwrap_or_else(|e| {
                panic!(
                    "{}: second json_to_proto of {} failed: {e}",
                    case.name,
                    String::from_utf8_lossy(&j1)
                )
            });
            assert_eq!(p1, p2, "{}: round trip changed wire bytes", case.name);

            let msg = DynamicMessage::decode(Arc::clone(schema.pool()), method.input, &p2)
                .expect("decode round-tripped message");
            if let Some(bits) = case.want_f32 {
                match msg.field_by_number(1) {
                    Some(Value::F32(f)) => assert_eq!(f.to_bits(), bits, "{}: f32 bits", case.name),
                    other => panic!("{}: expected F32, got {other:?}", case.name),
                }
            }
            if let Some(bits) = case.want_f64 {
                match msg.field_by_number(2) {
                    Some(Value::F64(f)) => assert_eq!(f.to_bits(), bits, "{}: f64 bits", case.name),
                    other => panic!("{}: expected F64, got {other:?}", case.name),
                }
            }
        }
    }
}
