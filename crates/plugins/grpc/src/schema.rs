//! The descriptor set: the method routes, the JSON transcoding and the service list of `getServices()`.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use buffa_descriptor::generated::descriptor::method_options::IdempotencyLevel;
use buffa_descriptor::{
    DescriptorPool, DynamicMessage, MessageIndex, ServiceDescriptor, ServiceIndex,
};
use connectrpc::MethodKind;
use ureq::tls::{RootCerts, TlsConfig};

use crate::json_budget::{JsonCosts, decode_json_bounded};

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

/// Gets the descriptor set at boot.
fn download(url: &str) -> Result<Vec<u8>, ureq::Error> {
    let timeout = Some(Duration::from_secs(30));
    let agent = ureq::Agent::config_builder()
        .timeout_connect(timeout)
        .timeout_recv_response(timeout)
        .timeout_recv_body(timeout)
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .new_agent();
    agent
        .get(url)
        .call()?
        .body_mut()
        .with_config()
        .limit(64 << 20)
        .read_to_vec()
}

/// The services of a FileDescriptorSet that rapira serves.
pub struct Schema {
    pub(crate) pool: Arc<DescriptorPool>,
    /// The key is `package.Service/Method`, the request path without its leading slash.
    pub(crate) methods: HashMap<String, Method>,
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
    pub(crate) json_costs: JsonCosts,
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
            add_routes(&pool, service, &mut methods);
            let index = pool
                .service_index(service.full_name())
                .expect("the pool holds each selected service");
            listed.push(index);
        }

        Ok(Schema {
            pool: Arc::new(pool),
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

    /// Drops unknown fields and bounds decoded memory to `buffa::DEFAULT_ELEMENT_MEMORY_LIMIT`. An unknown enum value name fails the decode.
    pub fn json_to_proto(&self, m: &Method, json: &[u8]) -> anyhow::Result<Vec<u8>> {
        let json = std::str::from_utf8(json)?;
        let msg = decode_json_bounded(
            Arc::clone(&self.pool),
            m.input,
            json,
            m.json_costs,
            buffa::DEFAULT_ELEMENT_MEMORY_LIMIT,
        )?;
        Ok(msg.encode_to_vec())
    }

    pub fn proto_to_json(&self, m: &Method, bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
        // The app produces the reply, so the element memory limit for untrusted input does not apply. to_json decodes an Any payload again under the default limit.
        let opts = buffa::DecodeOptions::new().with_element_memory_limit(usize::MAX);
        let msg =
            DynamicMessage::decode_with_options(Arc::clone(&self.pool), m.output, bytes, &opts)?;
        Ok(msg.to_json()?.into_bytes())
    }
}

/// Adds the unary and server-streaming methods of `service` to `methods` as routes.
fn add_routes(
    pool: &DescriptorPool,
    service: &ServiceDescriptor,
    methods: &mut HashMap<String, Method>,
) {
    for m in service.methods() {
        let route = format!("{}/{}", service.full_name(), m.name());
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
                json_costs: JsonCosts::for_message(pool, m.input()),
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
            add_routes(&pool, service, &mut methods);
            services.push(
                pool.service_index(service.full_name())
                    .expect("service index"),
            );
        }
        Schema {
            pool: Arc::new(pool),
            methods,
            services,
        }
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

    fn wkt_files() -> Vec<buffa_descriptor::generated::descriptor::FileDescriptorProto> {
        use buffa_descriptor::generated::descriptor::field_descriptor_proto::{Label, Type};
        use buffa_descriptor::generated::descriptor::{
            DescriptorProto, EnumDescriptorProto, EnumValueDescriptorProto, FieldDescriptorProto,
            FileDescriptorProto, MessageOptions, OneofDescriptorProto,
        };

        let field = |name: &str,
                     json_name: &str,
                     number: i32,
                     label: Label,
                     ty: Type,
                     type_name: Option<&str>,
                     oneof_index: Option<i32>| FieldDescriptorProto {
            name: Some(name.into()),
            json_name: Some(json_name.into()),
            number: Some(number),
            label: Some(label),
            r#type: Some(ty),
            type_name: type_name.map(str::to_owned),
            oneof_index,
            ..Default::default()
        };

        let struct_file = FileDescriptorProto {
            name: Some("google/protobuf/struct.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            enum_type: vec![EnumDescriptorProto {
                name: Some("NullValue".into()),
                value: vec![EnumValueDescriptorProto {
                    name: Some("NULL_VALUE".into()),
                    number: Some(0),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            message_type: vec![
                DescriptorProto {
                    name: Some("Struct".into()),
                    field: vec![field(
                        "fields",
                        "fields",
                        1,
                        Label::LABEL_REPEATED,
                        Type::TYPE_MESSAGE,
                        Some(".google.protobuf.Struct.FieldsEntry"),
                        None,
                    )],
                    nested_type: vec![DescriptorProto {
                        name: Some("FieldsEntry".into()),
                        field: vec![
                            field(
                                "key",
                                "key",
                                1,
                                Label::LABEL_OPTIONAL,
                                Type::TYPE_STRING,
                                None,
                                None,
                            ),
                            field(
                                "value",
                                "value",
                                2,
                                Label::LABEL_OPTIONAL,
                                Type::TYPE_MESSAGE,
                                Some(".google.protobuf.Value"),
                                None,
                            ),
                        ],
                        options: MessageOptions {
                            map_entry: Some(true),
                            ..Default::default()
                        }
                        .into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("Value".into()),
                    oneof_decl: vec![OneofDescriptorProto {
                        name: Some("kind".into()),
                        ..Default::default()
                    }],
                    field: vec![
                        field(
                            "null_value",
                            "nullValue",
                            1,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_ENUM,
                            Some(".google.protobuf.NullValue"),
                            Some(0),
                        ),
                        field(
                            "number_value",
                            "numberValue",
                            2,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_DOUBLE,
                            None,
                            Some(0),
                        ),
                        field(
                            "string_value",
                            "stringValue",
                            3,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_STRING,
                            None,
                            Some(0),
                        ),
                        field(
                            "bool_value",
                            "boolValue",
                            4,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_BOOL,
                            None,
                            Some(0),
                        ),
                        field(
                            "struct_value",
                            "structValue",
                            5,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_MESSAGE,
                            Some(".google.protobuf.Struct"),
                            Some(0),
                        ),
                        field(
                            "list_value",
                            "listValue",
                            6,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_MESSAGE,
                            Some(".google.protobuf.ListValue"),
                            Some(0),
                        ),
                    ],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("ListValue".into()),
                    field: vec![field(
                        "values",
                        "values",
                        1,
                        Label::LABEL_REPEATED,
                        Type::TYPE_MESSAGE,
                        Some(".google.protobuf.Value"),
                        None,
                    )],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let field_mask_file = FileDescriptorProto {
            name: Some("google/protobuf/field_mask.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("FieldMask".into()),
                field: vec![field(
                    "paths",
                    "paths",
                    1,
                    Label::LABEL_REPEATED,
                    Type::TYPE_STRING,
                    None,
                    None,
                )],
                ..Default::default()
            }],
            ..Default::default()
        };

        let any_file = FileDescriptorProto {
            name: Some("google/protobuf/any.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Any".into()),
                field: vec![
                    field(
                        "type_url",
                        "typeUrl",
                        1,
                        Label::LABEL_OPTIONAL,
                        Type::TYPE_STRING,
                        None,
                        None,
                    ),
                    field(
                        "value",
                        "value",
                        2,
                        Label::LABEL_OPTIONAL,
                        Type::TYPE_BYTES,
                        None,
                        None,
                    ),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };

        let wrappers_file = FileDescriptorProto {
            name: Some("google/protobuf/wrappers.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Int32Value".into()),
                field: vec![field(
                    "value",
                    "value",
                    1,
                    Label::LABEL_OPTIONAL,
                    Type::TYPE_INT32,
                    None,
                    None,
                )],
                ..Default::default()
            }],
            ..Default::default()
        };

        vec![struct_file, field_mask_file, any_file, wrappers_file]
    }

    /// Expected values: json_to_proto bounds decoded DynamicMessage memory to buffa::DEFAULT_ELEMENT_MEMORY_LIMIT (32 MiB) across Value, Struct, FieldMask, Any, wrappers, and repeated fields, while ignoring unknown fields.
    #[test]
    fn json_to_proto_enforces_element_memory_budget() {
        use buffa_descriptor::generated::descriptor::field_descriptor_proto::{Label, Type};
        use buffa_descriptor::generated::descriptor::{
            DescriptorProto, FieldDescriptorProto, FileDescriptorProto, MethodDescriptorProto,
            ServiceDescriptorProto,
        };

        let field = |name: &str, number: i32, label: Label, ty: Type, type_name: Option<&str>| {
            FieldDescriptorProto {
                name: Some(name.into()),
                json_name: Some(name.into()),
                number: Some(number),
                label: Some(label),
                r#type: Some(ty),
                type_name: type_name.map(str::to_owned),
                ..Default::default()
            }
        };
        let rpc = |name: &str, msg: &str| MethodDescriptorProto {
            name: Some(name.into()),
            input_type: Some(msg.into()),
            output_type: Some(msg.into()),
            ..Default::default()
        };

        let mut files = wkt_files();
        files.push(FileDescriptorProto {
            name: Some("budget.proto".into()),
            package: Some("test.v1".into()),
            syntax: Some("proto3".into()),
            dependency: vec![
                "google/protobuf/struct.proto".into(),
                "google/protobuf/field_mask.proto".into(),
                "google/protobuf/any.proto".into(),
                "google/protobuf/wrappers.proto".into(),
            ],
            message_type: vec![
                DescriptorProto {
                    name: Some("Inner".into()),
                    field: vec![field(
                        "id",
                        1,
                        Label::LABEL_OPTIONAL,
                        Type::TYPE_INT32,
                        None,
                    )],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("ValueReq".into()),
                    field: vec![
                        field(
                            "v",
                            1,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_MESSAGE,
                            Some(".google.protobuf.Value"),
                        ),
                        field(
                            "s",
                            2,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_MESSAGE,
                            Some(".google.protobuf.Struct"),
                        ),
                    ],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("MaskReq".into()),
                    field: vec![field(
                        "mask",
                        1,
                        Label::LABEL_OPTIONAL,
                        Type::TYPE_MESSAGE,
                        Some(".google.protobuf.FieldMask"),
                    )],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("AnyReq".into()),
                    field: vec![field(
                        "a",
                        1,
                        Label::LABEL_OPTIONAL,
                        Type::TYPE_MESSAGE,
                        Some(".google.protobuf.Any"),
                    )],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("WrapperReq".into()),
                    field: vec![field(
                        "nums",
                        1,
                        Label::LABEL_REPEATED,
                        Type::TYPE_MESSAGE,
                        Some(".google.protobuf.Int32Value"),
                    )],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("PlainReq".into()),
                    field: vec![
                        field("ids", 1, Label::LABEL_REPEATED, Type::TYPE_INT32, None),
                        field(
                            "items",
                            2,
                            Label::LABEL_REPEATED,
                            Type::TYPE_MESSAGE,
                            Some(".test.v1.Inner"),
                        ),
                    ],
                    ..Default::default()
                },
            ],
            service: vec![ServiceDescriptorProto {
                name: Some("BudgetService".into()),
                method: vec![
                    rpc("Value", ".test.v1.ValueReq"),
                    rpc("Mask", ".test.v1.MaskReq"),
                    rpc("Any", ".test.v1.AnyReq"),
                    rpc("Wrapper", ".test.v1.WrapperReq"),
                    rpc("Plain", ".test.v1.PlainReq"),
                ],
                ..Default::default()
            }],
            ..Default::default()
        });
        let schema = schema_from_files(files);

        let repeat_joined = |elem: &str, count: usize| -> String {
            let mut s = String::with_capacity(elem.len() * count + count);
            for i in 0..count {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(elem);
            }
            s
        };
        let struct_entries = |count: usize| -> String {
            let mut s = String::with_capacity(count * 12 + 16);
            s.push_str(r#"{"s":{"#);
            for i in 0..count {
                if i > 0 {
                    s.push(',');
                }
                s.push('"');
                s.push_str(&i.to_string());
                s.push_str(r#"":{}"#);
            }
            s.push_str("}}");
            s
        };

        let value_lists = format!(r#"{{"v":[{}]}}"#, repeat_joined("[]", 25_000));
        let value_scalars = format!(r#"{{"v":[{}]}}"#, repeat_joined("0", 45_000));
        let value_nulls = format!(r#"{{"v":[{}]}}"#, repeat_joined("null", 45_000));
        let struct_many = struct_entries(20_000);
        let mask_many = format!(r#"{{"mask":"{}"}}"#, repeat_joined("a", 450_000));
        let any_lists = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/google.protobuf.Value","value":[{}]}}}}"#,
            repeat_joined("[]", 25_000)
        );
        let wrapper_many = format!(r#"{{"nums":[{}]}}"#, repeat_joined("0", 45_000));
        let plain_items = format!(r#"{{"items":[{}]}}"#, repeat_joined(r#"{"id":1}"#, 40_000));
        let plain_ids_ok = format!(r#"{{"ids":[{}]}}"#, repeat_joined("1", 60_000));
        let plain_ids_over = format!(r#"{{"ids":[{}]}}"#, repeat_joined("1", 550_000));
        let unknown_huge = format!(
            r#"{{"ids":[1],"unknown":[{}]}}"#,
            repeat_joined("[]", 40_000)
        );

        struct Case<'a> {
            name: &'static str,
            route: &'static str,
            json: &'a [u8],
            want_ok: bool,
        }
        let cases = [
            Case {
                name: "small Value payload succeeds",
                route: "test.v1.BudgetService/Value",
                json: br#"{"v":[[],1,"ok",{"a":true},null]}"#,
                want_ok: true,
            },
            Case {
                name: "Value list amplification above 32 MiB budget is rejected",
                route: "test.v1.BudgetService/Value",
                json: value_lists.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "Value scalar array above 32 MiB budget is rejected",
                route: "test.v1.BudgetService/Value",
                json: value_scalars.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "Value null array above 32 MiB budget is rejected",
                route: "test.v1.BudgetService/Value",
                json: value_nulls.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "Struct amplification above 32 MiB budget is rejected",
                route: "test.v1.BudgetService/Value",
                json: struct_many.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "FieldMask comma amplification above 32 MiB budget is rejected",
                route: "test.v1.BudgetService/Mask",
                json: mask_many.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "Any wrapping Value amplification is rejected",
                route: "test.v1.BudgetService/Any",
                json: any_lists.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "repeated Int32Value wrapper amplification is rejected",
                route: "test.v1.BudgetService/Wrapper",
                json: wrapper_many.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "repeated plain message above 32 MiB budget is rejected",
                route: "test.v1.BudgetService/Plain",
                json: plain_items.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "plain repeated int32 within 32 MiB budget succeeds",
                route: "test.v1.BudgetService/Plain",
                json: plain_ids_ok.as_bytes(),
                want_ok: true,
            },
            Case {
                name: "plain repeated int32 above 32 MiB budget is rejected",
                route: "test.v1.BudgetService/Plain",
                json: plain_ids_over.as_bytes(),
                want_ok: false,
            },
            Case {
                name: "large unknown field is ignored without exhausting budget",
                route: "test.v1.BudgetService/Plain",
                json: unknown_huge.as_bytes(),
                want_ok: true,
            },
        ];

        for case in cases {
            let method = *schema.method(case.route).expect("test route");
            let res = schema.json_to_proto(&method, case.json);
            assert_eq!(
                res.is_ok(),
                case.want_ok,
                "{}: got {:?}",
                case.name,
                res.err()
            );
        }
    }
}
