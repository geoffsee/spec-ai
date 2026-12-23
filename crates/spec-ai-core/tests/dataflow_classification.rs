//! Integration tests verifying runtime dataflow classification (Issue #119).
//!
//! Attaches [`spec_ai_otel::dataflow::DataflowLayer`] to a scoped tracing subscriber,
//! exercises instrumented feedforward, boundary, and recurrent functions in
//! `spec-ai-core` and `spec-ai-policy`, verifies the reconstructed [`DataflowGraph`],
//! and validates the committed sample trace fixture.

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use async_trait::async_trait;
use futures::Stream;
use serde_json::json;
use spec_ai_config::config::agent::{AgentProfile, CortexConfig, CortexMode};
use spec_ai_config::config::{ApprovalConfig, ApprovalMode, SafetyConfig};
use spec_ai_config::persistence::Persistence;
use spec_ai_core::agent::core::AgentCore;
use spec_ai_core::agent::core::cortex::{
    CortexBackend, CortexSidecar, TurnOutcome, advised_route, recall_limits,
};
use spec_ai_core::agent::model::{
    GenerationConfig, ModelProvider, ModelResponse, ModelStreamItem, ProviderKind,
    ProviderMetadata, TokenUsage, ToolCall,
};
use spec_ai_core::tools::ToolRegistry;
use spec_ai_core::tools::builtin::EchoTool;
use spec_ai_neocortex::CortexSignals;
use spec_ai_otel::dataflow::{CapturedSpan, DataflowGraph, DataflowKind, DataflowLayer, EdgeKind};
use spec_ai_policy::policy::{PolicyDecision, PolicyEffect, PolicyEngine, PolicyRule, PolicySet};
use tempfile::tempdir;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

/// Two-iteration provider: first call requests the `echo` tool, second call settles.
struct ToolThenSettleProvider {
    calls: AtomicUsize,
}

impl ToolThenSettleProvider {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ModelProvider for ToolThenSettleProvider {
    fn model_name(&self) -> Option<String> {
        Some("dataflow-test-model".to_string())
    }

    async fn generate(&self, _prompt: &str, _config: &GenerationConfig) -> Result<ModelResponse> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            Ok(ModelResponse {
                content: String::new(),
                model: "dataflow-test-model".to_string(),
                usage: Some(TokenUsage {
                    prompt_tokens: 12,
                    completion_tokens: 6,
                    total_tokens: 18,
                    cached_tokens: 0,
                }),
                finish_reason: Some("tool_calls".to_string()),
                tool_calls: Some(vec![ToolCall {
                    id: "call-1".to_string(),
                    function_name: "echo".to_string(),
                    arguments: json!({ "message": "ping" }),
                }]),
                reasoning: None,
            })
        } else {
            Ok(ModelResponse {
                content: "Done: ping".to_string(),
                model: "dataflow-test-model".to_string(),
                usage: Some(TokenUsage {
                    prompt_tokens: 20,
                    completion_tokens: 4,
                    total_tokens: 24,
                    cached_tokens: 0,
                }),
                finish_reason: Some("stop".to_string()),
                tool_calls: None,
                reasoning: None,
            })
        }
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("streaming not used in dataflow classification test")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "Dataflow Test Provider".to_string(),
            supported_models: vec!["dataflow-test-model".to_string()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct StubCortexBackend;

impl CortexBackend for StubCortexBackend {
    fn observe(&mut self, _input: &[f32]) -> CortexSignals {
        CortexSignals {
            healthy: true,
            novelty: 0.9,
            route_probs: vec![0.85, 0.15],
            population_rate_hz: 12.0,
            active_fraction: 0.25,
            latency_ms: 1.0,
            ..CortexSignals::unhealthy(2)
        }
    }

    fn reward(&mut self, _reward: f32) {}

    fn train_route(&mut self, _route: usize) {}

    fn save(&self, _path: &std::path::Path) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn live_agent_turn_emits_classified_dataflow_graph() {
    let (layer, collector) = DataflowLayer::new();
    let subscriber = Registry::default().with(layer);

    let dir = tempdir().expect("create tempdir");
    let persistence = Persistence::new(dir.path().join("project.db")).expect("open persistence");

    let registry = ToolRegistry::new();
    registry.register(Arc::new(EchoTool));

    let policy_engine = Arc::new(PolicyEngine::with_policy_set(PolicySet {
        rules: vec![PolicyRule {
            agent: "*".to_string(),
            action: "tool_call".to_string(),
            resource: "echo".to_string(),
            effect: PolicyEffect::Allow,
        }],
    }));

    let profile = AgentProfile {
        enable_graph: false,
        ..AgentProfile::default()
    };

    let mut agent = AgentCore::new(
        profile,
        Arc::new(ToolThenSettleProvider::new()),
        None,
        persistence,
        "dataflow-test-session".to_string(),
        Some("tester".to_string()),
        Arc::new(registry),
        policy_engine.clone(),
        false,
        Vec::new(),
    );
    agent.set_approval_config(ApprovalConfig {
        mode: ApprovalMode::Allow,
        ..ApprovalConfig::default()
    });
    agent.set_safety_config(SafetyConfig {
        enabled: true,
        max_tool_loop_iterations: 4,
        ..SafetyConfig::default()
    });

    // Run an end-to-end tool-calling turn plus cortex helper calls under the scoped DataflowLayer.
    let future = async {
        let output = agent
            .run_step("Please echo ping")
            .await
            .expect("agent turn succeeds");
        assert_eq!(output.response, "Done: ping");
        assert_eq!(output.tool_invocations.len(), 1);
        assert!(output.tool_invocations[0].success);

        // Exercise feedforward cortex helpers and recurrent sidecar finish.
        let cortex_cfg = CortexConfig {
            route_with_cortex: true,
            recall_with_novelty: true,
            ..CortexConfig::default()
        };
        let signals = CortexSignals {
            healthy: true,
            novelty: 0.95,
            route_probs: vec![0.9, 0.1],
            ..CortexSignals::unhealthy(2)
        };
        assert_eq!(
            advised_route(CortexMode::Advise, &cortex_cfg, &signals),
            Some(true)
        );
        let (k, depth) = recall_limits(CortexMode::Advise, &cortex_cfg, &signals, 5, 1);
        assert!(k >= 5 && depth >= 1);

        let mut sidecar = CortexSidecar::with_backend(
            CortexMode::Advise,
            cortex_cfg,
            Box::new(StubCortexBackend),
        );
        sidecar.begin("Please echo ping", Some(vec![0.1, 0.2, 0.3]));
        sidecar.collect(true).await;
        sidecar
            .finish(
                TurnOutcome {
                    tool_successes: 1,
                    ..TurnOutcome::default()
                },
                "main",
            )
            .await;

        // Direct policy check sanity.
        assert_eq!(
            policy_engine.check("tester", "tool_call", "echo"),
            PolicyDecision::Allow
        );
    };

    future.with_subscriber(subscriber).await;

    // Wait briefly for the off-thread `cortex.feedback` blocking task to finish so
    // `captured_spans()` and `snapshot_graph()` observe the exact same settled span set.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if collector
            .captured_spans()
            .iter()
            .any(|s| s.name == "cortex.feedback")
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let captured = collector.captured_spans();
    assert!(
        !captured.is_empty(),
        "expected DataflowLayer to capture spans"
    );

    let graph = collector.snapshot_graph();
    let replayed = DataflowGraph::from_captured_spans(graph.trace_id.clone(), &captured);
    assert_eq!(
        graph, replayed,
        "live snapshot_graph must match DataflowGraph::from_captured_spans"
    );

    // Verify JSON round-trip of the reconstructed DataflowGraph.
    let json = graph.to_json().expect("serialize graph");
    let decoded = DataflowGraph::from_json(&json).expect("deserialize graph");
    assert_eq!(graph.trace_id, decoded.trace_id);
    assert_eq!(graph.nodes.len(), decoded.nodes.len());
    for (orig, rt) in graph.nodes.iter().zip(decoded.nodes.iter()) {
        assert_eq!(orig.id, rt.id);
        assert_eq!(orig.flow, rt.flow);
        assert_eq!(orig.otel_kind, rt.otel_kind);
        assert_eq!(orig.reads, rt.reads);
        assert_eq!(orig.writes, rt.writes);
        assert_eq!(orig.invocation_count, rt.invocation_count);
        assert!((orig.total_duration_ms - rt.total_duration_ms).abs() < 1e-9);
    }
    assert_eq!(graph.edges, decoded.edges);
    assert_eq!(graph.transitions, decoded.transitions);
    assert_eq!(graph.sequence.len(), decoded.sequence.len());

    // Verify all three flow kinds are present.
    let node_flow = |name: &str| graph.nodes.iter().find(|n| n.name == name).map(|n| n.flow);

    // Feedforward nodes
    assert_eq!(
        node_flow("agent.prompt.build"),
        Some(DataflowKind::Feedforward)
    );
    assert_eq!(
        node_flow("agent.prompt.bound_context"),
        Some(DataflowKind::Feedforward)
    );
    assert_eq!(node_flow("policy.check"), Some(DataflowKind::Feedforward));
    assert_eq!(
        node_flow("cortex.advised_route"),
        Some(DataflowKind::Feedforward)
    );
    assert_eq!(
        node_flow("cortex.recall_limits"),
        Some(DataflowKind::Feedforward)
    );

    // Boundary nodes
    assert_eq!(
        node_flow("agent.memory.recall"),
        Some(DataflowKind::Boundary)
    );
    assert_eq!(
        node_flow("agent.tool.authorize"),
        Some(DataflowKind::Boundary)
    );
    assert_eq!(
        node_flow("agent.safety.start_budget"),
        Some(DataflowKind::Boundary)
    );
    assert_eq!(
        node_flow("agent.safety.loop_iteration"),
        Some(DataflowKind::Boundary)
    );

    // Recurrent nodes
    assert_eq!(node_flow("agent.model_loop"), Some(DataflowKind::Recurrent));
    assert_eq!(
        node_flow("cortex.sidecar.finish"),
        Some(DataflowKind::Recurrent)
    );

    // Verify all three edge kinds exist in the reconstructed graph.
    assert!(
        graph.edges.iter().any(|e| e.kind == EdgeKind::Feedforward),
        "expected at least one Feedforward edge"
    );
    assert!(
        graph.edges.iter().any(|e| e.kind == EdgeKind::Boundary),
        "expected at least one Boundary edge"
    );
    assert!(
        graph.edges.iter().any(|e| e.kind == EdgeKind::Recurrent),
        "expected at least one Recurrent edge"
    );

    // Verify state-mediated recurrent edge (safety_budget written and read).
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.kind == EdgeKind::Recurrent
                && e.via_state.as_deref() == Some("safety_budget")),
        "expected state-mediated recurrent edge via safety_budget"
    );

    // Verify multi-iteration safety loop check settled properly.
    let loop_iter_node = graph
        .nodes
        .iter()
        .find(|n| n.name == "agent.safety.loop_iteration")
        .expect("agent.safety.loop_iteration node");
    assert_eq!(
        loop_iter_node.invocation_count, 2,
        "two-step tool turn should record two loop iterations"
    );
}

#[test]
fn sample_agent_trace_fixture_replays_cleanly() {
    let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/architecture/fixtures/sample-agent-trace.json");
    let raw = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", fixture_path.display()));
    let spans: Vec<CapturedSpan> =
        serde_json::from_str(&raw).expect("fixture must deserialize as Vec<CapturedSpan>");
    assert!(
        spans.len() >= 10,
        "fixture should capture a realistic multi-step turn"
    );

    let trace_id = spans[0].trace_id.clone();
    let graph = DataflowGraph::from_captured_spans(trace_id.clone(), &spans);
    assert_eq!(graph.trace_id, trace_id);

    // Check presence of feedforward, recurrent, and boundary nodes.
    let has_flow = |kind: DataflowKind| graph.nodes.iter().any(|n| n.flow == kind);
    assert!(has_flow(DataflowKind::Feedforward));
    assert!(has_flow(DataflowKind::Boundary));
    assert!(has_flow(DataflowKind::Recurrent));

    // Check presence of all three edge kinds.
    let has_edge = |kind: EdgeKind| graph.edges.iter().any(|e| e.kind == kind);
    assert!(has_edge(EdgeKind::Feedforward));
    assert!(has_edge(EdgeKind::Boundary));
    assert!(has_edge(EdgeKind::Recurrent));

    // Check multi-iteration settling sequence on agent.safety.loop_iteration and gen_ai.client.infer.
    let iter_steps: Vec<_> = graph
        .sequence
        .iter()
        .filter(|s| s.node == "agent.safety.loop_iteration")
        .collect();
    assert_eq!(iter_steps.len(), 2);
    assert_eq!(iter_steps[0].iteration, 1);
    assert!(!iter_steps[0].settled);
    assert_eq!(iter_steps[1].iteration, 2);
    assert!(iter_steps[1].settled);

    // Check state transitions were captured.
    assert!(
        graph
            .transitions
            .iter()
            .any(|t| t.to_state == "model_loop" && t.trigger == "prompt_ready")
    );
    assert!(
        graph
            .transitions
            .iter()
            .any(|t| t.to_state == "feedback_dispatched" && t.trigger == "turn_complete")
    );

    // Check JSON round-trip.
    let json = graph.to_json().expect("serialize fixture graph");
    let round_tripped = DataflowGraph::from_json(&json).expect("deserialize fixture graph");
    assert_eq!(graph, round_tripped);
}
