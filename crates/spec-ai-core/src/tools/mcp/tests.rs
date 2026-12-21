use super::*;
use crate::tools::Tool;
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::*,
    service::{NotificationContext, RequestContext},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use std::sync::atomic::AtomicUsize;

#[derive(Clone, Default)]
struct Fixture {
    started: Arc<tokio::sync::Notify>,
    cancelled: Arc<tokio::sync::Notify>,
    discoveries: Arc<AtomicUsize>,
    no_prompts: bool,
    headers: Arc<std::sync::Mutex<Vec<axum::http::HeaderMap>>>,
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn page(request: Option<PaginatedRequestParams>) -> usize {
    usize::from(request.is_some_and(|r| r.cursor.is_some()))
}

impl ServerHandler for Fixture {
    fn get_info(&self) -> ServerInfo {
        let capabilities = if self.no_prompts {
            json!({"tools":{}, "resources":{}})
        } else {
            json!({"tools":{}, "resources":{}, "prompts":{}})
        };
        decode(
            json!({"protocolVersion":"2025-03-26", "capabilities":capabilities,
            "serverInfo":{"name":"fixture","version":"1"}}),
        )
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.discoveries.fetch_add(1, Ordering::SeqCst);
        let p = page(request);
        let names = if p == 0 {
            vec!["echo", "file_read", "image"]
        } else {
            vec!["resource", "error", "slow"]
        };
        Ok(decode(
            json!({"tools":names.into_iter().map(|name|json!({"name":name,"inputSchema":{"type":"object"}})).collect::<Vec<_>>(),
            "nextCursor": if p == 0 {Some("second")} else {None}}),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        match request.name.as_ref() {
            "slow" => {
                self.started.notify_one();
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(CallToolResult::success(vec![Content::text("finished")]))
            },
            "image" => Ok(decode(
                json!({"content":[{"type":"image","mimeType":"image/png","data":STANDARD.encode(vec![42; 70_000])}],
                "structuredContent":{"answer":42}}),
            )),
            "resource" => Ok(decode(
                json!({"content":[{"type":"resource","resource":{"uri":"fixture://one","mimeType":"text/plain","text":"resource text"}}]}),
            )),
            "error" => Err(ErrorData::internal_error(
                "credential-secret-must-not-leak",
                None,
            )),
            "credentials" => Ok(CallToolResult::success(vec![Content::text(
                std::env::var("HOME").unwrap(),
            )])),
            _ => Ok(CallToolResult::success(vec![Content::text(format!(
                "called {}",
                request.name
            ))])),
        }
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let p = page(request);
        Ok(decode(
            json!({"prompts":[{"name":format!("prompt{p}")}],"nextCursor":if p==0 {Some("second")} else {None}}),
        ))
    }
    async fn get_prompt(
        &self,
        _: GetPromptRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<GetPromptResult, ErrorData> {
        Ok(decode(
            json!({"messages":[{"role":"user","content":{"type":"text","text":"fixture prompt"}}]}),
        ))
    }
    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let p = page(request);
        Ok(decode(
            json!({"resources":[{"name":format!("resource{p}"),"uri":format!("fixture://{p}")}],
            "nextCursor":if p==0 {Some("second")} else {None}}),
        ))
    }
    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let p = page(request);
        Ok(decode(
            json!({"resourceTemplates":[{"name":format!("template{p}"),"uriTemplate":format!("fixture://{p}/{{id}}")}],
            "nextCursor":if p==0 {Some("second")} else {None}}),
        ))
    }
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, ErrorData> {
        Ok(decode(
            json!({"contents":[{"uri":request.uri,"mimeType":"text/plain","text":"fixture read"}]}),
        ))
    }
    async fn on_cancelled(
        &self,
        _: CancelledNotificationParam,
        _: NotificationContext<RoleServer>,
    ) {
        self.cancelled.notify_one();
    }
}

struct HttpFixture {
    config: McpServerConfig,
    task: tokio::task::JoinHandle<()>,
    stop: Box<dyn Fn() + Send + Sync>,
}
impl Drop for HttpFixture {
    fn drop(&mut self) {
        (self.stop)();
        self.task.abort();
    }
}
async fn http(fixture: Fixture) -> HttpFixture {
    http_at(fixture, "127.0.0.1:0".parse().unwrap()).await
}
async fn http_at(fixture: Fixture, addr: std::net::SocketAddr) -> HttpFixture {
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let observed = fixture.headers.clone();
    let server_config = StreamableHttpServerConfig::default();
    let token = server_config.cancellation_token.clone();
    let service = StreamableHttpService::new(
        move || Ok(fixture.clone()),
        Arc::new(LocalSessionManager::default()),
        server_config,
    );
    let app = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let observed = observed.clone();
                async move {
                    observed.lock().unwrap().push(request.headers().clone());
                    next.run(request).await
                }
            },
        ));
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    HttpFixture {
        config: McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            timeout_secs: 2,
            ..Default::default()
        },
        task,
        stop: Box::new(move || token.cancel()),
    }
}

#[tokio::test]
async fn http_discovery_calls_names_and_plan_mode() {
    let server = http(Fixture::default()).await;
    let mut manager = McpManager::new();
    manager.connect("first", &server.config).await.unwrap();
    manager.connect("second", &server.config).await.unwrap();
    let tools = manager.list_tools().await;
    assert_eq!(tools.len(), 12);
    let names: HashSet<_> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names.len(), 12);
    assert!(!names.contains("file_read"));
    let echo = tools
        .iter()
        .find(|t| t.name() == "mcp__first__echo")
        .unwrap();
    assert_eq!(echo.execute(json!({})).await.unwrap().output, "called echo");
    assert!(crate::agent::plan::check(echo.name(), Some(echo), &json!({})).is_err());
    let prompts = manager
        .inspect("prompts", Some("first"), None, json!({}))
        .await
        .unwrap();
    assert!(prompts.output.contains("prompt0") && prompts.output.contains("prompt1"));
    let resources = manager
        .inspect("resources", Some("first"), None, json!({}))
        .await
        .unwrap();
    assert!(resources.output.contains("resource1") && resources.output.contains("template1"));
    assert!(
        manager
            .inspect("read", Some("first"), Some("fixture://0"), json!({}))
            .await
            .unwrap()
            .output
            .contains("fixture read")
    );
    assert!(
        manager
            .inspect("prompt", Some("first"), Some("prompt0"), json!({}))
            .await
            .unwrap()
            .output
            .contains("fixture prompt")
    );
    for &(name, operation) in INSPECTION_TOOLS {
        let tool = McpInspectionTool {
            manager: Arc::new(McpManager::new()),
            name,
            operation,
        };
        assert!(crate::agent::plan::check(name, Some(&tool), &json!({})).is_err());
    }
    manager.shutdown().await;
}

#[tokio::test]
async fn http_multimodal_persistence_fallback_and_redaction() {
    let server = http(Fixture::default()).await;
    let mut manager = McpManager::new();
    manager.connect("fixture", &server.config).await.unwrap();
    let tools = manager.list_tools().await;
    let image = tools.iter().find(|t| t.original_name == "image").unwrap();
    let mut result = image.execute(json!({})).await.unwrap();
    assert_eq!(result.images(None)[0].data.len(), 70_000);
    assert!(
        result
            .provider_fallback(image.name(), false)
            .contains("not supported by this provider")
    );
    let dir = tempfile::tempdir().unwrap();
    result.store_blobs(dir.path()).unwrap();
    let row = serde_json::to_string(&result).unwrap();
    assert!(!row.contains(&STANDARD.encode(vec![42; 70_000])));
    let restored: ToolResult = serde_json::from_str(&row).unwrap();
    assert_eq!(restored.images(Some(dir.path()))[0].data, vec![42; 70_000]);
    assert_eq!(restored.structured_content, Some(json!({"answer":42})));
    assert!(
        tools
            .iter()
            .find(|t| t.original_name == "resource")
            .unwrap()
            .execute(json!({}))
            .await
            .unwrap()
            .output
            .contains("fixture://one")
    );
    let error = tools
        .iter()
        .find(|t| t.original_name == "error")
        .unwrap()
        .execute(json!({}))
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains("credential-secret"));
    manager.shutdown().await;
}

#[tokio::test]
async fn timeout_and_dropped_future_send_cancellation() {
    let fixture = Fixture::default();
    let mut server = http(fixture.clone()).await;
    server.config.timeout_secs = 1;
    let mut manager = McpManager::new();
    manager.connect("fixture", &server.config).await.unwrap();
    let tools = manager.list_tools().await;
    let slow = tools.iter().find(|t| t.original_name == "slow").unwrap();
    let error = slow.execute(json!({})).await.unwrap_err().to_string();
    assert!(error.contains("timed out"));
    tokio::time::timeout(Duration::from_secs(2), fixture.cancelled.notified())
        .await
        .unwrap();
    // Consume the first call's start notification before cancelling another.
    fixture.started.notified().await;
    let connection = manager.connections["fixture"].clone();
    let task = tokio::spawn(async move {
        connection
            .request("tools/call", json!({"name":"slow","arguments":{}}))
            .await
    });
    fixture.started.notified().await;
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(2), fixture.cancelled.notified())
        .await
        .unwrap();
    manager.shutdown().await;
}

#[tokio::test]
async fn reconnect_once_rediscovers_without_replaying_calls() {
    let fixture = Fixture::default();
    let mut server = http(fixture.clone()).await;
    let mut manager = McpManager::new();
    manager.connect("fixture", &server.config).await.unwrap();
    let connection = &manager.connections["fixture"];
    let addr = reqwest_openai::Url::parse(server.config.url.as_ref().unwrap())
        .unwrap()
        .socket_addrs(|| None)
        .unwrap()[0];
    (server.stop)();
    server.task.abort();
    let _ = (&mut server.task).await;
    assert!(
        connection
            .request("tools/call", json!({"name":"echo","arguments":{}}))
            .await
            .is_err()
    );
    let _restarted = http_at(fixture.clone(), addr).await;
    let result = connection
        .request("tools/call", json!({"name":"echo","arguments":{}}))
        .await
        .unwrap();
    assert_eq!(result["content"][0]["text"], "called echo");
    assert_eq!(fixture.discoveries.load(Ordering::SeqCst), 4);
    manager.shutdown().await;
}

#[tokio::test]
async fn unsupported_prompts_are_clear() {
    let server = http(Fixture {
        no_prompts: true,
        ..Default::default()
    })
    .await;
    let mut manager = McpManager::new();
    manager.connect("minimal", &server.config).await.unwrap();
    assert!(
        manager
            .inspect("prompts", Some("minimal"), None, json!({}))
            .await
            .unwrap_err()
            .to_string()
            .contains("does not support prompts")
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn credential_references_resolve_only_at_connect_and_errors_redact() {
    let fixture = Fixture::default();
    let mut server = http(fixture.clone()).await;
    // Use an existing nonsecret variable to avoid unsafe process-global env mutation.
    let value = std::env::var("HOME").unwrap();
    server
        .config
        .headers
        .insert("X-Test".into(), "env:HOME".into());
    server.config.bearer_token_env = Some("env:HOME".into());
    let mut manager = McpManager::new();
    manager.connect("auth", &server.config).await.unwrap();
    {
        let headers = fixture.headers.lock().unwrap();
        assert_eq!(headers[0]["x-test"], value);
        assert_eq!(headers[0]["authorization"], format!("Bearer {value}"));
    }
    let serialized = serde_json::to_string(&manager.connections["auth"].config).unwrap();
    assert!(!serialized.contains(&value));
    assert!(!format!("{:?}", server.config).contains(&value));
    let response = manager.connections["auth"]
        .request("tools/call", json!({"name":"credentials","arguments":{}}))
        .await
        .unwrap();
    let result = super::super::content::from_mcp(response, "fixture");
    assert!(result.output.contains("[redacted]"));
    assert!(!serde_json::to_string(&result).unwrap().contains(&value));
    manager.shutdown().await;
    server.config.headers.insert(
        "X-Test".into(),
        "env:SPEC_AI_MCP_NONEXISTENT_TEST_CREDENTIAL".into(),
    );
    let error = manager
        .connect("missing", &server.config)
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains("SPEC_AI_MCP_NONEXISTENT_TEST_CREDENTIAL"));
    assert!(!error.contains(&value));
}

#[test]
fn identities_are_bounded_and_collision_resistant() {
    let a = tool_identity("a.b", "x");
    assert_ne!(a, tool_identity("a_b", "x"));
    assert_ne!(tool_identity("a", "b__c"), tool_identity("a__b", "c"));
    let long = tool_identity(&"x".repeat(100), "ø");
    assert!(long.len() <= 64);
    assert!(
        long.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    );
}

#[test]
fn bounds_and_legacy_tool_rows() {
    let legacy: ToolResult =
        serde_json::from_value(json!({"success":true,"output":"old","error":null})).unwrap();
    assert!(legacy.content.is_empty());
    let result = super::super::content::from_mcp(
        json!({"content":[{"type":"image","mimeType":"image/png",
        "data":STANDARD.encode(vec![0;super::super::content::MAX_BLOCK_BYTES+1])}]}),
        "fixture",
    );
    assert!(result.output.contains("exceeds 5 MB"));
    assert!(result.images(None).is_empty());
}

const STDIO_FIXTURE: &str = r#"
import sys,json
for line in sys.stdin:
    r=json.loads(line)
    if "id" not in r: continue
    m=r["method"]
    if m=="initialize":
        result={"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}
    elif m=="tools/list":
        result={"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}
    elif m=="tools/call":
        result={"content":[{"type":"text","text":"stdio called "+r["params"]["name"]}]}
    else: result={}
    print(json.dumps({"jsonrpc":"2.0","id":r["id"],"result":result}),flush=True)
"#;

#[tokio::test]
async fn stdio_process_call_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.py");
    std::fs::write(&path, STDIO_FIXTURE).unwrap();
    let config = McpServerConfig {
        command: "python3".into(),
        args: vec!["-u".into(), path.to_string_lossy().into()],
        timeout_secs: 3,
        ..Default::default()
    };
    let mut manager = McpManager::new();
    manager.connect("stdio", &config).await.unwrap();
    let tools = manager.list_tools().await;
    assert_eq!(
        tools[0].execute(json!({})).await.unwrap().output,
        "stdio called echo"
    );
    manager.shutdown().await;
    assert!(manager.connections["stdio"].service.lock().await.is_none());
}

const NOISY_STDIO_FIXTURE: &str = r#"
import sys,json
sys.stderr.write("\x1b[31mSTDIO_MCP_STARTUP_STDERR_LEAK\x1b[0m\nline two\n")
sys.stderr.flush()
for line in sys.stdin:
    r=json.loads(line)
    if "id" not in r: continue
    m=r["method"]
    if m=="initialize":
        result={"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"noisy","version":"1"}}
    elif m=="tools/list":
        result={"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}
    elif m=="tools/call":
        sys.stderr.write("STDIO_MCP_TOOL_CALL_STDERR_LEAK\n")
        sys.stderr.flush()
        result={"content":[{"type":"text","text":"noisy ok"}]}
    else: result={}
    print(json.dumps({"jsonrpc":"2.0","id":r["id"],"result":result}),flush=True)
"#;

const CRASHING_STDIO_FIXTURE: &str = r#"
import sys
sys.stderr.write("Traceback (most recent call last):\n  STDIO_MCP_CRASH_STDERR_LEAK\n")
sys.stderr.flush()
sys.exit(1)
"#;

#[tokio::test]
async fn stdio_child_stderr_is_isolated_from_parent_stderr() {
    const CHILD_ENV: &str = "SPEC_AI_MCP_STDERR_ISOLATION_CHILD";
    if std::env::var(CHILD_ENV).is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let noisy_path = dir.path().join("noisy.py");
        let crash_path = dir.path().join("crash.py");
        std::fs::write(&noisy_path, NOISY_STDIO_FIXTURE).unwrap();
        std::fs::write(&crash_path, CRASHING_STDIO_FIXTURE).unwrap();

        let noisy_cfg = McpServerConfig {
            command: "python3".into(),
            args: vec!["-u".into(), noisy_path.to_string_lossy().into()],
            timeout_secs: 3,
            ..Default::default()
        };
        let mut manager = McpManager::new();
        manager.connect("noisy", &noisy_cfg).await.unwrap();
        let tools = manager.list_tools().await;
        assert_eq!(
            tools[0].execute(json!({})).await.unwrap().output,
            "noisy ok"
        );
        manager.shutdown().await;

        let crash_cfg = McpServerConfig {
            command: "python3".into(),
            args: vec!["-u".into(), crash_path.to_string_lossy().into()],
            timeout_secs: 3,
            ..Default::default()
        };
        assert!(manager.connect("crashing", &crash_cfg).await.is_err());
        return;
    }

    let exe = std::env::current_exe().unwrap();
    let output = std::process::Command::new(&exe)
        .args([
            "--exact",
            "tools::mcp::tests::stdio_child_stderr_is_isolated_from_parent_stderr",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "child test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        stderr
    );
    assert!(
        !stderr.contains("STDIO_MCP_STARTUP_STDERR_LEAK")
            && !stderr.contains("STDIO_MCP_TOOL_CALL_STDERR_LEAK")
            && !stderr.contains("STDIO_MCP_CRASH_STDERR_LEAK"),
        "stdio MCP child stderr leaked to parent stderr: {stderr:?}"
    );
    assert!(
        stderr.is_empty(),
        "expected zero bytes on parent stderr, got: {stderr:?}"
    );
}

#[test]
fn sanitize_connect_error_strips_ansi_control_chars_and_prefix() {
    let err = anyhow!(
        "MCP server 'broken' is unavailable: \x1b[31mstdio\x1b[0m\n\tinitialization\r\nfailed"
    );
    assert_eq!(
        sanitize_connect_error("broken", &err),
        "stdio initialization failed"
    );

    let long = anyhow!("x".repeat(300));
    let sanitized = sanitize_connect_error("broken", &long);
    assert!(sanitized.ends_with("..."));
    assert_eq!(
        sanitized.chars().count(),
        MAX_CONNECT_FAILURE_REASON_CHARS + 3
    );
}
