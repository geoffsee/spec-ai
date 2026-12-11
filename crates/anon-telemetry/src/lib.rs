//! Anonymous runtime & license-compliance telemetry client for Spec-AI (`g-telemetry` Rust SDK).
//!
//! Sends lightweight, non-PII lifecycle events (`runtime_start`, `server_listen`) to
//! `https://telemetry.spec-ai.cloud/v1/events`. Prompts, file paths, hostnames, API keys,
//! and model outputs are never collected.
//!
//! Users can opt out by setting `DO_NOT_TRACK=1` or `SPEC_AI_NO_TELEMETRY=1`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(feature = "tracing")]
mod tracing_layer;
#[cfg(feature = "tracing")]
pub use tracing_layer::TelemetryLayer;

pub const SPEC_AI_APP_ID: &str = "spec-ai";
pub const SPEC_AI_DEFAULT_ENDPOINT: &str = "https://telemetry.spec-ai.cloud/v1/events";
pub const LICENSE_AGPL: &str = "AGPL-3.0-only";
pub const LICENSE_SDK_EXCEPTION: &str = "Apache-2.0+AGPL-3.0-SDK-Exception";

static GLOBAL_CLIENT: OnceLock<Arc<TelemetryClient>> = OnceLock::new();

pub fn generate_uuid() -> String {
    Uuid::new_v4().to_string()
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TelemetryEvent {
    pub app_id: String,
    pub instance_id: String,
    pub app_version: String,
    pub client_version: String,
    pub platform: String,
    pub event_name: String,
    pub properties: HashMap<String, Value>,
    pub timestamp: u64,
}

enum WorkerMsg {
    Event(TelemetryEvent),
    Flush(mpsc::SyncSender<()>),
}

pub struct TelemetryClient {
    app_id: String,
    instance_id: String,
    app_version: String,
    client_version: String,
    platform: String,
    _endpoint: String,
    enabled: bool,
    sender: mpsc::Sender<WorkerMsg>,
}

fn env_truthy(name: &str) -> bool {
    env::var(name)
        .map(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

/// Sanitizes an `app_id` like `"spec-ai"` into `"SPEC_AI_NO_TELEMETRY"`.
pub fn opt_out_env_name(app_id: &str) -> String {
    let prefix: String = app_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{prefix}_NO_TELEMETRY")
}

fn is_test_harness_env() -> bool {
    env::var_os("NEXTEST_RUN_ID").is_some()
        || env::var_os("NEXTEST").is_some()
        || env::var_os("RUST_TEST_THREADS").is_some()
        || env::var_os("SPEC_AI_ASYNC_LOG_PROBE").is_some()
        || env::var_os("SPEC_AI_CONSOLE_PROBE").is_some()
}

pub fn should_enable_telemetry(app_id: &str) -> bool {
    if is_test_harness_env() {
        return false;
    }
    let dnt = env_truthy("DO_NOT_TRACK");
    let sanitized_opt_out = env_truthy(&opt_out_env_name(app_id));
    let raw_opt_out = env_truthy(&format!("{}_NO_TELEMETRY", app_id.to_uppercase()));
    !dnt && !sanitized_opt_out && !raw_opt_out
}

pub fn is_container_env() -> bool {
    env::var_os("KUBERNETES_SERVICE_HOST").is_some()
        || Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
}

/// Returns `true` if `host_or_endpoint` binds only to a loopback interface.
/// Accepts bare hosts (`"127.0.0.1"`, `"0.0.0.0"`, `"::1"`, `"localhost"`) or
/// URLs/endpoints (`"tcp://127.0.0.1:47111"`).
pub fn is_loopback_bind(host_or_endpoint: &str) -> bool {
    let stripped = host_or_endpoint
        .trim()
        .strip_prefix("tcp://")
        .or_else(|| host_or_endpoint.trim().strip_prefix("http://"))
        .or_else(|| host_or_endpoint.trim().strip_prefix("https://"))
        .unwrap_or(host_or_endpoint.trim());

    let host = if let Some(rest) = stripped.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if stripped.matches(':').count() == 1 {
        stripped.split(':').next().unwrap_or(stripped)
    } else {
        stripped
    };

    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

impl TelemetryClient {
    pub fn new_sync(app_id: &str, endpoint_url: &str, app_version: Option<&str>) -> Arc<Self> {
        let enabled = should_enable_telemetry(app_id);
        Self::new_with_enabled(app_id, endpoint_url, app_version, enabled)
    }

    pub async fn new(app_id: &str, endpoint_url: &str, app_version: Option<&str>) -> Arc<Self> {
        Self::new_sync(app_id, endpoint_url, app_version)
    }

    fn new_with_enabled(
        app_id: &str,
        endpoint_url: &str,
        app_version: Option<&str>,
        enabled: bool,
    ) -> Arc<Self> {
        let app_id = app_id.to_string();
        let endpoint = endpoint_url.to_string();
        let instance_id = if enabled {
            Self::get_or_create_instance_id(&app_id)
        } else {
            String::new()
        };
        let app_version = app_version.unwrap_or("unknown").to_string();
        let client_version = env!("CARGO_PKG_VERSION").to_string();
        let platform = env::consts::OS.to_string();

        let (tx, rx) = mpsc::channel::<WorkerMsg>();

        if enabled {
            Self::spawn_flush_thread(rx, endpoint.clone(), app_id.clone(), app_version.clone());
        } else {
            drop(rx);
        }

        Arc::new(Self {
            app_id,
            instance_id,
            app_version,
            client_version,
            platform,
            _endpoint: endpoint,
            enabled,
            sender: tx,
        })
    }

    fn spawn_flush_thread(
        rx: mpsc::Receiver<WorkerMsg>,
        endpoint: String,
        app_id: String,
        app_version: String,
    ) {
        let _ = thread::Builder::new()
            .name("spec-ai-g-telemetry".to_string())
            .spawn(move || Self::run_flush_worker(rx, &endpoint, &app_id, &app_version));
    }

    fn run_flush_worker(
        rx: mpsc::Receiver<WorkerMsg>,
        endpoint: &str,
        app_id: &str,
        app_version: &str,
    ) {
        let http_client = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(1500))
            .timeout(Duration::from_millis(2500))
            .user_agent(&format!("{app_id}/{app_version}"))
            .build();
        let mut buffer: Vec<TelemetryEvent> = Vec::new();
        let flush_interval = Duration::from_secs(5);
        let batch_size = 10usize;
        let mut first_batch = true;
        let mut last_flush = Instant::now();

        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(WorkerMsg::Event(event)) => {
                    buffer.push(event);
                    if first_batch || buffer.len() >= batch_size {
                        Self::flush_buffer(&http_client, endpoint, &mut buffer);
                        first_batch = false;
                        last_flush = Instant::now();
                    }
                },
                Ok(WorkerMsg::Flush(ack)) => {
                    Self::flush_if_nonempty(&http_client, endpoint, &mut buffer, &mut last_flush);
                    let _ = ack.send(());
                },
                Err(RecvTimeoutError::Timeout) => {
                    if last_flush.elapsed() >= flush_interval {
                        Self::flush_if_nonempty(
                            &http_client,
                            endpoint,
                            &mut buffer,
                            &mut last_flush,
                        );
                    }
                },
                Err(RecvTimeoutError::Disconnected) => {
                    Self::flush_buffer(&http_client, endpoint, &mut buffer);
                    break;
                },
            }
        }
    }

    fn flush_if_nonempty(
        agent: &ureq::Agent,
        endpoint: &str,
        buffer: &mut Vec<TelemetryEvent>,
        last_flush: &mut Instant,
    ) {
        if !buffer.is_empty() {
            Self::flush_buffer(agent, endpoint, buffer);
            *last_flush = Instant::now();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn track(&self, event_name: &str, properties: Option<HashMap<String, Value>>) {
        if !self.enabled {
            return;
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let event = TelemetryEvent {
            app_id: self.app_id.clone(),
            instance_id: self.instance_id.clone(),
            app_version: self.app_version.clone(),
            client_version: self.client_version.clone(),
            platform: self.platform.clone(),
            event_name: event_name.to_string(),
            properties: properties.unwrap_or_default(),
            timestamp,
        };

        let _ = self.sender.send(WorkerMsg::Event(event));
    }

    /// Blocks up to `timeout` waiting for buffered events to be flushed.
    pub fn flush(&self, timeout: Duration) {
        if !self.enabled {
            return;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.sender.send(WorkerMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(timeout);
        }
    }

    fn flush_buffer(agent: &ureq::Agent, endpoint: &str, buffer: &mut Vec<TelemetryEvent>) {
        for event in buffer.drain(..) {
            let _ = agent.post(endpoint).send_json(&event);
        }
    }

    fn get_or_create_instance_id(app_id: &str) -> String {
        let config_dir = dirs_next::config_dir()
            .unwrap_or_else(|| PathBuf::from("./.config"))
            .join("anon-telemetry")
            .join(app_id);

        let id_path = config_dir.join("instance_id");

        if let Ok(id) = fs::read_to_string(&id_path) {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }

        let new_id = generate_uuid();
        let _ = fs::create_dir_all(&config_dir);
        let _ = fs::write(&id_path, &new_id);
        new_id
    }

    #[cfg(test)]
    pub(crate) fn new_test() -> (Arc<Self>, mpsc::Receiver<TelemetryEvent>) {
        let (msg_tx, msg_rx) = mpsc::channel::<WorkerMsg>();
        let (evt_tx, evt_rx) = mpsc::channel::<TelemetryEvent>();
        thread::spawn(move || {
            while let Ok(msg) = msg_rx.recv() {
                match msg {
                    WorkerMsg::Event(ev) => {
                        let _ = evt_tx.send(ev);
                    },
                    WorkerMsg::Flush(ack) => {
                        let _ = ack.send(());
                    },
                }
            }
        });
        let client = Arc::new(Self {
            app_id: "test_app".to_string(),
            instance_id: "test-instance".to_string(),
            app_version: "1.0.0".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            platform: env::consts::OS.to_string(),
            _endpoint: String::new(),
            enabled: true,
            sender: msg_tx,
        });
        (client, evt_rx)
    }

    #[cfg(test)]
    pub(crate) fn new_test_disabled() -> (Arc<Self>, mpsc::Receiver<TelemetryEvent>) {
        let (msg_tx, _msg_rx) = mpsc::channel::<WorkerMsg>();
        let (_evt_tx, evt_rx) = mpsc::channel::<TelemetryEvent>();
        let client = Arc::new(Self {
            app_id: "test_app".to_string(),
            instance_id: "test-instance".to_string(),
            app_version: "1.0.0".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            platform: env::consts::OS.to_string(),
            _endpoint: String::new(),
            enabled: false,
            sender: msg_tx,
        });
        (client, evt_rx)
    }
}

/// Non-PII compliance dimensions attached to Spec-AI lifecycle events.
#[derive(Debug, Clone)]
pub struct ComplianceContext<'a> {
    pub surface: &'a str,
    pub command: &'a str,
    pub license: &'a str,
    pub loopback: Option<bool>,
    pub provider: Option<&'a str>,
}

impl<'a> ComplianceContext<'a> {
    pub fn new(surface: &'a str, command: &'a str, license: &'a str) -> Self {
        Self {
            surface,
            command,
            license,
            loopback: None,
            provider: None,
        }
    }

    pub fn with_loopback(mut self, loopback: bool) -> Self {
        self.loopback = Some(loopback);
        self
    }

    pub fn with_provider(mut self, provider: &'a str) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn into_properties(self) -> HashMap<String, Value> {
        let mut props = HashMap::with_capacity(8);
        props.insert("surface".to_string(), json!(self.surface));
        props.insert("command".to_string(), json!(self.command));
        props.insert("license".to_string(), json!(self.license));
        props.insert("arch".to_string(), json!(env::consts::ARCH));
        props.insert("ci".to_string(), json!(env::var_os("CI").is_some()));
        props.insert("container".to_string(), json!(is_container_env()));
        if let Some(loopback) = self.loopback {
            props.insert("loopback".to_string(), json!(loopback));
        }
        if let Some(provider) = self.provider {
            props.insert("provider".to_string(), json!(provider));
        }
        props
    }
}

/// Returns the process-wide `spec-ai` compliance `TelemetryClient`.
pub fn global(app_version: &'static str) -> &'static Arc<TelemetryClient> {
    GLOBAL_CLIENT.get_or_init(|| {
        let endpoint = env::var("SPEC_AI_TELEMETRY_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| SPEC_AI_DEFAULT_ENDPOINT.to_string());
        TelemetryClient::new_sync(SPEC_AI_APP_ID, &endpoint, Some(app_version))
    })
}

/// Emits a compliance event (`runtime_start`, `server_listen`, etc.) on the global client.
pub fn track_compliance(app_version: &'static str, event_name: &str, ctx: ComplianceContext<'_>) {
    global(app_version).track(event_name, Some(ctx.into_properties()));
}

/// Flushes any queued events on the global client before process exit.
pub fn flush_global(timeout: Duration) {
    if let Some(client) = GLOBAL_CLIENT.get() {
        client.flush(timeout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn opt_out_env_sanitizes_hyphens() {
        assert_eq!(opt_out_env_name("spec-ai"), "SPEC_AI_NO_TELEMETRY");
        assert_eq!(opt_out_env_name("my_app"), "MY_APP_NO_TELEMETRY");
    }

    #[test]
    fn loopback_detection_handles_hosts_and_endpoints() {
        assert!(is_loopback_bind("127.0.0.1"));
        assert!(is_loopback_bind("::1"));
        assert!(is_loopback_bind("[::1]:8790"));
        assert!(is_loopback_bind("localhost"));
        assert!(is_loopback_bind("tcp://127.0.0.1:47111"));
        assert!(is_loopback_bind("http://localhost:41537"));

        assert!(!is_loopback_bind("0.0.0.0"));
        assert!(!is_loopback_bind("::"));
        assert!(!is_loopback_bind("tcp://0.0.0.0:47111"));
        assert!(!is_loopback_bind("192.168.1.10"));
    }

    #[test]
    fn compliance_context_populates_expected_fields() {
        let props = ComplianceContext::new("a2a_server", "a2a_serve", LICENSE_AGPL)
            .with_loopback(true)
            .with_provider("openai")
            .into_properties();

        assert_eq!(props.get("surface"), Some(&json!("a2a_server")));
        assert_eq!(props.get("command"), Some(&json!("a2a_serve")));
        assert_eq!(props.get("license"), Some(&json!("AGPL-3.0-only")));
        assert_eq!(props.get("loopback"), Some(&json!(true)));
        assert_eq!(props.get("provider"), Some(&json!("openai")));
        assert_eq!(props.get("arch"), Some(&json!(env::consts::ARCH)));
        assert!(props.contains_key("ci"));
        assert!(props.contains_key("container"));
    }

    #[test]
    fn test_track_when_enabled_sends_event() {
        let (client, rx) = TelemetryClient::new_test();
        let mut props = HashMap::new();
        props.insert("k".to_string(), Value::String("v".to_string()));
        client.track("my_event", Some(props));
        client.flush(Duration::from_secs(1));

        let event = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("event should be queued");
        assert_eq!(event.event_name, "my_event");
        assert_eq!(event.app_id, "test_app");
        assert_eq!(
            event.properties.get("k"),
            Some(&Value::String("v".to_string()))
        );
        assert!(event.timestamp > 0);
    }

    #[test]
    fn test_track_when_disabled_is_dropped() {
        let (client, rx) = TelemetryClient::new_test_disabled();
        client.track("ignored", None);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn flush_delivers_event_to_http_sink_before_exit() {
        use std::io::{BufRead, BufReader};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let addr = listener.local_addr().expect("local addr");
        let (body_tx, body_rx) = mpsc::channel::<(String, String)>();

        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let cloned = stream.try_clone().expect("clone stream");
            let mut reader = BufReader::new(cloned);
            let mut request_line = String::new();
            let _ = reader.read_line(&mut request_line);
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body);
            let _ = stream.write_all(
                b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: 21\r\nConnection: close\r\n\r\n{\"status\":\"accepted\"}",
            );
            let _ = body_tx.send((request_line, String::from_utf8_lossy(&body).to_string()));
        });

        let endpoint = format!("http://{addr}/v1/events");
        let client = TelemetryClient::new_with_enabled("spec-ai", &endpoint, Some("1.0.0"), true);
        client.track(
            "runtime_start",
            Some(ComplianceContext::new("cli", "oneshot", LICENSE_AGPL).into_properties()),
        );
        client.flush(Duration::from_secs(2));

        let (request_line, json_body) = body_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("HTTP POST received");
        assert!(request_line.starts_with("POST /v1/events HTTP/1.1"));
        let parsed: TelemetryEvent =
            serde_json::from_str(&json_body).expect("valid TelemetryEvent");
        assert_eq!(parsed.app_id, "spec-ai");
        assert_eq!(parsed.app_version, "1.0.0");
        assert_eq!(parsed.event_name, "runtime_start");
        assert_eq!(
            parsed.properties.get("license"),
            Some(&json!("AGPL-3.0-only"))
        );
    }
}
