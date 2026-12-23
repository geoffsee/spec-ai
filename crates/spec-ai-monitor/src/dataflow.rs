//! Real-time dataflow, state-transition, and temporal settling views for `spec-ai-monitor`.
//!
//! Converts live or replayed [`crate::model::Trace`] values into
//! [`spec_ai_otel::dataflow::DataflowGraph`] via
//! [`DataflowGraph::from_captured_spans`] (guaranteeing zero drift with
//! `spec-ai-otel`) and renders three server-side SVG views matching the
//! monitor's dark palette with zero client-side JS dependencies.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use serde_json::Value;
use spec_ai_otel::dataflow::{
    ATTR_DATAFLOW_EDGES, ATTR_DATAFLOW_KIND, ATTR_DATAFLOW_READS, ATTR_DATAFLOW_STATE,
    ATTR_DATAFLOW_TRIGGER, ATTR_DATAFLOW_WRITES, ATTR_OTEL_KIND, CapturedSpan, DataflowEdge,
    DataflowGraph, DataflowKind, DataflowNode, EdgeKind, LegacySpanCompat, OtelSpanKind,
    SequenceStep, StateTransition,
};

use crate::{
    model::{Span, Trace},
    theme::Theme,
};

/// Trace ID used by [`sample_agent_trace`].
pub const SAMPLE_TRACE_ID: &str = "sample-agent-turn-001";

/// Summary counts derived from a [`DataflowGraph`] for UI badges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphSummary {
    pub feedforward_nodes: usize,
    pub recurrent_nodes: usize,
    pub boundary_nodes: usize,
    pub ambiguous_nodes: usize,
    pub feedforward_edges: usize,
    pub recurrent_edges: usize,
    pub boundary_edges: usize,
    pub transitions: usize,
    pub max_iterations: u64,
}

impl GraphSummary {
    /// Computes summary counts from a [`DataflowGraph`].
    pub fn from_graph(graph: &DataflowGraph) -> Self {
        let mut summary = Self {
            transitions: graph.transitions.len(),
            ..Self::default()
        };
        for node in &graph.nodes {
            match node.flow {
                DataflowKind::Feedforward => summary.feedforward_nodes += 1,
                DataflowKind::Recurrent => summary.recurrent_nodes += 1,
                DataflowKind::Boundary => summary.boundary_nodes += 1,
                DataflowKind::Ambiguous => summary.ambiguous_nodes += 1,
            }
        }
        for edge in &graph.edges {
            match edge.kind {
                EdgeKind::Feedforward => summary.feedforward_edges += 1,
                EdgeKind::Recurrent => summary.recurrent_edges += 1,
                EdgeKind::Boundary => summary.boundary_edges += 1,
            }
        }
        summary.max_iterations = graph
            .sequence
            .iter()
            .map(|s| s.iteration)
            .max()
            .unwrap_or(0);
        summary
    }
}

/// Converts a monitor [`Trace`] into a [`DataflowGraph`] using
/// [`DataflowGraph::from_captured_spans`].
pub fn trace_to_dataflow_graph(trace: &Trace) -> DataflowGraph {
    let captured: Vec<CapturedSpan> = trace
        .spans
        .iter()
        .enumerate()
        .map(|(idx, s)| span_to_captured(s, idx as u64))
        .collect();
    DataflowGraph::from_captured_spans(&trace.id, &captured)
}

fn span_to_captured(span: &Span, sequence: u64) -> CapturedSpan {
    let mut attributes = BTreeMap::new();
    for (k, v) in &span.attributes {
        if let Some(s) = json_value_to_string(v) {
            attributes.insert(k.clone(), s);
        }
    }

    let otel_kind = attributes
        .get(ATTR_OTEL_KIND)
        .and_then(|v| OtelSpanKind::parse(v))
        .unwrap_or_else(|| LegacySpanCompat::otel_kind(&span.name));

    let parent_span_id = if span.parent_id.is_empty() {
        None
    } else {
        Some(span.parent_id.clone())
    };

    CapturedSpan {
        trace_id: span.trace_id.clone(),
        span_id: span.id.clone(),
        parent_span_id,
        parent_name: None,
        name: span.name.clone(),
        otel_kind,
        start_ms: span.start.max(0.0).round() as u64,
        sequence,
        duration_ms: span.duration.max(0.0),
        outcome: span.outcome.clone(),
        attributes,
    }
}

fn json_value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

/// Returns a realistic multi-iteration agent trace populated with
/// `spec_ai.dataflow.*` attributes so reviewers can inspect all three views
/// immediately without a running relay.
pub fn sample_agent_trace() -> Vec<Span> {
    let t0 = 1_700_000_000_000.0_f64;

    let mk = |id: &str,
              parent_id: &str,
              name: &str,
              offset_ms: f64,
              duration_ms: f64,
              attrs: &[(&str, &str)]|
     -> Span {
        let mut attributes = BTreeMap::new();
        for (k, v) in attrs {
            attributes.insert((*k).to_string(), Value::String((*v).to_string()));
        }
        Span {
            trace_id: SAMPLE_TRACE_ID.to_string(),
            id: id.to_string(),
            parent_id: parent_id.to_string(),
            name: name.to_string(),
            service: "spec-ai".to_string(),
            scope: "spec_ai_core::agent".to_string(),
            start: t0 + offset_ms,
            duration: duration_ms,
            outcome: "success".to_string(),
            attributes,
        }
    };

    vec![
        mk(
            "sp-01",
            "",
            "memory.recall",
            0.0,
            18.0,
            &[
                (ATTR_DATAFLOW_KIND, "feedforward"),
                (ATTR_OTEL_KIND, "internal"),
                (ATTR_DATAFLOW_READS, "DuckDB.messages,KnowledgeGraph"),
                (ATTR_DATAFLOW_EDGES, "feedforward:prompt.build"),
            ],
        ),
        mk(
            "sp-02",
            "sp-01",
            "prompt.build",
            20.0,
            12.0,
            &[
                (ATTR_DATAFLOW_KIND, "feedforward"),
                (ATTR_OTEL_KIND, "internal"),
                (ATTR_DATAFLOW_READS, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_EDGES, "feedforward:model.loop"),
            ],
        ),
        mk(
            "sp-03",
            "sp-02",
            "model.loop",
            35.0,
            145.0,
            &[
                (ATTR_DATAFLOW_KIND, "recurrent"),
                (ATTR_OTEL_KIND, "client"),
                (ATTR_DATAFLOW_READS, "ToolLoopTranscript,RunSafetyBudget"),
                (ATTR_DATAFLOW_WRITES, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_STATE, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_TRIGGER, "llm_tool_call"),
            ],
        ),
        mk(
            "sp-04",
            "sp-03",
            "policy.check",
            185.0,
            9.0,
            &[
                (ATTR_DATAFLOW_KIND, "feedforward"),
                (ATTR_OTEL_KIND, "internal"),
                (ATTR_DATAFLOW_READS, "RunSafetyBudget"),
                (ATTR_DATAFLOW_WRITES, "RunSafetyBudget"),
                (ATTR_DATAFLOW_STATE, "RunSafetyBudget"),
                (ATTR_DATAFLOW_TRIGGER, "policy_allow"),
                ("tool_name", "file_read"),
                ("decision", "allow"),
            ],
        ),
        mk(
            "sp-05",
            "sp-04",
            "tool.execute",
            198.0,
            42.0,
            &[
                (ATTR_DATAFLOW_KIND, "boundary"),
                (ATTR_OTEL_KIND, "client"),
                (ATTR_DATAFLOW_READS, "WorkspaceFS"),
                (ATTR_DATAFLOW_WRITES, "WorkspaceFS"),
                (ATTR_DATAFLOW_STATE, "WorkspaceFS"),
                (ATTR_DATAFLOW_TRIGGER, "tool_fs_read"),
                ("tool_name", "file_read"),
                ("result", "ok"),
            ],
        ),
        mk(
            "sp-06",
            "sp-05",
            "transcript.update",
            244.0,
            8.0,
            &[
                (ATTR_DATAFLOW_KIND, "recurrent"),
                (ATTR_OTEL_KIND, "internal"),
                (ATTR_DATAFLOW_READS, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_WRITES, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_STATE, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_TRIGGER, "append_tool_result"),
                (ATTR_DATAFLOW_EDGES, "recurrent:model.loop"),
            ],
        ),
        mk(
            "sp-07",
            "sp-06",
            "model.loop",
            258.0,
            122.0,
            &[
                (ATTR_DATAFLOW_KIND, "recurrent"),
                (ATTR_OTEL_KIND, "client"),
                (ATTR_DATAFLOW_READS, "ToolLoopTranscript,RunSafetyBudget"),
                (ATTR_DATAFLOW_WRITES, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_STATE, "ToolLoopTranscript"),
                (ATTR_DATAFLOW_TRIGGER, "llm_final_answer"),
                (ATTR_DATAFLOW_EDGES, "feedforward:graph.evaluate"),
            ],
        ),
        mk(
            "sp-08",
            "sp-07",
            "graph.evaluate",
            386.0,
            26.0,
            &[
                (ATTR_DATAFLOW_KIND, "feedforward"),
                (ATTR_OTEL_KIND, "internal"),
                (ATTR_DATAFLOW_READS, "KnowledgeGraph"),
                (ATTR_DATAFLOW_WRITES, "KnowledgeGraph"),
                (ATTR_DATAFLOW_STATE, "KnowledgeGraph"),
                (ATTR_DATAFLOW_TRIGGER, "graph_sync"),
                (ATTR_DATAFLOW_EDGES, "feedforward:cortex.reward"),
            ],
        ),
        mk(
            "sp-09",
            "sp-08",
            "cortex.reward",
            416.0,
            14.0,
            &[
                (ATTR_DATAFLOW_KIND, "feedforward"),
                (ATTR_OTEL_KIND, "internal"),
                (ATTR_DATAFLOW_WRITES, "CortexSNN"),
                (ATTR_DATAFLOW_STATE, "CortexSNN"),
                (ATTR_DATAFLOW_TRIGGER, "reward_signal"),
            ],
        ),
    ]
}

/// Renders the **Dataflow Diagram** (Structure view) as a self-contained themed SVG.
///
/// * Feedforward edges: left-to-right solid `theme.green`.
/// * Recurrent edges: curved dashed `theme.magenta` back-edges.
/// * Boundary edges: solid `theme.cyan`.
/// * Node shapes encode [`DataflowKind`] (rounded rect, double-ring pill, double-bordered badge,
///   or dashed muted rect).
pub fn render_dataflow_svg(
    graph: &DataflowGraph,
    selected_span: Option<&str>,
    theme: &Theme,
) -> String {
    if graph.nodes.is_empty() {
        return empty_svg(
            "Dataflow Diagram",
            "No spans in selected trace yet. Load a sample trace or wait for live spans.",
            theme,
        );
    }

    let bg = theme.bg_primary;
    let border = theme.border;
    let text = theme.fg_primary;
    let muted = theme.fg_secondary;
    let ff = theme.green;
    let rec = theme.magenta;
    let bnd = theme.cyan;
    let amb = theme.fg_muted;
    let amb_fill = theme.bg_secondary;

    let selected_node = resolve_selected_node(graph, selected_span);
    let node_first_span = first_span_by_node(graph);
    let layers = compute_topological_layers(graph);

    let max_layer = layers.values().copied().max().unwrap_or(0);
    let mut cols: Vec<Vec<&DataflowNode>> = vec![Vec::new(); max_layer + 1];
    for node in &graph.nodes {
        let layer = layers.get(&node.id).copied().unwrap_or(0);
        cols[layer].push(node);
    }
    let max_rows = cols.iter().map(Vec::len).max().unwrap_or(1);

    let node_w = 164.0_f64;
    let node_h = 56.0_f64;
    let col_gap = 78.0_f64;
    let row_gap = 46.0_f64;
    let pad_x = 36.0_f64;
    let header_h = 56.0_f64;
    let back_edge_count = graph
        .edges
        .iter()
        .filter(|e| e.from != e.to && e.kind == EdgeKind::Recurrent)
        .count();
    let pad_bottom = 68.0 + (back_edge_count.min(6) as f64) * 22.0;

    let width =
        (pad_x * 2.0 + (max_layer + 1) as f64 * node_w + max_layer as f64 * col_gap).max(680.0);
    let body_h = max_rows as f64 * node_h + max_rows.saturating_sub(1) as f64 * row_gap;
    let height = (header_h + 28.0 + body_h + pad_bottom).max(260.0);

    // Compute (x, y) top-left for each node.
    let mut pos: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
    for (col_idx, col_nodes) in cols.iter().enumerate() {
        let col_h =
            col_nodes.len() as f64 * node_h + col_nodes.len().saturating_sub(1) as f64 * row_gap;
        let y_start = header_h + 24.0 + (body_h - col_h) / 2.0;
        let x = pad_x + col_idx as f64 * (node_w + col_gap);
        for (row_idx, node) in col_nodes.iter().enumerate() {
            let y = y_start + row_idx as f64 * (node_h + row_gap);
            pos.insert(node.id.as_str(), (x, y));
        }
    }

    let mut out = String::with_capacity(8192);
    let _ = write!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width:.0} {height:.0}" width="100%" role="img" aria-label="Dataflow diagram for trace {trace_id}" style="display:block;background:{bg};border-radius:10px;border:1px solid {border}">"#,
        trace_id = xml_escape(&graph.trace_id),
    );

    // Arrowhead marker definitions.
    let _ = write!(
        out,
        r#"<defs>
<marker id="arrow-ff" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M 0 1 L 10 5 L 0 9 z" fill="{ff}"/></marker>
<marker id="arrow-rec" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M 0 1 L 10 5 L 0 9 z" fill="{rec}"/></marker>
<marker id="arrow-bnd" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M 0 1 L 10 5 L 0 9 z" fill="{bnd}"/></marker>
</defs>"#
    );

    // Header & Legend.
    let _ = write!(
        out,
        r#"<text x="18" y="24" fill="{text}" font-family="system-ui,sans-serif" font-size="13" font-weight="600">Structure — Dataflow Graph</text>"#
    );
    let _ = write!(
        out,
        r#"<g font-family="system-ui,sans-serif" font-size="11" fill="{muted}">
<line x1="18" y1="42" x2="42" y2="42" stroke="{ff}" stroke-width="2" marker-end="url(#arrow-ff)"/>
<text x="48" y="46">Feedforward</text>
<line x1="130" y1="42" x2="154" y2="42" stroke="{rec}" stroke-width="2" stroke-dasharray="6 4" marker-end="url(#arrow-rec)"/>
<text x="160" y="46">Recurrent / Back-edge</text>
<line x1="292" y1="42" x2="316" y2="42" stroke="{bnd}" stroke-width="2" marker-end="url(#arrow-bnd)"/>
<text x="322" y="46">Boundary</text>
<rect x="390" y="36" width="14" height="10" rx="2" fill="{amb_fill}" stroke="{amb}" stroke-dasharray="3 2"/>
<text x="410" y="46">Ambiguous</text>
</g>"#
    );

    // Render edges first (behind nodes).
    let mut back_edge_idx = 0usize;
    for edge in &graph.edges {
        let Some(&(x1, y1)) = pos.get(edge.from.as_str()) else {
            continue;
        };
        let Some(&(x2, y2)) = pos.get(edge.to.as_str()) else {
            continue;
        };
        render_dataflow_edge(
            &mut out,
            edge,
            (x1, y1),
            (x2, y2),
            node_w,
            node_h,
            height,
            &mut back_edge_idx,
            theme,
        );
    }

    // Render nodes.
    for node in &graph.nodes {
        let Some(&(x, y)) = pos.get(node.id.as_str()) else {
            continue;
        };
        let is_selected = selected_node.as_deref() == Some(node.id.as_str());
        let span_id = node_first_span
            .get(node.id.as_str())
            .copied()
            .unwrap_or(node.id.as_str());
        render_dataflow_node(
            &mut out,
            node,
            x,
            y,
            node_w,
            node_h,
            is_selected,
            span_id,
            theme,
        );
    }

    out.push_str("</svg>");
    out
}

#[allow(clippy::too_many_arguments)]
fn render_dataflow_edge(
    out: &mut String,
    edge: &DataflowEdge,
    from_pos: (f64, f64),
    to_pos: (f64, f64),
    node_w: f64,
    node_h: f64,
    svg_h: f64,
    back_edge_idx: &mut usize,
    theme: &Theme,
) {
    let bg = theme.bg_primary;
    let (stroke, dash, marker) = match edge.kind {
        EdgeKind::Feedforward => (theme.green, "", "url(#arrow-ff)"),
        EdgeKind::Recurrent => (
            theme.magenta,
            r#" stroke-dasharray="6 4""#,
            "url(#arrow-rec)",
        ),
        EdgeKind::Boundary => (theme.cyan, "", "url(#arrow-bnd)"),
    };

    let (x1, y1) = from_pos;
    let (x2, y2) = to_pos;

    let (path, label_x, label_y) = if edge.from == edge.to {
        // Self-loop above the node.
        let sx = x1 + node_w * 0.72;
        let ex = x1 + node_w * 0.28;
        let top = (y1 - 36.0).max(58.0);
        (
            format!("M {sx:.1} {y1:.1} C {sx:.1} {top:.1}, {ex:.1} {top:.1}, {ex:.1} {y1:.1}"),
            x1 + node_w * 0.5,
            top + 6.0,
        )
    } else if x2 <= x1 || edge.kind == EdgeKind::Recurrent {
        // Curved back-edge routed along the bottom arc so cycles stay visually distinct.
        let idx = *back_edge_idx;
        *back_edge_idx += 1;
        let sx = x1 + node_w * 0.5;
        let sy = y1 + node_h;
        let ex = x2 + node_w * 0.5;
        let ey = y2 + node_h;
        let sag = (sy.max(ey) + 30.0 + (idx % 6) as f64 * 22.0).min(svg_h - 14.0);
        // Cubic Bezier apex at t=0.5 is 0.25*sy + 0.75*sag (for sy==ey).
        let apex_y = 0.25 * sy.max(ey) + 0.75 * sag;
        (
            format!("M {sx:.1} {sy:.1} C {sx:.1} {sag:.1}, {ex:.1} {sag:.1}, {ex:.1} {ey:.1}"),
            (sx + ex) / 2.0,
            apex_y + 3.0,
        )
    } else {
        // Left-to-right forward cubic Bezier.
        let sx = x1 + node_w;
        let sy = y1 + node_h / 2.0;
        let ex = x2;
        let ey = y2 + node_h / 2.0;
        let mid_x = (sx + ex) / 2.0;
        (
            format!("M {sx:.1} {sy:.1} C {mid_x:.1} {sy:.1}, {mid_x:.1} {ey:.1}, {ex:.1} {ey:.1}"),
            mid_x,
            (sy + ey) / 2.0 - 6.0,
        )
    };

    let _ = write!(
        out,
        r#"<path d="{path}" fill="none" stroke="{stroke}" stroke-width="2"{dash} marker-end="{marker}" opacity="0.9"/>"#
    );

    let edge_label = if let Some(via) = &edge.via_state {
        if edge.count > 1 {
            format!("via:{via} ×{}", edge.count)
        } else {
            format!("via:{via}")
        }
    } else if edge.count > 1 {
        format!("×{}", edge.count)
    } else {
        String::new()
    };

    if !edge_label.is_empty() {
        let pill_w = (edge_label.len() as f64 * 6.2 + 10.0).max(24.0);
        let _ = write!(
            out,
            r#"<rect x="{:.1}" y="{:.1}" width="{pill_w:.1}" height="14" rx="4" fill="{bg}" opacity="0.88"/>"#,
            label_x - pill_w / 2.0,
            label_y - 10.5
        );
        let _ = write!(
            out,
            r#"<text x="{label_x:.1}" y="{label_y:.1}" text-anchor="middle" fill="{stroke}" font-family="ui-monospace,monospace" font-size="10">{}</text>"#,
            xml_escape(&edge_label)
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_dataflow_node(
    out: &mut String,
    node: &DataflowNode,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    is_selected: bool,
    span_id: &str,
    theme: &Theme,
) {
    let text = theme.fg_primary;
    let selected = theme.fg_primary;
    let (stroke, fill) = match node.flow {
        DataflowKind::Feedforward => (theme.green, theme.bg_tertiary),
        DataflowKind::Recurrent => (theme.magenta, theme.bg_tertiary),
        DataflowKind::Boundary => (theme.cyan, theme.bg_tertiary),
        DataflowKind::Ambiguous => (theme.fg_muted, theme.bg_secondary),
    };

    let body = format!("span_id={}", url_encode(span_id));
    let _ = write!(
        out,
        r#"<g data-post="/action/select-span" data-body="{}" data-node="{}" data-flow="{}" style="cursor:pointer">"#,
        xml_escape(&body),
        xml_escape(&node.id),
        node.flow.as_str(),
    );

    if is_selected {
        let _ = write!(
            out,
            r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="12" fill="none" stroke="{selected}" stroke-width="2.5" opacity="0.95"/>"#,
            x - 4.0,
            y - 4.0,
            w + 8.0,
            h + 8.0
        );
    }

    match node.flow {
        DataflowKind::Feedforward => {
            let _ = write!(
                out,
                r#"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="8" fill="{fill}" stroke="{stroke}" stroke-width="1.8"/>"#
            );
        },
        DataflowKind::Recurrent => {
            // Pill / double-ring shape for recurrent nodes.
            let _ = write!(
                out,
                r#"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="22" fill="{fill}" stroke="{stroke}" stroke-width="2"/>"#
            );
            let _ = write!(
                out,
                r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="18" fill="none" stroke="{stroke}" stroke-width="1" stroke-dasharray="4 3" opacity="0.8"/>"#,
                x + 4.0,
                y + 4.0,
                w - 8.0,
                h - 8.0
            );
        },
        DataflowKind::Boundary => {
            // Double-bordered badge with corner diamond accent for boundary nodes.
            let _ = write!(
                out,
                r#"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="6" fill="{fill}" stroke="{stroke}" stroke-width="2"/>"#
            );
            let _ = write!(
                out,
                r#"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="4" fill="none" stroke="{stroke}" stroke-width="1" opacity="0.75"/>"#,
                x + 4.0,
                y + 4.0,
                w - 8.0,
                h - 8.0
            );
        },
        DataflowKind::Ambiguous => {
            let _ = write!(
                out,
                r#"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="6" fill="{fill}" stroke="{stroke}" stroke-width="1.5" stroke-dasharray="4 3"/>"#
            );
        },
    }

    let label = truncate_label(&node.name, 20);
    let cx = x + w / 2.0;
    let _ = write!(
        out,
        r#"<text x="{cx:.1}" y="{:.1}" text-anchor="middle" fill="{text}" font-family="ui-monospace,monospace" font-size="11.5" font-weight="600">{}</text>"#,
        y + 24.0,
        xml_escape(&label)
    );

    let sub = format!(
        "{} · ×{} · {:.1}ms",
        node.flow.as_str(),
        node.invocation_count,
        node.total_duration_ms
    );
    let _ = write!(
        out,
        r#"<text x="{cx:.1}" y="{:.1}" text-anchor="middle" fill="{stroke}" font-family="system-ui,sans-serif" font-size="10">{}</text>"#,
        y + 42.0,
        xml_escape(&sub)
    );

    out.push_str("</g>");
}

/// Renders the **State-Transition Diagram** (Memory / Cyclic view) as a themed SVG.
///
/// Displays persistent state stores and directed transition arcs annotated with
/// triggers and cycle counts. Renders a clear empty-state panel if the trace is
/// purely acyclic.
pub fn render_state_transition_svg(
    graph: &DataflowGraph,
    selected_span: Option<&str>,
    theme: &Theme,
) -> String {
    let mut state_names: BTreeSet<String> = BTreeSet::new();
    for tr in &graph.transitions {
        if let Some(from) = &tr.from_state {
            state_names.insert(from.clone());
        }
        state_names.insert(tr.to_state.clone());
    }
    for node in &graph.nodes {
        if let Some(st) = &node.state {
            state_names.insert(st.clone());
        }
        for r in &node.reads {
            state_names.insert(r.clone());
        }
        for w in &node.writes {
            state_names.insert(w.clone());
        }
    }

    if state_names.is_empty() && graph.transitions.is_empty() {
        let has_recurrent = graph
            .nodes
            .iter()
            .any(|n| n.flow == DataflowKind::Recurrent)
            || graph.edges.iter().any(|e| e.kind == EdgeKind::Recurrent);
        let msg = if has_recurrent {
            "Recurrent flow detected — no named persistent state stores or transitions recorded."
        } else {
            "Purely acyclic trace — no persistent state stores or state transitions recorded."
        };
        return empty_svg("Memory — State-Transition Diagram", msg, theme);
    }

    let bg = theme.bg_primary;
    let surface = theme.bg_secondary;
    let node_fill = theme.bg_tertiary;
    let border = theme.border;
    let text = theme.fg_primary;
    let muted = theme.fg_secondary;
    let rec = theme.magenta;
    let bnd = theme.cyan;
    let selected = theme.fg_primary;

    let states: Vec<String> = state_names.into_iter().collect();
    let count = states.len().max(1);

    let (width, height, rx, ry) = if count >= 10 {
        let r = 331.0_f64.max(79.0 / (std::f64::consts::PI / count as f64).sin());
        let w = (2.0 * r + 152.0 + 96.0).ceil();
        let h = (2.0 * r + 42.0 + 132.0).ceil();
        (w, h, r, r)
    } else {
        let w = 760.0_f64;
        let h: f64 = if count <= 4 { 320.0 } else { 400.0 };
        (w, h, (w * 0.34).min(240.0), ((h - 110.0) * 0.42).max(70.0))
    };
    let center_x = width / 2.0;
    let center_y = (height + 36.0) / 2.0;

    let mut pos: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
    for (idx, st) in states.iter().enumerate() {
        if count == 1 {
            pos.insert(st.as_str(), (center_x, center_y));
        } else {
            let angle =
                -std::f64::consts::FRAC_PI_2 + (idx as f64 / count as f64) * std::f64::consts::TAU;
            let x = center_x + rx * angle.cos();
            let y = center_y + ry * angle.sin();
            pos.insert(st.as_str(), (x, y));
        }
    }

    // Aggregate transitions by (from, to, trigger) to display cycle counts cleanly.
    let mut agg_transitions: BTreeMap<(String, String, String), (u64, String, bool)> =
        BTreeMap::new();
    let mut state_to_span: BTreeMap<&str, &str> = BTreeMap::new();
    for tr in &graph.transitions {
        state_to_span
            .entry(tr.to_state.as_str())
            .or_insert(tr.span_id.as_str());
        let from = tr.from_state.clone().unwrap_or_else(|| tr.to_state.clone());
        let key = (from, tr.to_state.clone(), tr.trigger.clone());
        let matches_sel = selected_span == Some(tr.span_id.as_str());
        agg_transitions
            .entry(key)
            .and_modify(|(cnt, _, sel)| {
                *cnt += 1;
                *sel |= matches_sel;
            })
            .or_insert((1, tr.span_id.clone(), matches_sel));
    }
    // Also map read-only and writer-only state stores to their owning span so
    // every state pill participates in synchronized span selection.
    let node_spans = first_span_by_node(graph);
    for node in &graph.nodes {
        let Some(&sid) = node_spans.get(node.id.as_str()) else {
            continue;
        };
        if let Some(st) = &node.state {
            state_to_span.entry(st.as_str()).or_insert(sid);
        }
        for r in &node.reads {
            state_to_span.entry(r.as_str()).or_insert(sid);
        }
        for w in &node.writes {
            state_to_span.entry(w.as_str()).or_insert(sid);
        }
    }

    let mut out = String::with_capacity(8192);
    let _ = write!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width:.0} {height:.0}" width="100%" role="img" aria-label="State transition diagram for trace {trace_id}" style="display:block;background:{bg};border-radius:10px;border:1px solid {border}">"#,
        trace_id = xml_escape(&graph.trace_id),
    );
    let _ = write!(
        out,
        r#"<defs>
<marker id="st-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M 0 1 L 10 5 L 0 9 z" fill="{rec}"/></marker>
<marker id="st-arrow-sel" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M 0 1 L 10 5 L 0 9 z" fill="{selected}"/></marker>
</defs>"#
    );
    let _ = write!(
        out,
        r#"<text x="18" y="24" fill="{text}" font-family="system-ui,sans-serif" font-size="13" font-weight="600">Memory — Persistent State Transitions</text>"#
    );
    let _ = write!(
        out,
        r#"<text x="18" y="42" fill="{muted}" font-family="system-ui,sans-serif" font-size="11">{} persistent state stores · {} observed transitions</text>"#,
        states.len(),
        graph.transitions.len()
    );

    // Render transition arcs.
    let mut self_loop_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for ((from, to, trigger), (cnt, span_id, is_sel)) in &agg_transitions {
        let Some(&(x1, y1)) = pos.get(from.as_str()) else {
            continue;
        };
        let Some(&(x2, y2)) = pos.get(to.as_str()) else {
            continue;
        };
        let stroke = if *is_sel { selected } else { rec };
        let marker = if *is_sel {
            "url(#st-arrow-sel)"
        } else {
            "url(#st-arrow)"
        };
        let label = if *cnt > 1 {
            format!("{trigger} (×{cnt})")
        } else {
            trigger.clone()
        };

        let body = format!("span_id={}", url_encode(span_id));
        let _ = write!(
            out,
            r#"<g data-post="/action/select-span" data-body="{}" style="cursor:pointer">"#,
            xml_escape(&body)
        );

        if from == to {
            let loop_idx = self_loop_counts.entry(from.as_str()).or_insert(0);
            let idx = *loop_idx;
            *loop_idx += 1;
            let sx = x1 + 26.0;
            let sy = y1 - 20.0;
            let ex = x1 - 26.0;
            let ey = y1 - 20.0;
            let cy = (y1 - 62.0 - (idx as f64) * 18.0).max(56.0);
            if idx == 0 {
                let _ = write!(
                    out,
                    r#"<path d="M {sx:.1} {sy:.1} C {sx:.1} {cy:.1}, {ex:.1} {cy:.1}, {ex:.1} {ey:.1}" fill="none" stroke="{stroke}" stroke-width="1.8" stroke-dasharray="5 3" marker-end="{marker}"/>"#
                );
            }
            let text_label = truncate_label(&label, 24);
            let pill_w = (text_label.len() as f64 * 6.2 + 10.0).max(28.0);
            let ly = (sy - 30.0 - (idx as f64) * 16.0).max(60.0);
            let _ = write!(
                out,
                r#"<rect x="{:.1}" y="{:.1}" width="{pill_w:.1}" height="14" rx="4" fill="{bg}" opacity="0.9"/>"#,
                x1 - pill_w / 2.0,
                ly - 10.5
            );
            let _ = write!(
                out,
                r#"<text x="{x1:.1}" y="{ly:.1}" text-anchor="middle" fill="{stroke}" font-family="ui-monospace,monospace" font-size="10">{}</text>"#,
                xml_escape(&text_label)
            );
        } else {
            // Pull control point slightly toward the center for clean separation.
            let mx = (x1 + x2) / 2.0;
            let my = (y1 + y2) / 2.0;
            let cpx = mx + (center_x - mx) * 0.25;
            let cpy = my + (center_y - my) * 0.25;
            // End the quadratic curve at the destination node border so the
            // arrowhead is not covered by the state pill rendered afterward.
            let (end_x, end_y) =
                rect_border_endpoint(cpx, cpy, x2, y2, 152.0 / 2.0 + 3.0, 42.0 / 2.0 + 3.0);
            let _ = write!(
                out,
                r#"<path d="M {x1:.1} {y1:.1} Q {cpx:.1} {cpy:.1}, {end_x:.1} {end_y:.1}" fill="none" stroke="{stroke}" stroke-width="1.8" marker-end="{marker}" opacity="0.9"/>"#
            );
            let lx = (x1 + 2.0 * cpx + end_x) / 4.0;
            let ly = (y1 + 2.0 * cpy + end_y) / 4.0 - 4.0;
            let text_label = truncate_label(&label, 24);
            let pill_w = (text_label.len() as f64 * 6.2 + 10.0).max(28.0);
            let _ = write!(
                out,
                r#"<rect x="{:.1}" y="{:.1}" width="{pill_w:.1}" height="14" rx="4" fill="{bg}" opacity="0.9"/>"#,
                lx - pill_w / 2.0,
                ly - 10.5
            );
            let _ = write!(
                out,
                r#"<text x="{lx:.1}" y="{ly:.1}" text-anchor="middle" fill="{stroke}" font-family="ui-monospace,monospace" font-size="10">{}</text>"#,
                xml_escape(&text_label)
            );
        }

        out.push_str("</g>");
    }

    // Render state nodes.
    let node_w = 152.0_f64;
    let node_h = 42.0_f64;
    for st in &states {
        let Some(&(cx, cy)) = pos.get(st.as_str()) else {
            continue;
        };
        let x = cx - node_w / 2.0;
        let y = cy - node_h / 2.0;

        let is_selected = selected_span
            .and_then(|sid| {
                graph
                    .transitions
                    .iter()
                    .find(|t| t.span_id == sid)
                    .map(|t| t.to_state.as_str() == st.as_str())
            })
            .unwrap_or(false);

        let touch_count = graph
            .transitions
            .iter()
            .filter(|t| t.to_state == *st)
            .count();

        if let Some(sid) = state_to_span.get(st.as_str()) {
            let body = format!("span_id={}", url_encode(sid));
            let _ = write!(
                out,
                r#"<g data-post="/action/select-span" data-body="{}" data-state="{}" style="cursor:pointer">"#,
                xml_escape(&body),
                xml_escape(st)
            );
        } else {
            let _ = write!(out, r#"<g data-state="{}">"#, xml_escape(st));
        }

        let node_border = if is_selected {
            selected
        } else if touch_count > 0 {
            rec
        } else {
            bnd
        };
        let fill = if touch_count > 0 { node_fill } else { surface };

        let _ = write!(
            out,
            r#"<rect x="{x:.1}" y="{y:.1}" width="{node_w:.1}" height="{node_h:.1}" rx="20" fill="{fill}" stroke="{node_border}" stroke-width="2"/>"#
        );
        let _ = write!(
            out,
            r#"<text x="{cx:.1}" y="{:.1}" text-anchor="middle" fill="{text}" font-family="ui-monospace,monospace" font-size="11" font-weight="600">{}</text>"#,
            cy - 1.0,
            xml_escape(&truncate_label(st, 20))
        );
        let sub = if touch_count > 0 {
            format!("{touch_count} transition(s)")
        } else {
            "read-only store".to_string()
        };
        let _ = write!(
            out,
            r#"<text x="{cx:.1}" y="{:.1}" text-anchor="middle" fill="{muted}" font-family="system-ui,sans-serif" font-size="9.5">{sub}</text>"#,
            cy + 13.0
        );
        out.push_str("</g>");
    }

    out.push_str("</svg>");
    out
}

/// Renders the **Temporal Settling Sequence Diagram** (Timing view) as a themed SVG.
///
/// Shows one horizontal swimlane per component along trace time, distinguishing
/// fixed-step feedforward spans from multi-iteration recurrent spans with
/// iteration badges (`#1`, `#2`, ...) and settled/unsettled status.
pub fn render_settling_sequence_svg(
    graph: &DataflowGraph,
    selected_span: Option<&str>,
    theme: &Theme,
) -> String {
    if graph.sequence.is_empty() {
        return empty_svg(
            "Timing — Temporal Settling Sequence",
            "No sequence steps recorded in this trace.",
            theme,
        );
    }

    let bg = theme.bg_primary;
    let surface = theme.bg_secondary;
    let border = theme.border;
    let text = theme.fg_primary;
    let muted = theme.fg_secondary;
    let ff = theme.green;
    let rec = theme.magenta;
    let bnd = theme.cyan;

    // Preserve first-appearance order for swimlanes.
    let mut lanes: Vec<String> = Vec::new();
    let mut lane_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut lane_max_iter: BTreeMap<String, u64> = BTreeMap::new();
    let mut lane_flow: BTreeMap<String, DataflowKind> = BTreeMap::new();
    let mut lane_settled: BTreeMap<String, bool> = BTreeMap::new();

    for step in &graph.sequence {
        if !lane_index.contains_key(&step.node) {
            lane_index.insert(step.node.clone(), lanes.len());
            lanes.push(step.node.clone());
        }
        lane_max_iter
            .entry(step.node.clone())
            .and_modify(|m| *m = (*m).max(step.iteration))
            .or_insert(step.iteration);
        lane_flow.entry(step.node.clone()).or_insert(step.flow);
        if step.settled {
            lane_settled.insert(step.node.clone(), true);
        }
    }

    let min_start = graph
        .sequence
        .iter()
        .map(|s| s.start_ms as f64)
        .fold(f64::INFINITY, f64::min);
    let max_end = graph
        .sequence
        .iter()
        .map(|s| s.start_ms as f64 + s.duration_ms.max(1.0))
        .fold(f64::NEG_INFINITY, f64::max);
    let total_ms = (max_end - min_start).max(1.0);

    let width = 780.0_f64;
    let label_w = 165.0_f64;
    let status_w = 128.0_f64;
    let chart_x = label_w + 12.0;
    let chart_w = width - chart_x - status_w - 16.0;
    let header_h = 64.0_f64;
    let row_h = 34.0_f64;
    let height = header_h + lanes.len() as f64 * row_h + 24.0;

    let mut out = String::with_capacity(8192);
    let _ = write!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width:.0} {height:.0}" width="100%" role="img" aria-label="Temporal settling sequence diagram for trace {trace_id}" style="display:block;background:{bg};border-radius:10px;border:1px solid {border}">"#,
        trace_id = xml_escape(&graph.trace_id),
    );

    let _ = write!(
        out,
        r#"<text x="18" y="24" fill="{text}" font-family="system-ui,sans-serif" font-size="13" font-weight="600">Timing — Temporal Settling Sequence</text>"#
    );
    let _ = write!(
        out,
        r#"<text x="18" y="42" fill="{muted}" font-family="system-ui,sans-serif" font-size="11">Total span: {:.1}ms · {} steps · {} swimlanes</text>"#,
        total_ms,
        graph.sequence.len(),
        lanes.len()
    );

    // Time grid ticks (0%, 25%, 50%, 75%, 100%).
    for tick in 0..=4 {
        let frac = tick as f64 / 4.0;
        let gx = chart_x + frac * chart_w;
        let ms = frac * total_ms;
        let _ = write!(
            out,
            r#"<line x1="{gx:.1}" y1="{:.1}" x2="{gx:.1}" y2="{:.1}" stroke="{border}" stroke-width="1" stroke-dasharray="2 3"/>"#,
            header_h - 6.0,
            height - 14.0
        );
        let _ = write!(
            out,
            r#"<text x="{gx:.1}" y="{:.1}" text-anchor="middle" fill="{muted}" font-family="ui-monospace,monospace" font-size="9.5">{ms:.0}ms</text>"#,
            header_h - 10.0
        );
    }

    // Swimlane rows & status badges.
    for (idx, lane) in lanes.iter().enumerate() {
        let y = header_h + idx as f64 * row_h;
        let cy = y + row_h / 2.0;
        let row_bg = if idx % 2 == 0 { surface } else { bg };
        let _ = write!(
            out,
            r#"<rect x="8" y="{y:.1}" width="{:.1}" height="{:.1}" rx="4" fill="{row_bg}" opacity="0.65"/>"#,
            width - 16.0,
            row_h - 2.0
        );
        let _ = write!(
            out,
            r#"<text x="16" y="{:.1}" fill="{text}" font-family="ui-monospace,monospace" font-size="11">{}</text>"#,
            cy + 4.0,
            xml_escape(&truncate_label(lane, 21))
        );

        let max_iter = lane_max_iter.get(lane).copied().unwrap_or(1);
        let flow = lane_flow
            .get(lane)
            .copied()
            .unwrap_or(DataflowKind::Ambiguous);
        let settled = lane_settled.get(lane).copied().unwrap_or(false);
        let (status_text, status_color) = if flow == DataflowKind::Recurrent {
            if settled {
                (format!("settled ({max_iter} iters)"), rec)
            } else {
                (format!("unsettled ({max_iter})"), rec)
            }
        } else if flow == DataflowKind::Boundary {
            ("boundary".to_string(), bnd)
        } else if flow == DataflowKind::Ambiguous {
            ("unclassified".to_string(), theme.fg_muted)
        } else {
            ("fixed-step".to_string(), ff)
        };
        let _ = write!(
            out,
            r#"<text x="{:.1}" y="{:.1}" text-anchor="end" fill="{status_color}" font-family="system-ui,sans-serif" font-size="10">{status_text}</text>"#,
            width - 16.0,
            cy + 3.5
        );
    }

    // Draw connecting feedback arcs between successive iterations of the same lane.
    let mut prev_bar_end: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
    for step in &graph.sequence {
        let Some(&idx) = lane_index.get(&step.node) else {
            continue;
        };
        let y = header_h + idx as f64 * row_h;
        let bx = chart_x + ((step.start_ms as f64 - min_start) / total_ms) * chart_w;
        let bw = ((step.duration_ms / total_ms) * chart_w).max(10.0);
        let by = y + 7.0;
        let bh = row_h - 16.0;

        if step.flow == DataflowKind::Recurrent {
            if let Some((px, py)) = prev_bar_end.get(step.node.as_str()).copied() {
                let mid_x = (px + bx) / 2.0;
                let arc_y = (py - 9.0).max(header_h);
                let _ = write!(
                    out,
                    r#"<path d="M {px:.1} {py:.1} Q {mid_x:.1} {arc_y:.1}, {bx:.1} {by:.1}" fill="none" stroke="{rec}" stroke-width="1.3" stroke-dasharray="3 2" opacity="0.85"/>"#
                );
            }
            prev_bar_end.insert(step.node.as_str(), (bx + bw, by));
        }

        render_sequence_bar(
            &mut out,
            step,
            bx,
            by,
            bw,
            bh,
            selected_span == Some(step.span_id.as_str()),
            theme,
        );
    }

    out.push_str("</svg>");
    out
}

#[allow(clippy::too_many_arguments)]
fn render_sequence_bar(
    out: &mut String,
    step: &SequenceStep,
    bx: f64,
    by: f64,
    bw: f64,
    bh: f64,
    is_selected: bool,
    theme: &Theme,
) {
    let color = match step.flow {
        DataflowKind::Feedforward => theme.green,
        DataflowKind::Recurrent => theme.magenta,
        DataflowKind::Boundary => theme.cyan,
        DataflowKind::Ambiguous => theme.fg_muted,
    };
    let bg = theme.bg_primary;
    let selected = theme.fg_primary;

    let body = format!("span_id={}", url_encode(&step.span_id));
    let _ = write!(
        out,
        r#"<g data-post="/action/select-span" data-body="{}" data-span="{}" style="cursor:pointer">"#,
        xml_escape(&body),
        xml_escape(&step.span_id)
    );

    let stroke = if is_selected { selected } else { color };
    let stroke_w = if is_selected { "2.2" } else { "1" };
    let _ = write!(
        out,
        r#"<rect x="{bx:.1}" y="{by:.1}" width="{bw:.1}" height="{bh:.1}" rx="4" fill="{color}" fill-opacity="0.82" stroke="{stroke}" stroke-width="{stroke_w}"/>"#
    );

    if step.flow == DataflowKind::Recurrent {
        let badge = format!("#{}", step.iteration);
        let tx = bx + bw / 2.0;
        let ty = by + bh / 2.0 + 3.5;
        let _ = write!(
            out,
            r#"<text x="{tx:.1}" y="{ty:.1}" text-anchor="middle" fill="{bg}" font-family="ui-monospace,monospace" font-size="9.5" font-weight="700">{badge}</text>"#
        );
    }

    out.push_str("</g>");
}

/// Intersects the ray from `(from_x, from_y)` toward box center `(cx, cy)` with
/// the axis-aligned rectangle `[cx - half_w, cx + half_w] × [cy - half_h, cy + half_h]`.
fn rect_border_endpoint(
    from_x: f64,
    from_y: f64,
    cx: f64,
    cy: f64,
    half_w: f64,
    half_h: f64,
) -> (f64, f64) {
    let dx = from_x - cx;
    let dy = from_y - cy;
    if dx.abs() < f64::EPSILON && dy.abs() < f64::EPSILON {
        return (cx, cy);
    }
    let tx = if dx.abs() > f64::EPSILON {
        half_w / dx.abs()
    } else {
        f64::INFINITY
    };
    let ty = if dy.abs() > f64::EPSILON {
        half_h / dy.abs()
    } else {
        f64::INFINITY
    };
    let t = tx.min(ty).min(1.0);
    (cx + dx * t, cy + dy * t)
}

fn empty_svg(title: &str, message: &str, theme: &Theme) -> String {
    let bg = theme.bg_primary;
    let border = theme.border;
    let text = theme.fg_primary;
    let muted = theme.fg_secondary;
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 680 120" width="100%" role="img" aria-label="{title}" style="display:block;background:{bg};border-radius:10px;border:1px solid {border}"><text x="18" y="28" fill="{text}" font-family="system-ui,sans-serif" font-size="13" font-weight="600">{title}</text><text x="18" y="64" fill="{muted}" font-family="system-ui,sans-serif" font-size="12">{message}</text></svg>"#,
        title = xml_escape(title),
        message = xml_escape(message),
    )
}

fn resolve_selected_node(graph: &DataflowGraph, selected_span: Option<&str>) -> Option<String> {
    let sel = selected_span?;
    if let Some(step) = graph.sequence.iter().find(|s| s.span_id == sel) {
        return Some(step.node.clone());
    }
    if graph.nodes.iter().any(|n| n.id == sel) {
        return Some(sel.to_string());
    }
    None
}

fn first_span_by_node(graph: &DataflowGraph) -> BTreeMap<&str, &str> {
    let mut map = BTreeMap::new();
    for step in &graph.sequence {
        map.entry(step.node.as_str())
            .or_insert(step.span_id.as_str());
    }
    map
}

/// Computes left-to-right topological layers using non-recurrent edges (breaking cycles safely).
fn compute_topological_layers(graph: &DataflowGraph) -> BTreeMap<String, usize> {
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for node in &graph.nodes {
        indegree.insert(node.id.clone(), 0);
        adj.entry(node.id.clone()).or_default();
    }

    // Use first-appearance sequence index as tie-breaker to orient forward edges.
    let mut first_order: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, step) in graph.sequence.iter().enumerate() {
        first_order.entry(step.node.as_str()).or_insert(i);
    }

    for edge in &graph.edges {
        if edge.from == edge.to {
            continue;
        }
        if !indegree.contains_key(&edge.from) || !indegree.contains_key(&edge.to) {
            continue;
        }
        // Only count forward-oriented edges for acyclic layering; recurrent back-edges
        // arch below/above without collapsing the topological spine.
        let from_ord = first_order.get(edge.from.as_str()).copied().unwrap_or(0);
        let to_ord = first_order.get(edge.to.as_str()).copied().unwrap_or(0);
        if edge.kind == EdgeKind::Recurrent && to_ord <= from_ord {
            continue;
        }
        let neighbors = adj.entry(edge.from.clone()).or_default();
        if !neighbors.contains(&edge.to) {
            neighbors.push(edge.to.clone());
            if let Some(deg) = indegree.get_mut(&edge.to) {
                *deg += 1;
            }
        }
    }

    let mut layer: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<String> = indegree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(k, _)| k.clone())
        .collect();

    while let Some(u) = queue.pop_front() {
        let u_layer = *layer.entry(u.clone()).or_insert(0);
        let Some(neighbors) = adj.get(&u) else {
            continue;
        };
        for v in neighbors {
            let next_layer = u_layer + 1;
            layer
                .entry(v.clone())
                .and_modify(|l| *l = (*l).max(next_layer))
                .or_insert(next_layer);
            let Some(deg) = indegree.get_mut(v) else {
                continue;
            };
            *deg = deg.saturating_sub(1);
            if *deg == 0 {
                queue.push_back(v.clone());
            }
        }
    }

    // Fallback for any nodes still unvisited due to residual cycles.
    for node in &graph.nodes {
        layer.entry(node.id.clone()).or_insert(0);
    }
    layer
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{truncated}…")
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::merge_traces;

    #[test]
    fn sample_trace_converts_to_dataflow_graph_preserving_classifications() {
        let spans = sample_agent_trace();
        let traces = merge_traces(&[], &spans);
        assert_eq!(traces.len(), 1);
        let graph = trace_to_dataflow_graph(&traces[0]);

        assert_eq!(graph.trace_id, SAMPLE_TRACE_ID);
        assert_eq!(graph.sequence.len(), 9);

        let summary = GraphSummary::from_graph(&graph);
        assert!(summary.feedforward_nodes >= 4);
        assert!(summary.recurrent_nodes >= 2);
        assert_eq!(summary.boundary_nodes, 1);
        assert!(summary.feedforward_edges >= 3);
        assert!(summary.recurrent_edges >= 2);
        assert!(summary.boundary_edges >= 1);
        assert!(summary.transitions >= 5);
        assert_eq!(summary.max_iterations, 2);

        let model_loop = graph.nodes.iter().find(|n| n.id == "model.loop").unwrap();
        assert_eq!(model_loop.flow, DataflowKind::Recurrent);
        assert_eq!(model_loop.invocation_count, 2);

        let tool_exec = graph.nodes.iter().find(|n| n.id == "tool.execute").unwrap();
        assert_eq!(tool_exec.flow, DataflowKind::Boundary);
        assert_eq!(tool_exec.otel_kind, OtelSpanKind::Client);
    }

    #[test]
    fn svg_renderers_emit_valid_markup_and_expected_visual_markers() {
        let spans = sample_agent_trace();
        let trace = merge_traces(&[], &spans).into_iter().next().unwrap();
        let graph = trace_to_dataflow_graph(&trace);

        let tokyo = Theme::tokyo_night();
        let df_svg = render_dataflow_svg(&graph, Some("sp-03"), &tokyo);
        assert!(df_svg.starts_with("<svg "));
        assert!(df_svg.ends_with("</svg>"));
        assert!(df_svg.contains("#9ece6a")); // Tokyo Night green (feedforward)
        assert!(df_svg.contains("#bb9af7")); // Tokyo Night magenta (recurrent)
        assert!(df_svg.contains(tokyo.cyan)); // Tokyo Night cyan (boundary)
        assert!(!df_svg.contains("#38bdf8"));
        assert!(!df_svg.contains("#f59e0b"));
        assert!(df_svg.contains(r#"stroke-dasharray="6 4""#));
        assert!(df_svg.contains("model.loop"));
        assert!(df_svg.contains("tool.execute"));

        let dracula = Theme::dracula();
        let dracula_svg = render_dataflow_svg(&graph, Some("sp-03"), &dracula);
        assert!(dracula_svg.contains("#50fa7b")); // Dracula green (feedforward)
        assert!(dracula_svg.contains("#ff79c6")); // Dracula magenta (recurrent)
        assert!(dracula_svg.contains(dracula.cyan)); // Dracula cyan (boundary)

        let st_svg = render_state_transition_svg(&graph, Some("sp-06"), &tokyo);
        assert!(st_svg.starts_with("<svg "));
        assert!(st_svg.ends_with("</svg>"));
        assert!(st_svg.contains("ToolLoopTranscript"));
        assert!(st_svg.contains("RunSafetyBudget"));
        assert!(st_svg.contains("WorkspaceFS"));
        assert!(st_svg.contains("append_tool_result"));
        assert!(st_svg.contains("#bb9af7"));

        let seq_svg = render_settling_sequence_svg(&graph, Some("sp-07"), &tokyo);
        assert!(seq_svg.starts_with("<svg "));
        assert!(seq_svg.ends_with("</svg>"));
        assert!(seq_svg.contains("#1"));
        assert!(seq_svg.contains("#2"));
        assert!(seq_svg.contains("settled (2 iters)"));
        assert!(seq_svg.contains("fixed-step"));
        assert!(seq_svg.contains("#9ece6a"));
        assert!(seq_svg.contains("#bb9af7"));
    }

    #[test]
    fn state_transition_svg_handles_purely_acyclic_trace() {
        let trace = Trace {
            id: "acyclic-1".to_string(),
            service: "spec-ai".to_string(),
            start: 100.0,
            end: 130.0,
            spans: vec![Span {
                trace_id: "acyclic-1".to_string(),
                id: "s1".to_string(),
                parent_id: String::new(),
                name: "policy.check".to_string(),
                service: "spec-ai".to_string(),
                scope: String::new(),
                start: 100.0,
                duration: 10.0,
                outcome: "success".to_string(),
                attributes: BTreeMap::new(),
            }],
        };
        let graph = trace_to_dataflow_graph(&trace);
        let st_svg = render_state_transition_svg(&graph, None, &Theme::tokyo_night());
        assert!(st_svg.starts_with("<svg "));
        assert!(st_svg.contains("Purely acyclic trace"));
    }

    #[test]
    fn state_transition_svg_distinguishes_recurrent_without_states() {
        let trace = Trace {
            id: "rec-no-state".to_string(),
            service: "spec-ai".to_string(),
            start: 100.0,
            end: 150.0,
            spans: vec![Span {
                trace_id: "rec-no-state".to_string(),
                id: "s1".to_string(),
                parent_id: String::new(),
                name: "agent.step".to_string(),
                service: "spec-ai".to_string(),
                scope: String::new(),
                start: 100.0,
                duration: 20.0,
                outcome: "ok".to_string(),
                attributes: BTreeMap::new(),
            }],
        };
        let graph = trace_to_dataflow_graph(&trace);
        let st_svg = render_state_transition_svg(&graph, None, &Theme::tokyo_night());
        assert!(!st_svg.contains("Purely acyclic trace"));
        assert!(st_svg.contains("Recurrent flow detected"));
    }

    #[test]
    fn settling_sequence_separates_repeated_feedforward_and_shows_unsettled_recurrent() {
        let trace = Trace {
            id: "seq-edge-cases".to_string(),
            service: "spec-ai".to_string(),
            start: 100.0,
            end: 200.0,
            spans: vec![
                Span {
                    trace_id: "seq-edge-cases".to_string(),
                    id: "ff-1".to_string(),
                    parent_id: String::new(),
                    name: "policy.check".to_string(),
                    service: "spec-ai".to_string(),
                    scope: String::new(),
                    start: 100.0,
                    duration: 5.0,
                    outcome: "ok".to_string(),
                    attributes: BTreeMap::new(),
                },
                Span {
                    trace_id: "seq-edge-cases".to_string(),
                    id: "ff-2".to_string(),
                    parent_id: String::new(),
                    name: "policy.check".to_string(),
                    service: "spec-ai".to_string(),
                    scope: String::new(),
                    start: 110.0,
                    duration: 5.0,
                    outcome: "ok".to_string(),
                    attributes: BTreeMap::new(),
                },
                Span {
                    trace_id: "seq-edge-cases".to_string(),
                    id: "rec-1".to_string(),
                    parent_id: String::new(),
                    name: "agent.loop".to_string(),
                    service: "spec-ai".to_string(),
                    scope: String::new(),
                    start: 120.0,
                    duration: 15.0,
                    outcome: "ok".to_string(),
                    attributes: BTreeMap::new(),
                },
                Span {
                    trace_id: "seq-edge-cases".to_string(),
                    id: "rec-2".to_string(),
                    parent_id: String::new(),
                    name: "agent.loop".to_string(),
                    service: "spec-ai".to_string(),
                    scope: String::new(),
                    start: 140.0,
                    duration: 20.0,
                    outcome: "error".to_string(),
                    attributes: BTreeMap::new(),
                },
            ],
        };
        let graph = trace_to_dataflow_graph(&trace);
        let seq_svg = render_settling_sequence_svg(&graph, None, &Theme::tokyo_night());
        assert!(seq_svg.contains("fixed-step"));
        assert!(seq_svg.contains("unsettled (2)"));
        assert!(!seq_svg.contains("settled (2 iters)"));
    }

    #[test]
    fn state_transition_selects_readonly_stores_scales_large_layouts_and_labels_ambiguous() {
        let mut spans = Vec::new();
        for idx in 0..10 {
            let mut attrs = BTreeMap::new();
            attrs.insert(
                "spec_ai.dataflow.reads".to_string(),
                Value::String(format!("Store{idx}")),
            );
            spans.push(Span {
                trace_id: "large-1".to_string(),
                id: format!("sp-{idx}"),
                parent_id: String::new(),
                name: format!("custom.unclassified.{idx}"),
                service: "spec-ai".to_string(),
                scope: String::new(),
                start: 100.0 + (idx as f64) * 5.0,
                duration: 4.0,
                outcome: "ok".to_string(),
                attributes: attrs,
            });
        }
        let trace = Trace {
            id: "large-1".to_string(),
            service: "spec-ai".to_string(),
            start: 100.0,
            end: 160.0,
            spans,
        };
        let graph = trace_to_dataflow_graph(&trace);
        let st_svg = render_state_transition_svg(&graph, None, &Theme::tokyo_night());
        // Expanded canvas for 10+ states and selectable read-only store.
        assert!(!st_svg.contains(r#"viewBox="0 0 760 400""#));
        assert!(st_svg.contains(
            r#"data-post="/action/select-span" data-body="span_id=sp-0" data-state="Store0""#
        ));

        let seq_svg = render_settling_sequence_svg(&graph, None, &Theme::tokyo_night());
        assert!(seq_svg.contains("unclassified"));
        assert!(!seq_svg.contains("fixed-step"));
    }
}
