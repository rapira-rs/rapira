//! OpenTelemetry configuration resolved from `rapira.toml` and `OTEL_*` environment variables.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use http::header::{HeaderName, HeaderValue};
use opentelemetry_sdk::trace::{BatchConfig, BatchConfigBuilder, Sampler, SpanLimits};
use percent_encoding::percent_decode_str;
use rapira_config::{nonzero_timeout, opt_path};
use serde::Deserialize;
use url::Url;

const DEFAULT_HTTP_ENDPOINT: &str = "http://localhost:4318/v1/traces";
const DEFAULT_GRPC_ENDPOINT: &str = "http://localhost:4317";
const MAX_MS: u64 = 86_400_000;

/// The optional `[otel]` table in `rapira.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub endpoint: Option<String>,
    pub protocol: Option<String>,
    pub insecure: Option<bool>,
    pub service_name: Option<String>,
    pub service_version: Option<String>,
    pub compression: Option<String>,
    pub sampler: Option<String>,
    pub sample_ratio: Option<f64>,
    pub max_queue_size: Option<usize>,
    pub max_export_batch_size: Option<usize>,
    pub schedule_delay_ms: Option<u64>,
    pub export_timeout_secs: Option<u64>,
    pub max_concurrent_exports: Option<usize>,
    pub certificate: Option<String>,
    pub client_certificate: Option<String>,
    pub client_key: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub resource: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    HttpProtobuf,
    HttpJson,
    Grpc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SamplerConfig {
    AlwaysOn,
    AlwaysOff,
    TraceIdRatio(f64),
    ParentBasedAlwaysOn,
    ParentBasedAlwaysOff,
    ParentBasedTraceIdRatio(f64),
}

impl SamplerConfig {
    pub(crate) fn into_sdk(self) -> Sampler {
        match self {
            Self::AlwaysOn => Sampler::AlwaysOn,
            Self::AlwaysOff => Sampler::AlwaysOff,
            Self::TraceIdRatio(r) => Sampler::TraceIdRatioBased(r),
            Self::ParentBasedAlwaysOn => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
            Self::ParentBasedAlwaysOff => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
            Self::ParentBasedTraceIdRatio(r) => {
                Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(r)))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchSettings {
    pub max_queue_size: usize,
    pub max_export_batch_size: usize,
    pub schedule_delay: Duration,
    pub export_timeout: Duration,
    pub max_concurrent_exports: usize,
}

impl BatchSettings {
    pub(crate) fn to_sdk(&self) -> BatchConfig {
        BatchConfigBuilder::default()
            .with_max_queue_size(self.max_queue_size)
            .with_max_export_batch_size(self.max_export_batch_size)
            .with_scheduled_delay(self.schedule_delay)
            .with_max_export_timeout(self.export_timeout)
            .with_max_concurrent_exports(self.max_concurrent_exports)
            .build()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanLimitSettings {
    pub max_attributes_per_span: u32,
    pub max_events_per_span: u32,
    pub max_links_per_span: u32,
    pub max_attributes_per_event: u32,
    pub max_attributes_per_link: u32,
}

impl From<SpanLimitSettings> for SpanLimits {
    fn from(s: SpanLimitSettings) -> Self {
        Self {
            max_attributes_per_span: s.max_attributes_per_span,
            max_events_per_span: s.max_events_per_span,
            max_links_per_span: s.max_links_per_span,
            max_attributes_per_event: s.max_attributes_per_event,
            max_attributes_per_link: s.max_attributes_per_link,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsSettings {
    pub ca_cert: Option<PathBuf>,
    pub client_identity: Option<(PathBuf, PathBuf)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub endpoint: String,
    pub protocol: Protocol,
    pub compression: Compression,
    pub export_timeout: Duration,
    pub headers: BTreeMap<String, String>,
    pub resource_attrs: BTreeMap<String, String>,
    pub sampler: SamplerConfig,
    pub batch: BatchSettings,
    pub span_limits: SpanLimitSettings,
    pub tls: TlsSettings,
    pub propagate_tracecontext: bool,
    pub unsupported_propagators: Vec<String>,
}

/// Resolves `[otel]` and process `OTEL_*` environment variables, verifying configured TLS files exist and warning on unsupported propagators.
pub fn resolve(section: Option<Section>, dir: &Path) -> Result<Option<Settings>> {
    let settings = settings_with_env(section, dir, |name| std::env::var(name).ok())?;
    let Some(settings) = settings else {
        return Ok(None);
    };
    if let Some(ca) = &settings.tls.ca_cert {
        rapira_bundle::read(ca)
            .with_context(|| format!("reading OpenTelemetry CA certificate {}", ca.display()))?;
    }
    if let Some((cert, key)) = &settings.tls.client_identity {
        rapira_bundle::read(cert).with_context(|| {
            format!(
                "reading OpenTelemetry client certificate {}",
                cert.display()
            )
        })?;
        rapira_bundle::read(key)
            .with_context(|| format!("reading OpenTelemetry client key {}", key.display()))?;
    }
    if !settings.unsupported_propagators.is_empty() {
        tracing::warn!(
            target: "otel",
            propagators = %settings.unsupported_propagators.join(", "),
            "ignoring unsupported OTEL_PROPAGATORS entries; only tracecontext and baggage are supported"
        );
    }
    Ok(Some(settings))
}

/// Pure resolver parameterized by environment lookup so unit tests read no host environment or disk files.
pub fn settings_with_env(
    section: Option<Section>,
    dir: &Path,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<Settings>> {
    if let Some(disabled) = env_non_empty(&env, "OTEL_SDK_DISABLED") {
        match disabled.trim().to_ascii_lowercase().as_str() {
            "true" => return Ok(None),
            "false" => {}
            other => bail!("OTEL_SDK_DISABLED must be \"true\" or \"false\", got {other:?}"),
        }
    }

    let forced_enable = match env_non_empty(&env, "OTEL_TRACES_EXPORTER") {
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "none" => return Ok(None),
            "otlp" => true,
            other => bail!("OTEL_TRACES_EXPORTER must be \"otlp\" or \"none\", got {other:?}"),
        },
        None => false,
    };

    let has_env_endpoint = env_non_empty(&env, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
        || env_non_empty(&env, "OTEL_EXPORTER_OTLP_ENDPOINT").is_some();

    if section.is_none() && !forced_enable && !has_env_endpoint {
        return Ok(None);
    }

    let section = section.unwrap_or_default();

    let protocol = resolve_protocol(section.protocol.as_deref(), &env)?;
    let insecure = resolve_insecure(section.insecure, &env)?;
    let endpoint = resolve_endpoint(section.endpoint.as_deref(), protocol, insecure, &env)?;
    let tls = resolve_tls(&section, dir, &env)?;
    let compression = resolve_compression(section.compression.as_deref(), &env)?;
    let export_timeout = resolve_export_timeout(section.export_timeout_secs, &env)?;
    let headers = resolve_headers(&section.headers, &env)?;
    let resource_attrs = resolve_resource(&section, &env)?;
    let sampler = resolve_sampler(section.sampler.as_deref(), section.sample_ratio, &env)?;
    let batch = resolve_batch(&section, &env)?;
    let span_limits = resolve_span_limits(&env)?;
    let (propagate_tracecontext, unsupported_propagators) = resolve_propagators(&env);

    Ok(Some(Settings {
        endpoint,
        protocol,
        compression,
        export_timeout,
        headers,
        resource_attrs,
        sampler,
        batch,
        span_limits,
        tls,
        propagate_tracecontext,
        unsupported_propagators,
    }))
}

fn env_non_empty(env: &impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).filter(|v| !v.trim().is_empty())
}

fn pick_env(
    env: &impl Fn(&str) -> Option<String>,
    signal: &'static str,
    generic: &'static str,
) -> Option<(&'static str, String)> {
    env_non_empty(env, signal)
        .map(|v| (signal, v))
        .or_else(|| env_non_empty(env, generic).map(|v| (generic, v)))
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
            "{source} `{other}` is unknown; use \"http/protobuf\", \"http/json\", or \"grpc\""
        ),
    }
}

fn resolve_insecure(toml: Option<bool>, env: &impl Fn(&str) -> Option<String>) -> Result<bool> {
    if let Some(v) = toml {
        return Ok(v);
    }
    if let Some((source, raw)) = pick_env(
        env,
        "OTEL_EXPORTER_OTLP_TRACES_INSECURE",
        "OTEL_EXPORTER_OTLP_INSECURE",
    ) {
        return parse_bool(source, &raw);
    }
    Ok(false)
}

fn parse_bool(source: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => bail!("{source} must be \"true\" or \"false\", got {other:?}"),
    }
}

fn has_scheme(raw: &str) -> bool {
    raw.split(['?', '#'])
        .next()
        .is_some_and(|head| head.contains("://"))
}

fn parse_endpoint_url(source: &str, raw: &str, protocol: Protocol, insecure: bool) -> Result<Url> {
    let raw = raw.trim();
    ensure!(!raw.is_empty(), "{source} must not be empty");
    let candidate = if protocol == Protocol::Grpc && !has_scheme(raw) {
        let scheme = if insecure { "http://" } else { "https://" };
        format!("{scheme}{raw}")
    } else {
        raw.to_owned()
    };
    let url = Url::parse(&candidate).with_context(|| format!("invalid {source} `{raw}`"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.has_host(),
        "invalid {source} `{raw}`: expected an http or https URL with a host"
    );
    Ok(url)
}

fn format_endpoint_url(url: &Url, protocol: Protocol) -> String {
    if protocol == Protocol::Grpc
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
    {
        return url.as_str().trim_end_matches('/').to_owned();
    }
    url.to_string()
}

fn resolve_endpoint(
    toml: Option<&str>,
    protocol: Protocol,
    insecure: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String> {
    if let Some(raw) = toml {
        let mut url = parse_endpoint_url("otel.endpoint", raw, protocol, insecure)?;
        if protocol != Protocol::Grpc && matches!(url.path(), "" | "/") {
            url.set_path("/v1/traces");
        }
        return Ok(format_endpoint_url(&url, protocol));
    }
    if let Some(raw) = env_non_empty(env, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") {
        let url = parse_endpoint_url(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            &raw,
            protocol,
            insecure,
        )?;
        return Ok(format_endpoint_url(&url, protocol));
    }
    if let Some(raw) = env_non_empty(env, "OTEL_EXPORTER_OTLP_ENDPOINT") {
        let mut url = parse_endpoint_url("OTEL_EXPORTER_OTLP_ENDPOINT", &raw, protocol, insecure)?;
        if protocol != Protocol::Grpc {
            let base = url.path().trim_end_matches('/');
            let next = format!("{base}/v1/traces");
            url.set_path(&next);
        }
        return Ok(format_endpoint_url(&url, protocol));
    }
    Ok(match protocol {
        Protocol::Grpc => DEFAULT_GRPC_ENDPOINT.to_owned(),
        Protocol::HttpProtobuf | Protocol::HttpJson => DEFAULT_HTTP_ENDPOINT.to_owned(),
    })
}

fn resolve_tls(
    section: &Section,
    dir: &Path,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<TlsSettings> {
    let ca_cert = resolve_path(
        dir,
        section.certificate.as_deref(),
        "OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
        env,
    )?;
    let client_cert = resolve_path(
        dir,
        section.client_certificate.as_deref(),
        "OTEL_EXPORTER_OTLP_TRACES_CLIENT_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE",
        env,
    )?;
    let client_key = resolve_path(
        dir,
        section.client_key.as_deref(),
        "OTEL_EXPORTER_OTLP_TRACES_CLIENT_KEY",
        "OTEL_EXPORTER_OTLP_CLIENT_KEY",
        env,
    )?;
    let client_identity = match (client_cert, client_key) {
        (Some(cert), Some(key)) => Some((cert, key)),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            bail!("both client_certificate and client_key must be configured together")
        }
    };
    Ok(TlsSettings {
        ca_cert,
        client_identity,
    })
}

fn resolve_path(
    dir: &Path,
    toml: Option<&str>,
    signal_env: &'static str,
    generic_env: &'static str,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<PathBuf>> {
    if let Some(path) = opt_path(dir, toml)? {
        return Ok(Some(path));
    }
    if let Some((_, raw)) = pick_env(env, signal_env, generic_env) {
        return Ok(Some(std::path::absolute(Path::new(raw.trim()))?));
    }
    Ok(None)
}

fn resolve_compression(
    toml: Option<&str>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Compression> {
    if let Some(raw) = toml {
        return parse_compression("otel.compression", raw);
    }
    if let Some((source, raw)) = pick_env(
        env,
        "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION",
        "OTEL_EXPORTER_OTLP_COMPRESSION",
    ) {
        return parse_compression(source, &raw);
    }
    Ok(Compression::None)
}

fn parse_compression(source: &str, raw: &str) -> Result<Compression> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(Compression::None),
        "gzip" => Ok(Compression::Gzip),
        "zstd" => Ok(Compression::Zstd),
        other => bail!("{source} `{other}` is unknown; use \"none\", \"gzip\", or \"zstd\""),
    }
}

fn resolve_export_timeout(
    toml_secs: Option<u64>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Duration> {
    if let Some(secs) = toml_secs {
        return nonzero_timeout("otel", "export_timeout_secs", secs);
    }
    if let Some((source, raw)) = pick_env(
        env,
        "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
        "OTEL_EXPORTER_OTLP_TIMEOUT",
    ) {
        return parse_ms(source, &raw);
    }
    Ok(Duration::from_secs(10))
}

fn parse_ms(source: &str, raw: &str) -> Result<Duration> {
    let ms: u64 = raw
        .trim()
        .parse()
        .with_context(|| format!("{source} `{raw}` must be a positive integer in milliseconds"))?;
    ensure!(
        (1..=MAX_MS).contains(&ms),
        "{source} {ms} must be between 1 and {MAX_MS} ms"
    );
    Ok(Duration::from_millis(ms))
}

fn resolve_headers(
    toml_headers: &BTreeMap<String, String>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (k, v) in toml_headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes())
            .with_context(|| format!("invalid otel.headers key `{k}`"))?;
        HeaderValue::from_str(v)
            .with_context(|| format!("invalid otel.headers value for `{k}`"))?;
        out.insert(name.as_str().to_owned(), v.clone());
    }

    let env_headers = pick_env(
        env,
        "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        "OTEL_EXPORTER_OTLP_HEADERS",
    );

    if let Some((source, raw)) = env_headers {
        for item in raw.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let Some((k, v)) = item.split_once('=') else {
                bail!("invalid {source} entry `{item}`: expected key=value");
            };
            let k = k.trim();
            let name = HeaderName::from_bytes(k.as_bytes())
                .with_context(|| format!("invalid header name `{k}` in {source}"))?;
            let decoded = percent_decode_str(v.trim())
                .decode_utf8()
                .with_context(|| {
                    format!("header value for `{k}` in {source} is not valid UTF-8")
                })?;
            HeaderValue::from_str(&decoded)
                .with_context(|| format!("invalid header value for `{k}` in {source}"))?;
            out.insert(name.as_str().to_owned(), decoded.into_owned());
        }
    }
    Ok(out)
}

fn resolve_resource(
    section: &Section,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<BTreeMap<String, String>> {
    let mut attrs = BTreeMap::new();
    attrs.insert("service.name".to_owned(), "rapira".to_owned());
    attrs.insert("telemetry.sdk.name".to_owned(), "rapira".to_owned());
    attrs.insert("telemetry.sdk.language".to_owned(), "rust".to_owned());
    attrs.insert(
        "telemetry.sdk.version".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );

    if let Some(raw) = env_non_empty(env, "OTEL_RESOURCE_ATTRIBUTES") {
        for item in raw.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let Some((k, v)) = item.split_once('=') else {
                bail!("invalid OTEL_RESOURCE_ATTRIBUTES entry `{item}`: expected key=value");
            };
            let k = k.trim();
            ensure!(
                !k.is_empty(),
                "OTEL_RESOURCE_ATTRIBUTES contains an empty attribute key"
            );
            let decoded = percent_decode_str(v.trim())
                .decode_utf8()
                .with_context(|| {
                    format!("OTEL_RESOURCE_ATTRIBUTES value for `{k}` is not valid UTF-8")
                })?;
            attrs.insert(k.to_owned(), decoded.into_owned());
        }
    }

    if let Some(svc) = env_non_empty(env, "OTEL_SERVICE_NAME") {
        attrs.insert("service.name".to_owned(), svc.trim().to_owned());
    }

    for (k, v) in &section.resource {
        ensure!(!k.trim().is_empty(), "otel.resource key must not be empty");
        attrs.insert(k.clone(), v.clone());
    }

    if let Some(svc) = &section.service_name {
        ensure!(
            !svc.trim().is_empty(),
            "otel.service_name must not be empty"
        );
        attrs.insert("service.name".to_owned(), svc.clone());
    }
    if let Some(ver) = &section.service_version {
        ensure!(
            !ver.trim().is_empty(),
            "otel.service_version must not be empty"
        );
        attrs.insert("service.version".to_owned(), ver.clone());
    }
    Ok(attrs)
}

#[derive(Clone, Copy)]
enum SamplerKind {
    AlwaysOn,
    AlwaysOff,
    TraceIdRatio,
    ParentBasedAlwaysOn,
    ParentBasedAlwaysOff,
    ParentBasedTraceIdRatio,
}

fn resolve_sampler(
    toml_sampler: Option<&str>,
    toml_ratio: Option<f64>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<SamplerConfig> {
    let raw_sampler = toml_sampler
        .map(|s| ("otel.sampler", s.to_owned()))
        .or_else(|| env_non_empty(env, "OTEL_TRACES_SAMPLER").map(|s| ("OTEL_TRACES_SAMPLER", s)));

    let kind = match raw_sampler {
        Some((source, raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "always_on" => SamplerKind::AlwaysOn,
            "always_off" => SamplerKind::AlwaysOff,
            "traceidratio" => SamplerKind::TraceIdRatio,
            "parentbased_always_on" => SamplerKind::ParentBasedAlwaysOn,
            "parentbased_always_off" => SamplerKind::ParentBasedAlwaysOff,
            "parentbased_traceidratio" => SamplerKind::ParentBasedTraceIdRatio,
            other => bail!(
                "{source} `{other}` is unknown; use always_on, always_off, traceidratio, parentbased_always_on, parentbased_always_off, or parentbased_traceidratio"
            ),
        },
        None => SamplerKind::ParentBasedAlwaysOn,
    };

    let needs_ratio = matches!(
        kind,
        SamplerKind::TraceIdRatio | SamplerKind::ParentBasedTraceIdRatio
    );
    if !needs_ratio {
        if toml_ratio.is_some() {
            bail!(
                "otel.sample_ratio applies only when sampler is \"traceidratio\" or \"parentbased_traceidratio\""
            );
        }
        return Ok(match kind {
            SamplerKind::AlwaysOn => SamplerConfig::AlwaysOn,
            SamplerKind::AlwaysOff => SamplerConfig::AlwaysOff,
            SamplerKind::ParentBasedAlwaysOn => SamplerConfig::ParentBasedAlwaysOn,
            SamplerKind::ParentBasedAlwaysOff => SamplerConfig::ParentBasedAlwaysOff,
            SamplerKind::TraceIdRatio | SamplerKind::ParentBasedTraceIdRatio => unreachable!(),
        });
    }

    let (ratio_source, ratio) = if let Some(r) = toml_ratio {
        ("otel.sample_ratio", r)
    } else if let Some(raw) = env_non_empty(env, "OTEL_TRACES_SAMPLER_ARG") {
        let parsed: f64 = raw
            .trim()
            .parse()
            .with_context(|| format!("OTEL_TRACES_SAMPLER_ARG `{raw}` must be a float"))?;
        ("OTEL_TRACES_SAMPLER_ARG", parsed)
    } else {
        ("default", 1.0)
    };
    ensure!(
        ratio.is_finite() && (0.0..=1.0).contains(&ratio),
        "{ratio_source} {ratio} must be a finite number between 0.0 and 1.0"
    );
    Ok(match kind {
        SamplerKind::TraceIdRatio => SamplerConfig::TraceIdRatio(ratio),
        SamplerKind::ParentBasedTraceIdRatio => SamplerConfig::ParentBasedTraceIdRatio(ratio),
        _ => unreachable!(),
    })
}

fn parse_positive_usize(source: &str, raw: &str) -> Result<usize> {
    let val: usize = raw
        .trim()
        .parse()
        .with_context(|| format!("{source} `{raw}` must be a positive integer"))?;
    ensure!(val >= 1, "{source} must be at least 1");
    Ok(val)
}

fn resolve_batch(
    section: &Section,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<BatchSettings> {
    let max_queue_size = if let Some(v) = section.max_queue_size {
        ensure!(v >= 1, "otel.max_queue_size must be at least 1");
        v
    } else if let Some(raw) = env_non_empty(env, "OTEL_BSP_MAX_QUEUE_SIZE") {
        parse_positive_usize("OTEL_BSP_MAX_QUEUE_SIZE", &raw)?
    } else {
        2048
    };

    let max_export_batch_size = if let Some(v) = section.max_export_batch_size {
        ensure!(v >= 1, "otel.max_export_batch_size must be at least 1");
        ensure!(
            v <= max_queue_size,
            "otel.max_export_batch_size ({v}) exceeds max_queue_size ({max_queue_size})"
        );
        v
    } else if let Some(raw) = env_non_empty(env, "OTEL_BSP_MAX_EXPORT_BATCH_SIZE") {
        parse_positive_usize("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", &raw)?.min(max_queue_size)
    } else {
        512.min(max_queue_size)
    };

    let schedule_delay = if let Some(ms) = section.schedule_delay_ms {
        ensure!(
            (1..=MAX_MS).contains(&ms),
            "otel.schedule_delay_ms {ms} must be between 1 and {MAX_MS} ms"
        );
        Duration::from_millis(ms)
    } else if let Some(raw) = env_non_empty(env, "OTEL_BSP_SCHEDULE_DELAY") {
        parse_ms("OTEL_BSP_SCHEDULE_DELAY", &raw)?
    } else {
        Duration::from_millis(5000)
    };

    let export_timeout = if let Some(raw) = env_non_empty(env, "OTEL_BSP_EXPORT_TIMEOUT") {
        parse_ms("OTEL_BSP_EXPORT_TIMEOUT", &raw)?
    } else {
        Duration::from_millis(30_000)
    };

    let max_concurrent_exports = if let Some(v) = section.max_concurrent_exports {
        ensure!(v >= 1, "otel.max_concurrent_exports must be at least 1");
        v
    } else if let Some(raw) = env_non_empty(env, "OTEL_BSP_MAX_CONCURRENT_EXPORTS") {
        parse_positive_usize("OTEL_BSP_MAX_CONCURRENT_EXPORTS", &raw)?
    } else {
        1
    };

    Ok(BatchSettings {
        max_queue_size,
        max_export_batch_size,
        schedule_delay,
        export_timeout,
        max_concurrent_exports,
    })
}

fn parse_u32_env(env: &impl Fn(&str) -> Option<String>, name: &str) -> Result<Option<u32>> {
    let Some(raw) = env_non_empty(env, name) else {
        return Ok(None);
    };
    let val: u32 = raw
        .trim()
        .parse()
        .with_context(|| format!("{name} `{raw}` must be an unsigned integer"))?;
    Ok(Some(val))
}

fn resolve_span_limits(env: &impl Fn(&str) -> Option<String>) -> Result<SpanLimitSettings> {
    let attr_global = parse_u32_env(env, "OTEL_ATTRIBUTE_COUNT_LIMIT")?;
    let max_attributes_per_span = parse_u32_env(env, "OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT")?
        .or(attr_global)
        .unwrap_or(128);
    let max_attributes_per_event = parse_u32_env(env, "OTEL_EVENT_ATTRIBUTE_COUNT_LIMIT")?
        .or(attr_global)
        .unwrap_or(128);
    let max_attributes_per_link = parse_u32_env(env, "OTEL_LINK_ATTRIBUTE_COUNT_LIMIT")?
        .or(attr_global)
        .unwrap_or(128);
    let max_events_per_span = parse_u32_env(env, "OTEL_SPAN_EVENT_COUNT_LIMIT")?.unwrap_or(128);
    let max_links_per_span = parse_u32_env(env, "OTEL_SPAN_LINK_COUNT_LIMIT")?.unwrap_or(128);
    Ok(SpanLimitSettings {
        max_attributes_per_span,
        max_events_per_span,
        max_links_per_span,
        max_attributes_per_event,
        max_attributes_per_link,
    })
}

fn resolve_propagators(env: &impl Fn(&str) -> Option<String>) -> (bool, Vec<String>) {
    let Some(raw) = env_non_empty(env, "OTEL_PROPAGATORS") else {
        return (true, Vec::new());
    };
    let tokens: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.as_slice() == ["none"] {
        return (false, Vec::new());
    }
    let mut propagate_tracecontext = false;
    let mut unsupported = Vec::new();
    for token in tokens {
        match token.as_str() {
            "tracecontext" => propagate_tracecontext = true,
            "baggage" => {}
            _ => unsupported.push(token),
        }
    }
    (propagate_tracecontext, unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_map(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|&&(k, _)| k == name)
                .map(|&(_, v)| v.to_owned())
        }
    }

    #[test]
    fn activation_matrix() {
        struct Case {
            name: &'static str,
            toml: Option<&'static str>,
            env: &'static [(&'static str, &'static str)],
            want_active: Result<bool, &'static str>,
        }
        let cases = [
            Case {
                name: "absent table and empty env disables otel",
                toml: None,
                env: &[],
                want_active: Ok(false),
            },
            Case {
                name: "empty [otel] table activates otel with defaults",
                toml: Some(""),
                env: &[],
                want_active: Ok(true),
            },
            Case {
                name: "OTEL_SDK_DISABLED=true overrides [otel] table",
                toml: Some("endpoint = \"http://collector:4318\""),
                env: &[("OTEL_SDK_DISABLED", "TRUE")],
                want_active: Ok(false),
            },
            Case {
                name: "OTEL_TRACES_EXPORTER=none overrides [otel] table",
                toml: Some("endpoint = \"http://collector:4318\""),
                env: &[("OTEL_TRACES_EXPORTER", "None")],
                want_active: Ok(false),
            },
            Case {
                name: "OTEL_TRACES_EXPORTER=otlp activates without [otel] table",
                toml: None,
                env: &[("OTEL_TRACES_EXPORTER", "otlp")],
                want_active: Ok(true),
            },
            Case {
                name: "OTEL_EXPORTER_OTLP_ENDPOINT activates without [otel] table",
                toml: None,
                env: &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318")],
                want_active: Ok(true),
            },
            Case {
                name: "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT activates without [otel] table",
                toml: None,
                env: &[(
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                    "http://collector:4318/v1/traces",
                )],
                want_active: Ok(true),
            },
            Case {
                name: "invalid OTEL_TRACES_EXPORTER fails",
                toml: None,
                env: &[("OTEL_TRACES_EXPORTER", "jaeger")],
                want_active: Err("OTEL_TRACES_EXPORTER must be \"otlp\" or \"none\""),
            },
        ];

        for case in cases {
            let section = case.toml.map(|t| toml::from_str::<Section>(t).unwrap());
            let got = settings_with_env(section, Path::new("/w"), env_map(case.env));
            match (got, case.want_active) {
                (Ok(res), Ok(want)) => assert_eq!(res.is_some(), want, "{}", case.name),
                (Err(err), Err(needle)) => {
                    let msg = format!("{err:#}");
                    assert!(msg.contains(needle), "{}: {msg}", case.name);
                }
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn precedence_endpoints_headers_and_resource() {
        struct Case {
            name: &'static str,
            toml: Option<&'static str>,
            env: &'static [(&'static str, &'static str)],
            want_endpoint: &'static str,
            want_protocol: Protocol,
            want_compression: Compression,
            want_timeout_ms: u64,
        }
        let cases = [
            Case {
                name: "http default endpoint and protocol",
                toml: Some(""),
                env: &[],
                want_endpoint: "http://localhost:4318/v1/traces",
                want_protocol: Protocol::HttpProtobuf,
                want_compression: Compression::None,
                want_timeout_ms: 10_000,
            },
            Case {
                name: "generic OTLP endpoint appends /v1/traces and keeps query",
                toml: None,
                env: &[(
                    "OTEL_EXPORTER_OTLP_ENDPOINT",
                    "https://otel.example:4318/ingest/?env=prod",
                )],
                want_endpoint: "https://otel.example:4318/ingest/v1/traces?env=prod",
                want_protocol: Protocol::HttpProtobuf,
                want_compression: Compression::None,
                want_timeout_ms: 10_000,
            },
            Case {
                name: "empty signal env falls back to generic env",
                toml: None,
                env: &[
                    ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "   "),
                    ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://fallback:4318"),
                    ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", ""),
                    ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
                    ("OTEL_EXPORTER_OTLP_TRACES_COMPRESSION", ""),
                    ("OTEL_EXPORTER_OTLP_COMPRESSION", "zstd"),
                    ("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", ""),
                    ("OTEL_EXPORTER_OTLP_TIMEOUT", "2500"),
                ],
                want_endpoint: "http://fallback:4318/v1/traces",
                want_protocol: Protocol::HttpJson,
                want_compression: Compression::Zstd,
                want_timeout_ms: 2500,
            },
            Case {
                name: "signal compression none stops fallback to generic gzip",
                toml: Some(""),
                env: &[
                    ("OTEL_EXPORTER_OTLP_TRACES_COMPRESSION", "none"),
                    ("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip"),
                ],
                want_endpoint: "http://localhost:4318/v1/traces",
                want_protocol: Protocol::HttpProtobuf,
                want_compression: Compression::None,
                want_timeout_ms: 10_000,
            },
            Case {
                name: "grpc schemeless endpoint honors insecure flag",
                toml: Some(
                    "protocol = \"grpc\"\nendpoint = \"collector:4317\"\ninsecure = true\nexport_timeout_secs = 4\n",
                ),
                env: &[
                    ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
                    ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://ignored:4318"),
                ],
                want_endpoint: "http://collector:4317",
                want_protocol: Protocol::Grpc,
                want_compression: Compression::None,
                want_timeout_ms: 4_000,
            },
            Case {
                name: "grpc schemeless defaults to https when insecure is false",
                toml: None,
                env: &[
                    ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
                    ("OTEL_EXPORTER_OTLP_ENDPOINT", "collector.prod:4317"),
                ],
                want_endpoint: "https://collector.prod:4317",
                want_protocol: Protocol::Grpc,
                want_compression: Compression::None,
                want_timeout_ms: 10_000,
            },
            Case {
                name: "toml HTTP endpoint preserves custom non-root path",
                toml: Some("endpoint = \"https://collector:4318/custom/traces\""),
                env: &[],
                want_endpoint: "https://collector:4318/custom/traces",
                want_protocol: Protocol::HttpProtobuf,
                want_compression: Compression::None,
                want_timeout_ms: 10_000,
            },
        ];

        for case in cases {
            let section = case.toml.map(|t| toml::from_str::<Section>(t).unwrap());
            let got = settings_with_env(section, Path::new("/w"), env_map(case.env))
                .expect(case.name)
                .expect(case.name);
            assert_eq!(got.endpoint, case.want_endpoint, "{}", case.name);
            assert_eq!(got.protocol, case.want_protocol, "{}", case.name);
            assert_eq!(got.compression, case.want_compression, "{}", case.name);
            assert_eq!(
                got.export_timeout,
                Duration::from_millis(case.want_timeout_ms),
                "{}",
                case.name
            );
        }

        // Headers merge + env override + URL decode, and Resource precedence.
        let toml = r#"
service_name = "toml-svc"
service_version = "2.1.0"
[headers]
x-toml = "from-toml"
authorization = "Bearer toml"
[resource]
"service.name" = "ignored-resource-svc"
"deployment.environment" = "staging"
"#;
        let section: Section = toml::from_str(toml).unwrap();
        let got = settings_with_env(
            Some(section),
            Path::new("/w"),
            env_map(&[
                (
                    "OTEL_EXPORTER_OTLP_HEADERS",
                    "authorization=Bearer%20env,x-env=val%2B1",
                ),
                (
                    "OTEL_RESOURCE_ATTRIBUTES",
                    "service.name=from-attr,custom=a%20b,deployment.environment=dev",
                ),
                ("OTEL_SERVICE_NAME", "from-service-env"),
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.headers["x-toml"], "from-toml");
        assert_eq!(got.headers["authorization"], "Bearer env");
        assert_eq!(got.headers["x-env"], "val+1");
        assert_eq!(got.resource_attrs["service.name"], "toml-svc");
        assert_eq!(got.resource_attrs["service.version"], "2.1.0");
        assert_eq!(got.resource_attrs["deployment.environment"], "staging");
        assert_eq!(got.resource_attrs["custom"], "a b");

        // Verify OTEL_SERVICE_NAME beats OTEL_RESOURCE_ATTRIBUTES when TOML leaves service_name unset.
        let env_only = settings_with_env(
            None,
            Path::new("/w"),
            env_map(&[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318"),
                ("OTEL_RESOURCE_ATTRIBUTES", "service.name=wrong"),
                ("OTEL_SERVICE_NAME", "right"),
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(env_only.resource_attrs["service.name"], "right");
    }

    #[test]
    fn samplers_batch_limits_tls_and_propagators() {
        let got = settings_with_env(
            Some(toml::from_str::<Section>("certificate = \"ca.pem\"\nclient_certificate = \"cert.pem\"\nclient_key = \"key.pem\"").unwrap()),
            Path::new("/w"),
            env_map(&[
                ("OTEL_TRACES_SAMPLER", "parentbased_traceidratio"),
                ("OTEL_TRACES_SAMPLER_ARG", "0.25"),
                ("OTEL_BSP_MAX_QUEUE_SIZE", "256"),
                ("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", "1024"),
                ("OTEL_BSP_SCHEDULE_DELAY", "1500"),
                ("OTEL_BSP_EXPORT_TIMEOUT", "12000"),
                ("OTEL_BSP_MAX_CONCURRENT_EXPORTS", "3"),
                ("OTEL_ATTRIBUTE_COUNT_LIMIT", "64"),
                ("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT", "32"),
                ("OTEL_SPAN_EVENT_COUNT_LIMIT", "16"),
                ("OTEL_SPAN_LINK_COUNT_LIMIT", "8"),
                ("OTEL_PROPAGATORS", "baggage,b3,tracecontext"),
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.sampler, SamplerConfig::ParentBasedTraceIdRatio(0.25));
        assert_eq!(got.batch.max_queue_size, 256);
        assert_eq!(got.batch.max_export_batch_size, 256);
        assert_eq!(got.batch.schedule_delay, Duration::from_millis(1500));
        assert_eq!(got.batch.export_timeout, Duration::from_millis(12000));
        assert_eq!(got.batch.max_concurrent_exports, 3);
        assert_eq!(got.span_limits.max_attributes_per_span, 32);
        assert_eq!(got.span_limits.max_attributes_per_event, 64);
        assert_eq!(got.span_limits.max_attributes_per_link, 64);
        assert_eq!(got.span_limits.max_events_per_span, 16);
        assert_eq!(got.span_limits.max_links_per_span, 8);
        assert_eq!(got.tls.ca_cert, Some(PathBuf::from("/w/ca.pem")));
        assert_eq!(
            got.tls.client_identity,
            Some((PathBuf::from("/w/cert.pem"), PathBuf::from("/w/key.pem")))
        );
        assert!(got.propagate_tracecontext);
        assert_eq!(got.unsupported_propagators, vec!["b3".to_owned()]);

        let no_prop = settings_with_env(
            Some(Section::default()),
            Path::new("/w"),
            env_map(&[("OTEL_PROPAGATORS", "none")]),
        )
        .unwrap()
        .unwrap();
        assert!(!no_prop.propagate_tracecontext);
        assert!(no_prop.unsupported_propagators.is_empty());
    }

    #[test]
    fn validation_errors_name_the_invalid_field() {
        struct Case {
            name: &'static str,
            toml: &'static str,
            env: &'static [(&'static str, &'static str)],
            want: &'static str,
        }
        let cases = [
            Case {
                name: "unknown key",
                toml: "bogus = 1\n",
                env: &[],
                want: "unknown field `bogus`",
            },
            Case {
                name: "sample_ratio without ratio sampler",
                toml: "sampler = \"always_on\"\nsample_ratio = 0.5\n",
                env: &[],
                want: "otel.sample_ratio applies only",
            },
            Case {
                name: "sample_ratio out of range",
                toml: "sampler = \"traceidratio\"\nsample_ratio = 1.5\n",
                env: &[],
                want: "must be a finite number between 0.0 and 1.0",
            },
            Case {
                name: "half configured mTLS",
                toml: "client_certificate = \"cert.pem\"\n",
                env: &[],
                want: "both client_certificate and client_key",
            },
            Case {
                name: "batch size exceeds queue size in toml",
                toml: "max_queue_size = 10\nmax_export_batch_size = 20\n",
                env: &[],
                want: "exceeds max_queue_size",
            },
            Case {
                name: "bad endpoint url",
                toml: "endpoint = \"ftp://collector:4318\"\n",
                env: &[],
                want: "expected an http or https URL",
            },
            Case {
                name: "unknown sampler",
                toml: "sampler = \"xray\"\n",
                env: &[],
                want: "otel.sampler `xray` is unknown",
            },
        ];

        for case in cases {
            let err = toml::from_str::<Section>(case.toml)
                .map_err(anyhow::Error::from)
                .and_then(|s| settings_with_env(Some(s), Path::new("/w"), env_map(case.env)))
                .expect_err(case.name);
            let msg = format!("{err:#}");
            assert!(msg.contains(case.want), "{}: {msg}", case.name);
        }
    }
}
