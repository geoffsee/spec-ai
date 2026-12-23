//! Proc-macro-driven OpenTelemetry + dataflow graph translation and replay layer.
//!
//! This module pairs with [`crate::dataflow_span`] to provide a single source of
//! truth for runtime telemetry and diagram-ready dataflow graphs:
//!
//! * [`DataflowLayer`] is a composable [`tracing_subscriber::Layer`] that captures
//!   live spans (both `#[dataflow_span]` and legacy `tracing::info_span!` /
//!   `#[tracing::instrument]` spans) into a thread-safe, bounded [`DataflowCollector`].
//! * [`DataflowGraph::from_captured_spans`] reconstructs the complete dataflow
//!   graph (nodes, feedforward/recurrent/boundary edges, state transitions, and
//!   temporal settling sequence) purely from captured spans with zero static
//!   analysis of source code.
//! * [`LegacySpanCompat`] classifies legacy `spec-ai` span names when
//!   `spec_ai.dataflow.kind` is absent, enabling incremental migration.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// Standard OpenTelemetry span name override attribute.
pub const ATTR_OTEL_NAME: &str = "otel.name";
/// Standard OpenTelemetry span kind attribute (`internal`, `client`, `server`, `producer`, `consumer`).
pub const ATTR_OTEL_KIND: &str = "otel.kind";
/// Standard OpenTelemetry span status code attribute (`ok`, `error`, `unset`).
pub const ATTR_OTEL_STATUS_CODE: &str = "otel.status_code";
/// Standard OpenTelemetry SemConv 1.33+ fully-qualified code function name attribute.
pub const ATTR_CODE_FUNCTION_NAME: &str = "code.function.name";
/// Legacy OpenTelemetry code function attribute (read as fallback for older spans).
pub const ATTR_CODE_FUNCTION: &str = "code.function";
/// Legacy OpenTelemetry code namespace attribute (read as fallback for older spans).
pub const ATTR_CODE_NAMESPACE: &str = "code.namespace";
/// Dataflow kind attribute (`feedforward`, `recurrent`, `boundary`, `ambiguous`).
pub const ATTR_DATAFLOW_KIND: &str = "spec_ai.dataflow.kind";
/// Logical parent component attribute.
pub const ATTR_DATAFLOW_PARENT: &str = "spec_ai.dataflow.parent";
/// Comma-separated typed outgoing edge specifications (`<kind>:<target>`).
pub const ATTR_DATAFLOW_EDGES: &str = "spec_ai.dataflow.edges";
/// Comma-separated state keys read by the node.
pub const ATTR_DATAFLOW_READS: &str = "spec_ai.dataflow.reads";
/// Comma-separated state keys written by the node.
pub const ATTR_DATAFLOW_WRITES: &str = "spec_ai.dataflow.writes";
/// Persistent state name associated with the node or transition.
pub const ATTR_DATAFLOW_STATE: &str = "spec_ai.dataflow.state";
/// State-transition trigger label.
pub const ATTR_DATAFLOW_TRIGGER: &str = "spec_ai.dataflow.trigger";
/// Explicit marker indicating a recurrent loop did not settle (e.g. hit an iteration cap).
pub const ATTR_DATAFLOW_UNSETTLED: &str = "spec_ai.dataflow.unsettled";
/// Explicit marker indicating a recurrent loop was truncated before convergence.
pub const ATTR_DATAFLOW_TRUNCATED: &str = "spec_ai.dataflow.truncated";

/// Default maximum number of captured spans retained by [`DataflowCollector`].
pub const DEFAULT_MAX_CAPTURED_SPANS: usize = 4096;

/// Compile-time metadata descriptor emitted inside inline modules annotated with
/// `#[dataflow_span(...)]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModuleDataflowDescriptor {
    /// Logical module/component name.
    pub name: &'static str,
    /// Default dataflow kind for child functions in this module.
    pub flow: &'static str,
    /// Default OpenTelemetry span kind for child functions in this module.
    pub otel_kind: &'static str,
    /// Optional explicit parent component name.
    pub parent: Option<&'static str>,
    /// Optional module-level state name.
    pub state: Option<&'static str>,
}

/// Classification of how a node participates in the execution dataflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataflowKind {
    /// Straight-line, acyclic transformation or routing step.
    Feedforward,
    /// Iterative, feedback-driven, or state-accumulating loop step.
    Recurrent,
    /// External I/O, RPC, CLI, tool, or model boundary crossing.
    Boundary,
    /// Unclassified or legacy span whose flow semantics are not explicitly declared.
    Ambiguous,
}

impl DataflowKind {
    /// Canonical lowercase string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Feedforward => "feedforward",
            Self::Recurrent => "recurrent",
            Self::Boundary => "boundary",
            Self::Ambiguous => "ambiguous",
        }
    }

    /// Parses a `DataflowKind` from its attribute representation (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "feedforward" => Some(Self::Feedforward),
            "recurrent" => Some(Self::Recurrent),
            "boundary" => Some(Self::Boundary),
            "ambiguous" => Some(Self::Ambiguous),
            _ => None,
        }
    }
}

/// Classification of a directed edge in a [`DataflowGraph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// Acyclic forward control/data handoff.
    Feedforward,
    /// Feedback loop or state-mediated recurrent dependency.
    Recurrent,
    /// Boundary crossing to/from an external system, tool, or model.
    Boundary,
}

impl EdgeKind {
    /// Canonical lowercase string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Feedforward => "feedforward",
            Self::Recurrent => "recurrent",
            Self::Boundary => "boundary",
        }
    }

    /// Parses an `EdgeKind` from its attribute representation (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "feedforward" => Some(Self::Feedforward),
            "recurrent" => Some(Self::Recurrent),
            "boundary" => Some(Self::Boundary),
            _ => None,
        }
    }
}

/// OpenTelemetry `SpanKind` semantic convention value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OtelSpanKind {
    /// Internal operation within an application.
    Internal,
    /// Outbound synchronous remote call (e.g. LLM API or tool RPC).
    Client,
    /// Inbound synchronous request handler (e.g. CLI or HTTP server).
    Server,
    /// Asynchronous message/job producer.
    Producer,
    /// Asynchronous message/job consumer.
    Consumer,
}

impl OtelSpanKind {
    /// Canonical lowercase string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Client => "client",
            Self::Server => "server",
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        }
    }

    /// Parses an `OtelSpanKind` from its attribute representation (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "internal" => Some(Self::Internal),
            "client" => Some(Self::Client),
            "server" => Some(Self::Server),
            "producer" => Some(Self::Producer),
            "consumer" => Some(Self::Consumer),
            _ => None,
        }
    }
}

/// A captured OpenTelemetry/tracing span ready for live projection or offline trace replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapturedSpan {
    /// Trace identifier shared by all spans in the trace.
    pub trace_id: String,
    /// Unique identifier for this span.
    pub span_id: String,
    /// Parent span identifier, if this span was entered within another span.
    pub parent_span_id: Option<String>,
    /// Parent span name captured at creation time so live snapshots retain
    /// call edges even while the parent span is still open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_name: Option<String>,
    /// Span name (`otel.name` if provided, otherwise the `tracing` span name).
    pub name: String,
    /// OpenTelemetry span kind.
    pub otel_kind: OtelSpanKind,
    /// Span start timestamp in milliseconds since Unix epoch.
    pub start_ms: u64,
    /// Monotonic creation sequence number used to break millisecond timestamp ties.
    #[serde(default)]
    pub sequence: u64,
    /// Span duration in milliseconds.
    pub duration_ms: f64,
    /// Outcome string (e.g. `"ok"`, `"error"`, or `"unset"`).
    pub outcome: String,
    /// All recorded span attributes.
    pub attributes: BTreeMap<String, String>,
}

/// Aggregated node in a [`DataflowGraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataflowNode {
    /// Stable node identifier (matches the logical span/component name).
    pub id: String,
    /// Display name of the node.
    pub name: String,
    /// Dataflow classification of the node.
    pub flow: DataflowKind,
    /// OpenTelemetry span kind.
    pub otel_kind: OtelSpanKind,
    /// Rust module path (`code.namespace`), when available.
    pub code_namespace: Option<String>,
    /// Rust function name (`code.function`), when available.
    pub code_function: Option<String>,
    /// Deduplicated state keys read by this node.
    pub reads: Vec<String>,
    /// Deduplicated state keys written by this node.
    pub writes: Vec<String>,
    /// Optional persistent state associated with this node.
    pub state: Option<String>,
    /// Number of times this node was invoked in the trace.
    pub invocation_count: u64,
    /// Cumulative duration in milliseconds across all invocations.
    pub total_duration_ms: f64,
}

/// Directed edge in a [`DataflowGraph`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataflowEdge {
    /// Source node identifier.
    pub from: String,
    /// Target node identifier.
    pub to: String,
    /// Edge classification.
    pub kind: EdgeKind,
    /// Optional edge label (e.g. `"call"`, `"declared"`, or `"via:<state>"`).
    pub label: Option<String>,
    /// Number of times this edge was observed or declared.
    pub count: u64,
    /// State key mediating this edge, when derived from `writes` -> `reads`.
    pub via_state: Option<String>,
}

/// Observed state transition emitted by spans carrying `spec_ai.dataflow.state`
/// or `spec_ai.dataflow.trigger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateTransition {
    /// Previous state observed for the owning component, if any.
    pub from_state: Option<String>,
    /// New state entered by this span.
    pub to_state: String,
    /// Trigger label explaining why the transition occurred.
    pub trigger: String,
    /// Name of the span that emitted the transition.
    pub span_name: String,
    /// Identifier of the span that emitted the transition.
    pub span_id: String,
    /// Timestamp in milliseconds since Unix epoch.
    pub timestamp_ms: u64,
}

/// One temporal step in the execution/settling sequence of a [`DataflowGraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequenceStep {
    /// Span identifier.
    pub span_id: String,
    /// Parent span identifier, if any.
    pub parent_span_id: Option<String>,
    /// Logical node identifier.
    pub node: String,
    /// Dataflow classification of the node.
    pub flow: DataflowKind,
    /// Span start timestamp in milliseconds since Unix epoch.
    pub start_ms: u64,
    /// Span duration in milliseconds.
    pub duration_ms: f64,
    /// 1-based invocation counter for `node` across the input span slice.
    pub iteration: u64,
    /// Whether this step represents a converged (settled) final invocation of `node`
    /// across the input span slice (`false` for earlier iterations, errored final
    /// spans, or spans marked unsettled/truncated).
    pub settled: bool,
}

/// Diagram-ready dataflow graph reconstructed from OpenTelemetry / `tracing` spans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataflowGraph {
    /// Trace identifier associated with this graph.
    pub trace_id: String,
    /// Aggregated nodes sorted deterministically by `id`.
    pub nodes: Vec<DataflowNode>,
    /// Directed edges sorted deterministically.
    pub edges: Vec<DataflowEdge>,
    /// Ordered state transitions observed in the trace.
    pub transitions: Vec<StateTransition>,
    /// Temporal execution sequence with per-node iteration and settling markers.
    pub sequence: Vec<SequenceStep>,
}

impl DataflowGraph {
    /// Reconstructs a complete [`DataflowGraph`] purely from captured spans.
    ///
    /// This performs zero static analysis of source code: every node, edge,
    /// state transition, and sequence step is derived deterministically from
    /// the span hierarchy and `otel.*` / `spec_ai.dataflow.*` attributes.
    pub fn from_captured_spans(trace_id: impl Into<String>, spans: &[CapturedSpan]) -> Self {
        let trace_id = trace_id.into();

        // Sort spans deterministically by (start_ms, creation sequence, span_id).
        let mut ordered: Vec<&CapturedSpan> = spans.iter().collect();
        ordered.sort_by(|a, b| {
            a.start_ms
                .cmp(&b.start_ms)
                .then_with(|| a.sequence.cmp(&b.sequence))
                .then_with(|| a.span_id.cmp(&b.span_id))
        });

        // Map span_id -> resolved node name so parent edges can be resolved in O(1).
        let span_id_to_node: BTreeMap<&str, String> = ordered
            .iter()
            .map(|s| (s.span_id.as_str(), resolve_span_name(s)))
            .collect();

        let mut nodes_map: BTreeMap<String, DataflowNode> = BTreeMap::new();
        let mut edges_map: BTreeMap<(String, String, EdgeKind, Option<String>), DataflowEdge> =
            BTreeMap::new();
        let mut transitions: Vec<StateTransition> = Vec::new();
        let mut sequence: Vec<SequenceStep> = Vec::with_capacity(ordered.len());

        // Track state writers and readers for state-mediated recurrent edges.
        let mut state_writers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut state_readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // Track last observed state per logical scope (parent component or global).
        let mut last_state_by_scope: BTreeMap<String, String> = BTreeMap::new();
        // Track per-node invocation counts for sequence iterations.
        let mut node_iterations: BTreeMap<String, u64> = BTreeMap::new();
        // Track whether the final recorded invocation of each node converged cleanly.
        let mut node_final_converged: BTreeMap<String, bool> = BTreeMap::new();

        for span in &ordered {
            let node_name = resolve_span_name(span);
            let flow = resolve_dataflow_kind(span, &node_name);
            let otel_kind = resolve_otel_kind(span);

            let (code_namespace, code_function) = resolve_code_location(span);
            let reads = parse_csv_attr(span.attributes.get(ATTR_DATAFLOW_READS));
            let writes = parse_csv_attr(span.attributes.get(ATTR_DATAFLOW_WRITES));
            let state = span.attributes.get(ATTR_DATAFLOW_STATE).cloned();
            let trigger = span.attributes.get(ATTR_DATAFLOW_TRIGGER).cloned();
            let logical_parent = span.attributes.get(ATTR_DATAFLOW_PARENT).cloned();
            let declared_edges = parse_csv_attr(span.attributes.get(ATTR_DATAFLOW_EDGES));

            for r in &reads {
                state_readers
                    .entry(r.clone())
                    .or_default()
                    .insert(node_name.clone());
            }
            for w in &writes {
                state_writers
                    .entry(w.clone())
                    .or_default()
                    .insert(node_name.clone());
            }

            // Upsert DataflowNode.
            let entry = nodes_map
                .entry(node_name.clone())
                .or_insert_with(|| DataflowNode {
                    id: node_name.clone(),
                    name: node_name.clone(),
                    flow,
                    otel_kind,
                    code_namespace: code_namespace.clone(),
                    code_function: code_function.clone(),
                    reads: Vec::new(),
                    writes: Vec::new(),
                    state: state.clone(),
                    invocation_count: 0,
                    total_duration_ms: 0.0,
                });
            entry.invocation_count += 1;
            entry.total_duration_ms += span.duration_ms;
            if entry.code_namespace.is_none() {
                entry.code_namespace = code_namespace;
            }
            if entry.code_function.is_none() {
                entry.code_function = code_function;
            }
            if entry.state.is_none() {
                entry.state = state.clone();
            }
            extend_unique(&mut entry.reads, &reads);
            extend_unique(&mut entry.writes, &writes);

            // 1. Parent-child call edge (from runtime parent_span_id, open parent_name, or declared parent).
            let resolved_parent = span
                .parent_span_id
                .as_deref()
                .and_then(|pid| span_id_to_node.get(pid).cloned())
                .or_else(|| span.parent_name.clone())
                .or_else(|| logical_parent.clone());

            if let Some(parent_node) = resolved_parent {
                let edge_kind = if flow == DataflowKind::Recurrent || parent_node == node_name {
                    EdgeKind::Recurrent
                } else if flow == DataflowKind::Boundary {
                    EdgeKind::Boundary
                } else {
                    EdgeKind::Feedforward
                };
                upsert_edge(
                    &mut edges_map,
                    parent_node,
                    node_name.clone(),
                    edge_kind,
                    Some("call".to_string()),
                    None,
                );
            }

            // 2. Explicitly declared outgoing edges (`spec_ai.dataflow.edges`).
            for raw_edge in declared_edges {
                let (edge_kind, target) = parse_edge_spec(&raw_edge);
                if !target.is_empty() {
                    upsert_edge(
                        &mut edges_map,
                        node_name.clone(),
                        target,
                        edge_kind,
                        Some("declared".to_string()),
                        None,
                    );
                }
            }

            // 3. State transition tracking.
            if let Some(to_state) = state {
                let scope_key = logical_parent.unwrap_or_else(|| "__trace__".to_string());
                let from_state = last_state_by_scope.insert(scope_key, to_state.clone());
                let trigger_label = trigger.unwrap_or_else(|| node_name.clone());
                transitions.push(StateTransition {
                    from_state,
                    to_state,
                    trigger: trigger_label,
                    span_name: node_name.clone(),
                    span_id: span.span_id.clone(),
                    timestamp_ms: span.start_ms,
                });
            }

            // 4. Temporal sequence step.
            let iter_num = node_iterations
                .entry(node_name.clone())
                .and_modify(|c| *c += 1)
                .or_insert(1);
            node_final_converged.insert(node_name.clone(), span_converged(span));
            sequence.push(SequenceStep {
                span_id: span.span_id.clone(),
                parent_span_id: span.parent_span_id.clone(),
                node: node_name,
                flow,
                start_ms: span.start_ms,
                duration_ms: span.duration_ms,
                iteration: *iter_num,
                settled: false,
            });
        }

        // Mark the final invocation of each node as settled only if it converged cleanly.
        for step in &mut sequence {
            let total = node_iterations.get(&step.node).copied().unwrap_or(1);
            let converged = node_final_converged
                .get(&step.node)
                .copied()
                .unwrap_or(true);
            step.settled = step.iteration == total && converged;
        }

        // 5. State-mediated recurrent edges (writer -> reader via shared state key).
        add_state_mediated_edges(&mut edges_map, &state_writers, &state_readers);

        Self {
            trace_id,
            nodes: nodes_map.into_values().collect(),
            edges: edges_map.into_values().collect(),
            transitions,
            sequence,
        }
    }

    /// Serializes the graph to pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserializes a graph from JSON.
    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }
}

/// Compatibility classifier for legacy `tracing` span names in `spec-ai`.
///
/// When a span does not carry `spec_ai.dataflow.kind` (or `otel.kind`),
/// [`LegacySpanCompat`] maps well-known span prefixes to sensible defaults so
/// crates can migrate incrementally to `#[dataflow_span]`.
pub struct LegacySpanCompat;

impl LegacySpanCompat {
    /// Classifies a legacy span name into `(DataflowKind, OtelSpanKind)`.
    pub fn classify(span_name: &str) -> (DataflowKind, OtelSpanKind) {
        let name = span_name.trim();
        if name.starts_with("agent.run") || name.starts_with("agent.") {
            (DataflowKind::Recurrent, OtelSpanKind::Internal)
        } else if name == "tool.execute" || name.starts_with("tool.") {
            (DataflowKind::Boundary, OtelSpanKind::Client)
        } else if name == "policy.check" || name.starts_with("policy.") {
            (DataflowKind::Feedforward, OtelSpanKind::Internal)
        } else if name.starts_with("gen_ai.") {
            (DataflowKind::Boundary, OtelSpanKind::Client)
        } else if name.starts_with("neocortex.") {
            (DataflowKind::Recurrent, OtelSpanKind::Internal)
        } else if name.starts_with("cortex.") {
            (DataflowKind::Feedforward, OtelSpanKind::Internal)
        } else if name.starts_with("cli.") {
            (DataflowKind::Boundary, OtelSpanKind::Server)
        } else if name.starts_with("bootstrap.") {
            (DataflowKind::Feedforward, OtelSpanKind::Internal)
        } else {
            (DataflowKind::Ambiguous, OtelSpanKind::Internal)
        }
    }

    /// Returns the inferred [`DataflowKind`] for a legacy span name.
    pub fn dataflow_kind(span_name: &str) -> DataflowKind {
        Self::classify(span_name).0
    }

    /// Returns the inferred [`OtelSpanKind`] for a legacy span name.
    pub fn otel_kind(span_name: &str) -> OtelSpanKind {
        Self::classify(span_name).1
    }
}

static COLLECTOR_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Thread-safe, bounded collector storing spans captured by [`DataflowLayer`].
#[derive(Debug)]
pub struct DataflowCollector {
    max_spans: usize,
    spans: Mutex<VecDeque<CapturedSpan>>,
    collector_nonce: u64,
    trace_seq: AtomicU64,
    span_seq: AtomicU64,
}

impl Default for DataflowCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl DataflowCollector {
    /// Creates a new collector with [`DEFAULT_MAX_CAPTURED_SPANS`] capacity.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_MAX_CAPTURED_SPANS)
    }

    /// Creates a new collector bounded to at most `max_spans` retained spans.
    pub fn with_capacity(max_spans: usize) -> Self {
        let instance = COLLECTOR_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let time_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let pid = u64::from(std::process::id());
        // Mix timestamp, pid, and instance counter so IDs are unique across collectors and runs.
        let collector_nonce = time_nanos.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ pid.rotate_left(17)
            ^ instance.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        Self {
            max_spans: max_spans.max(1),
            spans: Mutex::new(VecDeque::new()),
            collector_nonce,
            trace_seq: AtomicU64::new(1),
            span_seq: AtomicU64::new(1),
        }
    }

    fn next_trace_id(&self) -> String {
        let seq = self.trace_seq.fetch_add(1, Ordering::Relaxed);
        format!("{:016x}{:016x}", self.collector_nonce, seq)
    }

    fn next_span_id_and_seq(&self) -> (String, u64) {
        let seq = self.span_seq.fetch_add(1, Ordering::Relaxed);
        let nonce_hi = (self.collector_nonce >> 32) as u32;
        (format!("{nonce_hi:08x}{seq:08x}"), seq)
    }

    fn push(&self, span: CapturedSpan) {
        let mut guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        while guard.len() >= self.max_spans {
            guard.pop_front();
        }
        guard.push_back(span);
    }

    /// Returns a snapshot of all currently captured spans.
    pub fn captured_spans(&self) -> Vec<CapturedSpan> {
        let guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    /// Builds a [`DataflowGraph`] from all currently captured spans.
    ///
    /// Delegates directly to [`DataflowGraph::from_captured_spans`], guaranteeing
    /// zero drift between live collection and offline trace replay.
    ///
    /// When all captured spans belong to a single trace, `graph.trace_id` carries
    /// that trace ID; when spans span multiple traces, `graph.trace_id` is empty.
    pub fn snapshot_graph(&self) -> DataflowGraph {
        let spans = self.captured_spans();
        let trace_id = match spans.first() {
            Some(first) if spans.iter().all(|s| s.trace_id == first.trace_id) => {
                first.trace_id.clone()
            },
            _ => String::new(),
        };
        DataflowGraph::from_captured_spans(trace_id, &spans)
    }

    /// Builds a [`DataflowGraph`] filtered to spans matching `trace_id`.
    pub fn snapshot_graph_for_trace(&self, trace_id: &str) -> DataflowGraph {
        let spans: Vec<CapturedSpan> = self
            .captured_spans()
            .into_iter()
            .filter(|s| s.trace_id == trace_id)
            .collect();
        DataflowGraph::from_captured_spans(trace_id, &spans)
    }

    /// Clears all captured spans.
    pub fn clear(&self) {
        let mut guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    /// Returns the number of currently captured spans.
    pub fn len(&self) -> usize {
        let guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    /// Returns `true` if no spans have been captured yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

static LAYER_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Composable [`tracing_subscriber::Layer`] that captures spans into a
/// [`DataflowCollector`] alongside `Toolkit::tracing_layer()`.
#[derive(Debug)]
pub struct DataflowLayer {
    layer_id: u64,
    collector: Arc<DataflowCollector>,
}

impl Clone for DataflowLayer {
    fn clone(&self) -> Self {
        Self::with_collector(self.collector.clone())
    }
}

impl DataflowLayer {
    /// Creates a new [`DataflowLayer`] paired with its [`DataflowCollector`].
    pub fn new() -> (Self, Arc<DataflowCollector>) {
        let collector = Arc::new(DataflowCollector::new());
        (Self::with_collector(collector.clone()), collector)
    }

    /// Creates a new [`DataflowLayer`] with a custom maximum span capacity.
    pub fn with_capacity(max_spans: usize) -> (Self, Arc<DataflowCollector>) {
        let collector = Arc::new(DataflowCollector::with_capacity(max_spans));
        (Self::with_collector(collector.clone()), collector)
    }

    /// Creates a [`DataflowLayer`] backed by an existing [`DataflowCollector`].
    pub fn with_collector(collector: Arc<DataflowCollector>) -> Self {
        let layer_id = LAYER_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        Self {
            layer_id,
            collector,
        }
    }

    /// Returns a handle to the underlying [`DataflowCollector`].
    pub fn collector(&self) -> Arc<DataflowCollector> {
        self.collector.clone()
    }
}

/// Container stored in `tracing_subscriber` span extensions so multiple
/// [`DataflowLayer`] instances can coexist on the same subscriber registry.
struct ActiveSpanStates(BTreeMap<u64, ActiveSpanState>);

/// Per-span state stored inside the `tracing_subscriber` registry span extensions.
struct ActiveSpanState {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    parent_name: Option<String>,
    raw_name: String,
    start_ms: u64,
    sequence: u64,
    started_at: Instant,
    attributes: BTreeMap<String, String>,
}

impl ActiveSpanState {
    fn resolved_name(&self) -> String {
        self.attributes
            .get(ATTR_OTEL_NAME)
            .filter(|v| !v.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| self.raw_name.clone())
    }
}

struct AttributeVisitor<'a> {
    attributes: &'a mut BTreeMap<String, String>,
}

impl Visit for AttributeVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.attributes
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.attributes
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.attributes
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.attributes
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.attributes
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.attributes
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.attributes
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.attributes
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

impl<S> Layer<S> for DataflowLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };

        let mut attributes = BTreeMap::new();
        attrs.record(&mut AttributeVisitor {
            attributes: &mut attributes,
        });

        let parent_id = if attrs.is_root() {
            None
        } else if let Some(explicit_parent) = attrs.parent() {
            Some(explicit_parent.clone())
        } else {
            ctx.current_span().id().cloned()
        };

        let (trace_id, parent_span_id, parent_name) = match parent_id.and_then(|pid| ctx.span(&pid))
        {
            Some(parent_span) => {
                let ext = parent_span.extensions();
                if let Some(parent_state) = ext
                    .get::<ActiveSpanStates>()
                    .and_then(|states| states.0.get(&self.layer_id))
                {
                    (
                        parent_state.trace_id.clone(),
                        Some(parent_state.span_id.clone()),
                        Some(parent_state.resolved_name()),
                    )
                } else {
                    (
                        self.collector.next_trace_id(),
                        None,
                        Some(parent_span.name().to_string()),
                    )
                }
            },
            None => (self.collector.next_trace_id(), None, None),
        };

        let (span_id, sequence) = self.collector.next_span_id_and_seq();

        let state = ActiveSpanState {
            trace_id,
            span_id,
            parent_span_id,
            parent_name,
            raw_name: span.name().to_string(),
            start_ms: now_unix_ms(),
            sequence,
            started_at: Instant::now(),
            attributes,
        };

        let mut ext = span.extensions_mut();
        if let Some(states) = ext.get_mut::<ActiveSpanStates>() {
            states.0.insert(self.layer_id, state);
        } else {
            let mut map = BTreeMap::new();
            map.insert(self.layer_id, state);
            ext.insert(ActiveSpanStates(map));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let mut ext = span.extensions_mut();
            if let Some(state) = ext
                .get_mut::<ActiveSpanStates>()
                .and_then(|states| states.0.get_mut(&self.layer_id))
            {
                values.record(&mut AttributeVisitor {
                    attributes: &mut state.attributes,
                });
            }
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let state = {
            let mut ext = span.extensions_mut();
            let (removed, remove_container) = match ext.get_mut::<ActiveSpanStates>() {
                Some(states) => (states.0.remove(&self.layer_id), states.0.is_empty()),
                None => (None, false),
            };
            if remove_container {
                ext.remove::<ActiveSpanStates>();
            }
            removed
        };
        let Some(state) = state else {
            return;
        };

        let duration_ms = state.started_at.elapsed().as_secs_f64() * 1000.0;
        let name = state
            .attributes
            .get(ATTR_OTEL_NAME)
            .cloned()
            .unwrap_or(state.raw_name);
        let otel_kind = state
            .attributes
            .get(ATTR_OTEL_KIND)
            .and_then(|v| OtelSpanKind::parse(v))
            .unwrap_or_else(|| LegacySpanCompat::otel_kind(&name));
        let outcome = state
            .attributes
            .get(ATTR_OTEL_STATUS_CODE)
            .or_else(|| state.attributes.get("outcome"))
            .cloned()
            .unwrap_or_else(|| "unset".to_string());

        self.collector.push(CapturedSpan {
            trace_id: state.trace_id,
            span_id: state.span_id,
            parent_span_id: state.parent_span_id,
            parent_name: state.parent_name,
            name,
            otel_kind,
            start_ms: state.start_ms,
            sequence: state.sequence,
            duration_ms,
            outcome,
            attributes: state.attributes,
        });
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn resolve_code_location(span: &CapturedSpan) -> (Option<String>, Option<String>) {
    if let Some(full) = span
        .attributes
        .get(ATTR_CODE_FUNCTION_NAME)
        .filter(|v| !v.trim().is_empty())
    {
        if let Some((ns, func)) = full.rsplit_once("::") {
            return (Some(ns.to_string()), Some(func.to_string()));
        }
        return (None, Some(full.clone()));
    }
    (
        span.attributes.get(ATTR_CODE_NAMESPACE).cloned(),
        span.attributes.get(ATTR_CODE_FUNCTION).cloned(),
    )
}

fn span_converged(span: &CapturedSpan) -> bool {
    let outcome_err = span.outcome.eq_ignore_ascii_case("error");
    let status_err = span
        .attributes
        .get(ATTR_OTEL_STATUS_CODE)
        .is_some_and(|v| v.eq_ignore_ascii_case("error"));
    let marked_unsettled = span
        .attributes
        .get(ATTR_DATAFLOW_UNSETTLED)
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let marked_truncated = span
        .attributes
        .get(ATTR_DATAFLOW_TRUNCATED)
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    !(outcome_err || status_err || marked_unsettled || marked_truncated)
}

fn resolve_span_name(span: &CapturedSpan) -> String {
    span.attributes
        .get(ATTR_OTEL_NAME)
        .filter(|v| !v.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| span.name.clone())
}

fn resolve_dataflow_kind(span: &CapturedSpan, node_name: &str) -> DataflowKind {
    span.attributes
        .get(ATTR_DATAFLOW_KIND)
        .and_then(|v| DataflowKind::parse(v))
        .unwrap_or_else(|| LegacySpanCompat::dataflow_kind(node_name))
}

fn resolve_otel_kind(span: &CapturedSpan) -> OtelSpanKind {
    span.attributes
        .get(ATTR_OTEL_KIND)
        .and_then(|v| OtelSpanKind::parse(v))
        .unwrap_or(span.otel_kind)
}

fn parse_csv_attr(attr: Option<&String>) -> Vec<String> {
    let Some(raw) = attr else {
        return Vec::new();
    };
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_edge_spec(raw: &str) -> (EdgeKind, String) {
    if let Some((prefix, target)) = raw.split_once(':') {
        let kind = EdgeKind::parse(prefix).unwrap_or(EdgeKind::Feedforward);
        (kind, target.trim().to_string())
    } else {
        (EdgeKind::Feedforward, raw.trim().to_string())
    }
}

fn extend_unique(dst: &mut Vec<String>, src: &[String]) {
    for item in src {
        if !dst.contains(item) {
            dst.push(item.clone());
        }
    }
}

fn add_state_mediated_edges(
    edges: &mut BTreeMap<(String, String, EdgeKind, Option<String>), DataflowEdge>,
    state_writers: &BTreeMap<String, BTreeSet<String>>,
    state_readers: &BTreeMap<String, BTreeSet<String>>,
) {
    for (state_key, writers) in state_writers {
        let Some(readers) = state_readers.get(state_key) else {
            continue;
        };
        for writer in writers {
            for reader in readers {
                upsert_edge(
                    edges,
                    writer.clone(),
                    reader.clone(),
                    EdgeKind::Recurrent,
                    Some(format!("via:{state_key}")),
                    Some(state_key.clone()),
                );
            }
        }
    }
}

fn upsert_edge(
    edges: &mut BTreeMap<(String, String, EdgeKind, Option<String>), DataflowEdge>,
    from: String,
    to: String,
    kind: EdgeKind,
    label: Option<String>,
    via_state: Option<String>,
) {
    let key = (from.clone(), to.clone(), kind, via_state.clone());
    edges
        .entry(key)
        .and_modify(|edge| {
            edge.count += 1;
        })
        .or_insert_with(|| DataflowEdge {
            from,
            to,
            kind,
            label,
            count: 1,
            via_state,
        });
}
