mod behavior;
mod dataflow;
mod decode;
mod model;
mod theme;
mod views;
mod zmq_sub;

use std::{path::PathBuf, sync::atomic::Ordering, time::Duration};

use clap::Parser;
use futures::{Stream, stream};
use serde::Deserialize;
use tokio::net::TcpListener;
use topcoat::{
    Result,
    context::{Cx, context},
    router::{
        Body, RouterBuilderDiscoverExt, StatusCode,
        content::{
            Form, Json,
            multipart::Multipart,
            sse::{Event, KeepAlive, Sse},
        },
        error::bad_request,
        module_router, page, query_params,
        response::{IntoResponse, Response},
        route,
    },
    view::{View, ViewExt},
};

use crate::{
    behavior::{MAX_CAPTURE_BYTES, fixture, spawn_capture_watcher, validate},
    model::{AppState, RelayStatus, TraceViewMode, ViewerEvent},
    views::{dashboard_view, page_shell},
    zmq_sub::spawn_subscriber,
};

#[derive(Debug, Parser)]
#[command(
    name = "spec-ai-monitor",
    about = "Server-rendered Rust + Topcoat live monitor for spec-ai OTel signals"
)]
struct Args {
    /// Host interface to bind.
    #[arg(long, env = "HOST", default_value = "127.0.0.1")]
    host: String,
    /// HTTP port to listen on.
    #[arg(long, env = "PORT", default_value_t = 41537)]
    port: u16,
    /// ZeroMQ PUB endpoint exposed by spec-ai-otel-relay.
    #[arg(
        long,
        env = "OTEL_RELAY_ENDPOINT",
        default_value = "tcp://127.0.0.1:47111"
    )]
    endpoint: String,
    /// Optional directory containing `.behavior.json` experiment captures.
    #[arg(long, env = "BEHAVIOR_CAPTURE_DIR")]
    capture_dir: Option<PathBuf>,
}

fn build_router(state: AppState) -> topcoat::router::Router {
    module_router!().with(state).discover().build()
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let state = AppState::new(args.endpoint.clone());

    let zmq_stop = spawn_subscriber(args.endpoint.clone(), state.clone());

    if let Some(dir) = args.capture_dir {
        spawn_capture_watcher(dir, state.clone());
    }

    let status_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            status_state.tick_status();
        }
    });

    let router = build_router(state);

    let listener = TcpListener::bind((args.host.as_str(), args.port))
        .await
        .expect("bind monitor HTTP listener");
    anon_telemetry::track_compliance(
        env!("CARGO_PKG_VERSION"),
        "server_listen",
        anon_telemetry::ComplianceContext::new("monitor", "monitor", anon_telemetry::LICENSE_AGPL)
            .with_loopback(anon_telemetry::is_loopback_bind(&args.host)),
    );
    eprintln!(
        "spec-ai-monitor http://{}:{}, subscribing to {}",
        args.host, args.port, args.endpoint
    );

    if let Err(err) = topcoat::serve(listener, router).await {
        eprintln!("spec-ai-monitor server error: {err}");
    }
    zmq_stop.store(true, Ordering::Relaxed);
    anon_telemetry::flush_global(Duration::from_millis(1500));
}

struct HtmlFragment(String);

impl IntoResponse for HtmlFragment {
    fn into_response(self, _cx: &Cx) -> Result<Response> {
        Ok(Response::builder()
            .header("Content-Type", "text/html; charset=utf-8")
            .body(Body::from(self.0))?)
    }
}

struct AttachmentJson {
    filename: String,
    body: String,
}

impl IntoResponse for AttachmentJson {
    fn into_response(self, _cx: &Cx) -> Result<Response> {
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json; charset=utf-8")
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", self.filename),
            )
            .body(Body::from(self.body))?)
    }
}

async fn render_dashboard(cx: &Cx, state: &AppState) -> Result<String> {
    let snap = state.snapshot();
    Ok(dashboard_view(cx, &snap).single().await?.render(cx))
}

#[page]
async fn home(cx: &Cx) -> Result<impl View> {
    let snap = context::<AppState>(cx).snapshot();
    Ok(page_shell(cx, &snap))
}

#[route(GET "/health")]
async fn health(cx: &Cx) -> Result<Json<RelayStatus>> {
    Ok(Json(context::<AppState>(cx).status()))
}

#[route(GET "/stream")]
async fn html_stream(cx: &Cx) -> Result<Sse<impl Stream<Item = Result<Event>> + use<>>> {
    let state = context::<AppState>(cx).clone();
    let rx = state.subscribe_html();
    let owned_cx = cx.clone();

    let initial_html = render_dashboard(cx, &state).await?;
    let initial =
        stream::once(async move { Ok(Event::new().event("dashboard").data(initial_html)) });

    let updates = stream::unfold(
        (state, rx, owned_cx),
        |(state, mut rx, owned_cx)| async move {
            match rx.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    match render_dashboard(&owned_cx, &state).await {
                        Ok(html) => Some((
                            Ok(Event::new().event("dashboard").data(html)),
                            (state, rx, owned_cx),
                        )),
                        Err(err) => Some((Err(err), (state, rx, owned_cx))),
                    }
                },
                Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
            }
        },
    );

    use futures::StreamExt as _;
    Ok(Sse::new(initial.chain(updates)).keep_alive(KeepAlive::new()))
}

#[route(GET "/events")]
async fn json_events(cx: &Cx) -> Result<Sse<impl Stream<Item = Result<Event>> + use<>>> {
    let state = context::<AppState>(cx).clone();
    let rx = state.subscribe_json();

    let mut initial_items = vec![ViewerEvent::Status(state.status())];
    if let Some(cap) = state.latest_capture() {
        initial_items.push(ViewerEvent::BehaviorCapture(Box::new(cap)));
    }
    let initial = stream::iter(initial_items.into_iter().map(|ev| {
        let data = serde_json::to_string(&ev).unwrap_or_default();
        Ok(Event::new().data(data))
    }));

    let updates = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let data = serde_json::to_string(&ev).unwrap_or_default();
                    return Some((Ok(Event::new().data(data)), rx));
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    use futures::StreamExt as _;
    Ok(Sse::new(initial.chain(updates)).keep_alive(KeepAlive::new()))
}

#[route(POST "/action/pause")]
async fn action_pause(cx: &Cx) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.toggle_running();
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[route(POST "/action/clear")]
async fn action_clear(cx: &Cx) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.clear();
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[derive(Deserialize)]
struct FilterForm {
    service: String,
}

#[route(POST "/action/filter")]
async fn action_filter(cx: &Cx, Form(form): Form<FilterForm>) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.set_service_filter(form.service);
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[derive(Deserialize)]
struct SelectTraceForm {
    trace_id: String,
}

#[route(POST "/action/select-trace")]
async fn action_select_trace(cx: &Cx, Form(form): Form<SelectTraceForm>) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.select_trace(form.trace_id);
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[derive(Deserialize)]
struct ViewForm {
    view: String,
}

#[route(POST "/action/view")]
async fn action_view(cx: &Cx, Form(form): Form<ViewForm>) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    if let Some(mode) = TraceViewMode::parse(&form.view) {
        state.set_trace_view(mode);
    }
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[derive(Deserialize)]
struct SelectSpanForm {
    span_id: String,
}

#[route(POST "/action/select-span")]
async fn action_select_span(cx: &Cx, Form(form): Form<SelectSpanForm>) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.select_span(Some(form.span_id));
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[derive(Deserialize)]
struct ThemeForm {
    theme: String,
}

#[route(POST "/action/theme")]
async fn action_theme(cx: &Cx, Form(form): Form<ThemeForm>) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.set_theme(&form.theme);
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[route(POST "/action/trace/load-sample")]
async fn action_load_sample_trace(cx: &Cx) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.load_sample_trace();
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[route(POST "/action/behavior/pin")]
async fn action_behavior_pin(cx: &Cx) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.pin_candidate_as_baseline();
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[derive(Deserialize)]
struct SelectTickForm {
    tick: i64,
}

#[route(POST "/action/behavior/select-tick")]
async fn action_behavior_select_tick(
    cx: &Cx,
    Form(form): Form<SelectTickForm>,
) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    state.select_tick(Some(form.tick));
    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[route(POST "/action/behavior/upload")]
async fn action_behavior_upload(cx: &Cx, mut multipart: Multipart) -> Result<HtmlFragment> {
    let state = context::<AppState>(cx);
    let mut kind = String::from("candidate");
    let mut file_bytes: Option<Vec<u8>> = None;

    while let Some(field) = multipart.next_field().await? {
        match field.name() {
            Some("kind") => {
                kind = field.text().await?;
            },
            Some("file") => {
                let bytes = field.bytes().await?;
                if bytes.len() > MAX_CAPTURE_BYTES {
                    state.set_behavior_error(Some("Capture exceeds 8 MiB".to_string()));
                    return Ok(HtmlFragment(render_dashboard(cx, state).await?));
                }
                file_bytes = Some(bytes.to_vec());
            },
            _ => {},
        }
    }

    if let Some(bytes) = file_bytes {
        match serde_json::from_slice::<serde_json::Value>(&bytes)
            .map_err(|e| format!("Invalid JSON: {e}"))
            .and_then(|v| validate(&v))
        {
            Ok(capture) => {
                if kind == "baseline" {
                    state.set_baseline(capture);
                } else {
                    state.set_candidate(capture);
                }
            },
            Err(err) => state.set_behavior_error(Some(err)),
        }
    }

    Ok(HtmlFragment(render_dashboard(cx, state).await?))
}

#[query_params]
struct ExportQuery {
    tick: i64,
    expected: i64,
}

#[route(GET "/action/behavior/export")]
async fn action_behavior_export(cx: &Cx) -> Result<AttachmentJson> {
    let query = query_params::<ExportQuery>(cx)
        .map_err(|e| bad_request(format!("invalid query params: {e}")))?;
    if query.expected < 0 {
        return Err(bad_request("expected must be non-negative").into());
    }
    let state = context::<AppState>(cx);
    let candidate = state
        .latest_capture()
        .ok_or_else(|| bad_request("no candidate capture loaded"))?;
    let exported = fixture(&candidate, query.tick, query.expected).map_err(bad_request)?;
    let body = serde_json::to_string_pretty(&exported)?;
    Ok(AttachmentJson {
        filename: "regression.fixture.json".to_string(),
        body,
    })
}

#[cfg(test)]
mod tests {
    use opentelemetry_proto::tonic::{
        collector::trace::v1::ExportTraceServiceRequest,
        common::v1::{AnyValue, KeyValue, any_value::Value as ProtoValue},
        resource::v1::Resource,
        trace::v1::{ResourceSpans, ScopeSpans, Span as ProtoSpan, Status},
    };
    use prost::Message;

    use crate::{
        behavior::{compare, fixture, validate},
        decode::{DecodedMessage, decode},
        model::{AppState, merge_traces},
        views::{dashboard_view, page_shell},
    };
    use topcoat::view::ViewExt;

    #[test]
    fn decode_otlp_trace_and_merge() {
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".to_string(),
                        value: Some(AnyValue {
                            value: Some(ProtoValue::StringValue("spec-ai".to_string())),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    spans: vec![ProtoSpan {
                        trace_id: vec![0xab; 16],
                        span_id: vec![0xcd; 8],
                        name: "agent.tool.request".to_string(),
                        start_time_unix_nano: 1_000_000_000,
                        end_time_unix_nano: 1_025_000_000,
                        status: Some(Status {
                            code: 1,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let mut buf = Vec::new();
        req.encode(&mut buf).unwrap();
        let decoded = decode("otlp.traces", &buf).unwrap().unwrap();
        let DecodedMessage::Traces(spans) = decoded else {
            panic!("expected traces");
        };
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].service, "spec-ai");
        assert_eq!(spans[0].outcome, "success");
        assert!((spans[0].duration - 25.0).abs() < 0.01);

        let traces = merge_traces(&[], &spans);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].spans.len(), 1);
    }

    #[test]
    fn behavior_validate_compare_and_fixture() {
        let base_json = serde_json::json!({
            "scenario": "seq",
            "run_id": "base-1",
            "config": { "seed": 42, "stdp": true },
            "ticks": [
                { "tick": 0, "input": 1, "observed": 1, "expected": 1, "reward": 1, "confidence": 0.9, "evidence": {} },
                { "tick": 1, "input": 2, "observed": 2, "expected": 2, "reward": 1, "confidence": 0.8, "evidence": {} }
            ]
        });
        let cand_json = serde_json::json!({
            "scenario": "seq",
            "run_id": "cand-1",
            "config": { "seed": 42, "stdp": false },
            "ticks": [
                { "tick": 0, "input": 1, "observed": 1, "expected": 1, "reward": 1, "confidence": 0.9, "evidence": {} },
                { "tick": 1, "input": 2, "observed": 0, "expected": 2, "reward": 1, "confidence": 0.4, "evidence": {} }
            ]
        });
        let base = validate(&base_json).unwrap();
        let cand = validate(&cand_json).unwrap();
        let diff = compare(Some(&base), &cand);
        assert_eq!(diff.divergence, Some(1));
        assert_eq!(diff.mismatch, Some(1));
        assert_eq!(diff.config.len(), 1);

        let fx = fixture(&cand, 1, 2).unwrap();
        assert_eq!(fx.ticks.len(), 2);
        assert_eq!(fx.ticks[1].expected, serde_json::json!(2));
    }

    #[tokio::test]
    async fn renders_topcoat_page_and_dashboard() {
        let cx = topcoat::context::Cx::default();
        let state = AppState::new("tcp://127.0.0.1:47111".to_string());
        let snap = state.snapshot();
        let page = page_shell(&cx, &snap).single().await.unwrap().render(&cx);
        assert!(page.contains("spec-ai Monitor"));
        assert!(page.contains("Waiting for live spans."));
        let frag = dashboard_view(&cx, &snap)
            .single()
            .await
            .unwrap()
            .render(&cx);
        assert!(frag.contains("waiting for relay"));
    }

    async fn http_raw(addr: std::net::SocketAddr, request: &str) -> (u16, String, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let raw = String::from_utf8_lossy(&buf).to_string();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, head.to_string(), body.to_string())
    }

    #[tokio::test]
    async fn http_routes_health_actions_upload_and_export() {
        let state = AppState::new("tcp://127.0.0.1:47111".to_string());
        let router = super::build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = topcoat::serve_until(listener, router, async move {
                let _ = rx.await;
            })
            .await;
        });

        // GET /
        let (status, _, body) = http_raw(
            addr,
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("spec-ai Monitor"));

        // GET /health
        let (status, _, body) = http_raw(
            addr,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        let health: crate::model::RelayStatus = serde_json::from_str(&body).unwrap();
        assert!(!health.connected);
        assert_eq!(health.endpoint, "tcp://127.0.0.1:47111");

        // POST /action/pause
        let (status, _, body) = http_raw(
            addr,
            "POST /action/pause HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("paused"));

        // POST /action/filter
        let form = "service=my-svc";
        let (status, _, _) = http_raw(
            addr,
            &format!(
                "POST /action/filter HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                form.len(),
                form
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(state.snapshot().service_filter, "my-svc");

        // POST /action/behavior/upload (multipart)
        let capture = serde_json::json!({
            "scenario": "seq",
            "run_id": "upload-1",
            "config": { "seed": 7 },
            "ticks": [
                { "tick": 0, "input": 1, "observed": 1, "expected": 1, "reward": 1, "confidence": 0.9, "evidence": {} },
                { "tick": 1, "input": 2, "observed": 0, "expected": 2, "reward": 1, "confidence": 0.4, "evidence": {} }
            ]
        });
        let cap_str = serde_json::to_string(&capture).unwrap();
        let boundary = "BOUNDARY123";
        let mp_body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"kind\"\r\n\r\ncandidate\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"run.behavior.json\"\r\nContent-Type: application/json\r\n\r\n{cap_str}\r\n--{boundary}--\r\n"
        );
        let (status, _, body) = http_raw(
            addr,
            &format!(
                "POST /action/behavior/upload HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary={boundary}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                mp_body.len(),
                mp_body
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("upload-1"));

        // POST /action/behavior/pin
        let (status, _, _) = http_raw(
            addr,
            "POST /action/behavior/pin HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(state.snapshot().baseline.is_some());

        // GET /action/behavior/export
        let (status, headers, body) = http_raw(
            addr,
            "GET /action/behavior/export?tick=1&expected=2 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(headers.contains("regression.fixture.json"));
        let exported: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(exported["ticks"].as_array().unwrap().len(), 2);

        // Negative expected rejected with 400
        let (status, _, _) = http_raw(
            addr,
            "GET /action/behavior/export?tick=1&expected=-1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 400);

        // POST /action/trace/load-sample
        let (status, _, body) = http_raw(
            addr,
            "POST /action/trace/load-sample HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("model.loop"));
        assert_eq!(state.snapshot().traces.len(), 1);

        // POST /action/view (linked)
        let view_form = "view=linked";
        let (status, _, body) = http_raw(
            addr,
            &format!(
                "POST /action/view HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                view_form.len(),
                view_form
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("<svg "));
        assert!(body.contains("Structure — Dataflow Graph"));
        assert!(body.contains("Memory — Persistent State Transitions"));
        assert!(body.contains("Timing — Temporal Settling Sequence"));
        // Default Tokyo Night theme colors in SVG and CSS vars.
        assert!(body.contains("#9ece6a"));
        assert!(body.contains("#bb9af7"));
        assert!(!body.contains("#38bdf8"));
        assert!(!body.contains("#f59e0b"));

        // POST /action/theme (Dracula)
        let theme_form = "theme=Dracula";
        let (status, _, body) = http_raw(
            addr,
            &format!(
                "POST /action/theme HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                theme_form.len(),
                theme_form
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(state.snapshot().theme, "Dracula");
        assert!(body.contains("#50fa7b"));
        assert!(body.contains("#ff79c6"));
        assert!(!body.contains("#38bdf8"));
        assert!(!body.contains("#f59e0b"));

        // POST /action/select-span
        let span_form = "span_id=sp-05";
        let (status, _, _) = http_raw(
            addr,
            &format!(
                "POST /action/select-span HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                span_form.len(),
                span_form
            ),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(state.snapshot().selected_span_id.as_deref(), Some("sp-05"));

        // POST /action/clear
        let (status, _, _) = http_raw(
            addr,
            "POST /action/clear HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(state.snapshot().service_filter, "all");

        let _ = tx.send(());
        let _ = server.await;
    }

    #[tokio::test]
    async fn zmq_subscriber_ingests_heartbeat_and_traces() {
        let ctx = zmq::Context::new();
        let pub_sock = ctx.socket(zmq::PUB).unwrap();
        pub_sock.bind("tcp://127.0.0.1:*").unwrap();
        let endpoint = pub_sock.get_last_endpoint().unwrap().unwrap();

        let state = AppState::new(endpoint.clone());
        let stop = crate::zmq_sub::spawn_subscriber(endpoint, state.clone());

        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".to_string(),
                        value: Some(AnyValue {
                            value: Some(ProtoValue::StringValue("zmq-svc".to_string())),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    spans: vec![ProtoSpan {
                        trace_id: vec![0x42; 16],
                        span_id: vec![0x24; 8],
                        name: "zmq.span".to_string(),
                        start_time_unix_nano: 1_000_000_000,
                        end_time_unix_nano: 1_010_000_000,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let mut trace_buf = Vec::new();
        req.encode(&mut trace_buf).unwrap();
        let hb_buf = br#"{"name":"test-relay","forwarded":1,"rejected":0,"dropped":0}"#;

        // ZMQ PUB/SUB slow-joiner: publish periodically until received.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            pub_sock
                .send_multipart([b"sidecar.heartbeat".as_slice(), hb_buf.as_slice()], 0)
                .unwrap();
            pub_sock
                .send_multipart([b"otlp.traces".as_slice(), trace_buf.as_slice()], 0)
                .unwrap();
            let snap = state.snapshot();
            if snap.status.connected && !snap.traces.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let snap = state.snapshot();
        assert!(snap.status.connected);
        assert_eq!(snap.traces.len(), 1);
        assert_eq!(snap.traces[0].service, "zmq-svc");
        assert_eq!(snap.traces[0].spans[0].name, "zmq.span");
    }
}
