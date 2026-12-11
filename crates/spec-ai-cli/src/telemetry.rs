//! OpenTelemetry bootstrap for the CLI binary (OTEL01, OTEL10, CLI28).

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use spec_ai_config::config::{OTEL_RELAY_SIDECAR, TelemetrySettings};
use spec_ai_otel::runtime::{InstallError, TelemetryGuard, TelemetryRuntime};
use spec_ai_otel::{SamplingConfig, ToolkitBuilder, ZmqExporter};
use spec_ai_sidecar::{Readiness, Sidecar, SidecarSet, SidecarSpec};

static GUARD: OnceLock<TelemetryGuard> = OnceLock::new();
static SIDECARS: OnceLock<Mutex<SidecarSet>> = OnceLock::new();
static TRANSPORT: OnceLock<Arc<ZmqExporter>> = OnceLock::new();

const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Initializes telemetry once per process and installs the tracing subscriber.
pub fn init(instance_id: Option<String>) -> Result<(), InstallError> {
    install_env(instance_id, true)
}

/// Loads telemetry and sidecar settings from the regular application config.
pub fn init_with_config(instance_id: Option<String>, path: Option<&Path>) -> Result<()> {
    init_config(instance_id, path, true)
}

/// Initializes telemetry without console output that would overwrite the TUI.
pub fn init_for_tui(instance_id: Option<String>, path: Option<&Path>) -> Result<()> {
    init_config(instance_id, path, false)
}

fn init_config(instance_id: Option<String>, path: Option<&Path>, console: bool) -> Result<()> {
    if GUARD.get().is_some() {
        return Ok(());
    }
    let settings = TelemetrySettings::load(path)?;
    if !settings.telemetry.enabled || spec_ai_otel::sdk_disabled() {
        return install_env(instance_id, console).map_err(Into::into);
    }

    let telemetry = &settings.telemetry;
    let mut attrs = Vec::new();
    if let Some(id) = instance_id {
        attrs.push(spec_ai_otel::KeyValue::new("service.instance.id", id));
    }
    let mut config = spec_ai_otel::toolkit_config_from_env(
        telemetry.service_name.as_deref().unwrap_or("spec-ai-cli"),
        Some(PKG_VERSION),
        attrs,
    );
    // Explicit TOML settings take precedence over environment defaults.
    if let Some(name) = &telemetry.service_name {
        config.service_name.clone_from(name);
    }
    if let Some(ratio) = telemetry.sample_ratio {
        config.sampling =
            SamplingConfig::ParentBased(Box::new(SamplingConfig::TraceIdRatio(ratio)));
    }
    config.metric_export_interval = Duration::from_millis(telemetry.metric_export_interval_ms);
    config.otlp_endpoint = None; // All signals use ZeroMQ, not an HTTP endpoint.
    config.validate()?;

    let mut sidecars = SidecarSet::new();
    let relay_config = settings.sidecar(OTEL_RELAY_SIDECAR);
    if relay_config.enabled {
        let spec = SidecarSpec::new(OTEL_RELAY_SIDECAR, "spec-ai-otel-relay")
            .arg("--ingest")
            .arg(&telemetry.ingest_endpoint)
            .arg("--publish")
            .arg(&telemetry.publish_endpoint)
            .with_config(&relay_config);
        let mut relay = Sidecar::spawn(&spec)?;
        match relay.wait_ready() {
            Readiness::Ready(_) => sidecars.push(relay),
            Readiness::Exited(Some(spec_ai_sidecar::EXIT_ALREADY_RUNNING)) => {
                // The existing relay is owned by another process; never stop it.
            },
            state => bail!("OTel relay did not become ready: {state:?}"),
        }
    }
    let exporter = Arc::new(
        ZmqExporter::connect(&telemetry.ingest_endpoint)
            .context("connect telemetry PUSH socket")?,
    );
    let builder = ToolkitBuilder::new(config)
        .with_trace_exporter(exporter.clone())
        .with_log_exporter(exporter.clone())
        .with_metric_exporter(exporter.clone());
    if let Some(guard) = TelemetryRuntime::install_with_builder(builder)? {
        install_subscriber(Some(&guard), console)?;
        let _ = TRANSPORT.set(exporter);
        let _ = SIDECARS.set(Mutex::new(sidecars));
        let _ = GUARD.set(guard);
    }
    Ok(())
}

fn install_env(instance_id: Option<String>, console: bool) -> Result<(), InstallError> {
    let guard = match spec_ai_otel::runtime::TelemetryRuntime::install_from_env(
        "spec-ai-cli",
        Some(PKG_VERSION),
        instance_id,
    )? {
        Some(guard) => guard,
        None => {
            install_subscriber(None, console)?;
            return Ok(());
        },
    };

    install_subscriber(Some(&guard), console)?;
    let _ = GUARD.set(guard);
    Ok(())
}

fn install_subscriber(guard: Option<&TelemetryGuard>, console: bool) -> Result<(), InstallError> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("spec_ai=info,tower_http=debug"));
    tracing_subscriber::registry()
        .with(filter)
        .with(guard.map(|guard| guard.runtime().toolkit().tracing_layer()))
        .with(guard.map(|guard| {
            guard
                .runtime()
                .toolkit()
                .log_bridge_layer::<tracing_subscriber::Registry>()
        }))
        .with(console.then(|| {
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_writer(std::io::stderr)
        }))
        // rmcp wire diagnostics can include arbitrary remote bodies/credentials.
        // Keep our sanitized MCP lifecycle metrics/logs, never raw SDK messages.
        .with(tracing_subscriber::filter::filter_fn(|metadata| {
            !metadata.target().starts_with("rmcp")
        }))
        .try_init()
        .map_err(|err| InstallError::Subscriber(err.to_string()))
}

/// Flushes telemetry before `process::exit`.
pub fn flush_before_exit(exit_code: i32) {
    spec_ai_otel::instrument::record_counter(
        "cli.exit",
        1,
        &[spec_ai_otel::KeyValue::new("exit_code", exit_code as i64)],
    );
    anon_telemetry::flush_global(Duration::from_millis(1500));
    spec_ai_otel::runtime::flush_before_process_exit();
    close_sidecars();
}

fn close_sidecars() {
    if let Some(exporter) = TRANSPORT.get() {
        exporter.close();
    }
    if let Some(sidecars) = SIDECARS.get() {
        sidecars
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stop_all();
    }
}

/// Flushes telemetry and stops owned sidecars on normal return or errors.
pub struct ShutdownOnDrop;

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        anon_telemetry::flush_global(Duration::from_millis(1500));
        spec_ai_otel::runtime::flush_before_process_exit();
        close_sidecars();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_http_logs_can_be_emitted_from_tokio() {
        const PROBE: &str = "SPEC_AI_ASYNC_LOG_PROBE";
        if std::env::var_os(PROBE).is_some() {
            super::init(None).unwrap();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                tracing::error!("async-log-probe");
            });
            super::flush_before_exit(0);
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "telemetry::tests::default_http_logs_can_be_emitted_from_tokio",
                "--exact",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .env("OTEL_SDK_DISABLED", "false")
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")
            .env("OTEL_EXPORTER_OTLP_TIMEOUT", "100")
            .env("RUST_LOG", "error")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("async-log-probe"),
            "{output:?}"
        );
    }

    fn check_console_output(tui: bool) {
        if std::env::var_os("SPEC_AI_CONSOLE_PROBE").is_some() {
            if tui {
                super::init_for_tui(None, None).unwrap();
            } else {
                super::init(None).unwrap();
            }
            tracing::error!("console-probe-event");
            return;
        }
        let test_name = if tui {
            "telemetry::tests::tui_logs_do_not_overwrite_terminal"
        } else {
            "telemetry::tests::cli_logs_use_stderr_not_stdout"
        };
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test_name, "--exact", "--nocapture"])
            .env("SPEC_AI_CONSOLE_PROBE", "1")
            .env("OTEL_SDK_DISABLED", "true")
            .env("RUST_LOG", "error")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout.contains("console-probe-event"), "{stdout}");
        assert_eq!(stderr.contains("console-probe-event"), !tui, "{stderr}");
    }

    #[test]
    fn tui_logs_do_not_overwrite_terminal() {
        check_console_output(true);
    }

    #[test]
    fn cli_logs_use_stderr_not_stdout() {
        check_console_output(false);
    }
}
