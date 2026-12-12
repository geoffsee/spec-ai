pub mod builtin;
pub mod content;
pub mod mcp;
pub mod plugin_adapter;
pub mod project_mcp;
pub use content::ToolContent;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{Instrument, debug};

use self::builtin::{
    ActivateSkillTool, AudioTranscriptionTool, BashTool, EchoTool, FileEditTool, FileExtractTool,
    FileReadTool, FileWriteTool, GenerateCodeTool, GraphTool, GrepTool, MathTool, PromptUserTool,
    RgTool, SearchTool, ShellTool,
};

#[cfg(feature = "api")]
use self::builtin::WebSearchTool;

#[cfg(feature = "web-scraping")]
use self::builtin::WebScraperTool;
use crate::agent::model::ModelProvider;
use crate::agent::safety::RunSafetyBudget;
use crate::embeddings::EmbeddingsClient;
use crate::persistence::Persistence;
use spec_ai_config::config::McpConfig;
use std::path::PathBuf;

pub use plugin_adapter::PluginToolAdapter;

#[cfg(feature = "openai")]
use async_openai::types::chat::ChatCompletionTool;

/// Result of tool execution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    /// Whether execution succeeded
    pub success: bool,
    /// Output from the tool
    pub output: String,
    /// Error message if execution failed
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

/// Which process stream a live output line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolOutputStream {
    Stdout,
    Stderr,
}

/// Receives live output lines from a running tool.
pub type ToolOutputSink = Arc<dyn Fn(ToolOutputStream, &str) + Send + Sync>;

/// Per-invocation context passed to tools that need run-level guardrails.
#[derive(Clone, Default)]
pub struct ToolExecutionContext {
    pub safety: Option<RunSafetyBudget>,
    pub persistence: Option<Persistence>,
    pub effort: Option<crate::config::Effort>,
    pub delegation_depth: usize,
    /// Stable model/tool invocation identity, never taken from tool arguments.
    pub invocation_key: Option<String>,
    pub run_id: Option<String>,
    /// Live output sink; tools that do not stream ignore it.
    pub output_sink: Option<ToolOutputSink>,
    /// Session whose file reads count for freshness checks and checkpoints.
    pub session_id: Option<String>,
    /// Directory file writes must stay inside, overriding the project root.
    pub file_root: Option<PathBuf>,
}

impl ToolResult {
    /// Create a successful result
    pub fn success(output: impl Into<String>) -> Self {
        Self {
            success: true,
            output: output.into(),
            error: None,
            content: Vec::new(),
            structured_content: None,
        }
    }

    /// Create a failure result
    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            success: false,
            output: String::new(),
            error: Some(error.into()),
            content: Vec::new(),
            structured_content: None,
        }
    }
}

/// Trait for all tools that can be executed by the agent
#[async_trait]
pub trait Tool: Send + Sync {
    /// Unique name of the tool
    fn name(&self) -> &str;

    /// Human-readable description of what the tool does
    fn description(&self) -> &str;

    /// JSON Schema describing the tool's parameters
    fn parameters(&self) -> Value;

    /// Whether this call only reads, so it may run in plan mode. Only
    /// built-in tools that are known not to change anything return true.
    fn is_read_only(&self, _args: &Value) -> bool {
        false
    }

    /// Execute the tool with the given arguments
    async fn execute(&self, args: Value) -> Result<ToolResult>;

    /// Execute with run context. Tools that do not need context use `execute`.
    async fn execute_with_context(
        &self,
        args: Value,
        _context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        self.execute(args).await
    }
}

/// Registry for managing and executing tools
pub struct ToolRegistry {
    tools: Mutex<BTreeMap<String, Arc<dyn Tool>>>,
    /// Read-only planning mode; every execution path goes through
    /// `execute_with_context`, which enforces it.
    plan_mode: Arc<AtomicBool>,
    mcp: Mutex<Option<Arc<mcp::McpManager>>>,
}

impl ToolRegistry {
    /// Create a new empty tool registry
    pub fn new() -> Self {
        Self {
            tools: Mutex::new(BTreeMap::new()),
            plan_mode: Arc::new(AtomicBool::new(false)),
            mcp: Mutex::new(None),
        }
    }

    /// Turn read-only planning mode on or off for every user of this registry.
    pub fn set_plan_mode(&self, enabled: bool) {
        self.plan_mode.store(enabled, Ordering::SeqCst);
    }

    pub fn plan_mode(&self) -> bool {
        self.plan_mode.load(Ordering::SeqCst)
    }

    /// `Err(reason)` when plan mode is on and this call is not read-only.
    pub fn check_plan_mode(&self, name: &str, args: &Value) -> std::result::Result<(), String> {
        if !self.plan_mode() {
            return Ok(());
        }
        crate::agent::plan::check(name, self.get(name).as_deref(), args)
    }

    /// Create a registry populated with all built-in tools.
    ///
    /// Tools that require persistence (e.g., `graph`) are only registered when
    /// an [`Arc<Persistence>`] is provided.
    #[allow(unused_variables)]
    pub fn with_builtin_tools(
        persistence: Option<Arc<Persistence>>,
        embeddings: Option<EmbeddingsClient>,
        code_model_provider: Option<Arc<dyn ModelProvider>>,
        skills_dirs: Vec<PathBuf>,
    ) -> Self {
        let registry = Self::new();
        for name in crate::jobs::JOB_TOOLS {
            registry.register(Arc::new(crate::jobs::JobTool::unbound(name)));
        }

        // Register all built-in tools
        registry.register(Arc::new(EchoTool::new()));
        registry.register(Arc::new(MathTool::new()));
        let files = Arc::new(crate::files::FileService::from_persistence(
            persistence.as_deref(),
        ));
        registry.register(Arc::new(FileReadTool::with_service(files.clone())));
        registry.register(Arc::new(FileExtractTool::new()));
        registry.register(Arc::new(FileWriteTool::with_service(files.clone())));
        registry.register(Arc::new(FileEditTool::with_service(files)));
        registry.register(Arc::new(PromptUserTool::new()));
        registry.register(Arc::new(SearchTool::new()));
        registry.register(Arc::new(GrepTool::new()));
        registry.register(Arc::new(RgTool::new()));
        registry.register(Arc::new(BashTool::new()));
        registry.register(Arc::new(ShellTool::new()));
        if !skills_dirs.is_empty() {
            registry.register(Arc::new(ActivateSkillTool::new(skills_dirs)));
        }
        if let Some(provider) = code_model_provider {
            registry.register(Arc::new(GenerateCodeTool::new(provider)));
        }

        // Register web search if api feature is enabled
        #[cfg(feature = "api")]
        registry.register(Arc::new(WebSearchTool::new().with_embeddings(embeddings)));

        // Register web scraper if feature is enabled
        #[cfg(feature = "web-scraping")]
        registry.register(Arc::new(WebScraperTool::new()));

        if let Some(persistence) = persistence {
            registry.register(Arc::new(GraphTool::new(persistence.clone())));
            registry.register(Arc::new(AudioTranscriptionTool::with_persistence(
                persistence,
            )));
        } else {
            registry.register(Arc::new(AudioTranscriptionTool::new()));
        }

        tracing::debug!("ToolRegistry created with {} tools", registry.len());
        for name in registry.list() {
            tracing::debug!("  - Tool: {}", name);
        }

        registry
    }

    /// A registry holding only the named tools of this one.
    pub fn restricted_to(&self, names: &[&str]) -> Self {
        let restricted = Self {
            tools: Mutex::new(BTreeMap::new()),
            plan_mode: self.plan_mode.clone(),
            mcp: Mutex::new(self.mcp.lock().unwrap().clone()),
        };
        for name in names {
            if let Some(tool) = self.get(name) {
                restricted.register(tool);
            }
        }
        restricted
    }

    /// Register a tool in the registry
    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        self.tools.lock().unwrap().insert(name, tool);
    }

    /// Get a tool by name
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.lock().unwrap().get(name).cloned()
    }

    /// List all registered tool names
    pub fn list(&self) -> Vec<String> {
        self.tools
            .lock()
            .unwrap()
            .keys()
            .map(|s| s.to_string())
            .collect()
    }

    /// Check if a tool is registered
    pub fn has(&self, name: &str) -> bool {
        self.tools.lock().unwrap().contains_key(name)
    }

    /// Execute a tool by name with the given arguments
    pub async fn execute(&self, name: &str, args: Value) -> Result<ToolResult> {
        self.execute_with_context(name, args, ToolExecutionContext::default())
            .await
    }

    /// Execute a tool by name with run context.
    pub async fn execute_with_context(
        &self,
        name: &str,
        args: Value,
        context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        if let Err(reason) = self.check_plan_mode(name, &args) {
            return Ok(ToolResult::failure(format!(
                "Tool '{name}' was denied: {reason}"
            )));
        }
        let tool = self
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("Tool not found: {}", name))?;

        debug!("Executing tool '{}'", name);
        let start = Instant::now();
        let span = tracing::info_span!("tool.execute", tool_name = %name);
        let blobs = context
            .persistence
            .as_ref()
            .and_then(|p| p.project_storage_dir())
            .map(|d| d.join("blobs"));
        let mut result = async { tool.execute_with_context(args, context).await }
            .instrument(span)
            .await;
        if let (Ok(result), Some(root)) = (&mut result, blobs) {
            result.store_blobs(&root)?;
        }
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        let success = matches!(&result, Ok(res) if res.success);
        spec_ai_otel::instrument::record_histogram(
            "tool.execute",
            duration_ms,
            &[
                spec_ai_otel::KeyValue::new("tool.name", name.to_string()),
                spec_ai_otel::KeyValue::new(
                    "outcome",
                    if success {
                        spec_ai_otel::Outcome::Success.as_str()
                    } else {
                        spec_ai_otel::Outcome::Error.as_str()
                    },
                ),
            ],
        );
        spec_ai_otel::instrument::record_counter(
            "tool.execute",
            1,
            &[
                spec_ai_otel::KeyValue::new("tool.name", name.to_string()),
                spec_ai_otel::KeyValue::new(
                    "outcome",
                    if success {
                        spec_ai_otel::Outcome::Success.as_str()
                    } else {
                        spec_ai_otel::Outcome::Error.as_str()
                    },
                ),
            ],
        );
        match &result {
            Ok(res) => {
                debug!(
                    "Tool '{}' completed: success={}, error={:?}",
                    name, res.success, res.error
                );
            },
            Err(err) => {
                debug!("Tool '{}' failed to execute: {}", name, err);
            },
        }
        result
    }

    /// Get the number of registered tools
    pub fn len(&self) -> usize {
        self.tools.lock().unwrap().len()
    }

    /// Check if the registry is empty
    pub fn is_empty(&self) -> bool {
        self.tools.lock().unwrap().is_empty()
    }

    /// Load plugins from a directory and register their tools
    ///
    /// # Arguments
    /// * `dir` - Directory containing plugin libraries
    /// * `allow_override` - Whether plugins can override built-in tools
    ///
    /// # Returns
    /// Statistics about the loading process
    pub fn load_plugins(
        &mut self,
        dir: &std::path::Path,
        allow_override: bool,
    ) -> anyhow::Result<spec_ai_plugin::LoadStats> {
        use spec_ai_plugin::{PluginLoader, expand_tilde};

        let expanded_dir = expand_tilde(dir);

        let mut loader = PluginLoader::new();
        let stats = loader.load_directory(&expanded_dir)?;

        // Register tools from plugins
        for (tool_ref, plugin_name) in loader.all_tools() {
            let adapter = match PluginToolAdapter::new(tool_ref, plugin_name) {
                Ok(a) => a,
                Err(e) => {
                    tracing::warn!(
                        "Failed to create adapter for tool from {}: {}",
                        plugin_name,
                        e
                    );
                    continue;
                },
            };

            let tool_name = adapter.name().to_string();

            // Check for conflicts with built-in tools
            if self.has(&tool_name) {
                if allow_override {
                    tracing::info!(
                        "Plugin tool '{}' from '{}' overriding built-in tool",
                        tool_name,
                        plugin_name
                    );
                } else {
                    tracing::warn!(
                        "Plugin tool '{}' from '{}' would override built-in, skipping (set allow_override_builtin=true to allow)",
                        tool_name,
                        plugin_name
                    );
                    continue;
                }
            }

            tracing::debug!(
                "Registering plugin tool '{}' from '{}'",
                tool_name,
                plugin_name
            );
            self.register(Arc::new(adapter));
        }

        Ok(stats)
    }

    /// Load MCP servers and register their tools
    pub async fn load_mcp_servers(&self, config: &McpConfig) -> anyhow::Result<()> {
        if !config.enabled {
            return Ok(());
        }

        // T03: MCP server connect success/failure counts.
        let mut manager = crate::tools::mcp::McpManager::new();
        for (name, server_config) in &config.servers {
            if server_config.disabled {
                tracing::info!("MCP server '{}' is disabled; not launching it", name);
                continue;
            }
            let connect_result = manager.connect(name, server_config).await;
            crate::agent::telemetry::record_mcp_connect(if connect_result.is_ok() {
                spec_ai_otel::Outcome::Success
            } else {
                spec_ai_otel::Outcome::Error
            });
            if let Err(e) = connect_result {
                tracing::error!("Failed to connect to MCP server '{}': {}", name, e);
            }
        }

        for adapter in manager.list_tools().await {
            tracing::info!("Registering MCP tool: {}", adapter.name());
            if !self.has(adapter.name()) {
                self.register(Arc::new(adapter));
            } else {
                tracing::warn!("MCP tool identity collision; skipping {}", adapter.name());
            }
        }

        let manager = Arc::new(manager);
        if !manager.is_empty() {
            for &(name, operation) in mcp::INSPECTION_TOOLS {
                if !self.has(name) {
                    self.register(Arc::new(mcp::McpInspectionTool {
                        manager: manager.clone(),
                        name,
                        operation,
                    }));
                }
            }
            *self.mcp.lock().unwrap() = Some(manager);
        }
        Ok(())
    }

    pub fn mcp_manager(&self) -> Option<Arc<mcp::McpManager>> {
        self.mcp.lock().unwrap().clone()
    }

    pub async fn shutdown_mcp(&self) {
        if let Some(manager) = self.mcp_manager() {
            manager.shutdown().await;
        }
    }

    /// Convert all tools in the registry to OpenAI ChatCompletionTool format.
    ///
    /// Used by providers that support native function calling (OpenAI-compatible,
    /// including MLX and LM Studio when enabled).
    #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
    pub fn to_openai_tools(&self) -> Vec<ChatCompletionTool> {
        use crate::agent::function_calling::tool_to_openai_function;

        let tools = self.tools.lock().unwrap();
        tools
            .values()
            .map(|tool| {
                tool_to_openai_function(tool.name(), tool.description(), &tool.parameters())
            })
            .collect()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyTool;

    #[async_trait]
    impl Tool for DummyTool {
        fn name(&self) -> &str {
            "dummy"
        }

        fn description(&self) -> &str {
            "A dummy tool for testing"
        }

        fn parameters(&self) -> Value {
            serde_json::json!({
                "type": "object",
                "properties": {}
            })
        }

        async fn execute(&self, _args: Value) -> Result<ToolResult> {
            Ok(ToolResult::success("dummy output"))
        }
    }

    #[tokio::test]
    async fn test_register_and_get_tool() {
        let registry = ToolRegistry::new();
        let tool = Arc::new(DummyTool);

        registry.register(tool.clone());

        assert!(registry.has("dummy"));
        assert!(registry.get("dummy").is_some());
        assert_eq!(registry.len(), 1);
    }

    #[tokio::test]
    async fn test_list_tools() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(DummyTool));

        let tools = registry.list();
        assert_eq!(tools.len(), 1);
        assert!(tools.contains(&"dummy".to_string()));
    }

    #[tokio::test]
    async fn test_execute_tool() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(DummyTool));
        let result = registry.execute("dummy", Value::Null).await.unwrap();
        assert!(result.success);
        assert_eq!(result.output, "dummy output");
    }

    #[tokio::test]
    async fn test_execute_nonexistent_tool() {
        let registry = ToolRegistry::new();
        let result = registry.execute("nonexistent", Value::Null).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_tool_result_success() {
        let result = ToolResult::success("test output");
        assert!(result.success);
        assert_eq!(result.output, "test output");
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn test_tool_result_failure() {
        let result = ToolResult::failure("test error");
        assert!(!result.success);
        assert_eq!(result.error, Some("test error".to_string()));
    }
}
