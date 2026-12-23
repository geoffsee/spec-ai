use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Local};
use serde_json::Value;
use topcoat::{
    Result,
    context::Cx,
    view::{Unescaped, View, component, view},
};

use crate::{
    behavior::{BehaviorCapture, compare},
    dataflow::{
        GraphSummary, render_dataflow_svg, render_settling_sequence_svg,
        render_state_transition_svg, trace_to_dataflow_graph,
    },
    model::{Metric, Span, Trace, TraceViewMode, ViewerSnapshot},
    theme::Theme,
};

const STYLES: &str = r#"
:root{color-scheme:dark;}
*{box-sizing:border-box}
body{margin:0;background:var(--bg-primary);color:var(--fg-primary);font:14px/1.4 system-ui,sans-serif}
.app{min-height:100vh;display:grid;grid-template-rows:auto auto 1fr;gap:12px;padding:16px}
header{display:flex;align-items:center;justify-content:space-between;gap:12px}
h1{margin:0;font-size:18px}
.toolbar{display:flex;gap:8px;flex-wrap:wrap;align-items:center}
button,input[type=number],select{background:var(--bg-secondary);color:var(--fg-primary);border:1px solid var(--border);padding:6px 10px;border-radius:8px}
button,select{cursor:pointer}
button:disabled{opacity:.45;cursor:not-allowed}
button.active{background:var(--purple);color:var(--bg-primary);border-color:var(--purple)}
.grid{display:grid;grid-template-columns:260px 1fr;gap:12px;min-height:0}
.panel{background:var(--bg-secondary);border:1px solid var(--border);border-radius:12px;padding:12px;overflow:auto}
.trace{display:block;width:100%;text-align:left;margin:6px 0;padding:8px;border-radius:8px;border:1px solid var(--border);background:var(--bg-tertiary);color:var(--fg-primary)}
.trace.selected{border-color:var(--purple);background:var(--selection)}
.span-row{display:grid;grid-template-columns:180px 1fr 80px;align-items:center;gap:8px;width:100%;margin:4px 0;padding:3px 6px;border-radius:6px;border:1px solid transparent;background:transparent;color:inherit;font:inherit;text-align:left;cursor:pointer}
.span-row.selected{border-color:var(--purple);background:var(--bg-tertiary)}
.view-tabs{display:flex;gap:6px;flex-wrap:wrap;margin:10px 0}
.summary-badges{display:flex;gap:8px;flex-wrap:wrap;margin:8px 0 12px}
.badge-ff{border-color:var(--green);color:var(--green)}
.badge-rec{border-color:var(--magenta);color:var(--magenta)}
.badge-bnd{border-color:var(--cyan);color:var(--cyan)}
.svg-frame{margin:8px 0;overflow-x:auto}
.linked-grid{display:grid;gap:12px;margin-top:8px}
.span-pills{display:flex;gap:6px;flex-wrap:wrap;margin:8px 0}
.span-pill{font-family:ui-monospace,monospace;font-size:11px;padding:3px 8px;border-radius:999px;border:1px solid var(--border);background:var(--bg-tertiary);color:var(--fg-primary)}
.span-pill.active{background:var(--purple);color:var(--bg-primary);border-color:var(--purple)}
.inspector{background:var(--bg-tertiary);border:1px solid var(--border);border-radius:8px;padding:8px 10px;margin:8px 0;font-size:12px}
.bar-wrap{display:block;height:10px;background:var(--bg-tertiary);border-radius:6px;overflow:hidden}
.bar{display:block;height:100%;background:var(--purple)}
.metrics{display:grid;gap:8px}
.metric{display:grid;grid-template-columns:minmax(140px,1fr) minmax(100px,1fr) minmax(140px,auto);align-items:center;gap:8px;overflow-wrap:anywhere}
.logs{font-family:ui-monospace,monospace;font-size:12px}
.log{padding:4px 0;border-bottom:1px solid var(--border)}
.stat{display:flex;gap:16px;flex-wrap:wrap;margin-top:8px;color:var(--fg-secondary)}
.badge{padding:2px 6px;border-radius:6px;background:var(--bg-tertiary);border:1px solid var(--border);font-size:11px}
table{width:100%;border-collapse:collapse;font-size:12px;margin-top:8px}
th,td{text-align:left;padding:4px 6px;border-bottom:1px solid var(--border)}
pre{background:var(--bg-tertiary);padding:8px;border-radius:8px;overflow:auto;font-size:12px}
.muted{color:var(--fg-muted)}
.small{font-size:12px}
.ok{color:var(--green)}
.warn{color:var(--yellow)}
.err{color:var(--red)}
@media(max-width:800px){header{align-items:flex-start;flex-direction:column}.grid{grid-template-columns:180px minmax(0,1fr)}.metric{grid-template-columns:1fr}.span-row{grid-template-columns:100px 1fr 60px}}
@media(max-width:500px){.grid{grid-template-columns:1fr}}
"#;

const CLIENT_SCRIPT: &str = r#"
(() => {
  const root = document.getElementById('dashboard');
  function replaceDashboard(html) {
    const active = document.activeElement;
    let restore = null;
    if (active && root.contains(active)) {
      if (active.hasAttribute('data-post')) {
        restore = {
          kind: 'post',
          url: active.getAttribute('data-post'),
          body: active.getAttribute('data-body') || '',
        };
      } else if (active.hasAttribute('data-theme-select')) {
        restore = { kind: 'theme' };
      }
    }
    root.innerHTML = html;
    if (restore) {
      let target = null;
      if (restore.kind === 'theme') {
        target = root.querySelector('select[data-theme-select]');
      } else {
        for (const el of root.querySelectorAll('[data-post]')) {
          if (el.getAttribute('data-post') === restore.url && (el.getAttribute('data-body') || '') === restore.body) {
            target = el;
            break;
          }
        }
      }
      if (target && typeof target.focus === 'function') {
        target.focus({ preventScroll: true });
      }
    }
  }
  let es;
  function connect() {
    es = new EventSource('/stream');
    es.addEventListener('dashboard', (ev) => {
      const focused = document.activeElement;
      if (focused && (focused.tagName === 'INPUT' || focused.tagName === 'TEXTAREA' || focused.tagName === 'SELECT')) return;
      replaceDashboard(ev.data);
    });
    es.onerror = () => {
      const badge = document.getElementById('relay-badge');
      if (badge) { badge.textContent = 'bridge disconnected'; badge.className = 'badge warn'; }
    };
  }
  connect();

  document.addEventListener('click', async (ev) => {
    const btn = ev.target.closest('[data-post]');
    if (!btn) return;
    ev.preventDefault();
    const url = btn.getAttribute('data-post');
    const body = btn.getAttribute('data-body') || '';
    const res = await fetch(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body,
    });
    if (res.ok) {
      const html = await res.text();
      if (html) replaceDashboard(html);
    }
  });

  document.addEventListener('change', async (ev) => {
    const themeSelect = ev.target.closest('select[data-theme-select]');
    if (themeSelect) {
      const res = await fetch('/action/theme', {
        method: 'POST',
        headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
        body: 'theme=' + encodeURIComponent(themeSelect.value),
      });
      if (res.ok) {
        const html = await res.text();
        if (html) replaceDashboard(html);
      }
      return;
    }

    const input = ev.target.closest('input[type=file][data-upload-kind]');
    if (!input || !input.files || !input.files[0]) return;
    const fd = new FormData();
    fd.append('kind', input.getAttribute('data-upload-kind'));
    fd.append('file', input.files[0]);
    const res = await fetch('/action/behavior/upload', { method: 'POST', body: fd });
    const html = await res.text();
    if (html) root.innerHTML = html;
  });
})();
"#;

pub fn page_shell<'a>(cx: &'a Cx, snapshot: &ViewerSnapshot) -> impl View + use<'a> {
    let snap = snapshot.clone();
    view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8" />
                <meta name="viewport" content="width=device-width, initial-scale=1.0" />
                <title>"spec-ai Monitor"</title>
                <style>(Unescaped::new_unchecked(STYLES))</style>
            </head>
            <body>
                <div id="dashboard" class="app">
                    dashboard_panel(snap: snap)
                </div>
                <script>(Unescaped::new_unchecked(CLIENT_SCRIPT))</script>
            </body>
        </html>
    }
}

#[component]
async fn dashboard_panel(cx: &Cx, snap: ViewerSnapshot) -> Result<impl View> {
    Ok(dashboard_view(cx, &snap))
}

pub fn dashboard_view<'a>(cx: &'a Cx, snap: &ViewerSnapshot) -> impl View + use<'a> {
    let active_theme = Theme::by_name(&snap.theme).unwrap_or_else(Theme::tokyo_night);
    let theme_css_vars = active_theme.to_css_vars();
    let theme_options: Vec<(&'static str, bool)> = Theme::all()
        .into_iter()
        .map(|t| (t.name, t.name == active_theme.name))
        .collect();

    let traces_count = format!("{} traces", snap.traces.len());
    let logs_count = format!("{} logs", snap.logs.len());
    let metrics_count = format!("{} metric series", snap.metrics.len());

    let relay_class = if snap.status.connected {
        "badge ok"
    } else {
        "badge warn"
    };
    let relay_label = if snap.status.connected {
        "relay connected"
    } else {
        "waiting for relay"
    };

    let hb_badge = snap
        .status
        .heartbeat
        .as_ref()
        .map(|h| format!("{} forwarded · {} dropped", h.forwarded, h.dropped));

    let running_class = if snap.running { "badge ok" } else { "badge" };
    let running_label = if snap.running { "streaming" } else { "paused" };
    let pause_btn_label = if snap.running { "Pause" } else { "Resume" };

    let mut filter_buttons = vec!["all".to_string()];
    filter_buttons.extend(snap.services.iter().cloned());

    let filtered_traces: Vec<Trace> = if snap.service_filter == "all" {
        snap.traces.clone()
    } else {
        snap.traces
            .iter()
            .filter(|t| t.spans.iter().any(|s| s.service == snap.service_filter))
            .cloned()
            .collect()
    };

    let active_trace: Option<Trace> = snap
        .selected_trace
        .as_deref()
        .and_then(|id| filtered_traces.iter().find(|t| t.id == id).cloned())
        .or_else(|| filtered_traces.first().cloned());

    let filtered_metrics: Vec<Metric> = snap
        .metrics
        .iter()
        .filter(|m| snap.service_filter == "all" || m.service == snap.service_filter)
        .cloned()
        .collect();

    let filtered_logs: Vec<_> = snap
        .logs
        .iter()
        .filter(|l| snap.service_filter == "all" || l.service == snap.service_filter)
        .take(25)
        .cloned()
        .collect();

    let baseline = snap.baseline.clone();
    let candidate = snap.candidate.clone();
    let selected_tick = snap.selected_tick;
    let behavior_error = snap.behavior_error.clone();

    let waterfall_heading = match &active_trace {
        Some(t) => format!("Trace view — {}", t.service),
        None => "Trace view".to_string(),
    };
    let trace_view_mode = snap.trace_view;
    let selected_span_id = snap.selected_span_id.clone();

    let waterfall_rows = active_trace
        .as_ref()
        .map(|t| waterfall_items(t, selected_span_id.as_deref()))
        .unwrap_or_default();

    let graph_view_data = active_trace.as_ref().map(|t| {
        let graph = trace_to_dataflow_graph(t);
        let summary = GraphSummary::from_graph(&graph);
        let sel = selected_span_id.as_deref();
        let dataflow_svg = render_dataflow_svg(&graph, sel, &active_theme);
        let state_svg = render_state_transition_svg(&graph, sel, &active_theme);
        let sequence_svg = render_settling_sequence_svg(&graph, sel, &active_theme);
        let pills: Vec<(String, String, bool)> = graph
            .sequence
            .iter()
            .map(|step| {
                let is_sel = sel == Some(step.span_id.as_str());
                let label = if step.iteration > 1 {
                    format!("{} #{}", step.node, step.iteration)
                } else {
                    step.node.clone()
                };
                (step.span_id.clone(), label, is_sel)
            })
            .collect();
        let selected_info = sel
            .and_then(|sid| graph.sequence.iter().find(|s| s.span_id == sid))
            .map(|step| {
                let status = if step.settled { "settled" } else { "in-loop" };
                format!(
                    "Selected span: {} ({}) · flow={} · iter #{} ({}) · {:.2}ms",
                    step.node,
                    step.span_id,
                    step.flow.as_str(),
                    step.iteration,
                    status,
                    step.duration_ms
                )
            });
        (
            summary,
            dataflow_svg,
            state_svg,
            sequence_svg,
            pills,
            selected_info,
        )
    });

    let active_id = active_trace.as_ref().map(|t| t.id.clone());
    let agent_trace = active_trace.clone();
    let active_service_filter = snap.service_filter.clone();

    let view_tabs: Vec<(&'static str, &'static str, bool)> = vec![
        (
            "waterfall",
            "Waterfall",
            trace_view_mode == TraceViewMode::Waterfall,
        ),
        (
            "dataflow",
            "Dataflow",
            trace_view_mode == TraceViewMode::Dataflow,
        ),
        (
            "state",
            "State Machine",
            trace_view_mode == TraceViewMode::StateMachine,
        ),
        (
            "sequence",
            "Settling Sequence",
            trace_view_mode == TraceViewMode::Sequence,
        ),
        ("linked", "Linked", trace_view_mode == TraceViewMode::Linked),
    ];

    view! {
        <style>(Unescaped::new_unchecked(theme_css_vars))</style>
        <header>
            <div>
                <h1>"spec-ai Monitor"</h1>
                <div class="stat">
                    <span class="badge">(traces_count)</span>
                    <span class="badge">(logs_count)</span>
                    <span class="badge">(metrics_count)</span>
                    <span id="relay-badge" class=(relay_class)>(relay_label)</span>
                    if let Some(hb) = hb_badge {
                        <span class="badge">(hb)</span>
                    }
                    <span class=(running_class)>(running_label)</span>
                </div>
            </div>
            <div class="toolbar">
                for svc in filter_buttons {
                    let cls = if active_service_filter == svc { "active" } else { "" };
                    let body = format!("service={}", url_encode(&svc));
                    <button class=(cls) data-post="/action/filter" data-body=(body)>(svc)</button>
                }
                <select data-theme-select="" aria-label="Theme">
                    for (name, is_sel) in theme_options {
                        <option value=(name) selected=(is_sel)>(name)</option>
                    }
                </select>
                <button data-post="/action/trace/load-sample">"Load sample trace"</button>
                <button data-post="/action/pause">(pause_btn_label)</button>
                <button data-post="/action/clear">"Clear"</button>
            </div>
        </header>

        behavior_view(
            base: baseline,
            candidate: candidate,
            selected_tick: selected_tick,
            error: behavior_error,
        )

        <div class="grid">
            <div class="panel">
                <strong>"Traces"</strong>
                if filtered_traces.is_empty() {
                    <p class="muted">"Waiting for live spans."</p>
                }
                for trace in filtered_traces {
                    let is_sel = active_id.as_deref() == Some(trace.id.as_str());
                    let cls = if is_sel { "trace selected" } else { "trace" };
                    let meta = format!("{} spans · {:.2}ms", trace.spans.len(), (trace.end - trace.start).max(0.0));
                    let body = format!("trace_id={}", url_encode(&trace.id));
                    <button class=(cls) data-post="/action/select-trace" data-body=(body)>
                        <div>(trace.service)</div>
                        <div class="muted small">(meta)</div>
                    </button>
                }
            </div>

            <div class="panel">
                if let Some(trace) = agent_trace {
                    agent_turn_view(trace: trace)
                }
                <strong>(waterfall_heading)</strong>

                <div class="view-tabs" role="tablist" aria-label="Trace visualization views">
                    for (tab_key, tab_label, is_active) in view_tabs {
                        let cls = if is_active { "active" } else { "" };
                        let body = format!("view={tab_key}");
                        <button class=(cls) role="tab" data-post="/action/view" data-body=(body)>(tab_label)</button>
                    }
                </div>

                if let Some((summary, dataflow_svg, state_svg, sequence_svg, pills, selected_info)) = graph_view_data {
                    let ff_badge = format!("Feedforward: {} nodes · {} edges", summary.feedforward_nodes, summary.feedforward_edges);
                    let rec_badge = format!("Recurrent: {} nodes · {} edges", summary.recurrent_nodes, summary.recurrent_edges);
                    let bnd_badge = format!("Boundary: {} nodes · {} edges", summary.boundary_nodes, summary.boundary_edges);
                    let tr_badge = format!("State transitions: {}", summary.transitions);

                    <div class="summary-badges">
                        <span class="badge badge-ff">(ff_badge)</span>
                        <span class="badge badge-rec">(rec_badge)</span>
                        <span class="badge badge-bnd">(bnd_badge)</span>
                        <span class="badge">(tr_badge)</span>
                    </div>

                    if trace_view_mode == TraceViewMode::Waterfall {
                        for row in waterfall_rows {
                            let row_cls = if row.selected { "span-row selected" } else { "span-row" };
                            let body = format!("span_id={}", url_encode(&row.span_id));
                            <button type="button" class=(row_cls) data-post="/action/select-span" data-body=(body)>
                                <span class="small" title=(row.title) style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">(row.name)</span>
                                <span class="bar-wrap">
                                    <span class="bar" style=(row.bar_style)></span>
                                </span>
                                <span class="small muted" style="text-align:right">(row.duration_label)</span>
                            </button>
                        }
                    } else {
                        <div class="span-pills" aria-label="Synchronized span selector">
                            for (sid, label, is_sel) in pills {
                                let cls = if is_sel { "span-pill active" } else { "span-pill" };
                                let body = format!("span_id={}", url_encode(&sid));
                                <button class=(cls) data-post="/action/select-span" data-body=(body)>(label)</button>
                            }
                        </div>
                        if let Some(info) = selected_info {
                            <div class="inspector">(info)</div>
                        }
                        if trace_view_mode == TraceViewMode::Dataflow {
                            <div class="svg-frame">(Unescaped::new_unchecked(dataflow_svg))</div>
                        } else if trace_view_mode == TraceViewMode::StateMachine {
                            <div class="svg-frame">(Unescaped::new_unchecked(state_svg))</div>
                        } else if trace_view_mode == TraceViewMode::Sequence {
                            <div class="svg-frame">(Unescaped::new_unchecked(sequence_svg))</div>
                        } else {
                            <div class="linked-grid">
                                <div class="svg-frame">(Unescaped::new_unchecked(dataflow_svg))</div>
                                <div class="svg-frame">(Unescaped::new_unchecked(state_svg))</div>
                                <div class="svg-frame">(Unescaped::new_unchecked(sequence_svg))</div>
                            </div>
                        }
                    }
                } else {
                    <p class="muted small">"Select a trace or click \"Load sample trace\" to inspect Waterfall, Dataflow, State Machine, and Settling Sequence views."</p>
                }

                <div style="margin-top:16px">
                    <strong>"Metrics"</strong>
                    <div class="metrics">
                        for m in filtered_metrics {
                            let title = serde_json::to_string(&m.attributes).unwrap_or_default();
                            let sub = format!("{} · {}", m.service, m.kind);
                            let val_label = format_metric_value(&m);
                            <div class="metric" title=(title)>
                                <div class="small">(m.name)</div>
                                <div class="small muted">(sub)</div>
                                <div class="small" style="text-align:right">(val_label)</div>
                            </div>
                        }
                    </div>
                </div>

                <div style="margin-top:16px">
                    <strong>"Logs"</strong>
                    <div class="logs">
                        for l in filtered_logs {
                            let ts = format_time_ms(l.time);
                            let prefix = format!("{ts} {}", l.severity);
                            <div class="log">
                                <span class="muted">(prefix)</span>
                                " "
                                <span style="color:var(--purple)">(l.service)</span>
                                " "
                                (l.msg)
                            </div>
                        }
                    </div>
                </div>
            </div>
        </div>
    }
}

struct WaterfallRow {
    span_id: String,
    name: String,
    title: String,
    bar_style: String,
    duration_label: String,
    selected: bool,
}

fn waterfall_items(trace: &Trace, selected_span_id: Option<&str>) -> Vec<WaterfallRow> {
    let max_dur = (trace.end - trace.start).max(0.001);
    let first_start = trace.spans.first().map(|s| s.start).unwrap_or(trace.start);
    trace
        .spans
        .iter()
        .map(|s| {
            let left = (((s.start - first_start) / max_dur) * 100.0).clamp(0.0, 100.0);
            let width = ((s.duration / max_dur) * 100.0).max(2.0).min(100.0 - left);
            let color = match s.outcome.as_str() {
                "error" => "var(--red)",
                "cancelled" => "var(--yellow)",
                _ => "var(--purple)",
            };
            WaterfallRow {
                span_id: s.id.clone(),
                name: s.name.clone(),
                title: format!("{}: {}", s.service, s.name),
                bar_style: format!("margin-left:{left:.2}%;width:{width:.2}%;background:{color}"),
                duration_label: format!("{:.2}ms", s.duration),
                selected: selected_span_id == Some(s.id.as_str()),
            }
        })
        .collect()
}

fn find_tool_request<'a>(
    by_id: &BTreeMap<&'a str, &'a Span>,
    mut cur: Option<&'a Span>,
) -> Option<&'a Span> {
    let mut visited = BTreeSet::new();
    while let Some(s) = cur {
        if !visited.insert(s.id.as_str()) {
            break;
        }
        if s.name == "agent.tool.request" {
            return Some(s);
        }
        cur = by_id.get(s.parent_id.as_str()).copied();
    }
    None
}

fn agent_decision_items(trace: &Trace) -> Vec<String> {
    const RELEVANT: &[&str] = &[
        "agent.tool.request",
        "agent.tool.approval",
        "policy.check",
        "tool.execute",
        "agent.turn.outcome",
    ];
    let by_id: BTreeMap<&str, &Span> = trace.spans.iter().map(|s| (s.id.as_str(), s)).collect();

    trace
        .spans
        .iter()
        .filter(|s| RELEVANT.contains(&s.name.as_str()))
        .map(|s| {
            let parent = find_tool_request(&by_id, Some(s));
            let subject = attr_str(&s.attributes, "tool_name")
                .or_else(|| parent.and_then(|p| attr_str(&p.attributes, "tool_name")))
                .or_else(|| attr_str(&s.attributes, "policy_action"))
                .unwrap_or_else(|| "turn".to_string());
            let mut line = format!("{} · {}", s.name, subject);
            if let Some(p) = parent {
                let call_id = attr_str(&p.attributes, "tool_call_id").unwrap_or_default();
                line.push_str(&format!(" · call {call_id}"));
            }
            if let Some(run_id) = attr_str(&s.attributes, "run_id") {
                line.push_str(&format!(" · {run_id}"));
            }
            if let Some(result) = attr_str(&s.attributes, "result") {
                line.push_str(&format!(" · result: {result}"));
            }
            if let Some(decision) = attr_str(&s.attributes, "decision") {
                line.push_str(&format!(" · {decision}"));
            }
            if let Some(Value::Bool(approved)) = s.attributes.get("approved") {
                line.push_str(if *approved {
                    " · approved"
                } else {
                    " · denied"
                });
            }
            if let Some(fr) = attr_str(&s.attributes, "finish_reason") {
                line.push_str(&format!(" · {fr}"));
            }
            if let Some(Value::Bool(next)) = s.attributes.get("next_action_recommended") {
                line.push_str(if *next {
                    " · next action recommended"
                } else {
                    " · next action not recommended"
                });
            }
            line
        })
        .collect()
}

#[component]
async fn agent_turn_view(cx: &Cx, trace: Trace) -> Result<impl View> {
    let items = agent_decision_items(&trace);
    Ok(view! {
        if !items.is_empty() {
            <section style="margin-bottom:12px">
                <strong>"Agent decisions · selected trace"</strong>
                <ol>
                    for item in items {
                        <li>(item)</li>
                    }
                </ol>
            </section>
        }
    })
}

#[component]
async fn behavior_view(
    cx: &Cx,
    base: Option<BehaviorCapture>,
    candidate: Option<BehaviorCapture>,
    selected_tick: Option<i64>,
    error: Option<String>,
) -> Result<impl View> {
    let base = base.as_ref();
    let candidate = candidate.as_ref();
    let has_candidate = candidate.is_some();
    let error_msg = error;

    let details = candidate.map(|cand| {
        let diff = compare(base, cand);
        let tick = selected_tick
            .or(diff.divergence)
            .or(diff.mismatch)
            .or(diff.confidence_change)
            .or_else(|| diff.ticks.first().copied());
        let header_line = match base {
            Some(b) => format!(
                "{} · candidate {} · baseline {}",
                show_val(&cand.scenario),
                show_val(&cand.run_id),
                show_val(&b.run_id)
            ),
            None => format!(
                "{} · candidate {}",
                show_val(&cand.scenario),
                show_val(&cand.run_id)
            ),
        };
        let summary_line = {
            let mut s = format!(
                "First expectation mismatch: {}",
                opt_tick(diff.mismatch)
            );
            if base.is_some() {
                s.push_str(&format!(
                    " · First changed or missing prediction: {} · First confidence change: {}",
                    opt_tick(diff.divergence),
                    opt_tick(diff.confidence_change)
                ));
            }
            s
        };
        let warnings_summary = format!("Comparison conditions ({} warnings)", diff.warnings.len());
        let warnings = diff.warnings.clone();
        let config_lines: Vec<String> = diff
            .config
            .iter()
            .map(|d| {
                format!(
                    "{}: {} → {}",
                    d.path,
                    show_val(&d.baseline),
                    show_val(&d.candidate)
                )
            })
            .collect();

        let table_rows: Vec<(i64, bool, String, String, String, String, String, String, String)> =
            diff.ticks
                .iter()
                .map(|&i| {
                    let row = &diff.rows[&i];
                    let a = row.base.as_ref();
                    let b = row.candidate.as_ref();
                    let result = match b {
                        None => "missing tick",
                        Some(bt) if bt.expected.is_null() => "unlabeled",
                        Some(bt) if bt.observed.is_null() => "no prediction",
                        Some(bt) if bt.expected == bt.observed => "match",
                        Some(_) => "mismatch",
                    };
                    (
                        i,
                        tick == Some(i),
                        b.map(|t| show_val(&t.input))
                            .unwrap_or_else(|| "not recorded".to_string()),
                        b.map(|t| show_val(&t.expected))
                            .unwrap_or_else(|| "not recorded".to_string()),
                        a.map(|t| show_val(&t.observed))
                            .unwrap_or_else(|| "not recorded".to_string()),
                        b.map(|t| show_val(&t.observed))
                            .unwrap_or_else(|| "not recorded".to_string()),
                        b.map(|t| show_val(&t.confidence))
                            .unwrap_or_else(|| "not recorded".to_string()),
                        b.map(|t| show_val(&t.reward))
                            .unwrap_or_else(|| "not recorded".to_string()),
                        result.to_string(),
                    )
                })
                .collect();

        let evidence = tick.and_then(|t| {
            let row = diff.rows.get(&t)?;
            let ev = serde_json::json!({
                "baseline": row.base.as_ref().map(|r| r.evidence.clone()).unwrap_or_else(|| Value::String("not recorded".to_string())),
                "candidate": row.candidate.as_ref().map(|r| r.evidence.clone()).unwrap_or_else(|| Value::String("not recorded".to_string())),
            });
            let pretty = serde_json::to_string_pretty(&ev).unwrap_or_default();
            Some((t, pretty, row.candidate.is_some()))
        });

        (
            base.is_some(),
            header_line,
            summary_line,
            warnings_summary,
            warnings,
            config_lines,
            table_rows,
            evidence,
        )
    });

    Ok(view! {
        <section class="panel">
            <strong>"Behavior experiments"</strong>
            <div class="toolbar" style="margin-top:8px">
                <label class="small">
                    "Baseline "
                    <input type="file" accept=".json" data-upload-kind="baseline" />
                </label>
                <label class="small">
                    "Candidate "
                    <input type="file" accept=".json" data-upload-kind="candidate" />
                </label>
                <button disabled=(!has_candidate) data-post="/action/behavior/pin">"Pin current run as baseline"</button>
            </div>
            if let Some(err) = error_msg {
                <p role="alert" class="err">(err)</p>
            }
            if let Some((has_base, header_line, summary_line, warnings_summary, warnings, config_lines, table_rows, evidence)) = details {
                <p>(header_line)</p>
                <p class="small muted">(summary_line)</p>
                if has_base {
                    <details>
                        <summary>(warnings_summary)</summary>
                        for w in warnings {
                            <div class="small warn">(w)</div>
                        }
                        for c in config_lines {
                            <div class="small muted">(c)</div>
                        }
                    </details>
                }
                <div style="max-height:22rem;overflow:auto">
                    <table>
                        <thead>
                            <tr>
                                <th>"Tick"</th>
                                <th>"Input"</th>
                                <th>"Expected"</th>
                                <th>"Baseline"</th>
                                <th>"Observed"</th>
                                <th>"Confidence"</th>
                                <th>"Scheduled reward"</th>
                                <th>"Result"</th>
                            </tr>
                        </thead>
                        <tbody>
                            for (i, is_selected, input, expected, base_obs, obs, conf, reward, result) in table_rows {
                                let label = if is_selected { format!("▸ {i}") } else { i.to_string() };
                                let body = format!("tick={i}");
                                <tr>
                                    <td><button data-post="/action/behavior/select-tick" data-body=(body)>(label)</button></td>
                                    <td>(input)</td>
                                    <td>(expected)</td>
                                    <td>(base_obs)</td>
                                    <td>(obs)</td>
                                    <td>(conf)</td>
                                    <td>(reward)</td>
                                    <td>(result)</td>
                                </tr>
                            }
                        </tbody>
                    </table>
                </div>
                if let Some((tick_num, pretty, has_cand_row)) = evidence {
                    let ev_heading = format!("Evidence at tick {tick_num}");
                    let tick_str = tick_num.to_string();
                    <div style="margin-top:10px">
                        <strong>(ev_heading)</strong>
                        <pre>(pretty)</pre>
                        if has_cand_row {
                            <form method="get" action="/action/behavior/export" class="toolbar">
                                <input type="hidden" name="tick" value=(tick_str) />
                                <label class="small">
                                    "Confirmed expected class "
                                    <input type="number" name="expected" min="0" required=(true) />
                                </label>
                                <button type="submit">"Export regression prefix"</button>
                            </form>
                        }
                    </div>
                }
            } else {
                <p class="muted small">"Open an experiment capture or wait for a completed run in the configured capture directory."</p>
            }
        </section>
    })
}

fn show_val(v: &Value) -> String {
    match v {
        Value::Null => "not recorded".to_string(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn opt_tick(v: Option<i64>) -> String {
    v.map(|n| n.to_string())
        .unwrap_or_else(|| "none".to_string())
}

fn attr_str(attrs: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    attrs.get(key).and_then(|v| match v {
        Value::Null => None,
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    })
}

fn format_metric_value(m: &Metric) -> String {
    if let Some(val) = &m.value {
        let s = match val {
            Value::Number(n) => n
                .as_f64()
                .map(|f| format!("{f:.6}"))
                .unwrap_or_else(|| n.to_string()),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        if m.unit.is_empty() {
            s
        } else {
            format!("{s} {}", m.unit)
        }
    } else {
        let mut s = format!("count {}", m.count.unwrap_or(0));
        if let Some(sum) = m.sum {
            if m.unit.is_empty() {
                s.push_str(&format!(", sum {sum:.4}"));
            } else {
                s.push_str(&format!(", sum {sum:.4} {}", m.unit));
            }
        }
        s
    }
}

fn format_time_ms(ms: f64) -> String {
    let secs = (ms / 1000.0) as i64;
    let nsecs = ((ms % 1000.0).max(0.0) * 1_000_000.0) as u32;
    DateTime::from_timestamp(secs, nsecs)
        .map(|dt| dt.with_timezone(&Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "00:00:00".to_string())
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AppState;
    use topcoat::view::ViewExt;

    fn span_with_attrs(
        trace_id: &str,
        id: &str,
        parent_id: &str,
        name: &str,
        service: &str,
        attrs: &[(&str, Value)],
    ) -> Span {
        let mut attributes = BTreeMap::new();
        for (k, v) in attrs {
            attributes.insert((*k).to_string(), v.clone());
        }
        Span {
            trace_id: trace_id.to_string(),
            id: id.to_string(),
            parent_id: parent_id.to_string(),
            name: name.to_string(),
            service: service.to_string(),
            scope: String::new(),
            start: 100.0,
            duration: 12.5,
            outcome: "success".to_string(),
            attributes,
        }
    }

    #[test]
    fn agent_decisions_follow_parent_ids_and_break_cycles() {
        let trace = Trace {
            id: "t1".into(),
            service: "spec-ai".into(),
            start: 100.0,
            end: 200.0,
            spans: vec![
                span_with_attrs(
                    "t1",
                    "req-a",
                    "",
                    "agent.tool.request",
                    "spec-ai",
                    &[
                        ("tool_name", serde_json::json!("file_read")),
                        ("tool_call_id", serde_json::json!("call-1")),
                    ],
                ),
                span_with_attrs(
                    "t1",
                    "req-b",
                    "",
                    "agent.tool.request",
                    "spec-ai",
                    &[
                        ("tool_name", serde_json::json!("shell")),
                        ("tool_call_id", serde_json::json!("call-2")),
                    ],
                ),
                // Child of req-a even though it appears after req-b.
                span_with_attrs(
                    "t1",
                    "exec-a",
                    "req-a",
                    "tool.execute",
                    "spec-ai",
                    &[("result", serde_json::json!("ok"))],
                ),
                // Cyclic parent chain must terminate without looping.
                span_with_attrs(
                    "t1",
                    "cyc-1",
                    "cyc-2",
                    "policy.check",
                    "spec-ai",
                    &[("decision", serde_json::json!("allow"))],
                ),
                span_with_attrs("t1", "cyc-2", "cyc-1", "other", "spec-ai", &[]),
            ],
        };
        let items = agent_decision_items(&trace);
        assert_eq!(items.len(), 4);
        assert!(items[2].contains("tool.execute · file_read · call call-1 · result: ok"));
        assert!(items[3].contains("policy.check · turn · allow"));
    }

    #[tokio::test]
    async fn dashboard_escapes_html_and_filters_by_service() {
        let cx = Cx::default();
        let state = AppState::new("tcp://127.0.0.1:47111".into());
        state.ingest_spans(vec![
            span_with_attrs(
                "t1",
                "s1",
                "",
                "\"<script>alert(1)</script>",
                "svc-alpha",
                &[],
            ),
            span_with_attrs("t2", "s2", "", "beta-op", "svc-beta", &[]),
        ]);
        state.set_service_filter("svc-alpha".into());

        let html = dashboard_view(&cx, &state.snapshot())
            .single()
            .await
            .unwrap()
            .render(&cx);
        // Text node escapes `<` / `>`; attribute value escapes `"`.
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&quot;"));
        assert!(!html.contains("><script>alert(1)</script><"));
        assert!(html.contains("svc-alpha"));
        assert!(!html.contains("beta-op"));
    }
}
