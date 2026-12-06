//! OpenTelemetry SDK runtime, shared async `BatchSpanProcessor`, and OTLP exporter setup.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{Context as OtelContext, KeyValue};
use opentelemetry_otlp::{
    Compression as OtlpCompression, WithExportConfig, WithHttpConfig, WithTonicConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider, Span, SpanData, SpanProcessor};

use crate::config::{Compression, Protocol, Settings};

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
    propagate_tracecontext: bool,
}

impl Otel {
    /// Starts the shared OTLP exporter and async `BatchSpanProcessor` on `rt`.
    pub fn start(settings: &Settings, rt: &tokio::runtime::Handle) -> Result<Arc<Self>> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let _guard = rt.enter();

        let resource = build_resource(settings);
        let batch_cfg = settings.batch.to_sdk();
        let exporter = match settings.protocol {
            Protocol::HttpProtobuf | Protocol::HttpJson => build_http_exporter(settings)?,
            Protocol::Grpc => build_grpc_exporter(settings)?,
        };
        let mut processor =
            BatchSpanProcessor::builder(exporter, opentelemetry_sdk::runtime::Tokio)
                .with_batch_config(batch_cfg)
                .build();
        processor.set_resource(&resource);
        let processor: Arc<dyn SpanProcessor> = Arc::new(processor);

        Ok(Arc::new(Self::from_processor(
            settings, resource, processor,
        )))
    }

    fn from_processor(
        settings: &Settings,
        resource: Resource,
        processor: Arc<dyn SpanProcessor>,
    ) -> Self {
        let provider = SdkTracerProvider::builder()
            .with_resource(resource)
            .with_sampler(settings.sampler.into_sdk())
            .with_span_limits(settings.span_limits.into())
            .with_span_processor(SharedSpanProcessor(Arc::clone(&processor)))
            .build();
        let sink = Arc::new(SpanSink {
            processor,
            dropped_invalid: AtomicU64::new(0),
        });
        Self {
            provider,
            sink,
            propagate_tracecontext: settings.propagate_tracecontext,
        }
    }

    /// Returns the tracer used for host HTTP and gRPC spans.
    pub fn tracer(&self) -> SdkTracer {
        self.provider.tracer("rapira")
    }

    /// Returns the shared PHP span sink.
    pub fn sink(&self) -> Arc<SpanSink> {
        Arc::clone(&self.sink)
    }

    /// Reports whether W3C `traceparent` extraction and replacement is enabled.
    pub fn propagate_tracecontext(&self) -> bool {
        self.propagate_tracecontext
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
                tracing::warn!(target: "otel", "spawning OpenTelemetry shutdown thread failed: {err}");
                if let Err(err) = self.provider.shutdown() {
                    tracing::warn!(target: "otel", "OpenTelemetry shutdown failed: {err}");
                }
            }
        }
    }
}

fn build_resource(settings: &Settings) -> Resource {
    Resource::builder_empty()
        .with_attributes(
            settings
                .resource_attrs
                .iter()
                .map(|(k, v)| KeyValue::new(k.clone(), v.clone())),
        )
        .build()
}

fn to_otlp_compression(c: Compression) -> Option<OtlpCompression> {
    match c {
        Compression::None => None,
        Compression::Gzip => Some(OtlpCompression::Gzip),
        Compression::Zstd => Some(OtlpCompression::Zstd),
    }
}

fn read_pem(label: &str, path: &Path) -> Result<Vec<u8>> {
    rapira_bundle::read(path)
        .with_context(|| format!("reading OpenTelemetry {label} {}", path.display()))
}

fn build_http_client(settings: &Settings) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().timeout(settings.export_timeout);
    if let Some(ca_path) = &settings.tls.ca_cert {
        let pem = read_pem("CA certificate", ca_path)?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem).with_context(|| {
            format!("parsing OpenTelemetry CA certificate {}", ca_path.display())
        })?;
        builder = builder.tls_certs_only(certs);
    }
    if let Some((cert_path, key_path)) = &settings.tls.client_identity {
        let mut combined = read_pem("client certificate", cert_path)?;
        if !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&read_pem("client key", key_path)?);
        let identity = reqwest::Identity::from_pem(&combined)
            .context("parsing OpenTelemetry client TLS identity")?;
        builder = builder.identity(identity);
    }
    builder.build().context("building OTLP HTTP client")
}

fn build_http_exporter(settings: &Settings) -> Result<opentelemetry_otlp::SpanExporter> {
    let client = build_http_client(settings)?;
    let protocol = match settings.protocol {
        Protocol::HttpProtobuf => opentelemetry_otlp::Protocol::HttpBinary,
        Protocol::HttpJson => opentelemetry_otlp::Protocol::HttpJson,
        Protocol::Grpc => unreachable!(),
    };
    // Match the builder's `"User-Agent"` casing so custom overrides replace the default,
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
    let mut builder = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_http_client(client)
        .with_protocol(protocol)
        .with_endpoint(&settings.endpoint)
        .with_timeout(settings.export_timeout)
        .with_headers(headers);
    if let Some(comp) = to_otlp_compression(settings.compression) {
        builder = builder.with_compression(comp);
    }
    builder.build().context("building OTLP HTTP span exporter")
}

fn build_grpc_exporter(settings: &Settings) -> Result<opentelemetry_otlp::SpanExporter> {
    let mut header_map = http::HeaderMap::new();
    for (k, v) in &settings.headers {
        let name = http::header::HeaderName::from_bytes(k.as_bytes())
            .with_context(|| format!("invalid header name `{k}`"))?;
        let val = http::header::HeaderValue::from_str(v)
            .with_context(|| format!("invalid header value for `{k}`"))?;
        header_map.insert(name, val);
    }
    let metadata = opentelemetry_otlp::tonic_types::metadata::MetadataMap::from_headers(header_map);
    let mut builder = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(&settings.endpoint)
        .with_timeout(settings.export_timeout)
        .with_metadata(metadata);
    if let Some(comp) = to_otlp_compression(settings.compression) {
        builder = builder.with_compression(comp);
    }
    if settings.endpoint.starts_with("https://")
        || settings.tls.ca_cert.is_some()
        || settings.tls.client_identity.is_some()
    {
        use opentelemetry_otlp::tonic_types::transport::{Certificate, ClientTlsConfig, Identity};

        let mut tls = ClientTlsConfig::new();
        if let Some(ca_path) = &settings.tls.ca_cert {
            let pem = read_pem("CA certificate", ca_path)?;
            tls = tls.ca_certificate(Certificate::from_pem(pem));
        } else {
            tls = tls.with_native_roots();
        }
        if let Some((cert_path, key_path)) = &settings.tls.client_identity {
            let cert = read_pem("client certificate", cert_path)?;
            let key = read_pem("client key", key_path)?;
            tls = tls.identity(Identity::from_pem(cert, key));
        }
        builder = builder.with_tls_config(tls);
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
    use opentelemetry_sdk::trace::{InMemorySpanExporterBuilder, SpanExporter};
    use std::path::Path;
    use std::sync::Mutex;

    #[derive(Clone, Debug)]
    struct RecordingExporter {
        inner: opentelemetry_sdk::trace::InMemorySpanExporter,
        state: Arc<Mutex<RecordedState>>,
    }

    #[derive(Default, Debug)]
    struct RecordedState {
        resource_service: Option<String>,
        snapshot_on_shutdown: Vec<SpanData>,
    }

    impl RecordingExporter {
        fn new() -> Self {
            Self {
                inner: InMemorySpanExporterBuilder::new().build(),
                state: Arc::new(Mutex::new(RecordedState::default())),
            }
        }
    }

    impl SpanExporter for RecordingExporter {
        async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
            self.inner.export(batch).await
        }

        fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
            let spans = self.inner.get_finished_spans().unwrap_or_default();
            self.state.lock().unwrap().snapshot_on_shutdown = spans;
            self.inner.shutdown_with_timeout(timeout)
        }

        fn set_resource(&mut self, resource: &Resource) {
            let svc = resource
                .iter()
                .find(|(k, _)| k.as_str() == "service.name")
                .map(|(_, v)| v.as_str().into_owned());
            self.state.lock().unwrap().resource_service = svc;
            self.inner.set_resource(resource);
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
        let settings = settings_with_env(Some(section), Path::new("/w"), |_| None)
            .unwrap()
            .unwrap();
        let resource = build_resource(&settings);

        let exporter = RecordingExporter::new();
        let state = Arc::clone(&exporter.state);

        let otel = {
            let _guard = rt.enter();
            let mut bsp = BatchSpanProcessor::builder(exporter, opentelemetry_sdk::runtime::Tokio)
                .with_batch_config(settings.batch.to_sdk())
                .build();
            // Resource must be set before wrapping in Arc so Arc<BatchSpanProcessor> receives it.
            bsp.set_resource(&resource);
            let processor: Arc<dyn SpanProcessor> = Arc::new(bsp);
            Otel::from_processor(&settings, resource, processor)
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
        let names: Vec<&str> = guard
            .snapshot_on_shutdown
            .iter()
            .map(|s| s.name.as_ref())
            .collect();
        assert_eq!(names, vec!["GET /users", "php.controller"]);
    }
}
