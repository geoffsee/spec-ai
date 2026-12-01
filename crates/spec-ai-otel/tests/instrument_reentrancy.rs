//! Metric helpers must not deadlock when SDK diagnostics reach the log bridge.
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use spec_ai_otel::{TelemetryRuntime, ToolkitBuilder, ToolkitConfig};
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn first_metric_with_unfiltered_log_bridge_does_not_deadlock() {
    let guard = TelemetryRuntime::install_with_builder(
        ToolkitBuilder::new(ToolkitConfig::new("reentrancy-test"))
            .with_trace_exporter(Arc::new(InMemorySpanExporter::default()))
            .with_metric_exporter(Arc::new(InMemoryMetricExporter::default()))
            .with_log_exporter(Arc::new(InMemoryLogExporter::default())),
    )
    .unwrap()
    .unwrap();
    let toolkit = guard.runtime().toolkit().clone();
    // A deadlocked table would also block the guard's flush on drop.
    std::mem::forget(guard);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let subscriber = tracing_subscriber::Registry::default()
            .with(toolkit.log_bridge_layer::<tracing_subscriber::Registry>());
        tracing::subscriber::with_default(subscriber, || {
            spec_ai_otel::instrument::record_counter("cli.exit", 1, &[]);
            spec_ai_otel::instrument::record_histogram("cli.repl", 1.0, &[]);
        });
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first metric recording deadlocked while building instrument tables");
}
