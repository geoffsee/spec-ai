//! W3C trace-context carriers for HTTP headers and string maps.

use std::collections::HashMap;

use opentelemetry::KeyValue;
use opentelemetry::propagation::{Extractor, Injector};

use crate::instrument;
use crate::runtime::try_global;

/// A mutable string map carrier for inject/extract.
#[derive(Debug, Default, Clone)]
pub struct StringMapCarrier(pub HashMap<String, String>);

impl Injector for StringMapCarrier {
    fn set(&mut self, key: &str, value: String) {
        self.0.insert(key.to_string(), value);
    }
}

impl Extractor for StringMapCarrier {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}

/// Injects the active span context into `carrier` and records propagation metrics.
pub fn inject_current_context(carrier: &mut StringMapCarrier) {
    let Some(runtime) = try_global() else {
        return;
    };
    runtime.toolkit().inject_current_context(carrier);
    instrument::record_counter(
        "otel.propagation.inject",
        1,
        &[KeyValue::new("carrier", "string_map")],
    );
}

/// Injects an explicit OpenTelemetry [`Context`] into `carrier`.
pub fn inject_context(context: &opentelemetry::Context, carrier: &mut StringMapCarrier) {
    let Some(runtime) = try_global() else {
        return;
    };
    runtime.toolkit().inject_context(context, carrier);
    instrument::record_counter(
        "otel.propagation.inject",
        1,
        &[KeyValue::new("carrier", "string_map")],
    );
}

/// Extracts a parent context from `carrier`.
pub fn extract_context(carrier: &StringMapCarrier) -> opentelemetry::Context {
    let Some(runtime) = try_global() else {
        return opentelemetry::Context::current();
    };
    instrument::record_counter(
        "otel.propagation.extract",
        1,
        &[KeyValue::new("carrier", "string_map")],
    );
    runtime.toolkit().extract_context(carrier)
}

/// Applies a remote parent context so subsequent spans are children of `parent`.
pub fn attach_parent(parent: opentelemetry::Context) -> impl Drop {
    parent.attach()
}

/// Sets a tracing span's parent from a remote OpenTelemetry context.
///
/// Send-safe alternative to [`attach_parent`]: the context is attached to the
/// span rather than to the current thread task, so no `!Send` guard is held
/// across await points.
pub fn mark_span_parent(span: &tracing::Span, parent: &opentelemetry::Context) {
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    let _unused = span.set_parent(parent.clone());
}
