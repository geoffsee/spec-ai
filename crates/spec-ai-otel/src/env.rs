//! Environment-driven [`ToolkitConfig`] construction (OTEL_* variables).

use std::env;
use std::time::Duration;

use opentelemetry::KeyValue;

use crate::{
    DEFAULT_EXPORT_TIMEOUT, DEFAULT_METRIC_EXPORT_INTERVAL, SamplingConfig, ToolkitConfig,
};

/// Returns true when `OTEL_SDK_DISABLED` is set to a truthy value.
pub fn sdk_disabled() -> bool {
    matches_env_truthy("OTEL_SDK_DISABLED")
}

fn matches_env_truthy(key: &str) -> bool {
    env::var(key)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Builds a [`ToolkitConfig`] from standard OpenTelemetry environment variables.
pub fn toolkit_config_from_env(
    default_service_name: &str,
    service_version: Option<&str>,
    extra_resource_attrs: Vec<KeyValue>,
) -> ToolkitConfig {
    let service_name = env::var("OTEL_SERVICE_NAME")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| default_service_name.to_string());

    let mut config = ToolkitConfig::new(service_name);
    if let Some(version) = service_version {
        config = config.with_service_version(version);
    }
    if let Ok(namespace) = env::var("OTEL_SERVICE_NAMESPACE") {
        if !namespace.trim().is_empty() {
            config = config.with_service_namespace(namespace);
        }
    }
    for attr in extra_resource_attrs {
        config = config.with_resource_attribute(attr);
    }
    if let Ok(endpoint) = env::var("OTEL_EXPORTER_OTLP_ENDPOINT") {
        let trimmed = endpoint.trim();
        if !trimmed.is_empty() {
            config = config.with_otlp_endpoint(trimmed.to_string());
        }
    }
    if let Ok(timeout_ms) = env::var("OTEL_EXPORTER_OTLP_TIMEOUT") {
        if let Ok(ms) = timeout_ms.trim().parse::<u64>() {
            if ms > 0 {
                config = config.with_export_timeout(Duration::from_millis(ms));
            }
        }
    } else {
        config = config.with_export_timeout(DEFAULT_EXPORT_TIMEOUT);
    }
    if let Ok(interval_ms) = env::var("OTEL_METRIC_EXPORT_INTERVAL") {
        if let Ok(ms) = interval_ms.trim().parse::<u64>() {
            if ms > 0 {
                config = config.with_metric_export_interval(Duration::from_millis(ms));
            }
        }
    } else {
        config = config.with_metric_export_interval(DEFAULT_METRIC_EXPORT_INTERVAL);
    }
    config = config.with_sampling(sampling_from_env());
    config
}

fn sampling_from_env() -> SamplingConfig {
    let sampler = env::var("OTEL_TRACES_SAMPLER")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let arg = env::var("OTEL_TRACES_SAMPLER_ARG")
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok());

    match sampler.as_str() {
        "" | "parentbased_always_on" | "always_on" => {
            SamplingConfig::ParentBased(Box::new(SamplingConfig::AlwaysOn))
        },
        "parentbased_always_off" | "always_off" => {
            SamplingConfig::ParentBased(Box::new(SamplingConfig::AlwaysOff))
        },
        "traceidratio" => SamplingConfig::TraceIdRatio(arg.unwrap_or(1.0)),
        "parentbased_traceidratio" => {
            SamplingConfig::ParentBased(Box::new(SamplingConfig::TraceIdRatio(arg.unwrap_or(1.0))))
        },
        _ => SamplingConfig::default(),
    }
}

/// Whether export is explicitly disabled via `OTEL_TRACES_EXPORTER=none` (and siblings).
pub fn traces_export_disabled() -> bool {
    export_signal_disabled("OTEL_TRACES_EXPORTER")
}

fn export_signal_disabled(key: &str) -> bool {
    env::var(key)
        .map(|value| value.trim().eq_ignore_ascii_case("none"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_based_traceidratio_parses_arg() {
        // SAFETY: test-only env mutation; single-threaded test harness.
        unsafe {
            std::env::set_var("OTEL_TRACES_SAMPLER", "parentbased_traceidratio");
            std::env::set_var("OTEL_TRACES_SAMPLER_ARG", "0.25");
        }
        let sampling = sampling_from_env();
        assert!(matches!(
            sampling,
            SamplingConfig::ParentBased(inner) if matches!(*inner, SamplingConfig::TraceIdRatio(r) if (r - 0.25).abs() < f64::EPSILON)
        ));
        unsafe {
            std::env::remove_var("OTEL_TRACES_SAMPLER");
            std::env::remove_var("OTEL_TRACES_SAMPLER_ARG");
        }
    }
}
