//! Shared OpenTelemetry helpers for agent, provider, and safety
//! instrumentation. All metrics use bounded labels only (provider, outcome,
//! limit kind, event variant) — never model names from local runtimes, raw
//! user input, or error strings.

use spec_ai_otel::{
    KeyValue, Outcome,
    instrument::{record_counter, record_histogram},
};

/// Records token usage for an LLM call (`llm.tokens` counter, bounded labels).
pub fn record_llm_tokens(
    provider: &str,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
) {
    record_counter(
        "llm.tokens",
        input_tokens,
        &[
            KeyValue::new("type", "input"),
            KeyValue::new("provider", provider.to_string()),
        ],
    );
    record_counter(
        "llm.tokens",
        output_tokens,
        &[
            KeyValue::new("type", "output"),
            KeyValue::new("provider", provider.to_string()),
        ],
    );
    if cached_tokens > 0 {
        record_counter(
            "llm.tokens",
            cached_tokens,
            &[
                KeyValue::new("type", "cached"),
                KeyValue::new("provider", provider.to_string()),
            ],
        );
    }
}

/// Records LLM inference latency (`gen_ai.client.infer.duration` histogram).
pub fn record_llm_duration(provider: &str, op: &str, duration_ms: f64, outcome: Outcome) {
    record_histogram(
        "gen_ai.client.infer.duration",
        duration_ms,
        &[
            KeyValue::new("gen_ai.system", provider.to_string()),
            KeyValue::new("op", op.to_string()),
            KeyValue::new("outcome", outcome.as_str()),
        ],
    );
}

/// Records an LLM request error (`llm.request.error` counter).
///
/// `kind` must be a bounded classification (e.g. `"http_4xx"`, `"http_5xx"`,
/// `"network"`, `"parse"`), never the raw error text.
pub fn record_llm_error(provider: &str, kind: &str) {
    record_counter(
        "llm.request.error",
        1,
        &[
            KeyValue::new("gen_ai.system", provider.to_string()),
            KeyValue::new("kind", kind.to_string()),
        ],
    );
}

/// Records a safety-budget consumption counter (`agent.safety.*`).
pub fn record_safety_usage(kind: &str, amount: u64) {
    record_counter(
        "agent.safety.usage",
        amount,
        &[KeyValue::new("kind", kind.to_string())],
    );
}

/// Records a safety limit hit (`agent.safety.limit_hit` counter + event).
pub fn record_safety_limit_hit(limit: &str) {
    record_counter(
        "agent.safety.limit_hit",
        1,
        &[KeyValue::new("safety.limit", limit.to_string())],
    );
    tracing::warn!(target: "otel_event", safety_limit = limit, "agent.safety.limit_hit");
}

/// Bridges a machine-readable `RunEvent` variant to a counter and a span
/// event (`agent.run_event` counter, bounded `kind` label).
pub fn record_run_event(kind: &str, success: bool) {
    record_counter(
        "agent.run_event",
        1,
        &[
            KeyValue::new("kind", kind.to_string()),
            KeyValue::new("outcome", if success { "success" } else { "error" }),
        ],
    );
    tracing::debug!(target: "otel_event", run_event = kind, "agent.run_event");
}

/// Records an embeddings call (`embeddings.create` histogram + counters).
pub fn record_embeddings(provider: &str, batch_size: usize, duration_ms: f64, outcome: Outcome) {
    record_histogram(
        "embeddings.create",
        duration_ms,
        &[
            KeyValue::new("provider", provider.to_string()),
            KeyValue::new("outcome", outcome.as_str()),
        ],
    );
    if outcome == Outcome::Success {
        record_counter(
            "embeddings.requests",
            1,
            &[KeyValue::new("provider", provider.to_string())],
        );
        record_counter(
            "embeddings.batch_size",
            batch_size as u64,
            &[KeyValue::new("provider", provider.to_string())],
        );
    }
}

/// Records an OCR extraction (`ocr.extract` histogram + counters).
pub fn record_ocr(mode: &str, duration_ms: f64, outcome: Outcome) {
    record_histogram(
        "ocr.extract",
        duration_ms,
        &[
            KeyValue::new("mode", mode.to_string()),
            KeyValue::new("outcome", outcome.as_str()),
        ],
    );
}

/// Records OCR model load (`ocr.model.load` counter + event).
pub fn record_ocr_load(outcome: Outcome) {
    record_counter(
        "ocr.model.load",
        1,
        &[KeyValue::new("outcome", outcome.as_str())],
    );
}

/// Records MCP server connect outcome (`tool.mcp.connect` counter).
pub fn record_mcp_connect(outcome: Outcome) {
    record_counter(
        "tool.mcp.connect",
        1,
        &[KeyValue::new("outcome", outcome.as_str())],
    );
}

/// Records an MCP tool RPC (`tool.mcp.call` histogram + counter).
pub fn record_mcp_call(server: &str, duration_ms: f64, outcome: Outcome) {
    record_histogram(
        "tool.mcp.call",
        duration_ms,
        &[
            KeyValue::new("mcp.server", server.to_string()),
            KeyValue::new("outcome", outcome.as_str()),
        ],
    );
}

/// Records plugin tool execution (`plugin.tool.execute` histogram + counter).
pub fn record_plugin_tool_execute(duration_ms: f64, outcome: Outcome) {
    record_histogram(
        "plugin.tool.execute",
        duration_ms,
        &[KeyValue::new("outcome", outcome.as_str())],
    );
}

/// Records a tool approval decision (`agent.tool.approval` counter).
pub fn record_tool_approval(mode: &str, approved: bool) {
    record_counter(
        "agent.tool.approval",
        1,
        &[
            KeyValue::new("mode", mode.to_string()),
            KeyValue::new("decision", if approved { "approved" } else { "denied" }),
        ],
    );
}

/// Records a policy decision for a tool call (`agent.tool.policy_decision`).
pub fn record_tool_policy_decision(decision: &str) {
    record_counter(
        "agent.tool.policy_decision",
        1,
        &[KeyValue::new("decision", decision.to_string())],
    );
}

/// Records tool result volume (`agent.tool.result` counter).
pub fn record_tool_result(success: bool) {
    record_counter(
        "agent.tool.result",
        1,
        &[KeyValue::new(
            "outcome",
            if success { "success" } else { "error" },
        )],
    );
}

/// Records graph auto-build activity (`agent.graph.auto_build` counter).
pub fn record_graph_auto_build(outcome: Outcome) {
    record_counter(
        "agent.graph.auto_build",
        1,
        &[KeyValue::new("outcome", outcome.as_str())],
    );
}

/// Records graph steering recommendations (`agent.graph.recommend` counter).
pub fn record_graph_recommend(recommendation_present: bool) {
    record_counter(
        "agent.graph.recommend",
        1,
        &[KeyValue::new(
            "present",
            if recommendation_present { "yes" } else { "no" },
        )],
    );
}
