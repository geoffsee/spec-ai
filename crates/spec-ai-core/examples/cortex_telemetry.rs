//! Offline producer for checking cortex telemetry through the real relay/viewer.
//! Run with `--features bundled,telemetry-zmq` and start the relay/viewer first.
fn main() -> anyhow::Result<()> {
    use spec_ai_otel::{TelemetryRuntime, ToolkitBuilder, ToolkitConfig, ZmqExporter};
    use std::sync::Arc;
    use std::time::Duration;
    use tracing_subscriber::layer::SubscriberExt;

    let endpoint = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "tcp://127.0.0.1:47110".into());
    let exporter = Arc::new(ZmqExporter::connect(&endpoint)?);
    let guard = TelemetryRuntime::install_with_builder(
        ToolkitBuilder::new(
            ToolkitConfig::new("cortex-telemetry-demo")
                .with_metric_export_interval(Duration::from_millis(100)),
        )
        .with_trace_exporter(exporter.clone())
        .with_metric_exporter(exporter.clone())
        .with_log_exporter(exporter.clone()),
    )?
    .ok_or_else(|| anyhow::anyhow!("Telemetry disabled by OTEL_SDK_DISABLED"))?;
    let toolkit = guard.runtime().toolkit();
    tracing::subscriber::set_global_default(
        tracing_subscriber::Registry::default()
            .with(toolkit.tracing_layer())
            .with(toolkit.log_bridge_layer::<tracing_subscriber::Registry>()),
    )?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(demo::run())?;
    drop(runtime); // Drain blocking observation and feedback before the final export.
    guard.runtime().force_flush()?;
    println!(
        "Cortex telemetry exported: sent={}, dropped={}",
        exporter.sent(),
        exporter.dropped()
    );
    guard.flush_and_shutdown();
    Ok(())
}

mod demo {
    use anyhow::Result;
    use spec_ai_core::agent::core::AgentCore;
    use spec_ai_core::agent::providers::MockProvider;
    use spec_ai_core::config::AgentProfile;
    use spec_ai_core::config::agent::{CortexConfig, CortexMode};
    use spec_ai_core::embeddings::{EmbeddingsClient, EmbeddingsService};
    use spec_ai_core::persistence::Persistence;
    use spec_ai_core::policy::PolicyEngine;
    use spec_ai_core::tools::ToolRegistry;
    use std::sync::Arc;

    struct SyntheticEmbeddings;
    #[async_trait::async_trait]
    impl EmbeddingsService for SyntheticEmbeddings {
        async fn create_embeddings(&self, _: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
            // Fixed synthetic data, never a network call or a production embedding model.
            Ok(inputs
                .iter()
                .map(|_| {
                    let mut rng = fastrand::Rng::with_seed(3);
                    (0..384).map(|_| rng.f32() * 2.0 - 1.0).collect()
                })
                .collect())
        }
    }

    pub async fn run() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for mode in [CortexMode::Observe, CortexMode::Advise] {
            let profile = AgentProfile {
                cortex_mode: mode,
                cortex: Some(CortexConfig {
                    timeout_ms: 1000, // Demo is about export, not the production latency budget.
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
            let mut agent = AgentCore::new(
                profile,
                Arc::new(MockProvider::new("Synthetic telemetry response.")),
                Some(EmbeddingsClient::with_service(
                    "synthetic",
                    Arc::new(SyntheticEmbeddings),
                )),
                Persistence::new(dir.path().join(format!("{mode:?}.duckdb")))?,
                format!("demo-{mode:?}"),
                Some(format!("demo-{mode:?}")),
                Arc::new(ToolRegistry::new()),
                Arc::new(PolicyEngine::new()),
                false,
                vec![],
            );
            agent.run_step("Synthetic cortex telemetry check.").await?;
            agent.save_cortex_snapshot().await;
            let _stream = agent
                .run_step_streaming("Synthetic streaming telemetry check.")
                .await?;
            agent
                .finalize_streaming_step("Synthetic telemetry response.", None, Some("stop".into()))
                .await?;
            agent.save_cortex_snapshot().await;
        }
        Ok(())
    }
}
