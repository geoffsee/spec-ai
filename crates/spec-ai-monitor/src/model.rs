use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::behavior::BehaviorCapture;

pub const MAX_TRACES: usize = 200;
pub const MAX_SPANS_PER_TRACE: usize = 1000;
pub const MAX_LOGS: usize = 80;
pub const MAX_METRICS: usize = 200;
pub const HEARTBEAT_TIMEOUT_MS: u64 = 6000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Span {
    pub trace_id: String,
    pub id: String,
    pub parent_id: String,
    pub name: String,
    pub service: String,
    pub scope: String,
    pub start: f64,
    pub duration: f64,
    pub outcome: String,
    pub attributes: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Trace {
    pub id: String,
    pub service: String,
    pub start: f64,
    pub end: f64,
    pub spans: Vec<Span>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub id: String,
    pub time: f64,
    pub service: String,
    pub severity: String,
    pub msg: String,
    pub trace_id: String,
    pub attributes: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Metric {
    pub id: String,
    pub service: String,
    pub name: String,
    pub kind: String,
    pub unit: String,
    pub attributes: BTreeMap<String, serde_json::Value>,
    pub time: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temporality: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Heartbeat {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub forwarded: u64,
    #[serde(default)]
    pub rejected: u64,
    #[serde(default)]
    pub dropped: u64,
    #[serde(default)]
    pub uptime_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelayStatus {
    pub connected: bool,
    pub endpoint: String,
    pub heartbeat: Option<Heartbeat>,
    pub malformed: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ViewerEvent {
    Status(RelayStatus),
    Traces(Vec<Span>),
    Logs(Vec<LogEntry>),
    Metrics(Vec<Metric>),
    BehaviorCapture(Box<BehaviorCapture>),
}

#[derive(Debug, Clone)]
pub struct ViewerSnapshot {
    pub status: RelayStatus,
    pub running: bool,
    pub service_filter: String,
    pub selected_trace: Option<String>,
    pub traces: Vec<Trace>,
    pub logs: Vec<LogEntry>,
    pub metrics: Vec<Metric>,
    pub services: Vec<String>,
    pub baseline: Option<BehaviorCapture>,
    pub candidate: Option<BehaviorCapture>,
    pub selected_tick: Option<i64>,
    pub behavior_error: Option<String>,
}

struct InnerState {
    endpoint: String,
    heartbeat: Option<Heartbeat>,
    last_heartbeat_ms: u64,
    malformed: u64,
    running: bool,
    service_filter: String,
    selected_trace: Option<String>,
    traces: Vec<Trace>,
    logs: Vec<LogEntry>,
    metrics: Vec<Metric>,
    baseline: Option<BehaviorCapture>,
    candidate: Option<BehaviorCapture>,
    selected_tick: Option<i64>,
    behavior_error: Option<String>,
}

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Mutex<InnerState>>,
    html_tx: broadcast::Sender<()>,
    json_tx: broadcast::Sender<ViewerEvent>,
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AppState {
    pub fn new(endpoint: String) -> Self {
        let (html_tx, _) = broadcast::channel(64);
        let (json_tx, _) = broadcast::channel(256);
        Self {
            inner: Arc::new(Mutex::new(InnerState {
                endpoint,
                heartbeat: None,
                last_heartbeat_ms: 0,
                malformed: 0,
                running: true,
                service_filter: "all".to_string(),
                selected_trace: None,
                traces: Vec::new(),
                logs: Vec::new(),
                metrics: Vec::new(),
                baseline: None,
                candidate: None,
                selected_tick: None,
                behavior_error: None,
            })),
            html_tx,
            json_tx,
        }
    }

    pub fn subscribe_html(&self) -> broadcast::Receiver<()> {
        self.html_tx.subscribe()
    }

    pub fn subscribe_json(&self) -> broadcast::Receiver<ViewerEvent> {
        self.json_tx.subscribe()
    }

    fn notify_html(&self) {
        let _ = self.html_tx.send(());
    }

    pub fn status(&self) -> RelayStatus {
        let g = self.inner.lock().unwrap();
        Self::status_from(&g)
    }

    fn status_from(g: &InnerState) -> RelayStatus {
        let now = now_millis();
        RelayStatus {
            connected: g.last_heartbeat_ms > 0
                && now.saturating_sub(g.last_heartbeat_ms) < HEARTBEAT_TIMEOUT_MS,
            endpoint: g.endpoint.clone(),
            heartbeat: g.heartbeat.clone(),
            malformed: g.malformed,
        }
    }

    pub fn snapshot(&self) -> ViewerSnapshot {
        let g = self.inner.lock().unwrap();
        let mut services = BTreeSet::new();
        for trace in &g.traces {
            for span in &trace.spans {
                services.insert(span.service.clone());
            }
        }
        for log in &g.logs {
            services.insert(log.service.clone());
        }
        for metric in &g.metrics {
            services.insert(metric.service.clone());
        }
        ViewerSnapshot {
            status: Self::status_from(&g),
            running: g.running,
            service_filter: g.service_filter.clone(),
            selected_trace: g.selected_trace.clone(),
            traces: g.traces.clone(),
            logs: g.logs.clone(),
            metrics: g.metrics.clone(),
            services: services.into_iter().collect(),
            baseline: g.baseline.clone(),
            candidate: g.candidate.clone(),
            selected_tick: g.selected_tick,
            behavior_error: g.behavior_error.clone(),
        }
    }

    pub fn record_heartbeat(&self, hb: Heartbeat) {
        let status = {
            let mut g = self.inner.lock().unwrap();
            g.heartbeat = Some(hb);
            g.last_heartbeat_ms = now_millis();
            Self::status_from(&g)
        };
        let _ = self.json_tx.send(ViewerEvent::Status(status));
        self.notify_html();
    }

    pub fn tick_status(&self) {
        let status = self.status();
        let _ = self.json_tx.send(ViewerEvent::Status(status));
        self.notify_html();
    }

    pub fn record_malformed(&self) {
        let mut g = self.inner.lock().unwrap();
        g.malformed += 1;
    }

    pub fn ingest_spans(&self, spans: Vec<Span>) {
        if spans.is_empty() {
            return;
        }
        let running = {
            let mut g = self.inner.lock().unwrap();
            if !g.running {
                false
            } else {
                g.traces = merge_traces(&g.traces, &spans);
                true
            }
        };
        if running {
            let _ = self.json_tx.send(ViewerEvent::Traces(spans));
            self.notify_html();
        }
    }

    pub fn ingest_logs(&self, logs: Vec<LogEntry>) {
        if logs.is_empty() {
            return;
        }
        let running = {
            let mut g = self.inner.lock().unwrap();
            if !g.running {
                false
            } else {
                let mut next: Vec<LogEntry> = logs.iter().rev().cloned().collect();
                next.extend(g.logs.iter().cloned());
                next.truncate(MAX_LOGS);
                g.logs = next;
                true
            }
        };
        if running {
            let _ = self.json_tx.send(ViewerEvent::Logs(logs));
            self.notify_html();
        }
    }

    pub fn ingest_metrics(&self, metrics: Vec<Metric>) {
        if metrics.is_empty() {
            return;
        }
        let running = {
            let mut g = self.inner.lock().unwrap();
            if !g.running {
                false
            } else {
                g.metrics = merge_metrics(&g.metrics, &metrics);
                true
            }
        };
        if running {
            let _ = self.json_tx.send(ViewerEvent::Metrics(metrics));
            self.notify_html();
        }
    }

    pub fn ingest_behavior_capture(&self, capture: BehaviorCapture) {
        let running = {
            let mut g = self.inner.lock().unwrap();
            if !g.running {
                false
            } else {
                g.candidate = Some(capture.clone());
                g.selected_tick = None;
                g.behavior_error = None;
                true
            }
        };
        if running {
            let _ = self
                .json_tx
                .send(ViewerEvent::BehaviorCapture(Box::new(capture)));
            self.notify_html();
        }
    }

    pub fn latest_capture(&self) -> Option<BehaviorCapture> {
        self.inner.lock().unwrap().candidate.clone()
    }

    pub fn toggle_running(&self) {
        let mut g = self.inner.lock().unwrap();
        g.running = !g.running;
        drop(g);
        self.notify_html();
    }

    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.traces.clear();
        g.logs.clear();
        g.metrics.clear();
        g.selected_trace = None;
        g.service_filter = "all".to_string();
        drop(g);
        self.notify_html();
    }

    pub fn set_service_filter(&self, service: String) {
        let mut g = self.inner.lock().unwrap();
        g.service_filter = if service.is_empty() {
            "all".to_string()
        } else {
            service
        };
        drop(g);
        self.notify_html();
    }

    pub fn select_trace(&self, trace_id: String) {
        let mut g = self.inner.lock().unwrap();
        g.selected_trace = if trace_id.is_empty() {
            None
        } else {
            Some(trace_id)
        };
        drop(g);
        self.notify_html();
    }

    pub fn set_baseline(&self, capture: BehaviorCapture) {
        let mut g = self.inner.lock().unwrap();
        g.baseline = Some(capture);
        g.selected_tick = None;
        g.behavior_error = None;
        drop(g);
        self.notify_html();
    }

    pub fn set_candidate(&self, capture: BehaviorCapture) {
        let mut g = self.inner.lock().unwrap();
        g.candidate = Some(capture);
        g.selected_tick = None;
        g.behavior_error = None;
        drop(g);
        self.notify_html();
    }

    pub fn pin_candidate_as_baseline(&self) {
        let mut g = self.inner.lock().unwrap();
        if let Some(c) = g.candidate.clone() {
            g.baseline = Some(c);
            g.selected_tick = None;
            g.behavior_error = None;
        }
        drop(g);
        self.notify_html();
    }

    pub fn select_tick(&self, tick: Option<i64>) {
        let mut g = self.inner.lock().unwrap();
        g.selected_tick = tick;
        drop(g);
        self.notify_html();
    }

    pub fn set_behavior_error(&self, err: Option<String>) {
        let mut g = self.inner.lock().unwrap();
        g.behavior_error = err;
        drop(g);
        self.notify_html();
    }
}

pub fn merge_traces(previous: &[Trace], incoming: &[Span]) -> Vec<Trace> {
    let mut order: Vec<String> = previous.iter().rev().map(|t| t.id.clone()).collect();
    let mut by_id: BTreeMap<String, Trace> = previous
        .iter()
        .cloned()
        .map(|t| (t.id.clone(), t))
        .collect();

    for span in incoming {
        let mut span_map: BTreeMap<String, Span> = by_id
            .get(&span.trace_id)
            .map(|t| t.spans.iter().cloned().map(|s| (s.id.clone(), s)).collect())
            .unwrap_or_default();
        span_map.insert(span.id.clone(), span.clone());

        let mut sorted: Vec<Span> = span_map.into_values().collect();
        sorted.sort_by(|a, b| a.start.total_cmp(&b.start));
        if sorted.len() > MAX_SPANS_PER_TRACE {
            let drain = sorted.len() - MAX_SPANS_PER_TRACE;
            sorted.drain(0..drain);
        }

        let start = sorted.iter().map(|s| s.start).fold(f64::INFINITY, f64::min);
        let end = sorted
            .iter()
            .map(|s| s.start + s.duration)
            .fold(f64::NEG_INFINITY, f64::max);
        let service = sorted
            .first()
            .map(|s| s.service.clone())
            .unwrap_or_else(|| "unknown".to_string());

        order.retain(|id| id != &span.trace_id);
        order.push(span.trace_id.clone());
        by_id.insert(
            span.trace_id.clone(),
            Trace {
                id: span.trace_id.clone(),
                service,
                start,
                end,
                spans: sorted,
            },
        );
    }

    order
        .into_iter()
        .rev()
        .take(MAX_TRACES)
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

pub fn merge_metrics(previous: &[Metric], incoming: &[Metric]) -> Vec<Metric> {
    let mut order: Vec<String> = previous.iter().map(|m| m.id.clone()).collect();
    let mut by_id: BTreeMap<String, Metric> = previous
        .iter()
        .cloned()
        .map(|m| (m.id.clone(), m))
        .collect();

    for metric in incoming {
        order.retain(|id| id != &metric.id);
        order.push(metric.id.clone());
        by_id.insert(metric.id.clone(), metric.clone());
    }

    let start = order.len().saturating_sub(MAX_METRICS);
    order[start..]
        .iter()
        .filter_map(|id| by_id.remove(id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_span(trace_id: &str, id: &str, start: f64, duration: f64, svc: &str) -> Span {
        Span {
            trace_id: trace_id.to_string(),
            id: id.to_string(),
            parent_id: String::new(),
            name: format!("span-{id}"),
            service: svc.to_string(),
            scope: String::new(),
            start,
            duration,
            outcome: "success".to_string(),
            attributes: BTreeMap::new(),
        }
    }

    fn mk_metric(id: &str, svc: &str, val: f64) -> Metric {
        Metric {
            id: id.to_string(),
            service: svc.to_string(),
            name: id.to_string(),
            kind: "gauge".to_string(),
            unit: String::new(),
            attributes: BTreeMap::new(),
            time: 0.0,
            value: Some(serde_json::json!(val)),
            count: None,
            sum: None,
            min: None,
            max: None,
            temporality: None,
        }
    }

    #[test]
    fn merge_traces_sorts_dedups_and_bounds() {
        let s2 = mk_span("t1", "s2", 20.0, 5.0, "svc-a");
        let s1 = mk_span("t1", "s1", 10.0, 15.0, "svc-a");
        let traces = merge_traces(&[], &[s2, s1]);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].spans[0].id, "s1");
        assert_eq!(traces[0].spans[1].id, "s2");
        assert_eq!(traces[0].start, 10.0);
        assert_eq!(traces[0].end, 25.0);

        // Updating an existing span replaces it rather than duplicating.
        let s1_updated = mk_span("t1", "s1", 10.0, 30.0, "svc-a");
        let traces = merge_traces(&traces, &[s1_updated]);
        assert_eq!(traces[0].spans.len(), 2);
        assert_eq!(traces[0].end, 40.0);

        // Bounded to MAX_TRACES with most recent first.
        let many: Vec<Span> = (0..(MAX_TRACES + 25))
            .map(|i| mk_span(&format!("trace-{i}"), "s0", i as f64, 1.0, "svc"))
            .collect();
        let bounded = merge_traces(&[], &many);
        assert_eq!(bounded.len(), MAX_TRACES);
        assert_eq!(bounded[0].id, format!("trace-{}", MAX_TRACES + 24));
    }

    #[test]
    fn merge_metrics_dedups_and_bounds() {
        let initial = vec![mk_metric("m1", "a", 1.0), mk_metric("m2", "a", 2.0)];
        let updated = merge_metrics(&initial, &[mk_metric("m1", "a", 9.0)]);
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[1].id, "m1");
        assert_eq!(updated[1].value, Some(serde_json::json!(9.0)));

        let many: Vec<Metric> = (0..(MAX_METRICS + 10))
            .map(|i| mk_metric(&format!("m-{i}"), "a", i as f64))
            .collect();
        let bounded = merge_metrics(&[], &many);
        assert_eq!(bounded.len(), MAX_METRICS);
    }

    #[test]
    fn app_state_pause_clear_heartbeat_and_log_bounds() {
        let state = AppState::new("tcp://127.0.0.1:47111".to_string());
        assert!(!state.status().connected);

        state.record_heartbeat(Heartbeat {
            name: "relay".into(),
            forwarded: 5,
            rejected: 0,
            dropped: 0,
            uptime_ms: Some(100),
        });
        assert!(state.status().connected);

        state.ingest_spans(vec![mk_span("t1", "s1", 1.0, 2.0, "svc-a")]);
        state.ingest_metrics(vec![mk_metric("m1", "svc-b", 1.0)]);
        let logs: Vec<LogEntry> = (0..(MAX_LOGS + 15))
            .map(|i| LogEntry {
                id: format!("l-{i}"),
                time: i as f64,
                service: "svc-c".into(),
                severity: "INFO".into(),
                msg: format!("msg {i}"),
                trace_id: String::new(),
                attributes: BTreeMap::new(),
            })
            .collect();
        state.ingest_logs(logs);

        let snap = state.snapshot();
        assert_eq!(snap.traces.len(), 1);
        assert_eq!(snap.metrics.len(), 1);
        assert_eq!(snap.logs.len(), MAX_LOGS);
        assert_eq!(snap.services, vec!["svc-a", "svc-b", "svc-c"]);

        // Pausing drops new telemetry but keeps heartbeat updates live.
        state.toggle_running();
        assert!(!state.snapshot().running);
        state.ingest_spans(vec![mk_span("t2", "s2", 3.0, 1.0, "svc-d")]);
        assert_eq!(state.snapshot().traces.len(), 1);
        state.record_malformed();
        assert_eq!(state.status().malformed, 1);

        // Clear resets traces/logs/metrics/filter/selection.
        state.set_service_filter("svc-a".into());
        state.select_trace("t1".into());
        state.clear();
        let after = state.snapshot();
        assert!(after.traces.is_empty());
        assert!(after.logs.is_empty());
        assert!(after.metrics.is_empty());
        assert_eq!(after.service_filter, "all");
        assert!(after.selected_trace.is_none());
    }
}
