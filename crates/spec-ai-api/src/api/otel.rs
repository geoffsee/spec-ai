//! HTTP trace-context extraction (API24) and request spans bridged to OpenTelemetry.

use axum::body::Body;
use axum::http::Request;
use axum::middleware::Next;
use axum::response::Response;
use spec_ai_otel::KeyValue;
use spec_ai_otel::instrument::record_counter;
use spec_ai_otel::propagation::{StringMapCarrier, extract_context, mark_span_parent};
use tracing::Instrument;

/// Records an auth-related counter (`auth.*`), bounded labels only.
pub fn record_auth(name: &'static str, outcome: &str) {
    record_counter(name, 1, &[KeyValue::new("outcome", outcome.to_string())]);
}

/// Records a mesh counter (`mesh.*`), bounded labels only.
pub fn record_mesh(name: &'static str, outcome: &str) {
    record_counter(name, 1, &[KeyValue::new("outcome", outcome.to_string())]);
}

/// Records a sync HTTP counter (`sync.http`), bounded labels only.
pub fn record_sync_http(op: &str, outcome: &str) {
    record_counter(
        "sync.http",
        1,
        &[
            KeyValue::new("op", op.to_string()),
            KeyValue::new("outcome", outcome.to_string()),
        ],
    );
}

/// Records a graph HTTP counter (`graph.http`), bounded labels only.
pub fn record_graph_http(op: &str, outcome: &str) {
    record_counter(
        "graph.http",
        1,
        &[
            KeyValue::new("op", op.to_string()),
            KeyValue::new("outcome", outcome.to_string()),
        ],
    );
}

/// Middleware that extracts W3C `traceparent` and attaches it before handlers run.
pub async fn trace_context_middleware(request: Request<Body>, next: Next) -> Response {
    let mut carrier = StringMapCarrier::default();
    for (name, value) in request.headers().iter() {
        if let Ok(v) = value.to_str() {
            carrier.0.insert(name.as_str().to_string(), v.to_string());
        }
    }
    let parent = extract_context(&carrier);
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    let span = tracing::info_span!(
        "http.server.request",
        http.method = %method,
        http.route = %path,
    );
    mark_span_parent(&span, &parent);

    next.run(request).instrument(span).await
}
