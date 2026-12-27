//! OpenTelemetry trace configuration, OTLP export runtime, and PHP span normalization.

pub mod config;
pub mod normalize;
mod runtime;

pub use opentelemetry;
pub use opentelemetry_sdk;
pub use opentelemetry_semantic_conventions;
pub use runtime::{Endpoint, Otel, SamplerHint, SpanSink, extract_parent, replace_traceparent};
