//! OpenTelemetry SDK runtime, shared async `BatchSpanProcessor`, and OTLP exporter setup.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use opentelemetry::Context as OtelContext;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig, WithTonicConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider, Span, SpanData, SpanProcessor};

use crate::config::{Protocol, Settings};

/// Shares one `BatchSpanProcessor` between `SdkTracerProvider` and PHP span export.
///
/// The caller applies `set_resource` before wrapping the processor in `Arc`.
#[derive(Debug)]
struct SharedSpanProcessor(Arc<dyn SpanProcessor>);

impl SpanProcessor for SharedSpanProcessor {
    fn on_start(&self, span: &mut Span, cx: &OtelContext) {
        self.0.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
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
    processor: Arc<dyn SpanProcessor>,
    dropped_invalid: AtomicU64,
}

impl SpanSink {
    /// Queues a normalized PHP span on the shared `BatchSpanProcessor` without blocking.
    pub fn submit(&self, span: SpanData) {
        self.processor.on_end(span);
    }

    /// Increments the counter for PHP spans dropped due to malformed trace or span IDs.
    pub fn record_invalid_drop(&self) {
        self.dropped_invalid.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the number of PHP spans dropped during normalization.
    pub fn dropped_invalid(&self) -> u64 {
        self.dropped_invalid.load(Ordering::Relaxed)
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
        let _ = rustls::crypto::ring::default_provider().install_default();
        let _guard = rt.enter();

        let resource = build_resource(settings);
        let exporter = match settings.protocol {
            Protocol::HttpProtobuf | Protocol::HttpJson => build_http_exporter(settings)?,
            Protocol::Grpc => build_grpc_exporter(settings)?,
        };
        let mut processor =
            BatchSpanProcessor::builder(exporter, opentelemetry_sdk::runtime::Tokio).build();
        processor.set_resource(&resource);
        let processor: Arc<dyn SpanProcessor> = Arc::new(processor);

        Ok(Arc::new(Self::from_processor(resource, processor)))
    }

    fn from_processor(resource: Resource, processor: Arc<dyn SpanProcessor>) -> Self {
        let provider = SdkTracerProvider::builder()
            .with_resource(resource)
            .with_span_processor(SharedSpanProcessor(Arc::clone(&processor)))
            .build();
        let sink = Arc::new(SpanSink {
            processor,
            dropped_invalid: AtomicU64::new(0),
        });
        Self { provider, sink }
    }

    /// Returns the tracer used for host HTTP and gRPC spans.
    pub fn tracer(&self) -> SdkTracer {
        self.provider.tracer("rapira")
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
    use opentelemetry::trace::{Span as _, Tracer as _};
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
            Otel::from_processor(resource, processor)
        };

        let mut host_span = otel.tracer().start("GET /users");
        host_span.end();

        let php_span = normalize_span(RawSpan {
            trace_id: b"4bf92f3577b34da6a3ce929d0e0e4736".to_vec(),
            span_id: b"00f067aa0ba902b7".to_vec(),
            parent_span_id: None,
            name: b"php.controller".to_vec(),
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
        .unwrap();
        let sink = otel.sink();
        assert_eq!(sink.dropped_invalid(), 0);
        sink.record_invalid_drop();
        assert_eq!(sink.dropped_invalid(), 1);
        sink.submit(php_span);

        otel.shutdown(Duration::from_secs(5));
        rt.shutdown_background();

        let guard = state.lock().unwrap();
        assert_eq!(guard.resource_service.as_deref(), Some("rapira-test"));
        let names: Vec<&str> = guard.exported.iter().map(|s| s.name.as_ref()).collect();
        assert_eq!(names, vec!["GET /users", "php.controller"]);
    }
}
