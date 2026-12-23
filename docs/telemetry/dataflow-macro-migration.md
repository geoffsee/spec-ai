# `#[dataflow_span]` Telemetry & Dataflow Migration Guide

Issue #118 introduces a proc-macro-driven translation layer (`spec-ai-otel-macros` + `spec_ai_otel::dataflow`) that emits both OpenTelemetry semantic-convention spans and diagram-ready `DataflowGraph` edge lists from a single source of truth.

## 1. Macro Syntax (`#[dataflow_span]`)

Import `dataflow_span` directly from `spec_ai_otel` (downstream crates do **not** need a direct dependency on `spec-ai-otel-macros` or to import `tracing::Instrument`):

```rust
use spec_ai_otel::dataflow_span;

#[dataflow_span(
    name = "agent.step",
    kind = "internal",          // internal | client | server | producer | consumer
    flow = "recurrent",         // feedforward | recurrent | boundary | ambiguous
    parent = "agent_runtime",   // optional logical parent component
    edges = ["feedforward:policy.check", "boundary:tool.execute"],
    reads = ["working_memory"],
    writes = ["working_memory"],
    state = "evaluating",
    trigger = "turn_started",
    attrs("gen_ai.operation.name" = "chat", "gen_ai.request.model" = model_name)
)]
async fn step(model_name: &str) {
    // Span remains attached across `.await` points automatically.
}
```

### Supported Targets

- **Synchronous `fn`** (free functions and methods taking `self`/`&self`/`&mut self`): wraps the body with `let _guard = __spec_ai_span.enter();`.
- **Asynchronous `async fn`** (free functions and methods): wraps the body with `spec_ai_otel::__macro_support::Instrument::instrument(async move { ... }, __spec_ai_span).await`.
- **Inline `mod foo { ... }`**: emits `pub const DATAFLOW_MODULE_DESCRIPTOR: spec_ai_otel::dataflow::ModuleDataflowDescriptor` and propagates module-level defaults (`flow`, `kind`, `parent` defaulting to the module name, `state`, `trigger`, `edges`, `reads`, `writes`, `attrs`) to child functions. Child `#[dataflow_span(...)]` attributes override module defaults.

## 2. OpenTelemetry Attribute Mapping

Every `#[dataflow_span]` emits standardized attributes onto the underlying `tracing::info_span!`:

| Macro Argument | Emitted Span Attribute | Default |
|---|---|---|
| `name = "..."` | `otel.name` (and span name) | Rust function name |
| `kind = "..."` | `otel.kind` | `"internal"` |
| *(automatic)* | `code.function` | Rust function name |
| *(automatic)* | `code.namespace` | `core::module_path!()` |
| `flow = "..."` | `spec_ai.dataflow.kind` | `"feedforward"` |
| `parent = "..."` | `spec_ai.dataflow.parent` | *(omitted)* |
| `edges = [...]` | `spec_ai.dataflow.edges` (CSV) | *(omitted)* |
| `reads = [...]` | `spec_ai.dataflow.reads` (CSV) | *(omitted)* |
| `writes = [...]` | `spec_ai.dataflow.writes` (CSV) | *(omitted)* |
| `state = "..."` | `spec_ai.dataflow.state` | *(omitted)* |
| `trigger = "..."` | `spec_ai.dataflow.trigger` | *(omitted)* |
| `attrs(k = v, ...)` | `k = v` | *(omitted)* |

## 3. Composing `DataflowLayer` Alongside `Toolkit::tracing_layer()`

Install both layers into the same `tracing_subscriber::Registry` so every span is exported to OpenTelemetry **and** projected into a live `DataflowGraph`:

```rust
use spec_ai_otel::{ToolkitBuilder, ToolkitConfig};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::Registry;

let toolkit = ToolkitBuilder::new(ToolkitConfig::new("spec-ai")).build()?;
let (dataflow_layer, collector) = toolkit.dataflow_layer();

let subscriber = Registry::default()
    .with(toolkit.tracing_layer::<Registry>())
    .with(dataflow_layer);

// Snapshot the live graph at any point:
let live_graph = collector.snapshot_graph();
let json = live_graph.to_json()?;
```

## 4. Pure Trace Replay (Zero-Drift Guarantee)

`DataflowGraph::from_captured_spans(trace_id, &spans)` reconstructs nodes, feedforward/recurrent/boundary edges, state-mediated edges (`writes` -> `reads`), state transitions, and temporal settling sequences purely from `CapturedSpan` records—without reading or analyzing Rust source code. `DataflowCollector::snapshot_graph()` delegates directly to `from_captured_spans`, guaranteeing zero drift between live collection and offline replay:

```rust
use spec_ai_otel::dataflow::DataflowGraph;

let spans = collector.captured_spans();
let replayed = DataflowGraph::from_captured_spans(&live_graph.trace_id, &spans);
assert_eq!(live_graph, replayed);
```

## 5. Incremental Migration from Legacy `tracing` Spans

Unannotated spans continue to work immediately via `LegacySpanCompat`, which infers `(DataflowKind, OtelSpanKind)` from legacy `spec-ai` span prefixes (`agent.run.*`, `tool.execute`, `policy.check`, `gen_ai.*`, `neocortex.*`, `cortex.*`, `cli.*`, `bootstrap.*`).

### Before (`#[tracing::instrument]`)

```rust
#[tracing::instrument(name = "tool.execute", skip(self, args), fields(tool.name = %name))]
async fn execute_tool(&self, name: &str, args: &serde_json::Value) -> Result<String, Error> {
    // ...
}
```

### After (`#[dataflow_span]`)

```rust
use spec_ai_otel::dataflow_span;

#[dataflow_span(
    name = "tool.execute",
    kind = "client",
    flow = "boundary",
    writes = ["working_memory"],
    attrs("tool.name" = name)
)]
async fn execute_tool(&self, name: &str, args: &serde_json::Value) -> Result<String, Error> {
    // ...
}
```

### Before (`tracing::info_span!`)

```rust
fn evaluate_policy(req: &PolicyRequest) -> Decision {
    let _span = tracing::info_span!("policy.check", rule = %req.rule).entered();
    // ...
}
```

### After (`#[dataflow_span]`)

```rust
use spec_ai_otel::dataflow_span;

#[dataflow_span(
    name = "policy.check",
    kind = "internal",
    flow = "feedforward",
    reads = ["policy_rules"],
    attrs("policy.rule" = req.rule.as_str())
)]
fn evaluate_policy(req: &PolicyRequest) -> Decision {
    // ...
}
```
