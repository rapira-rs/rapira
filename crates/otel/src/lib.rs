//! OpenTelemetry trace configuration, OTLP export runtime, W3C propagation, and PHP span normalization.

pub mod config;
pub mod normalize;
pub mod propagation;
mod runtime;

pub use opentelemetry;
pub use opentelemetry_sdk;
pub use opentelemetry_semantic_conventions as semconv;
pub use runtime::{Otel, SpanSink};
