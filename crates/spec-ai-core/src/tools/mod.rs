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
    ActivateSkillTool, FileEditTool, FileReadTool, FileWriteTool, GenerateCodeTool, PromptUserTool,
    RgTool, ShellTool,
};

#[cfg(any(feature = "api", feature = "web-scraping"))]
use self::builtin::WebTool;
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

/// Options controlling which optional built-in tools are registered by default.
#[derive(Debug, Clone, Copy)]
pub struct BuiltinToolsOptions {
    /// Whether interactive terminal tools such as `prompt_user` may be registered.
    /// Even when `true`, `prompt_user` is only registered if stdin/stdout is a live TTY
    /// not owned by a full-screen frontend.
    pub interactive: bool,
}

impl Default for BuiltinToolsOptions {
    fn default() -> Self {
        Self {
            interactive: PromptUserTool::is_interactive_available(),
        }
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

    /// Create a registry populated with the default built-in tool surface.
    ///
    /// Registers flat hot-path coding tools (`file_read`, `file_write`, `file_edit`, `rg`,
    /// `shell`) plus `web` (when web features are compiled in), and conditionally attaches
    /// `prompt_user`, `activate_skill`, and `generate_code` only when active.
    /// Supervised job tools (`jobs`) are omitted until bound via `JobRuntime::bind`.
    pub fn with_builtin_tools(
        persistence: Option<Arc<Persistence>>,
        embeddings: Option<EmbeddingsClient>,
        code_model_provider: Option<Arc<dyn ModelProvider>>,
        skills_dirs: Vec<PathBuf>,
    ) -> Self {
        Self::with_builtin_tools_options(
            persistence,
            embeddings,
            code_model_provider,
            skills_dirs,
            BuiltinToolsOptions::default(),
        )
    }

    /// Create a registry populated with the default built-in tool surface using explicit options.
    pub fn with_builtin_tools_options(
        persistence: Option<Arc<Persistence>>,
        embeddings: Option<EmbeddingsClient>,
        code_model_provider: Option<Arc<dyn ModelProvider>>,
        skills_dirs: Vec<PathBuf>,
        options: BuiltinToolsOptions,
    ) -> Self {
        Self::with_builtin_tools_with_web(
            persistence,
            embeddings,
            code_model_provider,
            skills_dirs,
            options,
            true,
        )
    }

    /// Create a registry populated with the default built-in tool surface, allowing callers
    /// to explicitly enable or omit the categorical `web` tool (e.g. for offline/disabled runs).
    #[allow(unused_variables)]
    pub fn with_builtin_tools_with_web(
        persistence: Option<Arc<Persistence>>,
        embeddings: Option<EmbeddingsClient>,
        code_model_provider: Option<Arc<dyn ModelProvider>>,
        skills_dirs: Vec<PathBuf>,
        options: BuiltinToolsOptions,
        enable_web: bool,
    ) -> Self {
        let registry = Self::new();

        // Flat hot-path coding tools
        let files = Arc::new(crate::files::FileService::from_persistence(
            persistence.as_deref(),
        ));
        registry.register(Arc::new(FileReadTool::with_service(files.clone())));
        registry.register(Arc::new(FileWriteTool::with_service(files.clone())));
        registry.register(Arc::new(FileEditTool::with_service(files)));
        registry.register(Arc::new(RgTool::new()));
        registry.register(Arc::new(ShellTool::new()));

        // Categorical web tool (only attached when enabled and compiled with web features).
        // Supervised `jobs` tool is intentionally omitted here and registered only when a
        // `JobRuntime` binds to this registry via `JobRuntime::bind`.
        #[cfg(any(feature = "api", feature = "web-scraping"))]
        if enable_web {
            registry.register(Arc::new(WebTool::new(embeddings)));
        }

        // Contextual / interactive tools (only attached when active)
        if options.interactive && PromptUserTool::is_interactive_available() {
            registry.register(Arc::new(PromptUserTool::new()));
        }
        if !skills_dirs.is_empty()
            && !crate::agent::skills::SkillScanner::new(skills_dirs.clone())
                .scan()
                .is_empty()
        {
            registry.register(Arc::new(ActivateSkillTool::new(skills_dirs)));
        }
        if let Some(provider) = code_model_provider {
            registry.register(Arc::new(GenerateCodeTool::new(provider)));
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

    /// Remove a tool from the registry by name, returning it if present.
    pub fn unregister(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.lock().unwrap().remove(name)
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
                let reason = mcp::sanitize_connect_error(name, &e);
                tracing::error!("Failed to connect to MCP server '{}': {}", name, reason);
                manager.record_failure(name, reason);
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
        }
        if !manager.is_empty() || manager.has_failures() {
            *self.mcp.lock().unwrap() = Some(manager);
        } else {
            *self.mcp.lock().unwrap() = None;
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

    /// Convert all tools in the registry to Anthropic Tool format.
    #[cfg(feature = "anthropic")]
    pub fn to_anthropic_tools(&self) -> Vec<crate::agent::providers::anthropic::Tool> {
        let tools = self.tools.lock().unwrap();
        tools
            .values()
            .map(|tool| crate::agent::providers::anthropic::Tool {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                input_schema: tool.parameters(),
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

    #[test]
    fn default_builtin_tool_surface_is_compact_and_deduplicated() {
        let registry = ToolRegistry::with_builtin_tools_options(
            None,
            None,
            None,
            Vec::new(),
            BuiltinToolsOptions { interactive: false },
        );
        let names = registry.list();

        // Core flat coding tools (+ web when feature-enabled); unbound `jobs` and
        // inactive optional tools (`activate_skill`, `generate_code`, `prompt_user`) are omitted.
        #[cfg(any(feature = "api", feature = "web-scraping"))]
        assert_eq!(names.len(), 6, "unexpected default tools: {names:?}");
        #[cfg(not(any(feature = "api", feature = "web-scraping")))]
        assert_eq!(names.len(), 5, "unexpected default tools: {names:?}");

        for required in ["file_read", "file_write", "file_edit", "rg", "shell"] {
            assert!(
                registry.has(required),
                "expected core tool '{required}' in {names:?}"
            );
        }
        #[cfg(any(feature = "api", feature = "web-scraping"))]
        assert!(
            registry.has("web"),
            "expected categorical 'web' tool in {names:?}"
        );

        for excluded in [
            "jobs",
            "activate_skill",
            "generate_code",
            "bash",
            "grep",
            "search",
            "echo",
            "math",
            "calculator",
            "prompt_user",
            "audio_transcription",
            "file_extract",
            "graph",
            "web_search",
            "web_scraper",
            "spawn_agent",
            "start_process",
            "list_jobs",
            "get_job",
            "read_job_output",
            "wait_job",
            "cancel_job",
            "submit_job_graph",
            "apply_job_artifact",
        ] {
            assert!(
                !registry.has(excluded),
                "unexpected legacy/redundant/inactive tool '{excluded}' in default surface: {names:?}"
            );
        }
    }

    #[test]
    fn omits_activate_skill_when_no_skills_discovered_and_includes_when_present() {
        let empty_dir = tempfile::tempdir().unwrap();
        let missing_dir = empty_dir.path().join("does-not-exist");

        let empty_registry = ToolRegistry::with_builtin_tools_options(
            None,
            None,
            None,
            vec![empty_dir.path().to_path_buf(), missing_dir],
            BuiltinToolsOptions { interactive: false },
        );
        assert!(
            !empty_registry.has("activate_skill"),
            "activate_skill should be omitted when 0 skills are discovered"
        );
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            !empty_registry
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "activate_skill")
        );

        let skill_dir = empty_dir.path().join("demo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo\n",
        )
        .unwrap();

        let populated_registry = ToolRegistry::with_builtin_tools_options(
            None,
            None,
            None,
            vec![empty_dir.path().to_path_buf()],
            BuiltinToolsOptions { interactive: false },
        );
        assert!(
            populated_registry.has("activate_skill"),
            "activate_skill should be registered when at least one skill is discovered"
        );
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            populated_registry
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "activate_skill")
        );
    }

    #[test]
    fn omits_generate_code_when_unset_and_includes_when_provider_supplied() {
        let without_code = ToolRegistry::with_builtin_tools_options(
            None,
            None,
            None,
            Vec::new(),
            BuiltinToolsOptions { interactive: false },
        );
        assert!(!without_code.has("generate_code"));
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            !without_code
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "generate_code")
        );

        let with_code = ToolRegistry::with_builtin_tools_options(
            None,
            None,
            Some(Arc::new(crate::agent::providers::MockProvider::default())),
            Vec::new(),
            BuiltinToolsOptions { interactive: false },
        );
        assert!(with_code.has("generate_code"));
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            with_code
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "generate_code")
        );
    }

    #[cfg(any(feature = "api", feature = "web-scraping"))]
    #[test]
    fn omits_web_when_disabled_and_includes_when_enabled() {
        let offline = ToolRegistry::with_builtin_tools_with_web(
            None,
            None,
            None,
            Vec::new(),
            BuiltinToolsOptions { interactive: false },
            false,
        );
        assert!(
            !offline.has("web"),
            "web tool should be omitted when disabled"
        );
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            !offline
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "web")
        );

        let online = ToolRegistry::with_builtin_tools_with_web(
            None,
            None,
            None,
            Vec::new(),
            BuiltinToolsOptions { interactive: false },
            true,
        );
        assert!(online.has("web"), "web tool should be present when enabled");
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            online
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "web")
        );

        assert!(online.unregister("web").is_some());
        assert!(!online.has("web"));
    }

    #[test]
    fn omits_jobs_until_bound_by_job_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("jobs.duckdb")).unwrap();
        let tools = Arc::new(ToolRegistry::with_builtin_tools_options(
            Some(Arc::new(persistence.clone())),
            None,
            None,
            Vec::new(),
            BuiltinToolsOptions { interactive: false },
        ));
        assert!(
            !tools.has("jobs"),
            "jobs should be omitted when no JobRuntime is bound"
        );
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            !tools
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "jobs")
        );

        let runtime = crate::jobs::JobRuntime::with_working_root(
            persistence.clone(),
            dir.path().to_path_buf(),
            dir.path().join("jobs"),
        )
        .unwrap();
        let services = Arc::new(crate::jobs::ParentServices {
            config: crate::config::AppConfig::default(),
            profile: crate::config::AgentProfile::default(),
            agent_name: "parent".into(),
            session_id: "session-jobs-test".into(),
            provider: Arc::new(crate::agent::providers::MockProvider::default()),
            persistence,
            effort: std::sync::RwLock::new(None),
            tools: tools.clone(),
            policy: std::sync::RwLock::new(Arc::new(crate::policy::PolicyEngine::new())),
            approval_override: std::sync::RwLock::new(None),
            approval_sender: std::sync::RwLock::new(None),
            event_sender: std::sync::RwLock::new(None),
        });
        runtime.bind(services).unwrap();

        assert!(
            tools.has("jobs"),
            "jobs should be registered once JobRuntime binds"
        );
        #[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
        assert!(
            tools
                .to_openai_tools()
                .iter()
                .any(|t| t.function.name == "jobs")
        );
    }
}
