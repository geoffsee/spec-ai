//! Process-wide metric helpers (no-op when telemetry is not initialized).
//!
//! Metric names are pre-registered once in a static table so instruments are
//! not re-created on every call. Labels must stay bounded: enums, outcomes,
//! and small vocabularies — never raw user input, prompts, model names from
//! local runtimes, or identifiers.

use std::cell::Cell;
use std::sync::OnceLock;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram};

use crate::runtime::try_global;

/// All counter instruments, created lazily on first use.
const COUNTER_NAMES: &[&str] = &[
    "otel.propagation.inject",
    "otel.propagation.extract",
    "otel.sampling.decisions",
    "otel.export.errors",
    "otel.lifecycle.errors",
    "otel.config.validation_failed",
    "otel.exporter.build_failed",
    "policy.decision",
    "policy.rule.matched",
    "policy.decision.default_deny",
    "policy.reload",
    "policy.default_allow_injected",
    "agent.tool.execute",
    "agent.tool.approval",
    "agent.tool.policy_decision",
    "agent.tool.result",
    "agent.run_event",
    "agent.loop.iterations",
    "agent.loop.early_terminate",
    "agent.tool_calls.requested",
    "agent.auto_tool.completions",
    "agent.engine.selected",
    "agent.memory.graph_expand",
    "agent.memory.recall.fallback",
    "agent.graph.auto_build",
    "agent.graph.recommend",
    "llm.tool_call.parse",
    "llm.tokens",
    "llm.request.error",
    "gen_ai.provider.create",
    "llm.credentials.resolve_failed",
    "gen_ai.finish_reason",
    "agent.safety.usage",
    "agent.safety.limit_hit",
    "bootstrap.plugin.run",
    "bootstrap.plugin.entities",
    "bootstrap.entities",
    "neocortex.agent.run",
    "neocortex.unified.run_step",
    "neocortex.sim.step",
    "tool.execute",
    "tool.mcp.connect",
    "plugin.tool.execute",
    "embeddings.requests",
    "embeddings.batch_size",
    "embeddings.input.truncated",
    "ocr.model.load",
    "sync.cycle",
    "sync.conflict",
    "sync.resolve",
    "sync.apply.entities",
    "sync.payload.entities",
    "sync.http",
    "mesh.registry",
    "mesh.message",
    "mesh.leader.change",
    "mesh.message.persist_failed",
    "auth.token",
    "auth.hash",
    "auth.validate",
    "auth.middleware",
    "auth.init",
    "collective.workflow",
    "collective.workflow.stage",
    "collective.delegation",
    "collective.consensus",
    "cli.exit",
    "cli.db_lock_conflict",
    "cli.server.start",
    "cli.spec.run",
    "cli.spec.required_tool_missing",
    "cli.mcp.load",
    "cli.approval.override",
    "cli.repl",
    "core.cli.state.init",
    "core.cli.command.handle",
    "cli.spec.parse",
    "config.cache",
    "tool.bash.execute",
    "neocortex.telemetry.persist_error",
    "neocortex.sim.spikes",
    "neocortex.snapshot.save",
    "sync.strategy.decide",
    "sync.persistence",
    "graph.store.op",
    "graph.store.errors",
    "graph.changelog",
    "tui.backend.init",
    "tui.backend.request",
    "tui.stream.chunks",
    "tui.stream.ttft",
    "tui.stream.duration",
    "db.migrate.checkpoint",
    "db.messages",
    "db.memory",
    "db.tool_log",
    "http.route.stream",
    // Caller-owned cortex metrics. Observation outcome is healthy/unhealthy;
    // skipped reason is missing_embedding/busy. Never label with input text.
    "cortex.observe",
    "cortex.observe.skipped",
    "cortex.observe.timeout",
    "cortex.observe.unavailable",
    "cortex.route",
];

/// All histogram instruments, created lazily on first use.
const HISTOGRAM_NAMES: &[&str] = &[
    "agent.stage.duration",
    "agent.run.duration",
    "agent.fast_reasoning.duration",
    "agent.run.streaming.finalize",
    "tool.execute",
    "tool.mcp.call",
    "plugin.tool.execute",
    "policy.check",
    "db.query.duration",
    "db.migrate",
    "db.checkpoint",
    "db.messages",
    "db.memory",
    "db.tool_log",
    "sync.peer",
    "sync.engine",
    "sync.resolve.duration",
    "collective.workflow.stage",
    "gen_ai.client.infer.duration",
    "embeddings.create",
    "ocr.extract",
    "agent.graph.auto_build.duration",
    "agent.graph.recommend.duration",
    "neocortex.agent.run",
    "neocortex.unified.run_step",
    "neocortex.sim.step",
    "bootstrap.plugin.run",
    "cli.one_shot",
    "cli.spec.parse",
    "sync.strategy.decide",
    "sync.persistence",
    "graph.store.op",
    "tui.backend.init",
    "tui.stream.ttft",
    "tui.stream.duration",
    "cli.mcp.load",
    "core.cli.state.init",
    "cli.repl",
    "cli.spec.run",
    "otel.export.duration",
    "otel.lifecycle.duration",
    "http.route.query",
    "cortex.observe.duration",
    "cortex.reward",
    "cortex.novelty",
];

/// Unit for a histogram instrument: scores in `[0, 1]` or `[-1, 1]` are
/// dimensionless (`"1"`), every other histogram is a duration in milliseconds.
fn histogram_unit(name: &str) -> &'static str {
    match name {
        "cortex.reward" | "cortex.novelty" => "1",
        _ => "ms",
    }
}

thread_local! {
    static BUILDING_TABLES: Cell<bool> = const { Cell::new(false) };
}

/// Creating a meter can emit SDK diagnostics through the log bridge, whose
/// exporter records metrics again. Without this guard that nested call waits
/// on the `OnceLock` its own thread is initializing and deadlocks.
struct BuildingTables;

impl BuildingTables {
    fn enter() -> Self {
        BUILDING_TABLES.with(|b| b.set(true));
        Self
    }

    fn active() -> bool {
        BUILDING_TABLES.with(Cell::get)
    }
}

impl Drop for BuildingTables {
    fn drop(&mut self) {
        BUILDING_TABLES.with(|b| b.set(false));
    }
}

fn counters() -> &'static Vec<(&'static str, Counter<u64>)> {
    static COUNTERS: OnceLock<Vec<(&'static str, Counter<u64>)>> = OnceLock::new();
    COUNTERS.get_or_init(|| {
        let _building = BuildingTables::enter();
        let meter = try_global()
            .expect("counter table built without telemetry runtime")
            .toolkit()
            .meter("spec-ai");
        COUNTER_NAMES
            .iter()
            .map(|name| (*name, meter.u64_counter(*name).build()))
            .collect()
    })
}

fn histograms() -> &'static Vec<(&'static str, Histogram<f64>)> {
    static HISTOGRAMS: OnceLock<Vec<(&'static str, Histogram<f64>)>> = OnceLock::new();
    HISTOGRAMS.get_or_init(|| {
        let _building = BuildingTables::enter();
        let meter = try_global()
            .expect("histogram table built without telemetry runtime")
            .toolkit()
            .meter("spec-ai");
        HISTOGRAM_NAMES
            .iter()
            .map(|name| {
                let histogram = meter
                    .f64_histogram(*name)
                    .with_unit(histogram_unit(name))
                    .build();
                (*name, histogram)
            })
            .collect()
    })
}

/// Increments a counter when telemetry is active.
pub fn record_counter(name: &'static str, value: u64, attrs: &[KeyValue]) {
    let Some(runtime) = try_global() else {
        return;
    };
    if BuildingTables::active() {
        return;
    }
    let counters = counters();
    if let Some((_, counter)) = counters.iter().find(|(n, _)| *n == name) {
        counter.add(value, attrs);
        return;
    }
    // Names outside the table still work (unbounded usage should be avoided).
    let meter = runtime.toolkit().meter("spec-ai");
    meter.u64_counter(name).build().add(value, attrs);
}

/// Records a histogram sample when telemetry is active.
pub fn record_histogram(name: &'static str, value: f64, attrs: &[KeyValue]) {
    let Some(runtime) = try_global() else {
        return;
    };
    if BuildingTables::active() {
        return;
    }
    let histograms = histograms();
    if let Some((_, histogram)) = histograms.iter().find(|(n, _)| *n == name) {
        histogram.record(value, attrs);
        return;
    }
    let meter = runtime.toolkit().meter("spec-ai");
    meter
        .f64_histogram(name)
        .with_unit(histogram_unit(name))
        .build()
        .record(value, attrs);
}

/// Records agent pipeline stage timing (`agent.stage.duration`).
pub fn record_agent_stage(stage: &str, duration_ms: f64) {
    record_histogram(
        "agent.stage.duration",
        duration_ms,
        &[KeyValue::new("stage", stage.to_string())],
    );
}

/// Records DuckDB query executor latency (`db.query.duration`).
pub fn record_db_query(op: &str, duration_ms: f64, outcome: crate::Outcome) {
    record_histogram(
        "db.query.duration",
        duration_ms,
        &[
            KeyValue::new("db.system", "duckdb"),
            KeyValue::new("db.operation", op.to_string()),
            KeyValue::new("outcome", outcome.as_str()),
        ],
    );
}

/// Records end-to-end agent turn duration (`agent.run.duration`).
pub fn record_agent_run(duration_ms: f64, outcome: crate::Outcome) {
    record_histogram(
        "agent.run.duration",
        duration_ms,
        &[KeyValue::new("outcome", outcome.as_str())],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cortex_metrics_are_registered() {
        for name in [
            "cortex.observe",
            "cortex.observe.skipped",
            "cortex.observe.timeout",
            "cortex.observe.unavailable",
            "cortex.route",
        ] {
            assert!(COUNTER_NAMES.contains(&name), "missing counter {name}");
        }
        for name in ["cortex.observe.duration", "cortex.reward", "cortex.novelty"] {
            assert!(HISTOGRAM_NAMES.contains(&name), "missing histogram {name}");
        }
    }

    #[test]
    fn cortex_score_histograms_are_dimensionless() {
        assert_eq!(histogram_unit("cortex.reward"), "1");
        assert_eq!(histogram_unit("cortex.novelty"), "1");
        assert_eq!(histogram_unit("cortex.observe.duration"), "ms");
        assert_eq!(histogram_unit("agent.run.duration"), "ms");
    }

    #[test]
    fn counter_table_has_no_duplicates() {
        let mut names: Vec<_> = COUNTER_NAMES.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), COUNTER_NAMES.len());
    }

    #[test]
    fn histogram_table_has_no_duplicates() {
        let mut names: Vec<_> = HISTOGRAM_NAMES.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), HISTOGRAM_NAMES.len());
    }

    #[test]
    fn helpers_are_noops_without_runtime() {
        // Must not panic without a runtime installed.
        record_counter("llm.tokens", 1, &[]);
        record_histogram("llm.tokens", 1.0, &[]);
        record_agent_stage("test", 1.0);
        record_db_query("test", 1.0, crate::Outcome::Success);
        record_agent_run(1.0, crate::Outcome::Success);
    }
}
