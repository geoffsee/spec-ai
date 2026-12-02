//! Process bootstrap: install subscribers, expose the toolkit, flush on exit.

use std::sync::{Arc, OnceLock};

use opentelemetry::KeyValue;
use thiserror::Error;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry};

use crate::env::{self, sdk_disabled, traces_export_disabled};
use crate::{Toolkit, ToolkitBuilder, ToolkitConfig, ToolkitError};

static GLOBAL: OnceLock<Arc<TelemetryRuntime>> = OnceLock::new();

/// Active telemetry runtime for this process.
#[derive(Debug)]
pub struct TelemetryRuntime {
    toolkit: Arc<Toolkit>,
    service_name: String,
}

/// RAII guard keeping telemetry alive until explicitly dropped or the process ends.
#[derive(Debug)]
pub struct TelemetryGuard {
    runtime: Arc<TelemetryRuntime>,
}

/// Errors while installing the global `tracing` subscriber.
#[derive(Debug, Error)]
pub enum InstallError {
    /// The subscriber could not be installed (usually already set).
    #[error("failed to set global tracing subscriber: {0}")]
    Subscriber(String),
    /// The toolkit could not be built.
    #[error(transparent)]
    Toolkit(#[from] ToolkitError),
}

/// Returns the global runtime when telemetry was initialized.
pub fn try_global() -> Option<Arc<TelemetryRuntime>> {
    GLOBAL.get().cloned()
}

impl TelemetryRuntime {
    /// Builds and registers telemetry from environment variables.
    pub fn install_from_env(
        default_service_name: &str,
        service_version: Option<&str>,
        instance_id: Option<String>,
    ) -> Result<Option<TelemetryGuard>, InstallError> {
        if sdk_disabled() || traces_export_disabled() {
            return Ok(None);
        }

        let mut resource_attrs = Vec::new();
        if let Some(id) = instance_id {
            resource_attrs.push(KeyValue::new("service.instance.id", id));
        }
        if let Ok(host) = hostname::get() {
            if let Ok(name) = host.into_string() {
                resource_attrs.push(KeyValue::new("host.name", name));
            }
        }

        let config =
            env::toolkit_config_from_env(default_service_name, service_version, resource_attrs);
        Self::install_with_config(config)
    }

    /// Installs telemetry using an explicit [`ToolkitConfig`].
    pub fn install_with_config(
        config: ToolkitConfig,
    ) -> Result<Option<TelemetryGuard>, InstallError> {
        Self::install_with_builder(ToolkitBuilder::new(config))
    }

    /// Installs telemetry from a prepared [`ToolkitBuilder`], for callers that
    /// supply their own exporters (for example a sidecar exporter).
    pub fn install_with_builder(
        builder: ToolkitBuilder,
    ) -> Result<Option<TelemetryGuard>, InstallError> {
        if sdk_disabled() {
            return Ok(None);
        }

        let service_name = builder.config.service_name.clone();
        let toolkit = Arc::new(builder.build()?);
        let runtime = Arc::new(TelemetryRuntime {
            toolkit,
            service_name,
        });
        if GLOBAL.set(runtime.clone()).is_err() {
            return Ok(Some(TelemetryGuard {
                runtime: GLOBAL.get().expect("runtime set").clone(),
            }));
        }
        Ok(Some(TelemetryGuard { runtime }))
    }

    /// The underlying toolkit (providers, propagator, layers).
    pub fn toolkit(&self) -> &Arc<Toolkit> {
        &self.toolkit
    }

    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// Composes fmt + OpenTelemetry layers and sets the global subscriber.
    pub fn install_tracing_subscriber(&self, default_directive: &str) -> Result<(), InstallError> {
        let env_filter = EnvFilter::try_from_default_env()
            .or_else(|_| EnvFilter::try_new(default_directive))
            .map_err(|e| InstallError::Subscriber(e.to_string()))?;

        let registry = Registry::default().with(env_filter);
        let otel_span_layer =
            tracing_opentelemetry::layer().with_tracer(self.toolkit.tracer("spec-ai"));
        let fmt_layer = tracing_subscriber::fmt::layer().with_target(true);

        registry
            .with(otel_span_layer)
            .with(fmt_layer)
            .with(tracing_subscriber::filter::filter_fn(|metadata| {
                !metadata.target().starts_with("rmcp")
            }))
            .try_init()
            .map_err(|e| InstallError::Subscriber(e.to_string()))?;

        tracing::info!(
            target: "spec-ai-otel",
            service_name = %self.service_name,
            "otel.subscriber.install"
        );
        Ok(())
    }

    pub fn force_flush(&self) -> Result<(), ToolkitError> {
        self.toolkit.force_flush()
    }

    pub fn shutdown(&self) -> Result<(), ToolkitError> {
        self.toolkit.shutdown()
    }
}

impl TelemetryGuard {
    pub fn runtime(&self) -> &Arc<TelemetryRuntime> {
        &self.runtime
    }

    pub fn install_tracing_subscriber(&self, default_directive: &str) -> Result<(), InstallError> {
        self.runtime.install_tracing_subscriber(default_directive)
    }

    pub fn flush_and_shutdown(&self) {
        let _ = self.runtime.force_flush();
        let _ = self.runtime.shutdown();
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        let _ = self.runtime.force_flush();
        let _ = self.runtime.shutdown();
    }
}

/// Flushes and shuts down telemetry before `std::process::exit` (CLI28).
pub fn flush_before_process_exit() {
    if let Some(runtime) = try_global() {
        let _ = runtime.force_flush();
        let _ = runtime.shutdown();
    }
}
