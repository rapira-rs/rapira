//! OpenTelemetry SDK runtime, shared async `BatchSpanProcessor`, and OTLP exporter setup.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use http::header::HeaderName;
use opentelemetry::Context as OtelContext;
use opentelemetry::propagation::{Extractor, TextMapPropagator as _};
use opentelemetry::trace::{Span as _, TraceFlags, TracerProvider as _};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig, WithTonicConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::runtime::{Runtime, RuntimeChannel, TrySend, TrySendError};
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider, Span, SpanData, SpanProcessor};
use tokio::sync::mpsc::{Sender, error::TrySendError as SendError};

use crate::config::{Protocol, Settings};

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
}

impl<T: Send> TrySend for CountingSender<T> {
    type Message = T;

    fn try_send(&self, item: T) -> std::result::Result<(), TrySendError> {
        match self.inner.try_reserve() {
            Ok(permit) => permit.send(item),
            Err(SendError::Full(())) if SEND_KIND.get() == SendKind::Shutdown => {
                // Only the shutdown thread can wait for a free slot.
                self.inner
                    .blocking_send(item)
                    .map_err(|_| TrySendError::ChannelClosed)?;
            }
            Err(error) => {
                if SEND_KIND.get() == SendKind::Span {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
                return Err(match error {
                    SendError::Full(()) => TrySendError::ChannelFull,
                    SendError::Closed(()) => TrySendError::ChannelClosed,
                });
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct CountingTokioRuntime {
    dropped: Arc<AtomicU64>,
}

impl Runtime for CountingTokioRuntime {
    fn spawn<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        opentelemetry_sdk::runtime::Tokio.spawn(future);
    }

    fn delay(&self, duration: Duration) -> impl std::future::Future<Output = ()> + Send + 'static {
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
            },
            receiver,
        )
    }
}

/// Shares one `BatchSpanProcessor` between `SdkTracerProvider` and PHP span export.
///
/// The caller applies `set_resource` before wrapping the processor in `Arc`.
#[derive(Clone, Debug)]
struct SharedSpanProcessor(Arc<dyn SpanProcessor>);

impl SpanProcessor for SharedSpanProcessor {
    fn on_start(&self, span: &mut Span, cx: &OtelContext) {
        self.0.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        let _guard = SendGuard::enter(SendKind::Span);
        self.0.on_end(span);
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.0.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.0.shutdown_with_timeout(timeout)
    }
}

/// Non-blocking sink that forwards finished, sampled PHP spans into the shared processor.
pub struct SpanSink {
    processor: SharedSpanProcessor,
    dropped: Arc<AtomicU64>,
}

impl SpanSink {
    /// Queues a normalized PHP span on the shared `BatchSpanProcessor` without blocking.
    pub fn submit(&self, span: SpanData) {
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
}

impl Otel {
    /// Starts the shared OTLP exporter and async `BatchSpanProcessor` on `rt`.
    pub fn start(settings: &Settings, rt: &tokio::runtime::Handle) -> Result<Arc<Self>> {
        let _guard = rt.enter();

        let resource = build_resource(settings);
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
        let processor: Arc<dyn SpanProcessor> = Arc::new(processor);

        Ok(Arc::new(Self::from_processor(resource, processor, dropped)))
    }

    fn from_processor(
        resource: Resource,
        processor: Arc<dyn SpanProcessor>,
        dropped: Arc<AtomicU64>,
    ) -> Self {
        let shared = SharedSpanProcessor(processor);
        let provider = SdkTracerProvider::builder()
            .with_resource(resource)
            .with_span_processor(shared.clone())
            .build();
        let sink = Arc::new(SpanSink {
            processor: shared,
            dropped,
        });
        Self { provider, sink }
    }

    /// Returns the tracer used for host HTTP and gRPC spans.
    pub fn tracer(&self) -> SdkTracer {
        let scope = opentelemetry::InstrumentationScope::builder("rapira")
            .with_version(env!("CARGO_PKG_VERSION"))
            .with_schema_url(opentelemetry_semantic_conventions::SCHEMA_URL)
            .build();
        self.provider.tracer_with_scope(scope)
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
    headers: &'a http::HeaderMap,
}

impl Extractor for TraceHeaders<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        if key.eq_ignore_ascii_case("traceparent") {
            Some(self.traceparent)
        } else if key.eq_ignore_ascii_case("tracestate") {
            self.headers
                .get(&TRACESTATE_HEADER)
                .and_then(|v| v.to_str().ok())
        } else {
            None
        }
    }

    fn keys(&self) -> Vec<&str> {
        Vec::new()
    }
}

/// Extracts W3C `traceparent` and `tracestate` headers into a parent OpenTelemetry context.
pub fn extract_parent(headers: &http::HeaderMap) -> OtelContext {
    let Some(traceparent) = headers
        .get(&TRACEPARENT_HEADER)
        .and_then(|v| v.to_str().ok())
    else {
        return OtelContext::new();
    };
    TraceContextPropagator::new().extract_with_context(
        &OtelContext::new(),
        &TraceHeaders {
            traceparent,
            headers,
        },
    )
}

/// Replaces any incoming `traceparent` headers with `span`'s context while preserving `tracestate` and all other headers.
pub fn replace_traceparent(span: &Span, headers: &mut http::HeaderMap) {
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
        // Match the builder's `"User-Agent"` casing so overrides replace the default,
        // and escape `%` because `WithHttpConfig::with_headers` URL-decodes values.
        let headers: HashMap<String, String> = settings
            .headers
            .iter()
            .map(|(k, v)| {
                let key = if k == "user-agent" {
                    "User-Agent".to_owned()
                } else {
                    k.clone()
                };
                (key, v.replace('%', "%25"))
            })
            .collect();
        builder = builder.with_headers(headers);
    }
    builder.build().context("building OTLP HTTP span exporter")
}

fn build_grpc_exporter(settings: &Settings) -> Result<opentelemetry_otlp::SpanExporter> {
    let mut builder = opentelemetry_otlp::SpanExporter::builder().with_tonic();
    if let Some(endpoint) = &settings.endpoint {
        builder = builder.with_endpoint(endpoint);
    }
    if !settings.headers.is_empty() {
        let mut header_map = http::HeaderMap::new();
        for (k, v) in &settings.headers {
            let name = http::header::HeaderName::from_bytes(k.as_bytes())
                .with_context(|| format!("invalid header name `{k}`"))?;
            let val = http::header::HeaderValue::from_str(v)
                .with_context(|| format!("invalid header value for `{k}`"))?;
            header_map.insert(name, val);
        }
        let metadata =
            opentelemetry_otlp::tonic_types::metadata::MetadataMap::from_headers(header_map);
        builder = builder.with_metadata(metadata);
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
    use crate::config::{Section, settings_with_env};
    use crate::normalize::{
        RawScope, RawSpan, RawSpanKind, RawStatus, RawStatusCode, normalize_span,
    };
    use opentelemetry::trace::Tracer as _;
    use opentelemetry_sdk::trace::SpanExporter;
    use std::sync::Mutex;

    #[derive(Clone, Debug)]
    struct RecordingExporter {
        state: Arc<Mutex<RecordedState>>,
    }

    #[derive(Default, Debug)]
    struct RecordedState {
        resource_service: Option<String>,
        exported: Vec<SpanData>,
    }

    impl RecordingExporter {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(RecordedState::default())),
            }
        }
    }

    impl SpanExporter for RecordingExporter {
        async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
            self.state.lock().unwrap().exported.extend(batch);
            Ok(())
        }

        fn set_resource(&mut self, resource: &Resource) {
            let svc = resource
                .iter()
                .find(|(k, _)| k.as_str() == "service.name")
                .map(|(_, v)| v.as_str().into_owned());
            self.state.lock().unwrap().resource_service = svc;
        }
    }

    #[test]
    fn shared_batch_processor_delivers_resource_and_flushes_host_and_php_spans() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let section: Section = toml::from_str("service_name = \"rapira-test\"").unwrap();
        let settings = settings_with_env(Some(section), |_| None).unwrap().unwrap();
        let resource = build_resource(&settings);

        let exporter = RecordingExporter::new();
        let state = Arc::clone(&exporter.state);

        let otel = {
            let _guard = rt.enter();
            let mut bsp =
                BatchSpanProcessor::builder(exporter, opentelemetry_sdk::runtime::Tokio).build();
            // Resource must be set before wrapping in Arc so Arc<BatchSpanProcessor> receives it.
            bsp.set_resource(&resource);
            let processor: Arc<dyn SpanProcessor> = Arc::new(bsp);
            Otel::from_processor(resource, processor, Arc::new(AtomicU64::new(0)))
        };

        let mut host_span = otel.tracer().start("GET /users");
        host_span.end();

        let php_span = sample_php_span("php.controller", "00f067aa0ba902b7");
        let sink = otel.sink();
        assert_eq!(sink.dropped(), 0);
        sink.record_invalid_drop();
        assert_eq!(sink.dropped(), 1);
        sink.submit(php_span);

        otel.shutdown(Duration::from_secs(5));
        rt.shutdown_background();

        let guard = state.lock().unwrap();
        assert_eq!(guard.resource_service.as_deref(), Some("rapira-test"));
        let names: Vec<&str> = guard.exported.iter().map(|s| s.name.as_ref()).collect();
        assert_eq!(names, vec!["GET /users", "php.controller"]);
    }

    fn sample_php_span(name: &str, span_id: &str) -> SpanData {
        normalize_span(RawSpan {
            trace_id: b"4bf92f3577b34da6a3ce929d0e0e4736".to_vec(),
            span_id: span_id.as_bytes().to_vec(),
            parent_span_id: None,
            name: name.as_bytes().to_vec(),
            kind: RawSpanKind::Internal,
            start_time_ns: 1_000,
            end_time_ns: 2_000,
            scope: RawScope {
                name: b"app".to_vec(),
                version: None,
                schema_url: None,
                attributes: Vec::new(),
            },
            status: RawStatus {
                code: RawStatusCode::Ok,
                description: Vec::new(),
            },
            attributes: Vec::new(),
            events: Vec::new(),
            links: Vec::new(),
            parent_is_remote: false,
            trace_state: Vec::new(),
            dropped_attributes_count: 0,
            dropped_events_count: 0,
            dropped_links_count: 0,
        })
        .unwrap()
    }

    #[test]
    fn traceparent_replacement_preserves_client_tracestate_and_baggage() {
        use opentelemetry::trace::{SpanBuilder, SpanKind, Tracer as _};
        use opentelemetry_sdk::trace::Sampler;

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
                name: "multiple incoming traceparents collapse to one host header",
                sampler: Sampler::AlwaysOn,
                incoming_traceparents: &[
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                    "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01",
                ],
                incoming_tracestate: None,
                incoming_baggage: None,
                want_trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736"),
                want_parent_id: Some("00f067aa0ba902b7"),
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
            let exporter = RecordingExporter::new();
            let provider = SdkTracerProvider::builder()
                .with_sampler(case.sampler)
                .with_simple_exporter(exporter)
                .build();
            let scope = opentelemetry::InstrumentationScope::builder("rapira")
                .with_version(env!("CARGO_PKG_VERSION"))
                .with_schema_url(opentelemetry_semantic_conventions::SCHEMA_URL)
                .build();
            let tracer = provider.tracer_with_scope(scope);

            let mut headers = http::HeaderMap::new();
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
