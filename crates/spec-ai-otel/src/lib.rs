//! A standalone OpenTelemetry toolkit for traces, metrics, and logs.
//!
//! This crate is deliberately *not* wired into any application. It provides the
//! building blocks a caller needs to export telemetry from a process:
//!
//! * a typed [`ToolkitConfig`] describing service identity, resource attributes,
//!   sampling, the OTLP endpoint, the export timeout, and the metric export
//!   interval,
//! * a [`ToolkitBuilder`] that creates *owned* OpenTelemetry SDK providers using
//!   either OTLP HTTP exporters or caller-supplied exporters,
//! * a [`Toolkit`] handle exposing tracers, meters, a composable
//!   `tracing-opentelemetry` span layer, and an OpenTelemetry log bridge for
//!   `tracing` events,
//! * explicit [`Toolkit::force_flush`] and [`Toolkit::shutdown`] methods, and
//! * W3C trace-context injection/extraction helpers that never touch the global
//!   propagator.
//!
//! # Design rules
//!
//! * Nothing is installed globally: the toolkit never calls
//!   `opentelemetry::global::set_*`, never installs a `tracing` subscriber, and
//!   never mutates the process environment.
//! * The caller owns subscriber composition. Install
//!   [`Toolkit::tracing_layer`] and [`Toolkit::log_bridge_layer`] into a
//!   `tracing_subscriber` registry of your choosing.
//! * The toolkit owns the SDK providers, and therefore owns their background
//!   threads. Call [`Toolkit::shutdown`] before the process exits.
//!
//! # Runtime requirements
//!
//! The bundled OTLP HTTP exporter uses the blocking `reqwest` client, so no
//! `tokio` runtime is required to *build* the toolkit, and telemetry is exported
//! from dedicated background threads. Exporter callbacks supplied by the caller
//! are invoked on those threads; if such a callback performs async work it must
//! not require an ambient runtime that is not present.
//!
//! # Examples
//!
//! Standalone usage with in-memory exporters (no network traffic):
//!
//! ```
//! use std::sync::Arc;
//! use opentelemetry::trace::Tracer;
//! use opentelemetry_sdk::trace::InMemorySpanExporter;
//! use spec_ai_otel::{SamplingConfig, ToolkitBuilder, ToolkitConfig};
//!
//! let config = ToolkitConfig::new("checkout-service")
//!     .with_sampling(SamplingConfig::AlwaysOn);
//!
//! let spans = Arc::new(InMemorySpanExporter::default());
//!
//! let toolkit = ToolkitBuilder::new(config)
//!     .with_trace_exporter(spans.clone())
//!     .build()
//!     .expect("valid toolkit configuration");
//!
//! let tracer = toolkit.tracer("checkout");
//! tracer.in_span("charge", |_cx| {
//!     // ... instrument the operation ...
//! });
//!
//! toolkit.force_flush().expect("flush succeeds");
//! assert_eq!(spans.get_finished_spans().unwrap().len(), 1);
//!
//! toolkit.shutdown().expect("shutdown succeeds");
//! ```
//!
//! Composing the `tracing` bridges into a subscriber:
//!
//! ```
//! use std::sync::Arc;
//! use opentelemetry_sdk::trace::InMemorySpanExporter;
//! use spec_ai_otel::{ToolkitBuilder, ToolkitConfig};
//! use tracing_subscriber::layer::SubscriberExt;
//! use tracing_subscriber::Registry;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let spans = Arc::new(InMemorySpanExporter::default());
//! let toolkit = ToolkitBuilder::new(ToolkitConfig::new("example"))
//!     .with_trace_exporter(spans.clone())
//!     .build()?;
//!
//! let subscriber = Registry::default().with(toolkit.tracing_layer::<Registry>());
//! tracing::subscriber::set_global_default(subscriber)?;
//!
//! tracing::info_span!("work", unit = "ms").in_scope(|| {
//!     tracing::info!("done");
//! });
//!
//! toolkit.force_flush()?;
//! # Ok(())
//! # }
//! ```

pub mod dataflow;
mod env;
pub mod instrument;
pub mod propagation;
pub mod runtime;

mod types;
#[cfg(feature = "zmq")]
pub mod zmq_exporter;

/// Internal re-exports used by the `#[dataflow_span]` procedural macro so
/// downstream crates only need to depend on `spec-ai-otel`.
#[doc(hidden)]
pub mod __macro_support {
    pub use tracing;
    pub use tracing::Instrument;
}

pub use env::{sdk_disabled, toolkit_config_from_env, traces_export_disabled};
pub use opentelemetry::KeyValue;
pub use propagation::{
    StringMapCarrier, attach_parent, extract_context, inject_context, inject_current_context,
    mark_span_parent,
};
pub use runtime::{
    InstallError, TelemetryGuard, TelemetryRuntime, flush_before_process_exit, try_global,
};
pub use spec_ai_otel_macros::dataflow_span;
pub use types::{Outcome, SignalKind, SignalOperation};
#[cfg(feature = "zmq")]
pub use zmq_exporter::ZmqExporter;

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use opentelemetry::logs::{Logger, LoggerProvider as LoggerProviderApi};
use opentelemetry::metrics::{Meter, MeterProvider as MeterProviderApi};
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::{Link, SpanKind, TraceId, Tracer, TracerProvider as TracerProviderApi};
use opentelemetry::{Context, InstrumentationScope};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{ExporterBuildError, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::logs::LogExporter as SdkLogExporter;
use opentelemetry_sdk::logs::{
    LogBatch, SdkLogRecord, SdkLogger, SdkLoggerProvider, SimpleLogProcessor,
};
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{
    BatchConfig, BatchSpanProcessor, Sampler, SamplingResult, SdkTracer, SdkTracerProvider,
    ShouldSample, SimpleSpanProcessor, SpanData, SpanExporter as SdkSpanExporter,
};
use thiserror::Error;
use tracing_opentelemetry::OpenTelemetryLayer;

/// A boxed future returned by the exporter traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default request timeout used for OTLP exports.
pub const DEFAULT_EXPORT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default interval between metric exports.
pub const DEFAULT_METRIC_EXPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Configuration errors detected before any provider is created.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// The service name was empty or whitespace only.
    #[error("service_name must not be empty")]
    EmptyServiceName,
    /// The sampling ratio was outside the `0.0..=1.0` range.
    #[error("sampling ratio {0} is out of range; expected 0.0..=1.0")]
    InvalidSamplingRatio(String),
    /// The export timeout was zero.
    #[error("export_timeout must be greater than zero")]
    ZeroExportTimeout,
    /// The metric export interval was zero.
    #[error("metric_export_interval must be greater than zero")]
    ZeroMetricExportInterval,
    /// The OTLP endpoint was not an absolute HTTP(S) URL.
    #[error("invalid OTLP endpoint {endpoint:?}; expected an http:// or https:// URL")]
    InvalidOtlpEndpoint {
        /// The offending endpoint value.
        endpoint: String,
    },
}

/// Errors returned while building or driving the toolkit.
#[derive(Debug, Error)]
pub enum ToolkitError {
    /// The configuration was rejected.
    #[error("invalid toolkit configuration: {0}")]
    Config(#[from] ConfigError),
    /// An OTLP exporter could not be constructed.
    #[error("failed to build OTLP exporter: {0}")]
    Otlp(#[from] ExporterBuildError),
    /// A signal failed to complete a lifecycle operation.
    #[error("{signal} signal failed to {operation}: {source}")]
    Signal {
        /// The signal that failed.
        signal: SignalKind,
        /// The operation that failed.
        operation: SignalOperation,
        /// The underlying SDK error.
        source: OTelSdkError,
    },
}

/// How spans are sampled.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum SamplingConfig {
    /// Record and export every span.
    #[default]
    AlwaysOn,
    /// Drop every span.
    AlwaysOff,
    /// Respect the parent's sampling decision, delegating to `root` for root spans.
    ParentBased(Box<SamplingConfig>),
    /// Sample the configured fraction of traces.
    TraceIdRatio(f64),
}

impl SamplingConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        match self {
            SamplingConfig::AlwaysOn | SamplingConfig::AlwaysOff => Ok(()),
            SamplingConfig::TraceIdRatio(ratio) => {
                if ratio.is_finite() && (0.0..=1.0).contains(ratio) {
                    Ok(())
                } else {
                    Err(ConfigError::InvalidSamplingRatio(ratio.to_string()))
                }
            },
            SamplingConfig::ParentBased(root) => root.validate(),
        }
    }
}

/// Typed configuration for the toolkit.
#[derive(Debug, Clone)]
pub struct ToolkitConfig {
    /// Logical service name reported as the `service.name` resource attribute.
    pub service_name: String,
    /// Optional service version reported as `service.version`.
    pub service_version: Option<String>,
    /// Optional service namespace reported as `service.namespace`.
    pub service_namespace: Option<String>,
    /// Additional resource attributes attached to every signal.
    pub resource_attributes: Vec<KeyValue>,
    /// Span sampling strategy.
    pub sampling: SamplingConfig,
    /// OTLP HTTP endpoint. When `None`, the OTLP exporter's own defaults (and
    /// the standard `OTEL_EXPORTER_OTLP_*` environment variables) apply.
    pub otlp_endpoint: Option<String>,
    /// Timeout applied to a single export request.
    pub export_timeout: Duration,
    /// Interval between periodic metric exports.
    pub metric_export_interval: Duration,
}

impl ToolkitConfig {
    /// Creates a configuration for `service_name` using default values.
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            service_version: None,
            service_namespace: None,
            resource_attributes: Vec::new(),
            sampling: SamplingConfig::default(),
            otlp_endpoint: None,
            export_timeout: DEFAULT_EXPORT_TIMEOUT,
            metric_export_interval: DEFAULT_METRIC_EXPORT_INTERVAL,
        }
    }

    /// Sets the service version.
    pub fn with_service_version(mut self, version: impl Into<String>) -> Self {
        self.service_version = Some(version.into());
        self
    }

    /// Sets the service namespace.
    pub fn with_service_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.service_namespace = Some(namespace.into());
        self
    }

    /// Adds a resource attribute.
    pub fn with_resource_attribute(mut self, attribute: KeyValue) -> Self {
        self.resource_attributes.push(attribute);
        self
    }

    /// Sets the sampling strategy.
    pub fn with_sampling(mut self, sampling: SamplingConfig) -> Self {
        self.sampling = sampling;
        self
    }

    /// Sets the OTLP HTTP endpoint used by the OTLP exporters.
    pub fn with_otlp_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.otlp_endpoint = Some(endpoint.into());
        self
    }

    /// Sets the per-request export timeout.
    pub fn with_export_timeout(mut self, timeout: Duration) -> Self {
        self.export_timeout = timeout;
        self
    }

    /// Sets the interval between metric exports.
    pub fn with_metric_export_interval(mut self, interval: Duration) -> Self {
        self.metric_export_interval = interval;
        self
    }

    /// Validates the configuration.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.service_name.trim().is_empty() {
            return Err(ConfigError::EmptyServiceName);
        }
        self.sampling.validate()?;
        if self.export_timeout.is_zero() {
            return Err(ConfigError::ZeroExportTimeout);
        }
        if self.metric_export_interval.is_zero() {
            return Err(ConfigError::ZeroMetricExportInterval);
        }
        if let Some(endpoint) = &self.otlp_endpoint {
            if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
                return Err(ConfigError::InvalidOtlpEndpoint {
                    endpoint: endpoint.clone(),
                });
            }
        }
        Ok(())
    }

    fn resource(&self) -> Resource {
        let mut builder = Resource::builder().with_service_name(self.service_name.clone());
        if let Some(version) = &self.service_version {
            builder = builder.with_attribute(KeyValue::new("service.version", version.clone()));
        }
        if let Some(namespace) = &self.service_namespace {
            builder = builder.with_attribute(KeyValue::new("service.namespace", namespace.clone()));
        }
        if !self.resource_attributes.is_empty() {
            builder = builder.with_attributes(self.resource_attributes.iter().cloned());
        }
        builder.build()
    }
}

/// A log record together with the instrumentation scope that produced it.
#[derive(Clone, Debug)]
pub struct LogRecord {
    /// The SDK log record.
    pub record: SdkLogRecord,
    /// The instrumentation scope of the emitting logger.
    pub scope: InstrumentationScope,
}

/// Object-safe span exporter.
///
/// The OpenTelemetry SDK's own exporter traits use return-position `impl
/// Trait` and therefore cannot be used as trait objects. This trait provides
/// the same capability with a boxed future so that callers can supply their
/// own exporters.
pub trait TraceExporter: Send + Sync + Debug {
    /// Exports a batch of finished spans.
    fn export(&self, batch: Vec<SpanData>) -> BoxFuture<'_, OTelSdkResult>;

    /// Flushes any buffered spans.
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    /// Shuts the exporter down.
    fn shutdown(&self) -> OTelSdkResult {
        Ok(())
    }

    /// Receives the toolkit's resource once it is known.
    ///
    /// Implementations that need the resource should store it with interior
    /// mutability. Exporters that implement the OpenTelemetry SDK exporter
    /// traits directly cannot be reached through this hook; they should
    /// implement this trait instead.
    fn set_resource(&self, _resource: &Resource) {}
}

/// Object-safe log exporter.
pub trait LogExporter: Send + Sync + Debug {
    /// Exports a batch of log records.
    fn export(&self, batch: Vec<LogRecord>) -> BoxFuture<'_, OTelSdkResult>;

    /// Flushes any buffered log records.
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    /// Shuts the exporter down.
    fn shutdown(&self) -> OTelSdkResult {
        Ok(())
    }

    /// Receives the toolkit's resource once it is known.
    fn set_resource(&self, _resource: &Resource) {}
}

/// Object-safe metric exporter.
pub trait MetricExporter: Send + Sync + Debug {
    /// Exports collected metrics.
    fn export<'a>(&'a self, metrics: &'a ResourceMetrics) -> BoxFuture<'a, OTelSdkResult>;

    /// Flushes any buffered metrics.
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    /// Shuts the exporter down.
    fn shutdown(&self) -> OTelSdkResult {
        Ok(())
    }

    /// The temporality used by this exporter.
    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }

    /// Receives the toolkit's resource once it is known.
    fn set_resource(&self, _resource: &Resource) {}
}

impl<E> TraceExporter for E
where
    E: opentelemetry_sdk::trace::SpanExporter + 'static,
{
    fn export(&self, batch: Vec<SpanData>) -> BoxFuture<'_, OTelSdkResult> {
        Box::pin(opentelemetry_sdk::trace::SpanExporter::export(self, batch))
    }

    fn force_flush(&self) -> OTelSdkResult {
        opentelemetry_sdk::trace::SpanExporter::force_flush(self)
    }

    fn shutdown(&self) -> OTelSdkResult {
        opentelemetry_sdk::trace::SpanExporter::shutdown(self)
    }
}

impl<E> LogExporter for E
where
    E: opentelemetry_sdk::logs::LogExporter + 'static,
{
    fn export(&self, batch: Vec<LogRecord>) -> BoxFuture<'_, OTelSdkResult> {
        Box::pin(async move {
            let entries: Vec<(&SdkLogRecord, &InstrumentationScope)> = batch
                .iter()
                .map(|entry| (&entry.record, &entry.scope))
                .collect();
            let log_batch = LogBatch::new(&entries);
            opentelemetry_sdk::logs::LogExporter::export(self, log_batch).await
        })
    }

    fn shutdown(&self) -> OTelSdkResult {
        opentelemetry_sdk::logs::LogExporter::shutdown(self)
    }
}

impl<E> MetricExporter for E
where
    E: PushMetricExporter + Debug + 'static,
{
    fn export<'a>(&'a self, metrics: &'a ResourceMetrics) -> BoxFuture<'a, OTelSdkResult> {
        Box::pin(PushMetricExporter::export(self, metrics))
    }

    fn force_flush(&self) -> OTelSdkResult {
        PushMetricExporter::force_flush(self)
    }

    fn shutdown(&self) -> OTelSdkResult {
        PushMetricExporter::shutdown(self)
    }

    fn temporality(&self) -> Temporality {
        PushMetricExporter::temporality(self)
    }
}

/// Adapts a boxed [`TraceExporter`] to the SDK's span exporter trait.
#[derive(Debug)]
struct DynTraceExporter(Arc<dyn TraceExporter>);

impl opentelemetry_sdk::trace::SpanExporter for DynTraceExporter {
    fn export(&self, batch: Vec<SpanData>) -> impl Future<Output = OTelSdkResult> + Send {
        let exporter = self.0.clone();
        // OTEL06: export duration + failure counters (counter-only diagnostics,
        // never routed through the log bridge to avoid recursion).
        let started = std::time::Instant::now();
        Box::pin(async move {
            let result = exporter.export(batch).await;
            record_export_outcome("traces", started.elapsed().as_secs_f64() * 1000.0, &result);
            result
        })
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        let _ = timeout;
        self.0.shutdown()
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.0.shutdown()
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.0.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.0.set_resource(resource);
    }
}

/// Adapts a boxed [`LogExporter`] to the SDK's log exporter trait.
#[derive(Debug)]
struct DynLogExporter(Arc<dyn LogExporter>);

impl opentelemetry_sdk::logs::LogExporter for DynLogExporter {
    fn export(&self, batch: LogBatch<'_>) -> impl Future<Output = OTelSdkResult> + Send {
        let owned: Vec<LogRecord> = batch
            .iter()
            .map(|(record, scope)| LogRecord {
                record: record.clone(),
                scope: scope.clone(),
            })
            .collect();
        let exporter = self.0.clone();
        // OTEL06: export duration + failure counters.
        let started = std::time::Instant::now();
        Box::pin(async move {
            let result = exporter.export(owned).await;
            record_export_outcome("logs", started.elapsed().as_secs_f64() * 1000.0, &result);
            result
        })
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        let _ = timeout;
        self.0.shutdown()
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.0.shutdown()
    }
}

/// Wraps the OTLP metric exporter, which does not implement [`Debug`].
struct OtlpMetricExporter(opentelemetry_otlp::MetricExporter);

impl Debug for OtlpMetricExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OtlpMetricExporter")
    }
}

impl MetricExporter for OtlpMetricExporter {
    fn export<'a>(&'a self, metrics: &'a ResourceMetrics) -> BoxFuture<'a, OTelSdkResult> {
        Box::pin(PushMetricExporter::export(&self.0, metrics))
    }

    fn force_flush(&self) -> OTelSdkResult {
        PushMetricExporter::force_flush(&self.0)
    }

    fn shutdown(&self) -> OTelSdkResult {
        PushMetricExporter::shutdown(&self.0)
    }

    fn temporality(&self) -> Temporality {
        PushMetricExporter::temporality(&self.0)
    }
}

/// Adapts a boxed [`MetricExporter`] to the SDK's metric exporter trait.
#[derive(Debug)]
struct DynMetricExporter(Arc<dyn MetricExporter>);

impl PushMetricExporter for DynMetricExporter {
    fn export(&self, metrics: &ResourceMetrics) -> impl Future<Output = OTelSdkResult> + Send {
        let exporter = self.0.clone();
        // OTEL06: export duration + failure counters.
        let started = std::time::Instant::now();
        Box::pin(async move {
            let result = exporter.export(metrics).await;
            record_export_outcome("metrics", started.elapsed().as_secs_f64() * 1000.0, &result);
            result
        })
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.0.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        let _ = timeout;
        self.0.shutdown()
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.0.shutdown()
    }

    fn temporality(&self) -> Temporality {
        self.0.temporality()
    }
}

/// OTEL06: records one export outcome as a counter + duration histogram.
/// Diagnostics deliberately bypass the log bridge to avoid export-failure
/// recursion.
fn record_export_outcome(signal: &'static str, duration_ms: f64, result: &OTelSdkResult) {
    let outcome = if result.is_ok() { "success" } else { "error" };
    crate::instrument::record_counter(
        "otel.export.errors",
        u64::from(result.is_err()),
        &[
            KeyValue::new("signal", signal),
            KeyValue::new("outcome", outcome),
        ],
    );
    crate::instrument::record_histogram(
        "otel.export.duration",
        duration_ms,
        &[
            KeyValue::new("signal", signal),
            KeyValue::new("outcome", outcome),
        ],
    );
}

/// OTEL08/OTEL09: records flush/shutdown lifecycle outcome.
fn record_lifecycle(operation: SignalOperation, duration_ms: f64, failure_count: usize) {
    let outcome = if failure_count == 0 {
        "success"
    } else {
        "error"
    };
    crate::instrument::record_counter(
        "otel.lifecycle.errors",
        failure_count as u64,
        &[
            KeyValue::new("operation", operation.as_str()),
            KeyValue::new("outcome", outcome),
        ],
    );
    crate::instrument::record_histogram(
        "otel.lifecycle.duration",
        duration_ms,
        &[
            KeyValue::new("operation", operation.as_str()),
            KeyValue::new("outcome", outcome),
        ],
    );
}

/// Bridges the toolkit's sampling configuration onto the SDK sampler API.
#[derive(Clone, Debug)]
struct ConfigSampler(SamplingConfig);

impl ShouldSample for ConfigSampler {
    fn should_sample(
        &self,
        parent_context: Option<&Context>,
        trace_id: TraceId,
        name: &str,
        span_kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        // OTEL05: sampling decisions are counted with bounded labels
        // (strategy + decision); never the trace id, and never a span.
        let (strategy, result) = match &self.0 {
            SamplingConfig::AlwaysOn => (
                "always_on",
                Sampler::AlwaysOn.should_sample(
                    parent_context,
                    trace_id,
                    name,
                    span_kind,
                    attributes,
                    links,
                ),
            ),
            SamplingConfig::AlwaysOff => (
                "always_off",
                Sampler::AlwaysOff.should_sample(
                    parent_context,
                    trace_id,
                    name,
                    span_kind,
                    attributes,
                    links,
                ),
            ),
            SamplingConfig::TraceIdRatio(ratio) => (
                "trace_id_ratio",
                Sampler::TraceIdRatioBased(*ratio).should_sample(
                    parent_context,
                    trace_id,
                    name,
                    span_kind,
                    attributes,
                    links,
                ),
            ),
            SamplingConfig::ParentBased(root) => (
                "parent_based",
                Sampler::parent_based(ConfigSampler((**root).clone())).should_sample(
                    parent_context,
                    trace_id,
                    name,
                    span_kind,
                    attributes,
                    links,
                ),
            ),
        };
        let decision = match result.decision {
            opentelemetry_sdk::trace::SamplingDecision::RecordAndSample => "sampled",
            opentelemetry_sdk::trace::SamplingDecision::RecordOnly => "record_only",
            opentelemetry_sdk::trace::SamplingDecision::Drop => "dropped",
        };
        crate::instrument::record_counter(
            "otel.sampling.decisions",
            1,
            &[
                KeyValue::new("strategy", strategy),
                KeyValue::new("decision", decision),
            ],
        );
        result
    }
}

/// Builder for [`Toolkit`].
///
/// Signals without a caller-supplied exporter fall back to OTLP HTTP
/// exporters configured from the [`ToolkitConfig`].
#[derive(Debug)]
pub struct ToolkitBuilder {
    config: ToolkitConfig,
    trace_exporter: Option<Arc<dyn TraceExporter>>,
    log_exporter: Option<Arc<dyn LogExporter>>,
    metric_exporter: Option<Arc<dyn MetricExporter>>,
}

impl ToolkitBuilder {
    /// Creates a builder for the given configuration.
    pub fn new(config: ToolkitConfig) -> Self {
        Self {
            config,
            trace_exporter: None,
            log_exporter: None,
            metric_exporter: None,
        }
    }

    /// Replaces the configuration.
    pub fn with_config(mut self, config: ToolkitConfig) -> Self {
        self.config = config;
        self
    }

    /// Uses a caller-supplied span exporter instead of the OTLP HTTP exporter.
    pub fn with_trace_exporter(mut self, exporter: Arc<dyn TraceExporter>) -> Self {
        self.trace_exporter = Some(exporter);
        self
    }

    /// Uses a caller-supplied log exporter instead of the OTLP HTTP exporter.
    pub fn with_log_exporter(mut self, exporter: Arc<dyn LogExporter>) -> Self {
        self.log_exporter = Some(exporter);
        self
    }

    /// Uses a caller-supplied metric exporter instead of the OTLP HTTP exporter.
    pub fn with_metric_exporter(mut self, exporter: Arc<dyn MetricExporter>) -> Self {
        self.metric_exporter = Some(exporter);
        self
    }

    /// Builds the toolkit, creating the SDK providers.
    pub fn build(self) -> Result<Toolkit, ToolkitError> {
        // OTEL03/OTEL04: config validation and exporter build failures are
        // counted (the meter is not yet available, so these counters are
        // recorded against the global runtime when one exists).
        if let Err(err) = self.config.validate() {
            crate::instrument::record_counter(
                "otel.config.validation_failed",
                1,
                &[KeyValue::new("outcome", "error")],
            );
            return Err(err.into());
        }
        let resource = self.config.resource();

        let tracer_provider = match self.build_tracer_provider(&resource) {
            Ok(provider) => provider,
            Err(err) => {
                crate::instrument::record_counter(
                    "otel.exporter.build_failed",
                    1,
                    &[KeyValue::new("signal", "traces")],
                );
                return Err(err);
            },
        };
        let logger_provider = match self.build_logger_provider(&resource) {
            Ok(provider) => provider,
            Err(err) => {
                crate::instrument::record_counter(
                    "otel.exporter.build_failed",
                    1,
                    &[KeyValue::new("signal", "logs")],
                );
                return Err(err);
            },
        };
        let meter_provider = match self.build_meter_provider(&resource) {
            Ok(provider) => provider,
            Err(err) => {
                crate::instrument::record_counter(
                    "otel.exporter.build_failed",
                    1,
                    &[KeyValue::new("signal", "metrics")],
                );
                return Err(err);
            },
        };

        Ok(Toolkit {
            tracer_provider,
            logger_provider,
            meter_provider,
            trace_exporter: self.trace_exporter,
            log_exporter: self.log_exporter,
            metric_exporter: self.metric_exporter,
            propagator: TraceContextPropagator::new(),
            resource,
        })
    }

    fn build_tracer_provider(
        &self,
        resource: &Resource,
    ) -> Result<SdkTracerProvider, ToolkitError> {
        let sampler: Box<dyn ShouldSample> = Box::new(ConfigSampler(self.config.sampling.clone()));

        let provider = match &self.trace_exporter {
            Some(exporter) => {
                let processor = SimpleSpanProcessor::new(DynTraceExporter(exporter.clone()));
                SdkTracerProvider::builder()
                    .with_span_processor(processor)
                    .with_sampler(sampler)
                    .with_resource(resource.clone())
                    .build()
            },
            None => {
                let mut exporter = build_otlp_span_exporter(&self.config)?;
                SdkSpanExporter::set_resource(&mut exporter, resource);
                let processor = BatchSpanProcessor::new(
                    DynTraceExporter(Arc::new(exporter)),
                    BatchConfig::default(),
                );
                SdkTracerProvider::builder()
                    .with_span_processor(processor)
                    .with_sampler(sampler)
                    .with_resource(resource.clone())
                    .build()
            },
        };

        Ok(provider)
    }

    fn build_logger_provider(
        &self,
        resource: &Resource,
    ) -> Result<SdkLoggerProvider, ToolkitError> {
        let provider = match &self.log_exporter {
            Some(exporter) => {
                let processor = SimpleLogProcessor::new(DynLogExporter(exporter.clone()));
                SdkLoggerProvider::builder()
                    .with_log_processor(processor)
                    .with_resource(resource.clone())
                    .build()
            },
            None => {
                let mut exporter = build_otlp_log_exporter(&self.config)?;
                SdkLogExporter::set_resource(&mut exporter, resource);
                SdkLoggerProvider::builder()
                    // The blocking HTTP client must export outside the caller's
                    // Tokio context, including when logs are emitted at startup.
                    .with_batch_exporter(DynLogExporter(Arc::new(exporter)))
                    .with_resource(resource.clone())
                    .build()
            },
        };

        Ok(provider)
    }

    fn build_meter_provider(&self, resource: &Resource) -> Result<SdkMeterProvider, ToolkitError> {
        let exporter: Arc<dyn MetricExporter> = match &self.metric_exporter {
            Some(exporter) => exporter.clone(),
            None => Arc::new(OtlpMetricExporter(build_otlp_metric_exporter(
                &self.config,
            )?)),
        };

        let reader = PeriodicReader::builder(DynMetricExporter(exporter))
            .with_interval(self.config.metric_export_interval)
            .build();

        Ok(SdkMeterProvider::builder()
            .with_reader(reader)
            .with_resource(resource.clone())
            .build())
    }
}

fn build_otlp_span_exporter(
    config: &ToolkitConfig,
) -> Result<opentelemetry_otlp::SpanExporter, ExporterBuildError> {
    let mut builder = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_timeout(config.export_timeout);
    if let Some(endpoint) = &config.otlp_endpoint {
        builder = builder.with_endpoint(endpoint.clone());
    }
    builder.build()
}

fn build_otlp_log_exporter(
    config: &ToolkitConfig,
) -> Result<opentelemetry_otlp::LogExporter, ExporterBuildError> {
    let mut builder = opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .with_timeout(config.export_timeout);
    if let Some(endpoint) = &config.otlp_endpoint {
        builder = builder.with_endpoint(endpoint.clone());
    }
    builder.build()
}

fn build_otlp_metric_exporter(
    config: &ToolkitConfig,
) -> Result<opentelemetry_otlp::MetricExporter, ExporterBuildError> {
    let mut builder = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_timeout(config.export_timeout);
    if let Some(endpoint) = &config.otlp_endpoint {
        builder = builder.with_endpoint(endpoint.clone());
    }
    builder.build()
}

/// An owned OpenTelemetry toolkit.
///
/// The toolkit owns the trace, metric, and log providers, and therefore owns the
/// background threads they run. Dropping the toolkit does *not* shut the
/// providers down; call [`Toolkit::shutdown`] explicitly.
#[derive(Debug)]
pub struct Toolkit {
    tracer_provider: SdkTracerProvider,
    logger_provider: SdkLoggerProvider,
    meter_provider: SdkMeterProvider,
    trace_exporter: Option<Arc<dyn TraceExporter>>,
    log_exporter: Option<Arc<dyn LogExporter>>,
    metric_exporter: Option<Arc<dyn MetricExporter>>,
    propagator: TraceContextPropagator,
    resource: Resource,
}

impl Toolkit {
    /// The resource describing this toolkit's service identity.
    pub fn resource(&self) -> &Resource {
        &self.resource
    }

    /// Creates a tracer from the toolkit's trace provider.
    pub fn tracer(&self, name: &'static str) -> SdkTracer {
        self.tracer_provider.tracer(name)
    }

    /// Creates a meter from the toolkit's meter provider.
    pub fn meter(&self, name: &'static str) -> Meter {
        self.meter_provider.meter(name)
    }

    /// Creates a logger from the toolkit's logger provider.
    pub fn logger(&self, name: &'static str) -> SdkLogger {
        self.logger_provider.logger(name)
    }

    /// A `tracing-opentelemetry` layer that turns `tracing` spans into
    /// OpenTelemetry spans.
    ///
    /// The layer is composable: the caller installs it into whatever
    /// `tracing` subscriber it already uses.
    pub fn tracing_layer<S>(&self) -> OpenTelemetryLayer<S, SdkTracer>
    where
        S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    {
        tracing_opentelemetry::layer().with_tracer(self.tracer("spec-ai-otel"))
    }

    /// A layer that bridges `tracing` events into OpenTelemetry log records.
    pub fn log_bridge_layer<S>(&self) -> OpenTelemetryTracingBridge<SdkLoggerProvider, SdkLogger>
    where
        S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    {
        OpenTelemetryTracingBridge::new(&self.logger_provider)
    }

    /// A composable `tracing_subscriber::Layer` that captures live spans into a
    /// [`dataflow::DataflowCollector`] for diagram-ready edge-list projection
    /// alongside [`Toolkit::tracing_layer`].
    pub fn dataflow_layer(&self) -> (dataflow::DataflowLayer, Arc<dataflow::DataflowCollector>) {
        dataflow::DataflowLayer::new()
    }

    /// A composable [`dataflow::DataflowLayer`] backed by a caller-supplied
    /// [`dataflow::DataflowCollector`].
    pub fn dataflow_layer_with_collector(
        &self,
        collector: Arc<dataflow::DataflowCollector>,
    ) -> dataflow::DataflowLayer {
        dataflow::DataflowLayer::with_collector(collector)
    }

    /// Flushes all signals.
    ///
    /// Every signal is attempted even if an earlier one fails; the first
    /// failure is returned. Use [`Toolkit::force_flush_failures`] to inspect
    /// all failures.
    pub fn force_flush(&self) -> Result<(), ToolkitError> {
        let failures = self.force_flush_failures();
        match failures.into_iter().next() {
            Some((signal, source)) => Err(ToolkitError::Signal {
                signal,
                operation: SignalOperation::ForceFlush,
                source,
            }),
            None => Ok(()),
        }
    }

    /// Flushes all signals and returns every failure.
    pub fn force_flush_failures(&self) -> Vec<(SignalKind, OTelSdkError)> {
        // OTEL08: flush failures and duration (counter-only diagnostics).
        let started = std::time::Instant::now();
        let mut failures = Vec::new();
        let traces = self.tracer_provider.force_flush().err().or_else(|| {
            self.trace_exporter
                .as_ref()
                .and_then(|e| e.force_flush().err())
        });
        if let Some(error) = traces {
            failures.push((SignalKind::Traces, error));
        }
        let metrics = self.meter_provider.force_flush().err().or_else(|| {
            self.metric_exporter
                .as_ref()
                .and_then(|e| e.force_flush().err())
        });
        if let Some(error) = metrics {
            failures.push((SignalKind::Metrics, error));
        }
        let logs = self.logger_provider.force_flush().err().or_else(|| {
            self.log_exporter
                .as_ref()
                .and_then(|e| e.force_flush().err())
        });
        if let Some(error) = logs {
            failures.push((SignalKind::Logs, error));
        }
        record_lifecycle(
            SignalOperation::ForceFlush,
            started.elapsed().as_secs_f64() * 1000.0,
            failures.len(),
        );
        failures
    }

    /// Shuts all signals down.
    ///
    /// Every signal is attempted even if an earlier one fails; the first
    /// failure is returned. Use [`Toolkit::shutdown_failures`] to inspect all
    /// failures.
    pub fn shutdown(&self) -> Result<(), ToolkitError> {
        self.shutdown_with_timeout(Duration::from_secs(5))
    }

    /// Shuts all signals down using the given timeout.
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> Result<(), ToolkitError> {
        // OTEL09: shutdown failures and duration. The timeout is applied per
        // provider, not as a total deadline.
        let started = std::time::Instant::now();
        let failures = self.shutdown_failures_with_timeout(timeout);
        record_lifecycle(
            SignalOperation::Shutdown,
            started.elapsed().as_secs_f64() * 1000.0,
            failures.len(),
        );
        match failures.into_iter().next() {
            Some((signal, source)) => Err(ToolkitError::Signal {
                signal,
                operation: SignalOperation::Shutdown,
                source,
            }),
            None => Ok(()),
        }
    }

    /// Shuts all signals down and returns every failure.
    pub fn shutdown_failures(&self) -> Vec<(SignalKind, OTelSdkError)> {
        self.shutdown_failures_with_timeout(Duration::from_secs(5))
    }

    /// Shuts all signals down using the given timeout and returns every failure.
    pub fn shutdown_failures_with_timeout(
        &self,
        timeout: Duration,
    ) -> Vec<(SignalKind, OTelSdkError)> {
        let mut failures = Vec::new();
        if let Err(error) = self.tracer_provider.shutdown_with_timeout(timeout) {
            failures.push((SignalKind::Traces, error));
        }
        if let Err(error) = self.meter_provider.shutdown_with_timeout(timeout) {
            failures.push((SignalKind::Metrics, error));
        }
        if let Err(error) = self.logger_provider.shutdown_with_timeout(timeout) {
            failures.push((SignalKind::Logs, error));
        }
        failures
    }

    /// Injects `context` into `carrier` using the W3C trace context format.
    ///
    /// The global propagator is never modified.
    pub fn inject_context<C: Injector>(&self, context: &Context, carrier: &mut C) {
        self.propagator.inject_context(context, carrier);
    }

    /// Injects the currently active `tracing` span context into `carrier`.
    pub fn inject_current_context<C: Injector>(&self, carrier: &mut C) {
        use tracing_opentelemetry::OpenTelemetrySpanExt;
        let context = tracing::Span::current().context();
        self.inject_context(&context, carrier);
    }

    /// Extracts a context from `carrier` using the W3C trace context format.
    ///
    /// The global propagator is never modified.
    pub fn extract_context<C: Extractor>(&self, carrier: &C) -> Context {
        self.propagator
            .extract_with_context(&Context::current(), carrier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::logs::AnyValue;
    use opentelemetry::logs::{LogRecord as _, Severity};
    use opentelemetry::trace::{SpanContext, TraceContextExt, TraceFlags, TraceState};
    use opentelemetry_sdk::logs::InMemoryLogExporter;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tracing_subscriber::Registry;
    use tracing_subscriber::layer::SubscriberExt;

    fn config() -> ToolkitConfig {
        ToolkitConfig::new("test-service").with_service_version("1.2.3")
    }

    fn toolkit_with_in_memory(
        spans: Arc<InMemorySpanExporter>,
        logs: Arc<InMemoryLogExporter>,
        metrics: Arc<InMemoryMetricExporter>,
    ) -> Toolkit {
        ToolkitBuilder::new(config())
            .with_trace_exporter(spans)
            .with_log_exporter(logs)
            .with_metric_exporter(metrics)
            .build()
            .expect("valid configuration")
    }

    fn resource_value(resource: &Resource, key: &str) -> Option<String> {
        let key = opentelemetry::Key::new(key.to_string());
        resource.get(&key).map(|value| value.to_string())
    }

    #[test]
    fn rejects_empty_service_name() {
        let error = ToolkitBuilder::new(ToolkitConfig::new("  "))
            .build()
            .expect_err("empty service name is rejected");
        assert!(matches!(
            error,
            ToolkitError::Config(ConfigError::EmptyServiceName)
        ));
    }

    #[test]
    fn rejects_invalid_sampling_ratio() {
        let error = ToolkitBuilder::new(
            ToolkitConfig::new("svc").with_sampling(SamplingConfig::TraceIdRatio(1.5)),
        )
        .build()
        .expect_err("out of range ratio is rejected");
        assert!(matches!(
            error,
            ToolkitError::Config(ConfigError::InvalidSamplingRatio(_))
        ));
    }

    #[test]
    fn rejects_zero_timeouts_and_intervals() {
        let error =
            ToolkitBuilder::new(ToolkitConfig::new("svc").with_export_timeout(Duration::ZERO))
                .build()
                .expect_err("zero timeout is rejected");
        assert!(matches!(
            error,
            ToolkitError::Config(ConfigError::ZeroExportTimeout)
        ));

        let error = ToolkitBuilder::new(
            ToolkitConfig::new("svc").with_metric_export_interval(Duration::ZERO),
        )
        .build()
        .expect_err("zero interval is rejected");
        assert!(matches!(
            error,
            ToolkitError::Config(ConfigError::ZeroMetricExportInterval)
        ));
    }

    #[test]
    fn rejects_non_http_endpoint() {
        let error =
            ToolkitBuilder::new(ToolkitConfig::new("svc").with_otlp_endpoint("localhost:4318"))
                .build()
                .expect_err("non http endpoint is rejected");
        assert!(matches!(
            error,
            ToolkitError::Config(ConfigError::InvalidOtlpEndpoint { .. })
        ));
    }

    #[test]
    fn resource_carries_service_identity() {
        let toolkit = ToolkitBuilder::new(
            config()
                .with_service_namespace("acme")
                .with_resource_attribute(KeyValue::new("deployment.environment", "test")),
        )
        .build()
        .expect("valid configuration");

        let resource = toolkit.resource();
        assert_eq!(
            resource_value(resource, "service.name"),
            Some("test-service".to_string())
        );
        assert_eq!(
            resource_value(resource, "service.version"),
            Some("1.2.3".to_string())
        );
        assert_eq!(
            resource_value(resource, "service.namespace"),
            Some("acme".to_string())
        );
        assert_eq!(
            resource_value(resource, "deployment.environment"),
            Some("test".to_string())
        );
    }

    #[test]
    fn exported_spans_reach_the_supplied_exporter() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = toolkit_with_in_memory(spans.clone(), logs, metrics);

        let tracer = toolkit.tracer("test");
        tracer.in_span("unit", |_cx| {});

        toolkit.force_flush().expect("flush succeeds");

        let finished = spans.get_finished_spans().expect("spans readable");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].name, "unit");
    }

    #[test]
    fn counters_and_histograms_are_collected() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = toolkit_with_in_memory(spans, logs, metrics.clone());

        let meter = toolkit.meter("test");
        let counter = meter.u64_counter("requests").build();
        let histogram = meter.f64_histogram("latency").build();
        counter.add(3, &[KeyValue::new("route", "/checkout")]);
        histogram.record(12.5, &[KeyValue::new("route", "/checkout")]);

        toolkit.force_flush().expect("flush succeeds");

        let exported = metrics.get_finished_metrics().expect("metrics readable");
        let resource = exported
            .first()
            .map(|resource_metrics| resource_metrics.resource().clone())
            .expect("metrics carry a resource");
        assert_eq!(
            resource_value(&resource, "service.name"),
            Some("test-service".to_string())
        );
        let names: Vec<String> = exported
            .iter()
            .flat_map(|resource_metrics| resource_metrics.scope_metrics())
            .flat_map(|scope_metrics| scope_metrics.metrics())
            .map(|metric| metric.name().to_string())
            .collect();
        assert!(names.iter().any(|name| name == "requests"));
        assert!(names.iter().any(|name| name == "latency"));
    }

    #[test]
    fn log_records_are_exported() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = toolkit_with_in_memory(spans, logs.clone(), metrics);

        let logger = toolkit.logger("test");
        let mut record = logger.create_log_record();
        record.set_severity_number(Severity::Info);
        record.set_body("hello from the toolkit".into());
        logger.emit(record);

        let emitted = logs.get_emitted_logs().expect("logs readable");
        assert_eq!(emitted.len(), 1);
        assert_eq!(
            emitted[0].record.body(),
            Some(&AnyValue::from("hello from the toolkit"))
        );
        assert_eq!(emitted[0].record.severity_number(), Some(Severity::Info));
    }

    #[test]
    fn custom_exporters_receive_the_toolkit_resource() {
        #[derive(Debug)]
        struct ResourceCapturingExporter {
            resource: Mutex<Option<Resource>>,
        }

        impl TraceExporter for ResourceCapturingExporter {
            fn export(&self, _batch: Vec<SpanData>) -> BoxFuture<'_, OTelSdkResult> {
                Box::pin(async { Ok(()) })
            }

            fn set_resource(&self, resource: &Resource) {
                *self.resource.lock().expect("lock") = Some(resource.clone());
            }
        }

        let exporter = Arc::new(ResourceCapturingExporter {
            resource: Mutex::new(None),
        });
        let toolkit = ToolkitBuilder::new(config())
            .with_trace_exporter(exporter.clone())
            .build()
            .expect("valid configuration");

        let captured = exporter.resource.lock().expect("lock").clone();
        let captured = captured.expect("resource delivered to the exporter");
        assert_eq!(
            resource_value(&captured, "service.name"),
            Some("test-service".to_string())
        );
        assert_eq!(
            resource_value(&captured, "service.version"),
            Some("1.2.3".to_string())
        );

        toolkit.shutdown().expect("shutdown succeeds");
    }

    #[test]
    fn tracing_events_are_bridged_to_logs() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = toolkit_with_in_memory(spans, logs.clone(), metrics);

        let subscriber = Registry::default().with(toolkit.log_bridge_layer::<Registry>());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "spec-ai-otel", "bridged event");
        });

        let emitted = logs.get_emitted_logs().expect("logs readable");
        assert_eq!(emitted.len(), 1);
        let event_name = emitted[0].record.event_name().expect("event name");
        assert!(
            event_name.starts_with("event "),
            "unexpected event name {event_name}"
        );
        assert_eq!(
            emitted[0].record.body(),
            Some(&AnyValue::from("bridged event"))
        );
    }

    #[test]
    fn always_off_sampler_drops_spans() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = ToolkitBuilder::new(config().with_sampling(SamplingConfig::AlwaysOff))
            .with_trace_exporter(spans.clone())
            .with_log_exporter(logs)
            .with_metric_exporter(metrics)
            .build()
            .expect("valid configuration");

        toolkit.tracer("test").in_span("dropped", |_cx| {});
        toolkit.force_flush().expect("flush succeeds");

        assert!(
            spans
                .get_finished_spans()
                .expect("spans readable")
                .is_empty()
        );
    }

    #[test]
    fn zero_ratio_sampler_drops_root_spans() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit =
            ToolkitBuilder::new(config().with_sampling(SamplingConfig::TraceIdRatio(0.0)))
                .with_trace_exporter(spans.clone())
                .with_log_exporter(logs)
                .with_metric_exporter(metrics)
                .build()
                .expect("valid configuration");

        toolkit.tracer("test").in_span("dropped", |_cx| {});
        toolkit.force_flush().expect("flush succeeds");

        assert!(
            spans
                .get_finished_spans()
                .expect("spans readable")
                .is_empty()
        );
    }

    #[test]
    fn parent_based_sampler_follows_the_parent() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = ToolkitBuilder::new(config().with_sampling(SamplingConfig::ParentBased(
            Box::new(SamplingConfig::AlwaysOff),
        )))
        .with_trace_exporter(spans.clone())
        .with_log_exporter(logs)
        .with_metric_exporter(metrics)
        .build()
        .expect("valid configuration");

        toolkit.tracer("test").in_span("root", |_cx| {});
        toolkit.force_flush().expect("flush succeeds");

        assert!(
            spans
                .get_finished_spans()
                .expect("spans readable")
                .is_empty()
        );
    }

    #[test]
    fn context_is_injected_and_extracted() {
        let toolkit = ToolkitBuilder::new(config())
            .build()
            .expect("valid configuration");

        let trace_id = TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap();
        let span_id = opentelemetry::trace::SpanId::from_hex("00f067aa0ba902b7").unwrap();
        let span_context = SpanContext::new(
            trace_id,
            span_id,
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        );
        let context = Context::current().with_remote_span_context(span_context);

        let mut carrier = HashMap::new();
        toolkit.inject_context(&context, &mut carrier);

        let traceparent = carrier.get("traceparent").expect("traceparent injected");
        assert_eq!(
            traceparent,
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        );

        let extracted = toolkit.extract_context(&carrier);
        let extracted_span = extracted.span().span_context().clone();
        assert_eq!(extracted_span.trace_id(), trace_id);
        assert_eq!(extracted_span.span_id(), span_id);
        assert!(extracted_span.is_sampled());
    }

    #[test]
    fn flush_and_shutdown_report_failures_across_signals() {
        #[derive(Debug)]
        struct FailingTraceExporter {
            shutdowns: Mutex<usize>,
        }

        impl TraceExporter for FailingTraceExporter {
            fn export(&self, _batch: Vec<SpanData>) -> BoxFuture<'_, OTelSdkResult> {
                Box::pin(async { Ok(()) })
            }

            fn force_flush(&self) -> OTelSdkResult {
                Err(OTelSdkError::InternalFailure("trace flush failed".into()))
            }

            fn shutdown(&self) -> OTelSdkResult {
                *self.shutdowns.lock().expect("lock") += 1;
                Err(OTelSdkError::InternalFailure(
                    "trace shutdown failed".into(),
                ))
            }
        }

        let exporter = Arc::new(FailingTraceExporter {
            shutdowns: Mutex::new(0),
        });
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = ToolkitBuilder::new(config())
            .with_trace_exporter(exporter.clone())
            .with_log_exporter(logs)
            .with_metric_exporter(metrics)
            .build()
            .expect("valid configuration");

        let flush_failures = toolkit.force_flush_failures();
        assert_eq!(flush_failures.len(), 1);
        assert_eq!(flush_failures[0].0, SignalKind::Traces);
        assert!(matches!(
            toolkit.force_flush(),
            Err(ToolkitError::Signal {
                signal: SignalKind::Traces,
                operation: SignalOperation::ForceFlush,
                ..
            })
        ));

        let shutdown_failures = toolkit.shutdown_failures();
        assert_eq!(shutdown_failures.len(), 1);
        assert_eq!(shutdown_failures[0].0, SignalKind::Traces);
        assert!(matches!(
            toolkit.shutdown(),
            Err(ToolkitError::Signal {
                signal: SignalKind::Traces,
                operation: SignalOperation::Shutdown,
                ..
            })
        ));
        assert!(*exporter.shutdowns.lock().expect("lock") >= 1);
    }

    #[test]
    fn shutdown_succeeds_for_healthy_signals() {
        let spans = Arc::new(InMemorySpanExporter::default());
        let logs = Arc::new(InMemoryLogExporter::default());
        let metrics = Arc::new(InMemoryMetricExporter::default());
        let toolkit = toolkit_with_in_memory(spans, logs, metrics);

        toolkit.force_flush().expect("flush succeeds");
        toolkit.shutdown().expect("shutdown succeeds");
    }

    #[test]
    fn otlp_exporters_can_be_constructed_without_sending_telemetry() {
        let toolkit = ToolkitBuilder::new(
            ToolkitConfig::new("otlp-service").with_otlp_endpoint("http://127.0.0.1:4318"),
        )
        .build()
        .expect("OTLP exporters are constructible");

        assert_eq!(
            resource_value(toolkit.resource(), "service.name"),
            Some("otlp-service".to_string())
        );

        toolkit.shutdown().expect("shutdown succeeds");
    }
}
