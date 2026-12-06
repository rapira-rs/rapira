//! OpenTelemetry trace configuration, OTLP export runtime, and PHP span normalization.

pub mod config;
pub mod normalize;
mod runtime;

pub use opentelemetry;
pub use opentelemetry_sdk;
pub use runtime::{Otel, SpanSink};
