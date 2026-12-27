//! OpenTelemetry SDK runtime, shared async `BatchSpanProcessor`, and OTLP exporter setup.

use std::borrow::Cow;
use std::cell::Cell;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use http::HeaderMap;
use http::header::HeaderName;
use opentelemetry::propagation::{Extractor, TextMapPropagator as _};
use opentelemetry::trace::{Span as _, TraceContextExt as _, TraceFlags, TracerProvider as _};
use opentelemetry::{Context as OtelContext, StringValue};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{
    OTEL_EXPORTER_OTLP_TIMEOUT, OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT,
    OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, WithExportConfig, WithHttpConfig, WithTonicConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::runtime::{Runtime, RuntimeChannel, TrySend, TrySendError};
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{
    Sampler, SdkTracer, SdkTracerProvider, Span, SpanData, SpanProcessor,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc::Sender;

use crate::config::{Protocol, Settings};

/// Pre-formatted network address and port backed by `Arc<str>` for cheap cloning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub addr: StringValue,
    pub port: i64,
}

impl Endpoint {
    /// Builds an endpoint from a socket address.
    pub fn from_addr(sa: SocketAddr) -> Self {
        Self::from_host_port(sa.ip().to_string(), sa.port())
    }

    /// Builds an endpoint from a host name or IP string and port.
    pub fn from_host_port(host: impl Into<Arc<str>>, port: u16) -> Self {
        Self {
            addr: StringValue::from(host.into()),
            port: i64::from(port),
        }
    }
}

/// Stateless startup sampling hint used by host plugins to decide whether to pre-build span attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SamplerHint {
    AlwaysRecord,
    NeverRecord,
    ParentBased { root_likely: bool },
    Ratio { likely: bool },
}

impl SamplerHint {
    /// Predicts whether a new server span created under `parent_cx` is likely to record.
    pub fn likely_recording(self, parent_cx: &OtelContext) -> bool {
        match self {
            Self::AlwaysRecord => true,
            Self::NeverRecord => false,
            Self::Ratio { likely } => likely,
            Self::ParentBased { root_likely } => {
                if parent_cx.has_active_span() {
                    parent_cx.span().span_context().is_sampled()
                } else {
                    root_likely
                }
            }
        }
    }
}

struct ResolvedSampler {
    sampler: Sampler,
    hint: SamplerHint,
}

fn parse_sampler_ratio(sampler_name: &str, arg: Option<&str>) -> f64 {
    if let Some(ratio) = arg.and_then(|raw| raw.parse::<f64>().ok()) {
        return ratio;
    }
    tracing::warn!(
        target: "otel",
        sampler = sampler_name,
        arg = ?arg,
        "invalid or missing OTEL_TRACES_SAMPLER_ARG; using ratio 1.0"
    );
    1.0
}

fn ratio_hint(ratio: f64) -> SamplerHint {
    if ratio >= 1.0 {
        SamplerHint::AlwaysRecord
    } else if ratio.is_nan() || ratio <= 0.0 {
        SamplerHint::NeverRecord
    } else {
        SamplerHint::Ratio {
            likely: ratio >= 0.5,
        }
    }
}

fn resolve_sampler_with_env(env: impl Fn(&str) -> Option<String>) -> ResolvedSampler {
    let arg = env("OTEL_TRACES_SAMPLER_ARG");
    let Some(name) = env("OTEL_TRACES_SAMPLER") else {
        return ResolvedSampler {
            sampler: Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
            hint: SamplerHint::ParentBased { root_likely: true },
        };
    };
    match name.as_str() {
        "always_on" => ResolvedSampler {
            sampler: Sampler::AlwaysOn,
            hint: SamplerHint::AlwaysRecord,
        },
        "always_off" => ResolvedSampler {
            sampler: Sampler::AlwaysOff,
            hint: SamplerHint::NeverRecord,
        },
        "traceidratio" => {
            let ratio = parse_sampler_ratio("traceidratio", arg.as_deref());
            ResolvedSampler {
                sampler: Sampler::TraceIdRatioBased(ratio),
                hint: ratio_hint(ratio),
            }
        }
        "parentbased_always_on" => ResolvedSampler {
            sampler: Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
            hint: SamplerHint::ParentBased { root_likely: true },
        },
        "parentbased_always_off" => ResolvedSampler {
            sampler: Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
            hint: SamplerHint::ParentBased { root_likely: false },
        },
        "parentbased_traceidratio" => {
            let ratio = parse_sampler_ratio("parentbased_traceidratio", arg.as_deref());
            ResolvedSampler {
                sampler: Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio))),
                hint: SamplerHint::ParentBased {
                    root_likely: ratio >= 0.5,
                },
            }
        }
        other => {
            tracing::warn!(
                target: "otel",
                sampler = other,
                "unsupported OTEL_TRACES_SAMPLER; using parentbased_always_on"
            );
            ResolvedSampler {
                sampler: Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
                hint: SamplerHint::ParentBased { root_likely: true },
            }
        }
    }
}

// The SDK keeps its message type private. It calls try_send on the calling thread.
#[derive(Clone, Copy, PartialEq)]
enum SendKind {
    Control,
    Span,
    Shutdown,
}

thread_local! {
    static SEND_KIND: Cell<SendKind> = const { Cell::new(SendKind::Control) };
}

struct SendGuard(SendKind);

impl SendGuard {
    fn enter(kind: SendKind) -> Self {
        Self(SEND_KIND.replace(kind))
    }
}

impl Drop for SendGuard {
    fn drop(&mut self) {
        SEND_KIND.set(self.0);
    }
}

#[derive(Debug)]
struct CountingSender<T> {
    inner: Sender<T>,
    dropped: Arc<AtomicU64>,
    runtime: Handle,
}

impl<T> CountingSender<T> {
    // Keep the shutdown future off the stack of each span producer.
    #[cold]
    fn send_shutdown(&self, item: T) -> std::result::Result<(), TrySendError> {
        self.runtime.block_on(async {
            self.inner
                .send(item)
                .await
                .map_err(|_| TrySendError::ChannelClosed)?;
            // The SDK can acknowledge shutdown before concurrent exports finish.
            // The worker keeps the receiver until it completes all exports.
            self.inner.closed().await;
            Ok(())
        })
    }
}

impl<T: Send> TrySend for CountingSender<T> {
    type Message = T;

    fn try_send(&self, item: T) -> std::result::Result<(), TrySendError> {
        let kind = SEND_KIND.get();
        if kind == SendKind::Shutdown {
            return self.send_shutdown(item);
        }
        let result = TrySend::try_send(&self.inner, item);
        if result.is_err() && kind == SendKind::Span {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}

#[derive(Clone)]
struct CountingTokioRuntime {
    dropped: Arc<AtomicU64>,
}

impl Runtime for CountingTokioRuntime {
    fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        opentelemetry_sdk::runtime::Tokio.spawn(future);
    }

    fn delay(&self, duration: Duration) -> impl Future<Output = ()> + Send + 'static {
        opentelemetry_sdk::runtime::Tokio.delay(duration)
    }
}

impl RuntimeChannel for CountingTokioRuntime {
    type Receiver<T: std::fmt::Debug + Send> =
        <opentelemetry_sdk::runtime::Tokio as RuntimeChannel>::Receiver<T>;
    type Sender<T: std::fmt::Debug + Send> = CountingSender<T>;

    fn batch_message_channel<T: std::fmt::Debug + Send>(
        &self,
        capacity: usize,
    ) -> (Self::Sender<T>, Self::Receiver<T>) {
        let (sender, receiver) =
            <opentelemetry_sdk::runtime::Tokio as RuntimeChannel>::batch_message_channel(
                &opentelemetry_sdk::runtime::Tokio,
                capacity,
            );
        (
            CountingSender {
                inner: sender,
                dropped: Arc::clone(&self.dropped),
                runtime: Handle::current(),
            },
            receiver,
        )
    }
}

/// The SDK takes ownership of its processor. PHP uses the same sink.
#[derive(Debug)]
struct SharedSpanProcessor(Arc<SpanSink>);

impl SpanProcessor for SharedSpanProcessor {
    fn on_start(&self, span: &mut Span, cx: &OtelContext) {
        self.0.processor.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        self.0.submit(span);
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.0.processor.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.0.processor.shutdown_with_timeout(timeout)
    }
}

/// Queues finished host and PHP spans without waiting.
#[derive(Debug)]
pub struct SpanSink {
    processor: BatchSpanProcessor<CountingTokioRuntime>,
    dropped: Arc<AtomicU64>,
}

impl SpanSink {
    /// Sends a span to the shared batch processor.
    pub fn submit(&self, span: SpanData) {
        let _guard = SendGuard::enter(SendKind::Span);
        self.processor.on_end(span);
    }

    /// Adds one for a PHP span with invalid trace or span IDs.
    pub fn record_invalid_drop(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the number of spans dropped because of invalid IDs or a full queue.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Process-wide OpenTelemetry tracing runtime shared across plugins and PHP workers.
pub struct Otel {
    provider: SdkTracerProvider,
    sink: Arc<SpanSink>,
    sampler_hint: SamplerHint,
}

impl Otel {
    /// Starts the shared OTLP exporter and async `BatchSpanProcessor` on `rt`.
    pub fn start(settings: &Settings, rt: &Handle) -> Result<Arc<Self>> {
        let _guard = rt.enter();

        let resource = build_resource(settings);
        let resolved_sampler = resolve_sampler_with_env(|name| std::env::var(name).ok());
        let exporter = match settings.protocol {
            Protocol::HttpProtobuf | Protocol::HttpJson => build_http_exporter(settings)?,
            Protocol::Grpc => build_grpc_exporter(settings)?,
        };
        let dropped = Arc::new(AtomicU64::new(0));
        let mut processor = BatchSpanProcessor::builder(
            exporter,
            CountingTokioRuntime {
                dropped: Arc::clone(&dropped),
            },
        )
        .build();
        processor.set_resource(&resource);
        let sink = Arc::new(SpanSink { processor, dropped });
        let provider = SdkTracerProvider::builder()
            .with_resource(resource)
            .with_sampler(resolved_sampler.sampler)
            .with_span_processor(SharedSpanProcessor(Arc::clone(&sink)))
            .build();
        Ok(Arc::new(Self {
            provider,
            sink,
            sampler_hint: resolved_sampler.hint,
        }))
    }

    /// Returns the tracer used for host HTTP and gRPC spans.
    pub fn tracer(&self) -> SdkTracer {
        let scope = opentelemetry::InstrumentationScope::builder("rapira")
            .with_version(env!("CARGO_PKG_VERSION"))
            .with_schema_url(opentelemetry_semantic_conventions::SCHEMA_URL)
            .build();
        self.provider.tracer_with_scope(scope)
    }

    /// Returns the startup sampling hint matching the configured provider sampler.
    pub fn sampler_hint(&self) -> SamplerHint {
        self.sampler_hint
    }

    /// Returns the shared PHP span sink.
    pub fn sink(&self) -> Arc<SpanSink> {
        Arc::clone(&self.sink)
    }

    /// Flushes and shuts down the shared processor within `timeout` from outside `rt`.
    ///
    /// Runs shutdown on a helper thread because `BatchSpanProcessor` with async runtime ignores its timeout parameter in `opentelemetry_sdk` 0.33.1.
    pub fn shutdown(&self, timeout: Duration) {
        let provider = self.provider.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        match std::thread::Builder::new()
            .name("rapira-otel-stop".into())
            .spawn(move || {
                let _guard = SendGuard::enter(SendKind::Shutdown);
                let _ = tx.send(provider.shutdown());
            }) {
            Ok(_) => match rx.recv_timeout(timeout) {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(target: "otel", "OpenTelemetry shutdown failed: {err}");
                }
                Err(_) => {
                    tracing::warn!(
                        target: "otel",
                        timeout_ms = timeout.as_millis() as u64,
                        "OpenTelemetry shutdown timed out"
                    );
                }
            },
            Err(err) => {
                tracing::warn!(
                    target: "otel",
                    "spawning OpenTelemetry shutdown thread failed: {err}"
                );
            }
        }
    }
}

const TRACEPARENT_HEADER: HeaderName = HeaderName::from_static("traceparent");
const TRACESTATE_HEADER: HeaderName = HeaderName::from_static("tracestate");

struct TraceHeaders<'a> {
    traceparent: &'a str,
    tracestate: Option<Cow<'a, str>>,
}

impl Extractor for TraceHeaders<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        if key.eq_ignore_ascii_case("traceparent") {
            Some(self.traceparent)
        } else if key.eq_ignore_ascii_case("tracestate") {
            self.tracestate.as_deref()
        } else {
            None
        }
    }

    fn keys(&self) -> Vec<&str> {
        Vec::new()
    }
}

fn combine_tracestate(headers: &HeaderMap) -> Option<Cow<'_, str>> {
    let mut values = headers.get_all(&TRACESTATE_HEADER).iter();
    let first = values.next()?.to_str().ok()?;
    let Some(second) = values.next() else {
        return Some(Cow::Borrowed(first));
    };
    let second = second.to_str().ok()?;
    let mut combined = String::with_capacity(first.len() + 1 + second.len());
    combined.push_str(first);
    combined.push(',');
    combined.push_str(second);
    for next in values {
        combined.push(',');
        combined.push_str(next.to_str().ok()?);
    }
    Some(Cow::Owned(combined))
}

/// Extracts W3C `traceparent` and `tracestate` headers into a parent OpenTelemetry context.
pub fn extract_parent(headers: &HeaderMap) -> OtelContext {
    let mut tps = headers.get_all(&TRACEPARENT_HEADER).iter();
    let (Some(first), None) = (tps.next(), tps.next()) else {
        return OtelContext::new();
    };
    let Ok(traceparent) = first.to_str() else {
        return OtelContext::new();
    };
    let tracestate = combine_tracestate(headers);
    TraceContextPropagator::new().extract_with_context(
        &OtelContext::new(),
        &TraceHeaders {
            traceparent,
            tracestate,
        },
    )
}

/// Replaces any incoming `traceparent` headers with `span`'s context while preserving `tracestate` and all other headers.
pub fn replace_traceparent(span: &Span, headers: &mut HeaderMap) {
    // Format the 55-byte W3C traceparent directly on the stack on purpose to avoid
    // per-request OtelContext, String, and TraceState allocations on the hot path.
    // Preserve client tracestate untouched and emit only the sampled flag bit:
    // https://www.w3.org/TR/trace-context/#other-flags
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let sc = span.span_context();
    if !sc.is_valid() {
        return;
    }
    let mut buf = [0u8; 55];
    buf[0] = b'0';
    buf[1] = b'0';
    buf[2] = b'-';
    for (i, &b) in sc.trace_id().to_bytes().iter().enumerate() {
        buf[3 + i * 2] = HEX[(b >> 4) as usize];
        buf[4 + i * 2] = HEX[(b & 0x0f) as usize];
    }
    buf[35] = b'-';
    for (i, &b) in sc.span_id().to_bytes().iter().enumerate() {
        buf[36 + i * 2] = HEX[(b >> 4) as usize];
        buf[37 + i * 2] = HEX[(b & 0x0f) as usize];
    }
    buf[52] = b'-';
    let flags = (sc.trace_flags() & TraceFlags::SAMPLED).to_u8();
    buf[53] = HEX[(flags >> 4) as usize];
    buf[54] = HEX[(flags & 0x0f) as usize];
    let val = http::HeaderValue::from_bytes(&buf).expect("valid ASCII traceparent");
    headers.insert(TRACEPARENT_HEADER, val);
}

fn build_resource(settings: &Settings) -> Resource {
    let mut builder = Resource::builder();
    if let Some(name) = &settings.service_name {
        builder = builder.with_service_name(name.clone());
    }
    builder.build()
}

fn apply_header_overrides(dst: &mut HeaderMap, overrides: &HeaderMap) {
    for (name, value) in overrides {
        dst.insert(name.clone(), value.clone());
    }
}

fn resolve_otlp_timeout_with_env(env: impl Fn(&str) -> Option<String>) -> Duration {
    if let Some(ms) = env(OTEL_EXPORTER_OTLP_TRACES_TIMEOUT).and_then(|s| s.parse().ok()) {
        return Duration::from_millis(ms);
    }
    if let Some(ms) = env(OTEL_EXPORTER_OTLP_TIMEOUT).and_then(|s| s.parse().ok()) {
        return Duration::from_millis(ms);
    }
    OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT
}

#[derive(Debug)]
struct HeaderOverrideClient {
    inner: reqwest::Client,
    headers: HeaderMap,
}

impl HttpClient for HeaderOverrideClient {
    fn send_bytes<'life0, 'async_trait>(
        &'life0 self,
        mut request: Request<Bytes>,
    ) -> Pin<
        Box<
            dyn Future<Output = std::result::Result<Response<Bytes>, HttpError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        apply_header_overrides(request.headers_mut(), &self.headers);
        self.inner.send_bytes(request)
    }
}

#[derive(Clone)]
struct HeaderOverrideInterceptor(HeaderMap);

impl tonic::service::Interceptor for HeaderOverrideInterceptor {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> std::result::Result<tonic::Request<()>, tonic::Status> {
        apply_header_overrides(request.metadata_mut().as_mut(), &self.0);
        Ok(request)
    }
}

fn build_http_exporter(settings: &Settings) -> Result<opentelemetry_otlp::SpanExporter> {
    let protocol = match settings.protocol {
        Protocol::HttpProtobuf => opentelemetry_otlp::Protocol::HttpBinary,
        Protocol::HttpJson => opentelemetry_otlp::Protocol::HttpJson,
        Protocol::Grpc => unreachable!(),
    };
    let mut builder = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(protocol);
    if let Some(endpoint) = &settings.endpoint {
        builder = builder.with_endpoint(endpoint);
    }
    if !settings.headers.is_empty() {
        let timeout = resolve_otlp_timeout_with_env(|name| std::env::var(name).ok());
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .context("building OTLP HTTP client")?;
        builder = builder.with_http_client(HeaderOverrideClient {
            inner: client,
            headers: settings.headers.clone(),
        });
    }
    builder.build().context("building OTLP HTTP span exporter")
}

fn build_grpc_exporter(settings: &Settings) -> Result<opentelemetry_otlp::SpanExporter> {
    let mut builder = opentelemetry_otlp::SpanExporter::builder().with_tonic();
    if let Some(endpoint) = &settings.endpoint {
        builder = builder.with_endpoint(endpoint);
    }
    if !settings.headers.is_empty() {
        builder = builder.with_interceptor(HeaderOverrideInterceptor(settings.headers.clone()));
    }
    if settings.grpc_uses_tls {
        use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;

        builder = builder.with_tls_config(ClientTlsConfig::new().with_native_roots());
    }
    builder.build().context("building OTLP gRPC span exporter")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings_with_env;

    #[test]
    fn endpoint_uses_shared_arc_str_and_formats_addrs() {
        let v4 = Endpoint::from_addr(([127, 0, 0, 1], 50051).into());
        assert_eq!(v4.addr.as_str(), "127.0.0.1");
        assert_eq!(v4.port, 50051);
        assert_eq!(v4.clone(), v4);

        let v6 = Endpoint::from_addr(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 8443)));
        assert_eq!(v6.addr.as_str(), "::1");
        assert_eq!(v6.port, 8443);

        let host = Endpoint::from_host_port("api.example.com", 443);
        assert_eq!(host.addr.as_str(), "api.example.com");
        assert_eq!(host.port, 443);
    }

    #[test]
    fn sampler_hint_resolution_and_prediction_matrix() {
        use opentelemetry::trace::{SpanContext, SpanId, TraceId, TraceState};

        struct EnvCase {
            name: &'static str,
            sampler: Option<&'static str>,
            arg: Option<&'static str>,
            want_hint: SamplerHint,
        }
        let env_cases = [
            EnvCase {
                name: "unset defaults to parentbased_always_on",
                sampler: None,
                arg: None,
                want_hint: SamplerHint::ParentBased { root_likely: true },
            },
            EnvCase {
                name: "always_on",
                sampler: Some("always_on"),
                arg: None,
                want_hint: SamplerHint::AlwaysRecord,
            },
            EnvCase {
                name: "always_off",
                sampler: Some("always_off"),
                arg: None,
                want_hint: SamplerHint::NeverRecord,
            },
            EnvCase {
                name: "traceidratio 0.0 is NeverRecord",
                sampler: Some("traceidratio"),
                arg: Some("0.0"),
                want_hint: SamplerHint::NeverRecord,
            },
            EnvCase {
                name: "traceidratio negative is NeverRecord",
                sampler: Some("traceidratio"),
                arg: Some("-0.5"),
                want_hint: SamplerHint::NeverRecord,
            },
            EnvCase {
                name: "traceidratio NaN is NeverRecord",
                sampler: Some("traceidratio"),
                arg: Some("NaN"),
                want_hint: SamplerHint::NeverRecord,
            },
            EnvCase {
                name: "traceidratio 0.1 is Ratio unlikely",
                sampler: Some("traceidratio"),
                arg: Some("0.1"),
                want_hint: SamplerHint::Ratio { likely: false },
            },
            EnvCase {
                name: "traceidratio 0.5 is Ratio likely",
                sampler: Some("traceidratio"),
                arg: Some("0.5"),
                want_hint: SamplerHint::Ratio { likely: true },
            },
            EnvCase {
                name: "traceidratio 1.0 is AlwaysRecord",
                sampler: Some("traceidratio"),
                arg: Some("1.0"),
                want_hint: SamplerHint::AlwaysRecord,
            },
            EnvCase {
                name: "traceidratio 2.0 is AlwaysRecord",
                sampler: Some("traceidratio"),
                arg: Some("2.0"),
                want_hint: SamplerHint::AlwaysRecord,
            },
            EnvCase {
                name: "traceidratio missing arg falls back to 1.0 AlwaysRecord",
                sampler: Some("traceidratio"),
                arg: None,
                want_hint: SamplerHint::AlwaysRecord,
            },
            EnvCase {
                name: "parentbased_always_on",
                sampler: Some("parentbased_always_on"),
                arg: None,
                want_hint: SamplerHint::ParentBased { root_likely: true },
            },
            EnvCase {
                name: "parentbased_always_off",
                sampler: Some("parentbased_always_off"),
                arg: None,
                want_hint: SamplerHint::ParentBased { root_likely: false },
            },
            EnvCase {
                name: "parentbased_traceidratio 0.01",
                sampler: Some("parentbased_traceidratio"),
                arg: Some("0.01"),
                want_hint: SamplerHint::ParentBased { root_likely: false },
            },
            EnvCase {
                name: "parentbased_traceidratio 0.75",
                sampler: Some("parentbased_traceidratio"),
                arg: Some("0.75"),
                want_hint: SamplerHint::ParentBased { root_likely: true },
            },
            EnvCase {
                name: "parentbased_traceidratio invalid arg falls back to 1.0",
                sampler: Some("parentbased_traceidratio"),
                arg: Some("bad"),
                want_hint: SamplerHint::ParentBased { root_likely: true },
            },
            EnvCase {
                name: "unknown sampler falls back to parentbased_always_on",
                sampler: Some("xray"),
                arg: None,
                want_hint: SamplerHint::ParentBased { root_likely: true },
            },
        ];

        for case in env_cases {
            let resolved = resolve_sampler_with_env(|key| match key {
                "OTEL_TRACES_SAMPLER" => case.sampler.map(str::to_owned),
                "OTEL_TRACES_SAMPLER_ARG" => case.arg.map(str::to_owned),
                _ => None,
            });
            assert_eq!(resolved.hint, case.want_hint, "{}", case.name);
        }

        let empty_cx = OtelContext::new();
        let sampled_parent = OtelContext::new().with_remote_span_context(SpanContext::new(
            TraceId::from(1),
            SpanId::from(1),
            TraceFlags::SAMPLED,
            true,
            TraceState::NONE,
        ));
        let unsampled_parent = OtelContext::new().with_remote_span_context(SpanContext::new(
            TraceId::from(1),
            SpanId::from(1),
            TraceFlags::NOT_SAMPLED,
            true,
            TraceState::NONE,
        ));

        struct PredictCase<'a> {
            name: &'a str,
            hint: SamplerHint,
            cx: &'a OtelContext,
            want: bool,
        }
        let predict_cases = [
            PredictCase {
                name: "AlwaysRecord ignores unsampled parent",
                hint: SamplerHint::AlwaysRecord,
                cx: &unsampled_parent,
                want: true,
            },
            PredictCase {
                name: "NeverRecord ignores sampled parent",
                hint: SamplerHint::NeverRecord,
                cx: &sampled_parent,
                want: false,
            },
            PredictCase {
                name: "Ratio likely true",
                hint: SamplerHint::Ratio { likely: true },
                cx: &unsampled_parent,
                want: true,
            },
            PredictCase {
                name: "Ratio likely false",
                hint: SamplerHint::Ratio { likely: false },
                cx: &sampled_parent,
                want: false,
            },
            PredictCase {
                name: "ParentBased root_likely=true without parent",
                hint: SamplerHint::ParentBased { root_likely: true },
                cx: &empty_cx,
                want: true,
            },
            PredictCase {
                name: "ParentBased root_likely=false without parent",
                hint: SamplerHint::ParentBased { root_likely: false },
                cx: &empty_cx,
                want: false,
            },
            PredictCase {
                name: "ParentBased follows sampled parent",
                hint: SamplerHint::ParentBased { root_likely: false },
                cx: &sampled_parent,
                want: true,
            },
            PredictCase {
                name: "ParentBased follows unsampled parent",
                hint: SamplerHint::ParentBased { root_likely: true },
                cx: &unsampled_parent,
                want: false,
            },
        ];

        for case in predict_cases {
            assert_eq!(
                case.hint.likely_recording(case.cx),
                case.want,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn header_overrides_replace_colliding_keys_and_keep_env_headers() {
        use tonic::service::Interceptor as _;

        let mut overrides = HeaderMap::new();
        overrides.insert("authorization", "Bearer toml-token".parse().unwrap());
        overrides.insert("user-agent", "rapira/1.0".parse().unwrap());
        overrides.insert("x-literal", "100%safe".parse().unwrap());

        let mut req = tonic::Request::new(());
        req.metadata_mut()
            .insert("authorization", "Bearer env-token".parse().unwrap());
        req.metadata_mut()
            .insert("x-env-only", "keep-me".parse().unwrap());
        req.metadata_mut().insert(
            "user-agent",
            "OTel-OTLP-Exporter-Rust/0.33.1".parse().unwrap(),
        );

        let mut interceptor = HeaderOverrideInterceptor(overrides);
        let out = interceptor.call(req).unwrap();
        let headers: &HeaderMap = out.metadata().as_ref();

        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer toml-token")
        );
        assert_eq!(
            headers.get("user-agent").and_then(|v| v.to_str().ok()),
            Some("rapira/1.0")
        );
        assert_eq!(
            headers.get("x-literal").and_then(|v| v.to_str().ok()),
            Some("100%safe")
        );
        assert_eq!(
            headers.get("x-env-only").and_then(|v| v.to_str().ok()),
            Some("keep-me")
        );
    }

    #[test]
    fn otlp_timeout_env_resolution_matches_sdk_priority() {
        assert_eq!(
            resolve_otlp_timeout_with_env(|_| None),
            OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT
        );
        assert_eq!(
            resolve_otlp_timeout_with_env(|k| match k {
                OTEL_EXPORTER_OTLP_TIMEOUT => Some("2500".to_owned()),
                _ => None,
            }),
            Duration::from_millis(2500)
        );
        assert_eq!(
            resolve_otlp_timeout_with_env(|k| match k {
                OTEL_EXPORTER_OTLP_TIMEOUT => Some("2500".to_owned()),
                OTEL_EXPORTER_OTLP_TRACES_TIMEOUT => Some("4000".to_owned()),
                _ => None,
            }),
            Duration::from_millis(4000)
        );
    }

    #[test]
    fn traceparent_replacement_preserves_client_tracestate_and_baggage() {
        use opentelemetry::trace::{SpanBuilder, SpanKind, Tracer as _};

        struct Case {
            name: &'static str,
            sampler: Sampler,
            incoming_traceparents: &'static [&'static str],
            incoming_tracestate: Option<&'static str>,
            incoming_baggage: Option<&'static str>,
            want_trace_id: Option<&'static str>,
            want_parent_id: Option<&'static str>,
            want_flags: &'static str,
        }
        let cases = [
            Case {
                name: "valid traceparent sampled preserves tracestate and baggage",
                sampler: Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
                incoming_traceparents: &["00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"],
                incoming_tracestate: Some("congo=t61rcWkgMzE"),
                incoming_baggage: Some("tenant=acme"),
                want_trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736"),
                want_parent_id: Some("00f067aa0ba902b7"),
                want_flags: "01",
            },
            Case {
                name: "AlwaysOff emits unsampled flags without adding tracestate",
                sampler: Sampler::AlwaysOff,
                incoming_traceparents: &["00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"],
                incoming_tracestate: None,
                incoming_baggage: None,
                want_trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736"),
                want_parent_id: Some("00f067aa0ba902b7"),
                want_flags: "00",
            },
            Case {
                name: "invalid traceparent starts fresh trace and preserves tracestate",
                sampler: Sampler::AlwaysOn,
                incoming_traceparents: &["not-valid"],
                incoming_tracestate: Some("rojo=00f067aa0ba902b7"),
                incoming_baggage: None,
                want_trace_id: None,
                want_parent_id: None,
                want_flags: "01",
            },
            Case {
                name: "multiple incoming traceparents start a fresh trace and drop parent tracestate",
                sampler: Sampler::AlwaysOn,
                incoming_traceparents: &[
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                    "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01",
                ],
                incoming_tracestate: Some("congo=t61rcWkgMzE"),
                incoming_baggage: None,
                want_trace_id: None,
                want_parent_id: None,
                want_flags: "01",
            },
            Case {
                name: "missing traceparent starts fresh trace and preserves tracestate and baggage",
                sampler: Sampler::AlwaysOn,
                incoming_traceparents: &[],
                incoming_tracestate: Some("rojo=00f067aa0ba902b7"),
                incoming_baggage: Some("tenant=acme"),
                want_trace_id: None,
                want_parent_id: None,
                want_flags: "01",
            },
        ];

        for case in cases {
            let provider = SdkTracerProvider::builder()
                .with_sampler(case.sampler)
                .build();
            let scope = opentelemetry::InstrumentationScope::builder("rapira")
                .with_version(env!("CARGO_PKG_VERSION"))
                .with_schema_url(opentelemetry_semantic_conventions::SCHEMA_URL)
                .build();
            let tracer = provider.tracer_with_scope(scope);

            let mut headers = HeaderMap::new();
            for &tp in case.incoming_traceparents {
                headers.append("traceparent", tp.parse().unwrap());
            }
            if let Some(ts) = case.incoming_tracestate {
                headers.insert("tracestate", ts.parse().unwrap());
            }
            if let Some(bg) = case.incoming_baggage {
                headers.insert("baggage", bg.parse().unwrap());
            }

            let parent_cx = extract_parent(&headers);
            let mut span = tracer.build_with_context(
                SpanBuilder::from_name("GET").with_kind(SpanKind::Server),
                &parent_cx,
            );
            replace_traceparent(&span, &mut headers);

            let tp_values: Vec<_> = headers.get_all("traceparent").iter().collect();
            assert_eq!(tp_values.len(), 1, "{}", case.name);
            let got_tp = tp_values[0].to_str().unwrap();
            let parts: Vec<&str> = got_tp.split('-').collect();
            assert_eq!(parts.len(), 4, "{}: {got_tp}", case.name);
            assert_eq!(parts[0], "00", "{}", case.name);
            assert_eq!(
                parts[2],
                span.span_context().span_id().to_string(),
                "{}",
                case.name
            );
            assert_ne!(
                Some(parts[2]),
                case.want_parent_id,
                "{}: host must use its own span ID",
                case.name
            );
            assert_eq!(parts[3], case.want_flags, "{}", case.name);
            if let Some(want_tid) = case.want_trace_id {
                assert_eq!(parts[1], want_tid, "{}", case.name);
            } else {
                for &incoming in case.incoming_traceparents {
                    if let Some(tid) = incoming.split('-').nth(1) {
                        assert_ne!(parts[1], tid, "{}: must start fresh trace", case.name);
                    }
                }
                assert!(
                    span.span_context().trace_state().header().is_empty(),
                    "{}: fresh trace must not inherit incoming tracestate",
                    case.name
                );
            }
            assert_eq!(
                headers.get("tracestate").and_then(|v| v.to_str().ok()),
                case.incoming_tracestate,
                "{}",
                case.name
            );
            assert_eq!(
                headers.get("baggage").and_then(|v| v.to_str().ok()),
                case.incoming_baggage,
                "{}",
                case.name
            );

            span.end();
            let _ = provider.shutdown();
        }
    }

    #[test]
    fn extract_parent_combines_multiple_tracestate_headers_in_order() {
        struct Case {
            name: &'static str,
            traceparents: &'static [&'static str],
            tracestates: &'static [&'static str],
            want_valid: bool,
            want_tracestate: &'static str,
        }
        let cases = [
            Case {
                name: "two tracestate headers combine with comma in order",
                traceparents: &["00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"],
                tracestates: &["congo=t61rcWkgMzE", "rojo=00f067aa0ba902b7"],
                want_valid: true,
                want_tracestate: "congo=t61rcWkgMzE,rojo=00f067aa0ba902b7",
            },
            Case {
                name: "empty first tracestate header preserves second header",
                traceparents: &["00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"],
                tracestates: &["", "foo=1"],
                want_valid: true,
                want_tracestate: "foo=1",
            },
            Case {
                name: "duplicate traceparent drops tracestate and returns empty context",
                traceparents: &[
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                    "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01",
                ],
                tracestates: &["congo=t61rcWkgMzE", "rojo=00f067aa0ba902b7"],
                want_valid: false,
                want_tracestate: "",
            },
        ];

        for case in cases {
            let mut headers = HeaderMap::new();
            for &tp in case.traceparents {
                headers.append("traceparent", tp.parse().unwrap());
            }
            for &ts in case.tracestates {
                headers.append("tracestate", ts.parse().unwrap());
            }
            let cx = extract_parent(&headers);
            let span = cx.span();
            let sc = span.span_context();
            assert_eq!(sc.is_valid(), case.want_valid, "{}", case.name);
            assert_eq!(
                sc.trace_state().header(),
                case.want_tracestate,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn grpc_exporter_builds_for_unix_socket_without_tls() {
        let resolved = settings_with_env(None, |key| match key {
            "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL" => Some("grpc".to_owned()),
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT" => Some("unix:///dev/otel-grpc.sock".to_owned()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert_eq!(resolved.protocol, Protocol::Grpc);
        assert!(!resolved.grpc_uses_tls);

        let settings = Settings {
            endpoint: Some("unix:///dev/otel-grpc.sock".to_owned()),
            ..resolved
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        build_grpc_exporter(&settings).expect("unix gRPC endpoint builds without TLS");
    }
}
