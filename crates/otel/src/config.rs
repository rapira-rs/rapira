//! OpenTelemetry configuration resolved from major `[otel]` fields and `OTEL_*` environment variables.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use http::header::{HeaderName, HeaderValue};
use serde::Deserialize;
use url::Url;

/// Major `[otel]` fields in `rapira.toml`. Remaining SDK knobs come from `OTEL_*` environment variables.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub endpoint: Option<String>,
    pub protocol: Option<String>,
    pub service_name: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// Transport protocol for OTLP trace export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    HttpProtobuf,
    HttpJson,
    Grpc,
}

/// Resolved OpenTelemetry startup settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub endpoint: Option<String>,
    pub protocol: Protocol,
    pub service_name: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub grpc_uses_tls: bool,
}

/// Resolves `[otel]` and process `OTEL_*` activation and transport settings.
pub fn resolve(section: Option<Section>) -> Result<Option<Settings>> {
    settings_with_env(section, |name| std::env::var(name).ok())
}

/// Pure resolver parameterized by environment lookup so unit tests read no host environment or files.
pub fn settings_with_env(
    section: Option<Section>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<Settings>> {
    if let Some(disabled) = env_non_empty(&env, "OTEL_SDK_DISABLED") {
        match disabled.trim().to_ascii_lowercase().as_str() {
            "true" => return Ok(None),
            "false" => {}
            other => bail!("OTEL_SDK_DISABLED must be \"true\" or \"false\", got {other:?}"),
        }
    }

    let exporter_otlp = if let Some(exporter) = env_non_empty(&env, "OTEL_TRACES_EXPORTER") {
        match exporter.trim().to_ascii_lowercase().as_str() {
            "none" => return Ok(None),
            "otlp" => true,
            other => {
                bail!("OTEL_TRACES_EXPORTER `{other}` is unsupported; use \"otlp\" or \"none\"")
            }
        }
    } else {
        false
    };

    let has_env_endpoint = env_non_empty(&env, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
        || env_non_empty(&env, "OTEL_EXPORTER_OTLP_ENDPOINT").is_some();

    let Some(section) = section else {
        if !exporter_otlp && !has_env_endpoint {
            return Ok(None);
        }
        return resolve_section(Section::default(), &env).map(Some);
    };

    resolve_section(section, &env).map(Some)
}

fn resolve_section(section: Section, env: &impl Fn(&str) -> Option<String>) -> Result<Settings> {
    let protocol = resolve_protocol(section.protocol.as_deref(), env)?;
    let endpoint = section
        .endpoint
        .as_deref()
        .map(|raw| parse_toml_endpoint(raw, protocol))
        .transpose()?;
    let service_name = section
        .service_name
        .as_deref()
        .map(parse_service_name)
        .transpose()?;
    let headers = parse_toml_headers(&section.headers)?;
    let grpc_uses_tls = resolve_grpc_uses_tls(protocol, endpoint.as_deref(), env);

    Ok(Settings {
        endpoint,
        protocol,
        service_name,
        headers,
        grpc_uses_tls,
    })
}

fn env_non_empty(env: &impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).filter(|value| !value.trim().is_empty())
}

fn pick_env<'a>(
    env: &impl Fn(&str) -> Option<String>,
    signal_var: &'a str,
    generic_var: &'a str,
) -> Option<(&'a str, String)> {
    if let Some(val) = env_non_empty(env, signal_var) {
        return Some((signal_var, val));
    }
    env_non_empty(env, generic_var).map(|val| (generic_var, val))
}

fn resolve_protocol(toml: Option<&str>, env: &impl Fn(&str) -> Option<String>) -> Result<Protocol> {
    if let Some(raw) = toml {
        return parse_protocol("otel.protocol", raw);
    }
    if let Some((source, raw)) = pick_env(
        env,
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        "OTEL_EXPORTER_OTLP_PROTOCOL",
    ) {
        return parse_protocol(source, &raw);
    }
    Ok(Protocol::HttpProtobuf)
}

fn parse_protocol(source: &str, raw: &str) -> Result<Protocol> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "http/protobuf" => Ok(Protocol::HttpProtobuf),
        "http/json" => Ok(Protocol::HttpJson),
        "grpc" => Ok(Protocol::Grpc),
        other => bail!(
            "{source} `{other}` is unsupported; use \"http/protobuf\", \"http/json\", or \"grpc\""
        ),
    }
}

fn parse_toml_endpoint(raw: &str, protocol: Protocol) -> Result<String> {
    let raw = raw.trim();
    ensure!(!raw.is_empty(), "otel.endpoint must not be empty");
    let mut url = Url::parse(raw).with_context(|| format!("invalid otel.endpoint `{raw}`"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.has_host(),
        "invalid otel.endpoint `{raw}`: expected an http or https URL with a host"
    );
    if protocol != Protocol::Grpc && matches!(url.path(), "" | "/") {
        url.set_path("/v1/traces");
    }
    if protocol == Protocol::Grpc
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
    {
        return Ok(url.as_str().trim_end_matches('/').to_owned());
    }
    Ok(url.into())
}

fn parse_service_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "otel.service_name must not be empty");
    Ok(trimmed.to_owned())
}

fn parse_toml_headers(raw_headers: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (k, v) in raw_headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes())
            .with_context(|| format!("invalid otel.headers key `{k}`"))?;
        HeaderValue::from_str(v)
            .with_context(|| format!("invalid otel.headers value for `{k}`"))?;
        out.insert(name.as_str().to_owned(), v.clone());
    }
    Ok(out)
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &[u8]) -> bool {
    haystack
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn resolve_grpc_uses_tls(
    protocol: Protocol,
    toml_endpoint: Option<&str>,
    env: &impl Fn(&str) -> Option<String>,
) -> bool {
    if protocol != Protocol::Grpc {
        return false;
    }
    let env_endpoint = env_non_empty(env, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .or_else(|| env_non_empty(env, "OTEL_EXPORTER_OTLP_ENDPOINT"));
    let Some(effective) = toml_endpoint.or(env_endpoint.as_deref()) else {
        return false;
    };
    let effective = effective.trim();
    if starts_with_ignore_ascii_case(effective, b"https://") {
        return true;
    }
    if starts_with_ignore_ascii_case(effective, b"http://") {
        return false;
    }
    !env("OTEL_EXPORTER_OTLP_TRACES_INSECURE")
        .or_else(|| env("OTEL_EXPORTER_OTLP_INSECURE"))
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn activation_and_opt_out() {
        struct Case<'a> {
            name: &'a str,
            toml: Option<&'a str>,
            env: &'a [(&'a str, &'a str)],
            want_enabled: Option<bool>,
            want_err: Option<&'a str>,
        }

        let cases = [
            Case {
                name: "absent config and absent env stays disabled",
                toml: None,
                env: &[],
                want_enabled: Some(false),
                want_err: None,
            },
            Case {
                name: "blank endpoint env stays disabled",
                toml: None,
                env: &[("OTEL_EXPORTER_OTLP_ENDPOINT", "   ")],
                want_enabled: Some(false),
                want_err: None,
            },
            Case {
                name: "empty otel table enables tracing",
                toml: Some(""),
                env: &[],
                want_enabled: Some(true),
                want_err: None,
            },
            Case {
                name: "OTEL_TRACES_EXPORTER=otlp enables tracing without table",
                toml: None,
                env: &[("OTEL_TRACES_EXPORTER", "otlp")],
                want_enabled: Some(true),
                want_err: None,
            },
            Case {
                name: "OTEL_EXPORTER_OTLP_ENDPOINT enables tracing without table",
                toml: None,
                env: &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318")],
                want_enabled: Some(true),
                want_err: None,
            },
            Case {
                name: "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT enables tracing without table",
                toml: None,
                env: &[(
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                    "http://collector:4318/v1/traces",
                )],
                want_enabled: Some(true),
                want_err: None,
            },
            Case {
                name: "OTEL_SDK_DISABLED=true overrides otel table",
                toml: Some("endpoint = \"http://collector:4318\""),
                env: &[("OTEL_SDK_DISABLED", "TRUE")],
                want_enabled: Some(false),
                want_err: None,
            },
            Case {
                name: "OTEL_SDK_DISABLED=false leaves tracing enabled",
                toml: Some(""),
                env: &[("OTEL_SDK_DISABLED", "false")],
                want_enabled: Some(true),
                want_err: None,
            },
            Case {
                name: "OTEL_TRACES_EXPORTER=none overrides otel table",
                toml: Some("endpoint = \"http://collector:4318\""),
                env: &[("OTEL_TRACES_EXPORTER", "none")],
                want_enabled: Some(false),
                want_err: None,
            },
            Case {
                name: "invalid OTEL_SDK_DISABLED fails",
                toml: Some(""),
                env: &[("OTEL_SDK_DISABLED", "yes")],
                want_enabled: None,
                want_err: Some("OTEL_SDK_DISABLED"),
            },
            Case {
                name: "unsupported OTEL_TRACES_EXPORTER fails",
                toml: Some(""),
                env: &[("OTEL_TRACES_EXPORTER", "console")],
                want_enabled: None,
                want_err: Some("OTEL_TRACES_EXPORTER"),
            },
        ];

        for case in cases {
            let section: Option<Section> = case.toml.map(|s| toml::from_str(s).unwrap());
            let got = settings_with_env(section, env_lookup(case.env));
            match (case.want_enabled, case.want_err) {
                (Some(expected), None) => {
                    assert_eq!(got.unwrap().is_some(), expected, "{}", case.name);
                }
                (None, Some(substr)) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(substr), "{}: {err}", case.name);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn protocol_precedence_and_validation() {
        struct Case<'a> {
            name: &'a str,
            toml: &'a str,
            env: &'a [(&'a str, &'a str)],
            want: Option<Protocol>,
            want_err: Option<&'a str>,
        }

        let cases = [
            Case {
                name: "defaults to http/protobuf",
                toml: "",
                env: &[],
                want: Some(Protocol::HttpProtobuf),
                want_err: None,
            },
            Case {
                name: "generic env sets protocol",
                toml: "",
                env: &[("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")],
                want: Some(Protocol::HttpJson),
                want_err: None,
            },
            Case {
                name: "signal env overrides generic env",
                toml: "",
                env: &[
                    ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
                    ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "GRPC"),
                ],
                want: Some(Protocol::Grpc),
                want_err: None,
            },
            Case {
                name: "blank signal env falls back to generic env",
                toml: "",
                env: &[
                    ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
                    ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "  "),
                ],
                want: Some(Protocol::Grpc),
                want_err: None,
            },
            Case {
                name: "toml protocol overrides signal env",
                toml: "protocol = \"http/json\"",
                env: &[("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "grpc")],
                want: Some(Protocol::HttpJson),
                want_err: None,
            },
            Case {
                name: "unknown toml protocol fails",
                toml: "protocol = \"thrift\"",
                env: &[],
                want: None,
                want_err: Some("otel.protocol"),
            },
            Case {
                name: "empty toml protocol fails",
                toml: "protocol = \"\"",
                env: &[],
                want: None,
                want_err: Some("otel.protocol"),
            },
        ];

        for case in cases {
            let section: Section = toml::from_str(case.toml).unwrap();
            let got = settings_with_env(Some(section), env_lookup(case.env));
            match (case.want, case.want_err) {
                (Some(want), None) => {
                    assert_eq!(got.unwrap().unwrap().protocol, want, "{}", case.name);
                }
                (None, Some(substr)) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(substr), "{}: {err}", case.name);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn toml_endpoint_normalization_and_validation() {
        struct Case<'a> {
            name: &'a str,
            toml: &'a str,
            env: &'a [(&'a str, &'a str)],
            want: Option<Option<&'a str>>,
            want_err: Option<&'a str>,
        }

        let cases = [
            Case {
                name: "env-only endpoint leaves settings.endpoint None",
                toml: "",
                env: &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318")],
                want: Some(None),
                want_err: None,
            },
            Case {
                name: "http root endpoint appends /v1/traces",
                toml: "endpoint = \"http://collector:4318\"",
                env: &[],
                want: Some(Some("http://collector:4318/v1/traces")),
                want_err: None,
            },
            Case {
                name: "http trailing slash appends /v1/traces",
                toml: "protocol = \"http/json\"\nendpoint = \"https://collector:4318/\"",
                env: &[],
                want: Some(Some("https://collector:4318/v1/traces")),
                want_err: None,
            },
            Case {
                name: "http custom path stays verbatim",
                toml: "endpoint = \"https://collector:4318/ingest/traces?x=1\"",
                env: &[],
                want: Some(Some("https://collector:4318/ingest/traces?x=1")),
                want_err: None,
            },
            Case {
                name: "grpc endpoint keeps scheme and strips root slash",
                toml: "protocol = \"grpc\"\nendpoint = \"https://collector:4317/\"",
                env: &[],
                want: Some(Some("https://collector:4317")),
                want_err: None,
            },
            Case {
                name: "empty endpoint rejected",
                toml: "endpoint = \"  \"",
                env: &[],
                want: None,
                want_err: Some("otel.endpoint must not be empty"),
            },
            Case {
                name: "non-http scheme rejected",
                toml: "endpoint = \"ftp://collector:4318\"",
                env: &[],
                want: None,
                want_err: Some("expected an http or https URL"),
            },
            Case {
                name: "schemeless grpc toml endpoint rejected",
                toml: "protocol = \"grpc\"\nendpoint = \"collector:4317\"",
                env: &[],
                want: None,
                want_err: Some("expected an http or https URL"),
            },
        ];

        for case in cases {
            let section: Section = toml::from_str(case.toml).unwrap();
            let got = settings_with_env(Some(section), env_lookup(case.env));
            match (case.want, case.want_err) {
                (Some(want), None) => {
                    assert_eq!(
                        got.unwrap().unwrap().endpoint.as_deref(),
                        want,
                        "{}",
                        case.name
                    );
                }
                (None, Some(substr)) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(substr), "{}: {err}", case.name);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn service_name_and_headers_validation() {
        struct ServiceCase<'a> {
            name: &'a str,
            toml: &'a str,
            want: Option<Option<&'a str>>,
            want_err: Option<&'a str>,
        }

        let service_cases = [
            ServiceCase {
                name: "absent service_name stays None for SDK env/default",
                toml: "",
                want: Some(None),
                want_err: None,
            },
            ServiceCase {
                name: "trimmed service_name stored",
                toml: "service_name = \"  billing-api  \"",
                want: Some(Some("billing-api")),
                want_err: None,
            },
            ServiceCase {
                name: "blank service_name fails",
                toml: "service_name = \"   \"",
                want: None,
                want_err: Some("otel.service_name must not be empty"),
            },
        ];

        for case in service_cases {
            let section: Section = toml::from_str(case.toml).unwrap();
            let got = settings_with_env(Some(section), env_lookup(&[]));
            match (case.want, case.want_err) {
                (Some(want), None) => {
                    assert_eq!(
                        got.unwrap().unwrap().service_name.as_deref(),
                        want,
                        "{}",
                        case.name
                    );
                }
                (None, Some(substr)) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(substr), "{}: {err}", case.name);
                }
                _ => unreachable!(),
            }
        }

        struct HeaderCase<'a> {
            name: &'a str,
            toml: &'a str,
            want: Option<&'a [(&'a str, &'a str)]>,
            want_err: Option<&'a str>,
        }

        let header_cases = [
            HeaderCase {
                name: "valid headers lowercased",
                toml: "[headers]\nAuthorization = \"Bearer tok\"\nUser-Agent = \"custom/1.0\"\n",
                want: Some(&[
                    ("authorization", "Bearer tok"),
                    ("user-agent", "custom/1.0"),
                ]),
                want_err: None,
            },
            HeaderCase {
                name: "invalid header name fails",
                toml: "[headers]\n\"bad header\" = \"x\"\n",
                want: None,
                want_err: Some("invalid otel.headers key"),
            },
            HeaderCase {
                name: "newline in header value fails",
                toml: "[headers]\nx-a = \"a\\nb\"\n",
                want: None,
                want_err: Some("invalid otel.headers value"),
            },
        ];

        for case in header_cases {
            let section: Section = toml::from_str(case.toml).unwrap();
            let got = settings_with_env(Some(section), env_lookup(&[]));
            match (case.want, case.want_err) {
                (Some(pairs), None) => {
                    let want: BTreeMap<String, String> = pairs
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect();
                    assert_eq!(got.unwrap().unwrap().headers, want, "{}", case.name);
                }
                (None, Some(substr)) => {
                    let err = got.unwrap_err().to_string();
                    assert!(err.contains(substr), "{}: {err}", case.name);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn grpc_uses_tls_matrix() {
        struct Case<'a> {
            name: &'a str,
            toml: &'a str,
            env: &'a [(&'a str, &'a str)],
            want: bool,
        }

        let cases = [
            Case {
                name: "http/protobuf ignores https endpoint for grpc_uses_tls",
                toml: "endpoint = \"https://collector:4318\"",
                env: &[],
                want: false,
            },
            Case {
                name: "grpc default endpoint is plaintext",
                toml: "protocol = \"grpc\"",
                env: &[],
                want: false,
            },
            Case {
                name: "grpc toml https enables tls",
                toml: "protocol = \"grpc\"\nendpoint = \"https://collector:4317\"",
                env: &[],
                want: true,
            },
            Case {
                name: "grpc toml http disables tls",
                toml: "protocol = \"grpc\"\nendpoint = \"http://collector:4317\"",
                env: &[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "https://ignored:4317")],
                want: false,
            },
            Case {
                name: "grpc env https enables tls",
                toml: "protocol = \"grpc\"",
                env: &[("OTEL_EXPORTER_OTLP_ENDPOINT", "HTTPS://collector:4317")],
                want: true,
            },
            Case {
                name: "grpc env http disables tls",
                toml: "protocol = \"grpc\"",
                env: &[(
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                    "HTTP://collector:4317",
                )],
                want: false,
            },
            Case {
                name: "schemeless env endpoint defaults tls on",
                toml: "protocol = \"grpc\"",
                env: &[("OTEL_EXPORTER_OTLP_ENDPOINT", "collector:4317")],
                want: true,
            },
            Case {
                name: "schemeless env endpoint with insecure=true disables tls",
                toml: "protocol = \"grpc\"",
                env: &[
                    ("OTEL_EXPORTER_OTLP_ENDPOINT", "collector:4317"),
                    ("OTEL_EXPORTER_OTLP_INSECURE", "TRUE"),
                ],
                want: false,
            },
            Case {
                name: "empty signal insecure blocks generic insecure=true fallback",
                toml: "protocol = \"grpc\"",
                env: &[
                    ("OTEL_EXPORTER_OTLP_ENDPOINT", "collector:4317"),
                    ("OTEL_EXPORTER_OTLP_TRACES_INSECURE", ""),
                    ("OTEL_EXPORTER_OTLP_INSECURE", "true"),
                ],
                want: true,
            },
        ];

        for case in cases {
            let section: Section = toml::from_str(case.toml).unwrap();
            let got = settings_with_env(Some(section), env_lookup(case.env))
                .unwrap()
                .unwrap();
            assert_eq!(got.grpc_uses_tls, case.want, "{}", case.name);
        }
    }

    #[test]
    fn removed_toml_fields_are_rejected() {
        struct Case<'a> {
            name: &'a str,
            toml: &'a str,
        }

        let cases = [
            Case {
                name: "insecure removed",
                toml: "insecure = true",
            },
            Case {
                name: "service_version removed",
                toml: "service_version = \"1.0.0\"",
            },
            Case {
                name: "compression removed",
                toml: "compression = \"gzip\"",
            },
            Case {
                name: "sampler removed",
                toml: "sampler = \"always_on\"",
            },
            Case {
                name: "sample_ratio removed",
                toml: "sample_ratio = 0.5",
            },
            Case {
                name: "max_queue_size removed",
                toml: "max_queue_size = 1024",
            },
            Case {
                name: "max_export_batch_size removed",
                toml: "max_export_batch_size = 256",
            },
            Case {
                name: "schedule_delay_ms removed",
                toml: "schedule_delay_ms = 1000",
            },
            Case {
                name: "export_timeout_secs removed",
                toml: "export_timeout_secs = 5",
            },
            Case {
                name: "max_concurrent_exports removed",
                toml: "max_concurrent_exports = 2",
            },
            Case {
                name: "certificate removed",
                toml: "certificate = \"ca.pem\"",
            },
            Case {
                name: "client_certificate removed",
                toml: "client_certificate = \"cert.pem\"",
            },
            Case {
                name: "client_key removed",
                toml: "client_key = \"key.pem\"",
            },
            Case {
                name: "resource table removed",
                toml: "[resource]\n\"deployment.environment\" = \"prod\"\n",
            },
        ];

        for case in cases {
            let err = toml::from_str::<Section>(case.toml)
                .expect_err(case.name)
                .to_string();
            assert!(
                err.contains("unknown field"),
                "{}: unexpected error {err}",
                case.name
            );
        }
    }
}
