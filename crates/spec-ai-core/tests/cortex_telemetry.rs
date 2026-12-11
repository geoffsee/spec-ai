//! Exported telemetry contract, isolated from other tests' global runtime.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use spec_ai_core::agent::core::cortex::{CortexBackend, CortexSidecar, TurnOutcome};
use spec_ai_core::config::agent::{CortexConfig, CortexMode};
use spec_ai_neocortex::CortexSignals;
use spec_ai_otel::{TelemetryRuntime, ToolkitBuilder, ToolkitConfig};
use tracing::Instrument;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::layer::SubscriberExt;

struct Backend(Arc<Mutex<usize>>);
impl CortexBackend for Backend {
    fn observe(&mut self, _: &[f32]) -> CortexSignals {
        let _span = tracing::info_span!("test.backend.observe").entered();
        *self.0.lock().unwrap() += 1;
        let mut signals = CortexSignals::unhealthy(2);
        signals.healthy = true;
        signals.novelty = 0.75;
        signals
    }
    fn reward(&mut self, _: f32) {}
    fn train_route(&mut self, _: usize) {}
    fn save(&self, _: &std::path::Path) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn blocking_observation_exports_child_span_and_turn_attributes() {
    let spans = Arc::new(InMemorySpanExporter::default());
    let metrics = Arc::new(InMemoryMetricExporter::default());
    let guard = TelemetryRuntime::install_with_builder(
        ToolkitBuilder::new(ToolkitConfig::new("cortex-test"))
            .with_trace_exporter(spans.clone())
            .with_metric_exporter(metrics.clone())
            .with_log_exporter(Arc::new(InMemoryLogExporter::default())),
    )
    .unwrap()
    .unwrap();
    let subscriber =
        tracing_subscriber::Registry::default().with(guard.runtime().toolkit().tracing_layer());
    let calls = Arc::new(Mutex::new(0));
    async {
        let turn = tracing::info_span!(
            "agent.run",
            "cortex.mode" = tracing::field::Empty,
            "cortex.healthy" = tracing::field::Empty,
            "cortex.reward" = tracing::field::Empty,
            "cortex.chosen_route" = tracing::field::Empty,
        );
        async {
            let mut sidecar = CortexSidecar::with_backend(
                CortexMode::Advise,
                CortexConfig {
                    timeout_ms: 1000,
                    ..Default::default()
                },
                Box::new(Backend(calls.clone())),
            );
            sidecar.begin("PRIVATE INPUT MUST NOT BE EXPORTED", Some(vec![1.0]));
            sidecar.collect(true).await;
            assert!(sidecar.last_signals.healthy);
            sidecar
                .finish(
                    TurnOutcome {
                        fast_accepted: true,
                        ..Default::default()
                    },
                    "fast",
                )
                .await;
        }
        .instrument(turn)
        .await;
    }
    .with_subscriber(subscriber)
    .await;
    // The observation signal is sent after its instrumentation is recorded.
    guard.runtime().force_flush().unwrap();
    let exported = spans.get_finished_spans().unwrap();
    let turn = exported.iter().find(|s| s.name == "agent.run").unwrap();
    let observe = exported
        .iter()
        .find(|s| s.name == "cortex.observe")
        .expect("blocking observation must export cortex.observe");
    assert_eq!(observe.parent_span_id, turn.span_context.span_id());
    assert_eq!(
        observe.span_context.trace_id(),
        turn.span_context.trace_id()
    );
    let backend = exported
        .iter()
        .find(|s| s.name == "test.backend.observe")
        .unwrap();
    assert_eq!(backend.parent_span_id, observe.span_context.span_id());
    assert!(
        observe
            .attributes
            .iter()
            .any(|a| a.key.as_str() == "cortex.healthy" && a.value.to_string() == "true")
    );
    assert!(
        turn.attributes
            .iter()
            .any(|a| a.key.as_str() == "cortex.chosen_route" && a.value.to_string() == "fast")
    );
    assert!(!format!("{exported:?}").contains("PRIVATE INPUT"));
    assert_eq!(*calls.lock().unwrap(), 1);
    let exported_metrics = metrics.get_finished_metrics().unwrap();
    let instruments: Vec<_> = exported_metrics
        .iter()
        .flat_map(|r| r.scope_metrics())
        .flat_map(|s| s.metrics())
        .collect();
    for (name, unit) in [
        ("cortex.observe.duration", "ms"),
        ("cortex.reward", "1"),
        ("cortex.novelty", "1"),
    ] {
        let metric = instruments
            .iter()
            .find(|m| m.name() == name)
            .unwrap_or_else(|| panic!("missing metric {name}"));
        assert_eq!(metric.unit(), unit);
        let AggregatedMetrics::F64(MetricData::Histogram(data)) = metric.data() else {
            panic!("{name} must be a histogram");
        };
        assert_eq!(data.data_points().map(|p| p.count()).sum::<u64>(), 1);
    }
    let observation = instruments
        .iter()
        .find(|m| m.name() == "cortex.observe")
        .unwrap();
    let AggregatedMetrics::U64(MetricData::Sum(data)) = observation.data() else {
        panic!("counter required")
    };
    assert_eq!(data.data_points().map(|p| p.value()).sum::<u64>(), 1);
    assert!(data.data_points().any(|p| {
        p.attributes()
            .any(|a| a.key.as_str() == "outcome" && a.value.to_string() == "healthy")
    }));
    assert!(instruments.iter().any(|m| m.name() == "cortex.route"));
    assert!(!format!("{exported_metrics:?}").contains("PRIVATE INPUT"));

    // A gated blocking backend makes timeout and busy skips deterministic.
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    let mut sidecar = CortexSidecar::with_backend(
        CortexMode::Advise,
        CortexConfig {
            timeout_ms: 1,
            ..Default::default()
        },
        Box::new(GatedBackend {
            started: Some(started_tx),
            release: release_rx,
            finished: Some(finished_tx),
        }),
    );
    sidecar.begin("missing", None);
    sidecar.begin("slow", Some(vec![1.0]));
    started_rx.await.unwrap();
    sidecar.collect(true).await;
    sidecar
        .finish(TurnOutcome::default(), "unbounded route must be other")
        .await;
    sidecar.begin("busy", Some(vec![1.0]));
    release_tx.send(()).unwrap();
    finished_rx.await.unwrap();
    guard.runtime().force_flush().unwrap();
    let exported_metrics = metrics.get_finished_metrics().unwrap();
    let instruments: Vec<_> = exported_metrics
        .iter()
        .flat_map(|r| r.scope_metrics())
        .flat_map(|s| s.metrics())
        .collect();
    for (name, label, value) in [
        ("cortex.observe.skipped", "reason", "missing_embedding"),
        ("cortex.observe.skipped", "reason", "busy"),
        ("cortex.observe.timeout", "mode", "advise"),
        ("cortex.observe", "outcome", "unhealthy"),
        ("cortex.route", "route", "other"),
    ] {
        let metric = instruments
            .iter()
            .rev()
            .find(|m| m.name() == name)
            .unwrap_or_else(|| panic!("missing {name}"));
        let AggregatedMetrics::U64(MetricData::Sum(data)) = metric.data() else {
            panic!("counter required")
        };
        let point = data
            .data_points()
            .find(|p| {
                p.attributes()
                    .any(|a| a.key.as_str() == label && a.value.to_string() == value)
            })
            .unwrap_or_else(|| panic!("missing {name} {label}={value}"));
        assert_eq!(point.value(), 1, "{name} {label}={value}");
    }
    // Use the real entry points, including finalization outside the stream setup span.
    let subscriber =
        tracing_subscriber::Registry::default().with(guard.runtime().toolkit().tracing_layer());
    async {
        let (mut agent, _dir) = real_agent();
        agent.run_step("synthetic observation").await.unwrap();
        agent.save_cortex_snapshot().await;
        let _stream = agent.run_step_streaming("synthetic stream").await.unwrap();
        agent
            .finalize_streaming_step("test response", None, Some("stop".into()))
            .await
            .unwrap();
        agent.save_cortex_snapshot().await;
        drop(agent);
    }
    .with_subscriber(subscriber)
    .await;
    guard.runtime().force_flush().unwrap();
    let exported = spans.get_finished_spans().unwrap();
    for name in ["agent.run", "agent.run.streaming"] {
        let run = exported.iter().rev().find(|s| s.name == name).unwrap();
        for (key, value) in [
            ("cortex.mode", "advise"),
            ("cortex.healthy", "true"),
            ("cortex.chosen_route", "main"),
        ] {
            assert!(
                run.attributes
                    .iter()
                    .any(|a| a.key.as_str() == key && a.value.to_string() == value),
                "{name} missing {key}={value}: {:?}",
                run.attributes
            );
        }
        assert!(
            exported
                .iter()
                .any(|s| s.name == "cortex.observe"
                    && s.parent_span_id == run.span_context.span_id())
        );
        let feedback = exported
            .iter()
            .find(|s| s.name == "cortex.feedback" && s.parent_span_id == run.span_context.span_id())
            .expect("feedback should retain the originating turn");
        assert!(
            exported
                .iter()
                .any(|s| s.name == "neocortex.observer.reward"
                    && s.parent_span_id == feedback.span_context.span_id())
        );
    }
}

struct SyntheticEmbeddings;
#[async_trait::async_trait]
impl spec_ai_core::embeddings::EmbeddingsService for SyntheticEmbeddings {
    async fn create_embeddings(&self, _: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        Ok(inputs
            .iter()
            .map(|_| {
                let mut rng = fastrand::Rng::with_seed(3);
                (0..384).map(|_| rng.f32() * 2.0 - 1.0).collect()
            })
            .collect())
    }
}

fn real_agent() -> (spec_ai_core::agent::core::AgentCore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let persistence =
        spec_ai_core::persistence::Persistence::new(dir.path().join("telemetry.duckdb")).unwrap();
    let profile = spec_ai_core::config::AgentProfile {
        cortex_mode: CortexMode::Advise,
        cortex: Some(CortexConfig {
            timeout_ms: 1000,
            route_with_cortex: true,
            snapshot_dir: Some(dir.path().join("snapshots")),
            ..Default::default()
        }),
        enable_graph: false,
        graph_memory: false,
        auto_graph: false,
        graph_steering: false,
        fast_reasoning: false,
        ..Default::default()
    };
    let agent = spec_ai_core::agent::core::AgentCore::new(
        profile,
        Arc::new(spec_ai_core::agent::providers::MockProvider::new(
            "test response",
        )),
        Some(spec_ai_core::embeddings::EmbeddingsClient::with_service(
            "synthetic",
            Arc::new(SyntheticEmbeddings),
        )),
        persistence,
        "telemetry-test".into(),
        Some("telemetry-test".into()),
        Arc::new(spec_ai_core::tools::ToolRegistry::new()),
        Arc::new(spec_ai_core::policy::PolicyEngine::new()),
        false,
        vec![],
    );
    (agent, dir)
}

struct GatedBackend {
    started: Option<tokio::sync::oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
    finished: Option<tokio::sync::oneshot::Sender<()>>,
}
impl CortexBackend for GatedBackend {
    fn observe(&mut self, _: &[f32]) -> CortexSignals {
        self.started.take().unwrap().send(()).unwrap();
        self.release.recv_timeout(Duration::from_secs(5)).unwrap();
        CortexSignals::unhealthy(2)
    }
    fn reward(&mut self, _: f32) {
        if let Some(done) = self.finished.take() {
            let _ = done.send(());
        }
    }
    fn train_route(&mut self, _: usize) {}
    fn save(&self, _: &std::path::Path) -> Result<()> {
        Ok(())
    }
}
