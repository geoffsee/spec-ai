use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_core::{Level, LevelFilter};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::TelemetryClient;

pub struct TelemetryLayer {
    client: Arc<TelemetryClient>,
    min_level: LevelFilter,
    event_name_prefix: String,
    include_span_context: bool,
}

impl TelemetryLayer {
    pub fn new(client: Arc<TelemetryClient>) -> Self {
        Self {
            client,
            min_level: LevelFilter::ERROR,
            event_name_prefix: "trace".to_string(),
            include_span_context: true,
        }
    }

    pub fn with_min_level(mut self, level: LevelFilter) -> Self {
        self.min_level = level;
        self
    }

    pub fn with_event_name_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.event_name_prefix = prefix.into();
        self
    }

    pub fn with_span_context(mut self, include: bool) -> Self {
        self.include_span_context = include;
        self
    }
}

struct FieldVisitor {
    fields: HashMap<String, Value>,
    message: Option<String>,
}

impl FieldVisitor {
    fn new() -> Self {
        Self {
            fields: HashMap::new(),
            message: None,
        }
    }
}

impl Visit for FieldVisitor {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(num) = serde_json::Number::from_f64(value) {
            self.fields
                .insert(field.name().to_string(), Value::Number(num));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields
                .insert(field.name().to_string(), Value::String(value.to_string()));
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.fields
            .insert(field.name().to_string(), Value::String(value.to_string()));
        let mut chain = Vec::new();
        let mut cur = value.source();
        while let Some(src) = cur {
            chain.push(Value::String(src.to_string()));
            cur = src.source();
        }
        if !chain.is_empty() {
            self.fields.insert(
                format!("{}.source_chain", field.name()),
                Value::Array(chain),
            );
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let formatted = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(formatted);
        } else {
            self.fields
                .insert(field.name().to_string(), Value::String(formatted));
        }
    }
}

fn level_label(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    }
}

impl<S> Layer<S> for TelemetryLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if !self.client.is_enabled() {
            return;
        }
        let meta = event.metadata();
        if *meta.level() > self.min_level {
            return;
        }

        let mut visitor = FieldVisitor::new();
        event.record(&mut visitor);

        let mut props = visitor.fields;
        if let Some(msg) = visitor.message {
            props.insert("message".to_string(), Value::String(msg));
        }
        props.insert(
            "target".to_string(),
            Value::String(meta.target().to_string()),
        );
        if let Some(module) = meta.module_path() {
            props.insert("module".to_string(), Value::String(module.to_string()));
        }
        if let Some(file) = meta.file() {
            props.insert("file".to_string(), Value::String(file.to_string()));
        }
        if let Some(line) = meta.line() {
            props.insert("line".to_string(), Value::Number(line.into()));
        }

        if self.include_span_context
            && let Some(scope) = ctx.event_scope(event)
        {
            let spans: Vec<Value> = scope
                .from_root()
                .map(|s| Value::String(s.name().to_string()))
                .collect();
            if !spans.is_empty() {
                props.insert("spans".to_string(), Value::Array(spans));
            }
        }

        let event_name = format!("{}.{}", self.event_name_prefix, level_label(meta.level()));
        self.client.track(&event_name, Some(props));
    }
}
