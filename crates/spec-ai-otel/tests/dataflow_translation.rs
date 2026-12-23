//! Integration tests for `#[dataflow_span]`, `DataflowLayer`, `DataflowGraph`
//! trace replay, and `LegacySpanCompat`.

use std::collections::BTreeMap;
use std::sync::Arc;

use opentelemetry::trace::SpanKind as OtelSdkSpanKind;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use spec_ai_otel::dataflow::{
    ATTR_CODE_FUNCTION_NAME, ATTR_DATAFLOW_EDGES, ATTR_DATAFLOW_KIND, ATTR_DATAFLOW_PARENT,
    ATTR_DATAFLOW_READS, ATTR_DATAFLOW_STATE, ATTR_DATAFLOW_TRIGGER, ATTR_DATAFLOW_WRITES,
    ATTR_OTEL_KIND, ATTR_OTEL_NAME, ATTR_OTEL_STATUS_CODE, CapturedSpan, DataflowGraph,
    DataflowKind, DataflowLayer, EdgeKind, LegacySpanCompat, OtelSpanKind,
};
use spec_ai_otel::{SamplingConfig, ToolkitBuilder, ToolkitConfig, dataflow_span};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

// Note: Intentionally do NOT import `tracing::Instrument` anywhere in this file
// to prove `#[dataflow_span]` on `async fn` is self-contained.

struct AgentHarness {
    model: &'static str,
    turns: u32,
}

impl AgentHarness {
    #[dataflow_span(
        name = "agent.step",
        kind = "internal",
        flow = "recurrent",
        reads = ["working_memory"],
        writes = ["working_memory"],
        state = "evaluating",
        trigger = "step_started",
        attrs("gen_ai.request.model" = self.model)
    )]
    fn run_sync_step(&mut self, query: &str) -> String {
        self.turns += 1;
        let checked = check_policy(query);
        format!("turn-{}:{checked}", self.turns)
    }

    #[dataflow_span(
        name = "agent.async_turn",
        kind = "client",
        flow = "boundary",
        edges = ["feedforward:post_process", "recurrent:agent.step"],
        reads = ["working_memory"],
        writes = ["response_buffer"],
        state = "responding",
        trigger = "model_call",
        attrs("gen_ai.operation.name" = "chat", "gen_ai.request.model" = self.model)
    )]
    async fn run_async_turn(&self, prompt: &str) -> String {
        tokio::task::yield_now().await;
        let tool_out = invoke_tool(prompt).await;
        format!("{}::{tool_out}", self.model)
    }
}

#[dataflow_span(
    name = "policy.evaluate",
    kind = "internal",
    flow = "feedforward",
    edges = ["boundary:tool.run"],
    reads = ["policy_rules"]
)]
fn check_policy(input: &str) -> String {
    format!("allowed({input})")
}

#[dataflow_span(
    name = "tool.run",
    kind = "client",
    flow = "boundary",
    writes = ["working_memory"],
    attrs("tool.name" = "search")
)]
async fn invoke_tool(arg: &str) -> String {
    tokio::task::yield_now().await;
    format!("result({arg})")
}

#[dataflow_span(
    name = "cortex_pipeline",
    flow = "feedforward",
    kind = "internal",
    state = "pipeline_active"
)]
mod cortex_pipeline {
    use spec_ai_otel::dataflow_span;

    pub const fn max_depth() -> usize {
        4
    }

    pub fn ingest(text: &str) -> usize {
        text.len()
    }

    #[dataflow_span(
        name = "cortex.refine",
        flow = "recurrent",
        trigger = "refinement_pass"
    )]
    pub async fn refine(score: usize) -> usize {
        tokio::task::yield_now().await;
        score + 1
    }
}

#[test]
fn simultaneous_otel_spans_and_dataflow_edge_list() {
    let exporter = Arc::new(InMemorySpanExporter::default());
    let toolkit = ToolkitBuilder::new(
        ToolkitConfig::new("dataflow-test").with_sampling(SamplingConfig::AlwaysOn),
    )
    .with_trace_exporter(exporter.clone())
    .build()
    .expect("valid toolkit");

    let (dataflow_layer, collector) = toolkit.dataflow_layer();
    let subscriber = Registry::default()
        .with(toolkit.tracing_layer::<Registry>())
        .with(dataflow_layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio current_thread runtime");

    tracing::dispatcher::with_default(&dispatch, || {
        rt.block_on(async {
            let mut harness = AgentHarness {
                model: "gpt-test",
                turns: 0,
            };
            let s1 = harness.run_sync_step("hello");
            assert_eq!(s1, "turn-1:allowed(hello)");

            let s2 = harness.run_async_turn("hello").await;
            assert_eq!(s2, "gpt-test::result(hello)");
        });
    });

    toolkit.force_flush().expect("flush succeeds");

    // 1. Verify OpenTelemetry SDK received OTel-compliant spans with all attributes.
    let otel_spans = exporter.get_finished_spans().expect("read in-memory spans");
    assert!(
        otel_spans.len() >= 4,
        "expected at least 4 OTel spans, got {}",
        otel_spans.len()
    );

    let async_turn_otel = otel_spans
        .iter()
        .find(|s| s.name.as_ref() == "agent.async_turn")
        .expect("agent.async_turn OTel span present");
    assert_eq!(async_turn_otel.span_kind, OtelSdkSpanKind::Client);

    let otel_attr_map: std::collections::BTreeMap<String, String> = async_turn_otel
        .attributes
        .iter()
        .map(|kv| (kv.key.as_str().to_string(), kv.value.as_str().into_owned()))
        .collect();
    let fn_name = otel_attr_map
        .get(ATTR_CODE_FUNCTION_NAME)
        .map(String::as_str)
        .expect("code.function.name attribute present");
    assert!(
        fn_name.ends_with("::run_async_turn"),
        "expected qualified function name ending with ::run_async_turn, got {fn_name}"
    );
    assert_eq!(
        otel_attr_map.get(ATTR_DATAFLOW_KIND).map(String::as_str),
        Some("boundary")
    );
    assert_eq!(
        otel_attr_map.get(ATTR_DATAFLOW_EDGES).map(String::as_str),
        Some("feedforward:post_process,recurrent:agent.step")
    );
    assert_eq!(
        otel_attr_map.get(ATTR_DATAFLOW_READS).map(String::as_str),
        Some("working_memory")
    );
    assert_eq!(
        otel_attr_map.get(ATTR_DATAFLOW_WRITES).map(String::as_str),
        Some("response_buffer")
    );
    assert_eq!(
        otel_attr_map.get(ATTR_DATAFLOW_STATE).map(String::as_str),
        Some("responding")
    );
    assert_eq!(
        otel_attr_map.get(ATTR_DATAFLOW_TRIGGER).map(String::as_str),
        Some("model_call")
    );
    assert_eq!(
        otel_attr_map
            .get("gen_ai.operation.name")
            .map(String::as_str),
        Some("chat")
    );
    assert_eq!(
        otel_attr_map
            .get("gen_ai.request.model")
            .map(String::as_str),
        Some("gpt-test")
    );

    // Verify async span stayed attached across `.await`: `tool.run` must be a child of `agent.async_turn`.
    let tool_otel = otel_spans
        .iter()
        .find(|s| s.name.as_ref() == "tool.run")
        .expect("tool.run OTel span present");
    assert_eq!(
        tool_otel.parent_span_id,
        async_turn_otel.span_context.span_id(),
        "tool.run should be parented to agent.async_turn across .await"
    );

    // 2. Verify DataflowLayer captured the exact same spans and built the edge list.
    let graph = collector.snapshot_graph();
    assert_eq!(graph.nodes.len(), 4);

    // Call edge: agent.step -> policy.evaluate (feedforward)
    assert!(graph.edges.iter().any(|e| {
        e.from == "agent.step" && e.to == "policy.evaluate" && e.kind == EdgeKind::Feedforward
    }));
    // Call edge across .await: agent.async_turn -> tool.run (boundary)
    assert!(graph.edges.iter().any(|e| {
        e.from == "agent.async_turn" && e.to == "tool.run" && e.kind == EdgeKind::Boundary
    }));
    // Declared edges from agent.async_turn
    assert!(graph.edges.iter().any(|e| {
        e.from == "agent.async_turn"
            && e.to == "post_process"
            && e.kind == EdgeKind::Feedforward
            && e.label.as_deref() == Some("declared")
    }));
    assert!(graph.edges.iter().any(|e| {
        e.from == "agent.async_turn"
            && e.to == "agent.step"
            && e.kind == EdgeKind::Recurrent
            && e.label.as_deref() == Some("declared")
    }));
    // State-mediated edge: tool.run writes `working_memory`, agent.step reads `working_memory`
    assert!(graph.edges.iter().any(|e| {
        e.from == "tool.run"
            && e.to == "agent.step"
            && e.kind == EdgeKind::Recurrent
            && e.via_state.as_deref() == Some("working_memory")
    }));

    // State transitions recorded from `state` + `trigger`
    assert_eq!(graph.transitions.len(), 2);
    assert_eq!(graph.transitions[0].to_state, "evaluating");
    assert_eq!(graph.transitions[0].trigger, "step_started");
    assert_eq!(
        graph.transitions[1].from_state.as_deref(),
        Some("evaluating")
    );
    assert_eq!(graph.transitions[1].to_state, "responding");
    assert_eq!(graph.transitions[1].trigger, "model_call");

    toolkit.shutdown().expect("shutdown succeeds");
}

#[test]
fn module_level_dataflow_span_propagates_defaults_and_descriptor() {
    assert_eq!(
        cortex_pipeline::DATAFLOW_MODULE_DESCRIPTOR.name,
        "cortex_pipeline"
    );
    assert_eq!(
        cortex_pipeline::DATAFLOW_MODULE_DESCRIPTOR.flow,
        "feedforward"
    );
    assert_eq!(
        cortex_pipeline::DATAFLOW_MODULE_DESCRIPTOR.otel_kind,
        "internal"
    );
    assert_eq!(
        cortex_pipeline::DATAFLOW_MODULE_DESCRIPTOR.state,
        Some("pipeline_active")
    );

    let (dataflow_layer, collector) = DataflowLayer::new();
    let subscriber = Registry::default().with(dataflow_layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio current_thread runtime");

    tracing::dispatcher::with_default(&dispatch, || {
        rt.block_on(async {
            let len = cortex_pipeline::ingest("diagram");
            assert_eq!(len, 7);
            let refined = cortex_pipeline::refine(len).await;
            assert_eq!(refined, 8);
        });
    });

    let captured = collector.captured_spans();
    assert_eq!(captured.len(), 2);

    let ingest_span = captured
        .iter()
        .find(|s| s.name == "ingest")
        .expect("ingest span captured");
    assert_eq!(
        ingest_span
            .attributes
            .get(ATTR_DATAFLOW_PARENT)
            .map(String::as_str),
        Some("cortex_pipeline")
    );
    assert_eq!(
        ingest_span
            .attributes
            .get(ATTR_DATAFLOW_KIND)
            .map(String::as_str),
        Some("feedforward")
    );
    assert_eq!(
        ingest_span
            .attributes
            .get(ATTR_DATAFLOW_STATE)
            .map(String::as_str),
        Some("pipeline_active")
    );

    let refine_span = captured
        .iter()
        .find(|s| s.name == "cortex.refine")
        .expect("cortex.refine span captured");
    assert_eq!(
        refine_span
            .attributes
            .get(ATTR_DATAFLOW_PARENT)
            .map(String::as_str),
        Some("cortex_pipeline")
    );
    // Child override takes precedence over module default `feedforward`
    assert_eq!(
        refine_span
            .attributes
            .get(ATTR_DATAFLOW_KIND)
            .map(String::as_str),
        Some("recurrent")
    );
    assert_eq!(
        refine_span
            .attributes
            .get(ATTR_DATAFLOW_TRIGGER)
            .map(String::as_str),
        Some("refinement_pass")
    );
    assert_eq!(
        refine_span
            .attributes
            .get(ATTR_OTEL_NAME)
            .map(String::as_str),
        Some("cortex.refine")
    );
    assert_eq!(
        refine_span
            .attributes
            .get(ATTR_OTEL_KIND)
            .map(String::as_str),
        Some("internal")
    );
}

#[test]
fn zero_drift_replay_matches_live_graph_identically() {
    let (dataflow_layer, collector) = DataflowLayer::new();
    let subscriber = Registry::default().with(dataflow_layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    tracing::dispatcher::with_default(&dispatch, || {
        let mut harness = AgentHarness {
            model: "replay-model",
            turns: 0,
        };
        // Run multiple iterations so temporal settling (iteration 1 -> 2 -> 3) is exercised.
        let _ = harness.run_sync_step("iter-1");
        let _ = harness.run_sync_step("iter-2");
        let _ = harness.run_sync_step("iter-3");
    });

    let live_graph = collector.snapshot_graph();
    let raw_spans = collector.captured_spans();

    // Pure trace replay from captured spans alone (zero source analysis).
    let replayed_graph = DataflowGraph::from_captured_spans(&live_graph.trace_id, &raw_spans);
    assert_eq!(
        live_graph, replayed_graph,
        "replayed graph must match live-collected graph identically"
    );

    // JSON serialization round-trip preserves exact structure and durations within float precision.
    let json = live_graph.to_json().expect("serialize DataflowGraph");
    let round_tripped = DataflowGraph::from_json(&json).expect("deserialize DataflowGraph");
    assert_eq!(live_graph.trace_id, round_tripped.trace_id);
    assert_eq!(live_graph.edges, round_tripped.edges);
    assert_eq!(live_graph.transitions, round_tripped.transitions);
    assert_eq!(live_graph.nodes.len(), round_tripped.nodes.len());
    for (a, b) in live_graph.nodes.iter().zip(&round_tripped.nodes) {
        assert_eq!(a.id, b.id);
        assert_eq!(a.flow, b.flow);
        assert_eq!(a.otel_kind, b.otel_kind);
        assert_eq!(a.reads, b.reads);
        assert_eq!(a.writes, b.writes);
        assert_eq!(a.invocation_count, b.invocation_count);
        assert!((a.total_duration_ms - b.total_duration_ms).abs() < 1e-9);
    }
    assert_eq!(live_graph.sequence.len(), round_tripped.sequence.len());
    for (a, b) in live_graph.sequence.iter().zip(&round_tripped.sequence) {
        assert_eq!(a.span_id, b.span_id);
        assert_eq!(a.parent_span_id, b.parent_span_id);
        assert_eq!(a.node, b.node);
        assert_eq!(a.flow, b.flow);
        assert_eq!(a.iteration, b.iteration);
        assert_eq!(a.settled, b.settled);
        assert!((a.duration_ms - b.duration_ms).abs() < 1e-9);
    }

    // Verify iteration counts and settling flags for recurrent `agent.step`.
    let step_steps: Vec<_> = replayed_graph
        .sequence
        .iter()
        .filter(|s| s.node == "agent.step")
        .collect();
    assert_eq!(step_steps.len(), 3);
    assert_eq!(step_steps[0].iteration, 1);
    assert!(!step_steps[0].settled);
    assert_eq!(step_steps[1].iteration, 2);
    assert!(!step_steps[1].settled);
    assert_eq!(step_steps[2].iteration, 3);
    assert!(step_steps[2].settled);
}

#[test]
fn legacy_span_compat_classifies_unannotated_tracing_spans() {
    assert_eq!(
        LegacySpanCompat::classify("agent.run.turn"),
        (DataflowKind::Recurrent, OtelSpanKind::Internal)
    );
    assert_eq!(
        LegacySpanCompat::classify("tool.execute"),
        (DataflowKind::Boundary, OtelSpanKind::Client)
    );
    assert_eq!(
        LegacySpanCompat::classify("policy.check"),
        (DataflowKind::Feedforward, OtelSpanKind::Internal)
    );
    assert_eq!(
        LegacySpanCompat::classify("gen_ai.chat"),
        (DataflowKind::Boundary, OtelSpanKind::Client)
    );
    assert_eq!(
        LegacySpanCompat::classify("neocortex.retrieve"),
        (DataflowKind::Recurrent, OtelSpanKind::Internal)
    );
    assert_eq!(
        LegacySpanCompat::classify("cortex.route"),
        (DataflowKind::Feedforward, OtelSpanKind::Internal)
    );
    assert_eq!(
        LegacySpanCompat::classify("cli.run"),
        (DataflowKind::Boundary, OtelSpanKind::Server)
    );
    assert_eq!(
        LegacySpanCompat::classify("bootstrap.init"),
        (DataflowKind::Feedforward, OtelSpanKind::Internal)
    );
    assert_eq!(
        LegacySpanCompat::classify("unknown.custom"),
        (DataflowKind::Ambiguous, OtelSpanKind::Internal)
    );

    let (dataflow_layer, collector) = DataflowLayer::new();
    let subscriber = Registry::default().with(dataflow_layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    tracing::dispatcher::with_default(&dispatch, || {
        tracing::info_span!("agent.run.loop").in_scope(|| {
            tracing::info_span!("policy.check", rule = "allow_read").in_scope(|| {});
            tracing::info_span!("tool.execute", tool = "grep").in_scope(|| {});
        });
    });

    let graph = collector.snapshot_graph();
    let policy_node = graph
        .nodes
        .iter()
        .find(|n| n.id == "policy.check")
        .expect("policy.check node present");
    assert_eq!(policy_node.flow, DataflowKind::Feedforward);
    assert_eq!(policy_node.otel_kind, OtelSpanKind::Internal);

    let tool_node = graph
        .nodes
        .iter()
        .find(|n| n.id == "tool.execute")
        .expect("tool.execute node present");
    assert_eq!(tool_node.flow, DataflowKind::Boundary);
    assert_eq!(tool_node.otel_kind, OtelSpanKind::Client);

    assert!(graph.edges.iter().any(|e| {
        e.from == "agent.run.loop" && e.to == "policy.check" && e.kind == EdgeKind::Feedforward
    }));
    assert!(graph.edges.iter().any(|e| {
        e.from == "agent.run.loop" && e.to == "tool.execute" && e.kind == EdgeKind::Boundary
    }));
}

#[dataflow_span(name = "async.coercion", flow = "feedforward")]
async fn async_return_coercion(fail: bool) -> Result<(), Box<dyn std::error::Error>> {
    if fail {
        return Err(Box::new(std::io::Error::other("boom")));
    }
    Ok(())
}

#[dataflow_span(name = "async.nested_impl_trait", flow = "feedforward")]
async fn async_nested_impl_trait(
    fail: bool,
) -> Result<impl std::fmt::Display, Box<dyn std::error::Error>> {
    if fail {
        return Err(Box::new(std::io::Error::other("nested boom")));
    }
    Ok("ok")
}

#[dataflow_span(name = "async_trait.outer", flow = "boundary", kind = "client")]
fn boxed_async_trait_style() -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send>>
{
    Box::pin(async move {
        tokio::task::yield_now().await;
        invoke_tool("from_boxed").await
    })
}

#[dataflow_span(name = "loop.failing_step", flow = "recurrent")]
fn failing_recurrent_step(fail: bool) {
    if fail {
        tracing::Span::current().record(ATTR_OTEL_STATUS_CODE, "error");
    }
}

#[test]
fn macro_supports_const_fn_async_coercion_boxed_futures_open_parent_and_unsettled() {
    assert_eq!(cortex_pipeline::max_depth(), 4);

    let (dataflow_layer, collector) = DataflowLayer::new();
    let subscriber = Registry::default().with(dataflow_layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio current_thread runtime");

    tracing::dispatcher::with_default(&dispatch, || {
        rt.block_on(async {
            assert!(async_return_coercion(true).await.is_err());
            assert!(async_return_coercion(false).await.is_ok());
            assert!(async_nested_impl_trait(true).await.is_err());
            assert_eq!(
                async_nested_impl_trait(false).await.unwrap().to_string(),
                "ok"
            );

            let res = boxed_async_trait_style().await;
            assert_eq!(res, "result(from_boxed)");
        });

        // Open-parent live snapshot retains call edge before parent closes.
        let parent_span = tracing::info_span!("agent.live_parent");
        let _guard = parent_span.enter();
        let _ = check_policy("while_open");
        let mid_graph = collector.snapshot_graph();
        assert!(
            mid_graph
                .edges
                .iter()
                .any(|e| e.from == "agent.live_parent" && e.to == "policy.evaluate"),
            "live snapshot must retain call edge while parent span is still open"
        );
        drop(_guard);
        drop(parent_span);

        // Failing final recurrent iteration must remain unsettled.
        failing_recurrent_step(false);
        failing_recurrent_step(true);
    });

    let captured = collector.captured_spans();
    // Unannotated outcome defaults to "unset" rather than falsely claiming "ok".
    let policy_span = captured
        .iter()
        .find(|s| s.name == "policy.evaluate")
        .expect("policy.evaluate span");
    assert_eq!(policy_span.outcome, "unset");

    // Box::pin(async move { ... }) preserved parent-child across .await.
    let graph = collector.snapshot_graph();
    assert!(
        graph.edges.iter().any(|e| {
            e.from == "async_trait.outer" && e.to == "tool.run" && e.kind == EdgeKind::Boundary
        }),
        "boxed async_trait-style future must parent child spans across .await"
    );

    // Mixed-trace snapshot clears graph.trace_id.
    assert!(graph.trace_id.is_empty());

    // Final recurrent step with error status must be unsettled.
    let failing_steps: Vec<_> = graph
        .sequence
        .iter()
        .filter(|s| s.node == "loop.failing_step")
        .collect();
    assert_eq!(failing_steps.len(), 2);
    assert!(!failing_steps[0].settled);
    assert!(
        !failing_steps[1].settled,
        "errored final recurrent iteration must remain unsettled"
    );
}

#[dataflow_span(name = "cache_mod", reads = ["module_cache"])]
mod cache_mod {
    use spec_ai_otel::dataflow_span;

    pub fn inherits_reads() {}

    #[dataflow_span(reads = [])]
    pub fn clears_reads() {}
}

#[test]
fn explicit_empty_reads_overrides_module_default() {
    let (dataflow_layer, collector) = DataflowLayer::new();
    let subscriber = Registry::default().with(dataflow_layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    tracing::dispatcher::with_default(&dispatch, || {
        cache_mod::inherits_reads();
        cache_mod::clears_reads();
    });

    let captured = collector.captured_spans();
    let inherited = captured
        .iter()
        .find(|s| s.name == "inherits_reads")
        .expect("inherits_reads span captured");
    assert_eq!(
        inherited
            .attributes
            .get(ATTR_DATAFLOW_READS)
            .map(String::as_str),
        Some("module_cache")
    );

    let cleared = captured
        .iter()
        .find(|s| s.name == "clears_reads")
        .expect("clears_reads span captured");
    assert!(
        !cleared.attributes.contains_key(ATTR_DATAFLOW_READS),
        "explicit `reads = []` must clear inherited module reads"
    );
}

#[dataflow_span(name = "async_trait.with_prefix", flow = "boundary", kind = "client")]
fn boxed_async_trait_with_prefix()
-> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send>> {
    let checked = check_policy("prefix_arg");
    Box::pin(async move {
        tokio::task::yield_now().await;
        invoke_tool(&checked).await
    })
}

#[test]
fn boxed_async_trait_parents_sync_prefix_and_awaited_child() {
    let (dataflow_layer, collector) = DataflowLayer::new();
    let subscriber = Registry::default().with(dataflow_layer);
    let dispatch = tracing::Dispatch::new(subscriber);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio current_thread runtime");

    tracing::dispatcher::with_default(&dispatch, || {
        rt.block_on(async {
            let out = boxed_async_trait_with_prefix().await;
            assert_eq!(out, "result(allowed(prefix_arg))");
        });
    });

    let graph = collector.snapshot_graph();
    assert!(
        graph.edges.iter().any(|e| {
            e.from == "async_trait.with_prefix"
                && e.to == "policy.evaluate"
                && e.kind == EdgeKind::Feedforward
        }),
        "sync call in prefix before Box::pin(async move {{ ... }}) must be parented to outer span"
    );
    assert!(
        graph.edges.iter().any(|e| {
            e.from == "async_trait.with_prefix"
                && e.to == "tool.run"
                && e.kind == EdgeKind::Boundary
        }),
        "async child after .await must remain parented to outer span"
    );
}

#[test]
fn two_dataflow_layers_on_same_registry_do_not_panic() {
    let (layer_a, collector_a) = DataflowLayer::new();
    let (layer_b, collector_b) = DataflowLayer::new();
    let subscriber = Registry::default().with(layer_a).with(layer_b);
    let dispatch = tracing::Dispatch::new(subscriber);

    tracing::dispatcher::with_default(&dispatch, || {
        let mut harness = AgentHarness {
            model: "dual-layer",
            turns: 0,
        };
        let _ = harness.run_sync_step("dual");
        failing_recurrent_step(true);
    });

    let spans_a = collector_a.captured_spans();
    let spans_b = collector_b.captured_spans();
    assert_eq!(spans_a.len(), 3);
    assert_eq!(spans_b.len(), 3);

    let graph_a = collector_a.snapshot_graph();
    let graph_b = collector_b.snapshot_graph();
    assert!(graph_a.edges.iter().any(|e| {
        e.from == "agent.step" && e.to == "policy.evaluate" && e.kind == EdgeKind::Feedforward
    }));
    assert!(graph_b.edges.iter().any(|e| {
        e.from == "agent.step" && e.to == "policy.evaluate" && e.kind == EdgeKind::Feedforward
    }));
}

#[test]
fn replay_preserves_explicit_internal_otel_kind() {
    let span = CapturedSpan {
        trace_id: "trace-internal".to_string(),
        span_id: "span-1".to_string(),
        parent_span_id: None,
        parent_name: None,
        name: "tool.execute".to_string(),
        otel_kind: OtelSpanKind::Internal,
        start_ms: 1000,
        sequence: 1,
        duration_ms: 1.5,
        outcome: "ok".to_string(),
        attributes: BTreeMap::new(),
    };

    let graph = DataflowGraph::from_captured_spans("trace-internal", &[span]);
    let node = graph
        .nodes
        .iter()
        .find(|n| n.id == "tool.execute")
        .expect("tool.execute node present");
    assert_eq!(
        node.otel_kind,
        OtelSpanKind::Internal,
        "replaying a CapturedSpan with explicit OtelSpanKind::Internal must not be overridden by LegacySpanCompat"
    );
}
