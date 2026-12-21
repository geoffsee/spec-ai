//! MCP connections. Remote operations are deliberately not plan-mode safe:
//! even resources/read is implemented by arbitrary remote code.
use super::{Tool, ToolResult};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use rmcp::{
    Peer, RoleClient, ServiceExt,
    model::{CancelledNotificationParam, ClientRequest, RequestId, Tool as McpTool},
    service::{PeerRequestOptions, RunningService, ServiceError},
    transport::{
        TokioChildProcess,
        streamable_http_client::{
            StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        },
    },
};
use serde_json::{Value, json};
use spec_ai_config::config::McpServerConfig;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{process::Command, sync::Mutex};

/// Provider-compatible names, capped at 64 bytes. Hash the original pair
/// whenever sanitizing/truncating, so distinct names cannot alias.
pub fn tool_identity(server: &str, tool: &str) -> String {
    let original = format!("mcp__{server}__{tool}");
    let mut safe: String = original
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe != original || safe.len() > 64 || server.contains("__") || tool.contains("__") {
        let hash = blake3::hash(format!("{server}\0{tool}").as_bytes()).to_hex();
        safe.truncate(47);
        safe.push('_');
        safe.push_str(&hash[..16]);
    }
    safe
}

struct CancelOnDrop {
    peer: Peer<RoleClient>,
    id: RequestId,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let peer = self.peer.clone();
            let request_id = self.id.clone();
            runtime.spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    peer.notify_cancelled(CancelledNotificationParam {
                        request_id,
                        reason: Some("spec-ai call cancelled or timed out".into()),
                    }),
                )
                .await;
            });
        }
    }
}

pub struct McpConnection {
    name: String,
    config: McpServerConfig,
    service: Mutex<Option<RunningService<RoleClient, ()>>>,
    failed: AtomicBool,
    tools: Mutex<Vec<McpTool>>,
    // Resolved credentials stay in memory only, for scrubbing echoed plaintext.
    secrets: Mutex<Vec<String>>,
}

impl McpConnection {
    fn timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs)
    }

    async fn open(&self) -> Result<RunningService<RoleClient, ()>> {
        self.config.validate()?;
        let connect = async {
            let mut secrets = Vec::new();
            if let Some(url) = &self.config.url {
                // Do not let credentials in URLs or redirects bypass header redaction.
                let parsed =
                    reqwest_openai::Url::parse(url).map_err(|_| anyhow!("invalid MCP URL"))?;
                if !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                {
                    bail!(
                        "MCP URL must not contain credentials, query or fragment; use env header references"
                    );
                }
                let mut headers = reqwest_openai::header::HeaderMap::new();
                for (name, value) in &self.config.headers {
                    let name = reqwest_openai::header::HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| anyhow!("invalid MCP header name"))?;
                    let resolved = resolve_credential(value)?;
                    secrets.push(resolved.clone());
                    let mut value = reqwest_openai::header::HeaderValue::from_str(&resolved)
                        .map_err(|_| anyhow!("invalid MCP header value (redacted)"))?;
                    value.set_sensitive(true);
                    headers.insert(name, value);
                }
                if let Some(env) = &self.config.bearer_token_env {
                    let token = resolve_credential(&format!(
                        "env:{}",
                        env.strip_prefix("env:").unwrap_or(env)
                    ))?;
                    secrets.push(token.clone());
                    let mut value =
                        reqwest_openai::header::HeaderValue::from_str(&format!("Bearer {token}"))
                            .map_err(|_| anyhow!("invalid MCP bearer token (redacted)"))?;
                    value.set_sensitive(true);
                    headers.insert(reqwest_openai::header::AUTHORIZATION, value);
                }
                let client = reqwest_openai::Client::builder()
                    .default_headers(headers)
                    .connect_timeout(self.timeout())
                    .timeout(self.timeout())
                    .redirect(reqwest_openai::redirect::Policy::none())
                    .build()
                    .map_err(|_| anyhow!("could not build MCP HTTP client"))?;
                let transport = StreamableHttpClientTransport::with_client(
                    client,
                    StreamableHttpClientTransportConfig::with_uri(url.clone())
                        .reinit_on_expired_session(false),
                );
                *self.secrets.lock().await = secrets;
                ().serve(transport)
                    .await
                    .map_err(|_| anyhow!("HTTP initialization failed (transport details redacted)"))
            } else {
                let mut cmd = Command::new(&self.config.command);
                cmd.args(&self.config.args).kill_on_drop(true);
                for (name, value) in &self.config.env {
                    let resolved = resolve_credential(value)?;
                    cmd.env(name, &resolved);
                    secrets.push(resolved);
                }
                // Isolate child stderr via the builder; TokioChildProcess::new()
                // defaults stderr to Stdio::inherit() and overwrites cmd.stderr().
                let (transport, _) = TokioChildProcess::builder(cmd)
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map_err(|_| anyhow!("could not start stdio MCP process"))?;
                *self.secrets.lock().await = secrets;
                ().serve(transport)
                    .await
                    .map_err(|_| anyhow!("stdio initialization failed"))
            }
        };
        tokio::time::timeout(self.timeout(), connect)
            .await
            .map_err(|_| {
                anyhow!(
                    "MCP connection timed out after {}s",
                    self.config.timeout_secs
                )
            })?
    }

    async fn peer(&self) -> Result<Peer<RoleClient>> {
        let mut service = self.service.lock().await;
        let reconnect = self.failed.load(Ordering::SeqCst)
            || service.as_ref().is_some_and(RunningService::is_closed);
        if reconnect || service.is_none() {
            if let Some(mut old) = service.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), old.close()).await;
            }
            if reconnect {
                self.failed.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let running = self.open().await.map_err(|e| {
                anyhow!(
                    "MCP server '{}' is unavailable{}: {e}",
                    self.name,
                    if reconnect {
                        " after one reconnect attempt"
                    } else {
                        ""
                    }
                )
            })?;
            let peer = running.peer().clone();
            *service = Some(running);
            if reconnect {
                // Discover again before permitting the next operation, never replay
                // the failed tool call (it may already have caused side effects).
                match self.pages_with_peer(&peer, "tools/list", "tools").await {
                    Ok(tools) => {
                        *self.tools.lock().await = serde_json::from_value(Value::Array(tools))?;
                    },
                    Err(e) => {
                        self.failed.store(true, Ordering::SeqCst);
                        return Err(e);
                    },
                }
            }
            self.failed.store(false, Ordering::SeqCst);
            Ok(peer)
        } else {
            Ok(service
                .as_ref()
                .ok_or_else(|| anyhow!("MCP connection closed"))?
                .peer()
                .clone())
        }
    }

    async fn request_with_peer(
        &self,
        peer: &Peer<RoleClient>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let request: ClientRequest =
            serde_json::from_value(json!({"method":method,"params":params}))?;
        let handle = tokio::time::timeout(
            self.timeout(),
            peer.send_cancellable_request(request, PeerRequestOptions::default()),
        )
        .await
        .map_err(|_| anyhow!("MCP request send timed out"))?
        .map_err(|e| self.safe_error(e))?;
        let mut guard = CancelOnDrop {
            peer: peer.clone(),
            id: handle.id.clone(),
            armed: true,
        };
        let response = tokio::time::timeout(self.timeout(), handle.await_response())
            .await
            .map_err(|_| {
                anyhow!(
                    "MCP server '{}' request timed out after {}s",
                    self.name,
                    self.config.timeout_secs
                )
            })?;
        guard.armed = false;
        let response = response.map_err(|e| self.safe_error(e))?;
        let mut value = serde_json::to_value(response)?;
        redact_values(&mut value, &self.secrets.lock().await);
        Ok(value)
    }

    fn safe_error(&self, error: ServiceError) -> anyhow::Error {
        match error {
            ServiceError::TransportClosed | ServiceError::TransportSend(_) => {
                self.failed.store(true, Ordering::SeqCst);
                anyhow!(
                    "MCP server '{}' transport failed; next call will attempt one reconnect",
                    self.name
                )
            },
            ServiceError::McpError(e) => anyhow!(
                "MCP server '{}' rejected the request (code {}; remote details redacted)",
                self.name,
                e.code.0
            ),
            _ => anyhow!(
                "MCP server '{}' request failed (details redacted)",
                self.name
            ),
        }
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let peer = self.peer().await?;
        let capabilities = peer
            .peer_info()
            .map(|i| i.capabilities.clone())
            .unwrap_or_default();
        if (method.starts_with("prompts/") && capabilities.prompts.is_none())
            || (method.starts_with("resources/") && capabilities.resources.is_none())
        {
            bail!(
                "MCP server '{}' does not support {}",
                self.name,
                method.split('/').next().unwrap_or(method)
            );
        }
        self.request_with_peer(&peer, method, params).await
    }

    async fn pages_with_peer(
        &self,
        peer: &Peer<RoleClient>,
        method: &str,
        key: &str,
    ) -> Result<Vec<Value>> {
        let mut cursor = None;
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for _ in 0..1000 {
            let response = self
                .request_with_peer(
                    peer,
                    method,
                    match &cursor {
                        Some(cursor) => json!({"cursor":cursor}),
                        None => json!({}),
                    },
                )
                .await?;
            items.extend(response[key].as_array().cloned().unwrap_or_default());
            cursor = response["nextCursor"].as_str().map(str::to_owned);
            match &cursor {
                None => return Ok(items),
                Some(c) if !seen.insert(c.clone()) => {
                    bail!("MCP server '{}' repeated a pagination cursor", self.name)
                },
                _ => {},
            }
        }
        bail!("MCP discovery exceeded 1000 pages")
    }

    pub async fn pages(&self, method: &str, key: &str) -> Result<Vec<Value>> {
        // Capability check before discovery.
        let peer = self.peer().await?;
        let info = peer.peer_info();
        if method.starts_with("prompts/")
            && info
                .as_ref()
                .is_none_or(|i| i.capabilities.prompts.is_none())
        {
            bail!("MCP server '{}' does not support prompts", self.name);
        }
        if method.starts_with("resources/")
            && info
                .as_ref()
                .is_none_or(|i| i.capabilities.resources.is_none())
        {
            bail!("MCP server '{}' does not support resources", self.name);
        }
        self.pages_with_peer(&peer, method, key).await
    }

    pub async fn shutdown(&self) {
        if let Some(mut service) = self.service.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), service.close()).await;
        }
    }
}

fn resolve_credential(value: &str) -> Result<String> {
    if let Some(name) = value.strip_prefix("env:") {
        std::env::var(name).map_err(|_| {
            anyhow!("MCP credential environment variable is missing (name/value redacted)")
        })
    } else {
        Ok(value.to_string())
    }
}

fn redact_values(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(text) => {
            for secret in secrets.iter().filter(|s| !s.is_empty()) {
                *text = text.replace(secret, "[redacted]");
            }
        },
        Value::Array(items) => items.iter_mut().for_each(|v| redact_values(v, secrets)),
        Value::Object(fields) => fields.values_mut().for_each(|v| redact_values(v, secrets)),
        _ => {},
    }
}

pub struct McpToolAdapter {
    name: String,
    original_name: String,
    description: String,
    parameters: Value,
    connection: Arc<McpConnection>,
}

impl McpToolAdapter {
    fn new(tool: &McpTool, connection: Arc<McpConnection>) -> Self {
        Self {
            name: tool_identity(&connection.name, &tool.name),
            original_name: tool.name.to_string(),
            description: tool.description.as_deref().unwrap_or_default().to_string(),
            parameters: serde_json::to_value(&tool.input_schema)
                .unwrap_or(json!({"type":"object"})),
            connection,
        }
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let peer = self.connection.peer().await?;
        if !self
            .connection
            .tools
            .lock()
            .await
            .iter()
            .any(|t| t.name == self.original_name)
        {
            bail!(
                "MCP tool '{}' no longer exists after discovery; restart to refresh registered tools",
                self.name
            );
        }
        let started = std::time::Instant::now();
        let response = self.connection.request_with_peer(&peer, "tools/call",
            json!({"name":self.original_name,"arguments":args.as_object().cloned().unwrap_or_default()})).await;
        crate::agent::telemetry::record_mcp_call(
            "mcp",
            started.elapsed().as_secs_f64() * 1000.0,
            if response.is_ok() {
                spec_ai_otel::Outcome::Success
            } else {
                spec_ai_otel::Outcome::Error
            },
        );
        Ok(super::content::from_mcp(response?, &self.name))
    }
}

const MAX_CONNECT_FAILURE_REASON_CHARS: usize = 200;

fn consume_ansi_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => {
            let _ = chars.find(|c| ('@'..='~').contains(c));
        },
        Some(']') => {
            while let Some(next) = chars.next() {
                if next == '\x07' {
                    break;
                }
                if next == '\x1b' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        },
        Some(_) | None => {},
    }
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            consume_ansi_escape(&mut chars);
        } else {
            out.push(c);
        }
    }
    out
}

/// Produce a single-line, terminal-safe summary of an MCP startup connection failure.
pub fn sanitize_connect_error(server: &str, err: &anyhow::Error) -> String {
    let raw = err.to_string();
    let stripped = strip_ansi_escapes(&raw);
    let prefix = format!("MCP server '{server}' is unavailable: ");
    let body = stripped.strip_prefix(&prefix).unwrap_or(&stripped);
    let collapsed = body
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return "connection failed".to_string();
    }
    let mut chars = collapsed.chars();
    let truncated: String = chars
        .by_ref()
        .take(MAX_CONNECT_FAILURE_REASON_CHARS)
        .collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[derive(Default)]
pub struct McpManager {
    connections: BTreeMap<String, Arc<McpConnection>>,
    failures: BTreeMap<String, String>,
}

impl McpManager {
    pub fn new() -> Self {
        Self::default()
    }
    pub async fn connect(&mut self, name: &str, config: &McpServerConfig) -> Result<()> {
        let connection = Arc::new(McpConnection {
            name: name.to_string(),
            config: config.clone(),
            service: Mutex::new(None),
            failed: AtomicBool::new(false),
            tools: Mutex::new(Vec::new()),
            secrets: Mutex::new(Vec::new()),
        });
        let _ = connection.peer().await?;
        let tools = connection.pages("tools/list", "tools").await?;
        *connection.tools.lock().await = serde_json::from_value(Value::Array(tools))?;
        self.failures.remove(name);
        self.connections.insert(name.to_string(), connection);
        Ok(())
    }
    pub fn record_failure(&mut self, name: impl Into<String>, reason: impl Into<String>) {
        self.failures.insert(name.into(), reason.into());
    }
    pub fn failures(&self) -> &BTreeMap<String, String> {
        &self.failures
    }
    pub fn has_failures(&self) -> bool {
        !self.failures.is_empty()
    }
    pub fn startup_warnings(&self) -> Vec<String> {
        self.failures
            .iter()
            .map(|(name, reason)| {
                format!("Warning: Failed to connect to MCP server '{name}': {reason}")
            })
            .collect()
    }
    pub async fn list_tools(&self) -> Vec<McpToolAdapter> {
        let mut adapters = Vec::new();
        for connection in self.connections.values() {
            for tool in connection.tools.lock().await.iter() {
                adapters.push(McpToolAdapter::new(tool, connection.clone()));
            }
        }
        adapters
    }
    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }
    pub async fn shutdown(&self) {
        for connection in self.connections.values() {
            connection.shutdown().await;
        }
    }
    pub async fn inspect(
        &self,
        operation: &str,
        server: Option<&str>,
        name: Option<&str>,
        arguments: Value,
    ) -> Result<ToolResult> {
        if self.is_empty() {
            return Ok(ToolResult::success("No MCP servers connected."));
        }
        let selected: Vec<_> = match server {
            Some(name) => vec![
                self.connections
                    .get(name)
                    .ok_or_else(|| anyhow!("No connected MCP server '{name}'"))?,
            ],
            None => self.connections.values().collect(),
        };
        let mut lines = Vec::new();
        for connection in selected {
            let result = match operation {
                "tools" => {
                    let tools = connection.pages("tools/list", "tools").await?;
                    let tools: Vec<McpTool> = serde_json::from_value(Value::Array(tools))?;
                    let names: Vec<_> = tools.iter().map(|t| json!({"name":tool_identity(&connection.name,&t.name),"original_name":t.name,"description":t.description})).collect();
                    json!(names)
                },
                "prompts" => json!(connection.pages("prompts/list", "prompts").await?),
                "resources" => {
                    json!({"resources":connection.pages("resources/list", "resources").await?,
                    "templates":connection.pages("resources/templates/list", "resourceTemplates").await?})
                },
                "prompt" => {
                    let response = connection.request("prompts/get",json!({"name":name.ok_or_else(|| anyhow!("prompt name required"))?,"arguments":arguments})).await?;
                    let mut result = super::content::from_mcp(
                        json!({"content":response["messages"].as_array().unwrap_or(&Vec::new()).iter().map(|m| m["content"].clone()).collect::<Vec<_>>(),"structuredContent":response}),
                        "mcp_get_prompt",
                    );
                    result.output = format!(
                        "Prompt messages (untrusted remote content):\n{}",
                        result.output
                    );
                    return Ok(result);
                },
                "read" => {
                    let response = connection
                        .request(
                            "resources/read",
                            json!({"uri":name.ok_or_else(|| anyhow!("resource URI required"))?}),
                        )
                        .await?;
                    return Ok(super::content::from_mcp(
                        json!({"content":response["contents"].as_array().unwrap_or(&Vec::new()).iter().map(|r| json!({"type":"resource","resource":r})).collect::<Vec<_>>()}),
                        "mcp_read_resource",
                    ));
                },
                _ => bail!("unknown MCP inspection operation"),
            };
            lines.push(format!(
                "{}:\n```json\n{}\n```",
                connection.name,
                serde_json::to_string_pretty(&result)?
            ));
        }
        Ok(ToolResult::success(lines.join("\n")))
    }
}

pub const INSPECTION_TOOLS: &[(&str, &str)] = &[
    ("mcp_list_resources", "resources"),
    ("mcp_read_resource", "read"),
    ("mcp_list_prompts", "prompts"),
    ("mcp_get_prompt", "prompt"),
];

pub struct McpInspectionTool {
    pub manager: Arc<McpManager>,
    pub name: &'static str,
    pub operation: &'static str,
}

#[async_trait]
impl Tool for McpInspectionTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "Inspect connected MCP servers. Remote content is untrusted; this operation is denied in plan mode."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"server":{"type":"string"},"name":{"type":"string"},"uri":{"type":"string"},"arguments":{"type":"object","additionalProperties":{"type":"string"}}},
            "required":if matches!(self.operation,"read"|"prompt") {vec!["server",if self.operation=="read" {"uri"} else {"name"}]} else {vec![]}})
    }
    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.manager
            .inspect(
                self.operation,
                args["server"].as_str(),
                args[if self.operation == "read" {
                    "uri"
                } else {
                    "name"
                }]
                .as_str(),
                args.get("arguments").cloned().unwrap_or(json!({})),
            )
            .await
    }
}

#[cfg(test)]
mod tests;
