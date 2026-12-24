//! Application-level configuration
//!
//! Defines the top-level application configuration, including model settings,
//! database configuration, UI preferences, and logging.

use crate::config::agent::AgentProfile;
use anyhow::{Context, Result};
use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// Embedded default configuration file
const DEFAULT_CONFIG: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/spec-ai.config.toml"));

/// Configuration file name
const CONFIG_FILE_NAME: &str = "spec-ai.config.toml";

#[cfg(test)]
mod phase4_tests {
    use super::*;
    #[test]
    fn samples_and_effort_settings_parse() {
        for text in [
            DEFAULT_CONFIG,
            include_str!("../../../../spec-ai.config.toml"),
            include_str!("../../../spec-ai/spec-ai.config.toml"),
            include_str!("../../../spec-ai-tui-app/spec-ai.config.toml"),
        ] {
            let config: AppConfig = toml::from_str(text).unwrap();
            assert_eq!(config.ui.osc52, Osc52Mode::Auto);
        }
        let config: AppConfig = toml::from_str("[model]\nprovider = 'mock'\ndefault_effort = 'xhigh'\neffort_routes = { high = 'grok-4.7' }\n[ui]\nprompt = '> '\ntheme = 'default'\nosc52 = 'never'").unwrap();
        assert_eq!(config.model.default_effort, Some(Effort::XHigh));
        assert_eq!(config.model.effort_routes[&Effort::High], "grok-4.7");
        assert_eq!(config.ui.osc52, Osc52Mode::Never);

        let default_eff: AppConfig = toml::from_str(
            "[model]\nprovider = 'openai'\nbase_url = 'http://127.0.0.1:8080/v1'\ndefault_effort = 'default'\nsend_reasoning_effort = true\nmax_output_tokens = 16384\n",
        )
        .unwrap();
        assert_eq!(default_eff.model.default_effort, None);
        assert_eq!(
            default_eff.model.base_url.as_deref(),
            Some("http://127.0.0.1:8080/v1")
        );
        assert!(default_eff.model.send_reasoning_effort);
        assert_eq!(default_eff.model.max_output_tokens, Some(16384));

        let off_eff: AppConfig =
            toml::from_str("[model]\nprovider = 'openai'\ndefault_effort = 'off'\n").unwrap();
        assert_eq!(off_eff.model.default_effort, Some(Effort::None));
    }

    #[test]
    fn first_run_default_templates_allow_coding_tools_and_practical_loop_limit() {
        for (name, text) in [
            ("spec-ai-config", DEFAULT_CONFIG),
            (
                "spec-ai",
                include_str!("../../../spec-ai/spec-ai.config.toml"),
            ),
            (
                "spec-ai-tui-app",
                include_str!("../../../spec-ai-tui-app/spec-ai.config.toml"),
            ),
        ] {
            let config: AppConfig = toml::from_str(text)
                .unwrap_or_else(|err| panic!("failed to parse {name} template: {err}"));
            assert!(
                config.safety.max_tool_loop_iterations >= 25,
                "{name}: expected max_tool_loop_iterations >= 25, got {}",
                config.safety.max_tool_loop_iterations
            );
            assert!(
                config.safety.max_model_calls_per_run >= config.safety.max_tool_loop_iterations,
                "{name}: max_model_calls_per_run ({}) should be >= max_tool_loop_iterations ({})",
                config.safety.max_model_calls_per_run,
                config.safety.max_tool_loop_iterations
            );

            let default_agent = config
                .agents
                .get("default")
                .unwrap_or_else(|| panic!("{name}: missing [agents.default]"));
            let denied = default_agent.denied_tools.as_deref().unwrap_or(&[]);
            for coding_tool in ["bash", "shell", "file_write", "file_read"] {
                assert!(
                    !denied.iter().any(|t| t == coding_tool),
                    "{name}: coding tool '{coding_tool}' should not be in [agents.default].denied_tools"
                );
                assert!(
                    default_agent.is_tool_allowed(coding_tool),
                    "{name}: coding tool '{coding_tool}' should be allowed for default agent"
                );
            }
        }
    }
}

/// Top-level application configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    /// Database configuration
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Model provider configuration
    #[serde(default)]
    pub model: ModelConfig,
    /// Decoupled embeddings provider configuration (overrides legacy `model.embeddings_model`)
    #[serde(default)]
    pub embeddings: Option<EmbeddingsConfig>,
    /// UI configuration
    #[serde(default)]
    pub ui: UiConfig,
    /// Logging configuration
    #[serde(default)]
    pub logging: LoggingConfig,
    /// Audio transcription configuration
    #[serde(default)]
    pub audio: AudioConfig,
    /// Mesh networking configuration
    #[serde(default)]
    pub mesh: MeshConfig,
    /// Plugin configuration for custom tools
    #[serde(default)]
    pub plugins: PluginConfig,
    /// Graph synchronization configuration
    #[serde(default)]
    pub sync: SyncConfig,
    /// Agent Skills Protocol configuration (https://agentskills.io)
    #[serde(default)]
    pub skills: SkillsConfig,
    /// Model Context Protocol (MCP) configuration
    #[serde(default)]
    pub mcp: McpConfig,
    /// HTTP API authentication configuration
    #[serde(default)]
    pub auth: AuthConfig,
    /// Recursion and cost safety configuration
    #[serde(default)]
    pub safety: SafetyConfig,
    /// Tool approval behavior for eligible tools
    #[serde(default)]
    pub approval: ApprovalConfig,
    /// Standing goal and coordination settings
    #[serde(default)]
    pub goals: GoalsConfig,
    /// Agent2Agent protocol server and remote agents
    #[serde(default)]
    pub a2a: crate::config::a2a::A2aConfig,
    /// Available agent profiles
    #[serde(default)]
    pub agents: HashMap<String, AgentProfile>,
    /// Default agent to use (if not specified)
    #[serde(default)]
    pub default_agent: Option<String>,
}

impl AppConfig {
    /// Load configuration from file or create a default configuration
    pub fn load() -> Result<Self> {
        let _span = tracing::info_span!("config.load").entered();
        // Try to load from spec-ai.config.toml in current directory
        if let Ok(content) = std::fs::read_to_string(CONFIG_FILE_NAME) {
            return toml::from_str(&content)
                .map_err(|e| anyhow::anyhow!("Failed to parse {}: {}", CONFIG_FILE_NAME, e));
        }

        // Try to load from ~/.spec-ai/spec-ai.config.toml
        if let Ok(base_dirs) =
            BaseDirs::new().ok_or(anyhow::anyhow!("Could not determine home directory"))
        {
            let home_config = base_dirs.home_dir().join(".spec-ai").join(CONFIG_FILE_NAME);
            if let Ok(content) = std::fs::read_to_string(&home_config) {
                return toml::from_str(&content).map_err(|e| {
                    anyhow::anyhow!("Failed to parse {}: {}", home_config.display(), e)
                });
            }
        }

        // Try to load from environment variable CONFIG_PATH
        if let Ok(config_path) = std::env::var("CONFIG_PATH") {
            if let Ok(content) = std::fs::read_to_string(&config_path) {
                return toml::from_str(&content)
                    .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e));
            }
        }

        // No config file found - create one from embedded default
        eprintln!(
            "No configuration file found. Creating {} with default settings...",
            CONFIG_FILE_NAME
        );
        if let Err(e) = std::fs::write(CONFIG_FILE_NAME, DEFAULT_CONFIG) {
            eprintln!("Warning: Could not create {}: {}", CONFIG_FILE_NAME, e);
            eprintln!("Continuing with default configuration in memory.");
        } else {
            eprintln!(
                "Created {}. You can edit this file to customize your settings.",
                CONFIG_FILE_NAME
            );
        }

        // Parse and return the embedded default config
        toml::from_str(DEFAULT_CONFIG)
            .map_err(|e| anyhow::anyhow!("Failed to parse embedded default config: {}", e))
    }

    /// Load configuration from a specific file path
    /// If the file doesn't exist, creates it with default settings
    pub fn load_from_file(path: &std::path::Path) -> Result<Self> {
        let _span = tracing::info_span!("config.load").entered();
        // Try to read existing file
        match std::fs::read_to_string(path) {
            Ok(content) => toml::from_str(&content).map_err(|e| {
                anyhow::anyhow!("Failed to parse config file {}: {}", path.display(), e)
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // File doesn't exist - create it with default config
                eprintln!(
                    "Configuration file not found at {}. Creating with default settings...",
                    path.display()
                );

                // Create parent directories if needed
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)
                        .context(format!("Failed to create directory {}", parent.display()))?;
                }

                // Write default config
                std::fs::write(path, DEFAULT_CONFIG).context(format!(
                    "Failed to create config file at {}",
                    path.display()
                ))?;

                eprintln!(
                    "Created {}. You can edit this file to customize your settings.",
                    path.display()
                );

                // Parse and return the embedded default config
                toml::from_str(DEFAULT_CONFIG)
                    .map_err(|e| anyhow::anyhow!("Failed to parse embedded default config: {}", e))
            },
            Err(e) => Err(anyhow::anyhow!(
                "Failed to read config file {}: {}",
                path.display(),
                e
            )),
        }
    }

    /// Validate the configuration
    pub fn validate(&self) -> Result<()> {
        for (name, server) in &self.mcp.servers {
            server
                .validate()
                .map_err(|e| anyhow::anyhow!("MCP server '{name}': {e}"))?;
        }
        // Validate model provider: must be non-empty and supported
        if self.model.provider.is_empty() {
            return Err(anyhow::anyhow!("Model provider cannot be empty"));
        }
        // Validate against known provider names independent of compile-time feature flags
        {
            let p = self.model.provider.to_lowercase();
            let known = ["mock", "openai", "anthropic", "ollama", "mlx", "lmstudio"];
            if !known.contains(&p.as_str()) {
                return Err(anyhow::anyhow!(
                    "Invalid model provider: {}",
                    self.model.provider
                ));
            }
        }

        // Validate temperature
        if self.model.temperature < 0.0 || self.model.temperature > 2.0 {
            return Err(anyhow::anyhow!(
                "Temperature must be between 0.0 and 2.0, got {}",
                self.model.temperature
            ));
        }

        self.safety.validate()?;
        self.approval.validate()?;
        self.a2a.validate()?;

        if let Some(ref embeddings) = self.embeddings {
            embeddings.validate()?;
        }

        // Validate log level
        match self.logging.level.as_str() {
            "trace" | "debug" | "info" | "warn" | "error" => {},
            _ => return Err(anyhow::anyhow!("Invalid log level: {}", self.logging.level)),
        }

        // If a default agent is specified, it must exist in the agents map
        if let Some(default_agent) = &self.default_agent {
            if !self.agents.contains_key(default_agent) {
                return Err(anyhow::anyhow!(
                    "Default agent '{}' not found in agents map",
                    default_agent
                ));
            }
        }

        Ok(())
    }

    /// Apply environment variable overrides to the configuration
    pub fn apply_env_overrides(&mut self) {
        // Helper: prefer AGENT_* over SPEC_AI_* if both present
        fn first(a: &str, b: &str) -> Option<String> {
            std::env::var(a).ok().or_else(|| std::env::var(b).ok())
        }

        if let Some(provider) = first("AGENT_MODEL_PROVIDER", "SPEC_AI_PROVIDER") {
            self.model.provider = provider;
        }
        if let Some(model_name) = first("AGENT_MODEL_NAME", "SPEC_AI_MODEL") {
            self.model.model_name = Some(model_name);
        }
        if let Some(code_model) = first("AGENT_CODE_MODEL", "SPEC_AI_CODE_MODEL") {
            self.model.code_model = Some(code_model);
        }
        if let Some(api_key_source) = first("AGENT_API_KEY_SOURCE", "SPEC_AI_API_KEY_SOURCE") {
            self.model.api_key_source = Some(api_key_source);
        }
        if let Some(temp_str) = first("AGENT_MODEL_TEMPERATURE", "SPEC_AI_TEMPERATURE") {
            if let Ok(temp) = temp_str.parse::<f32>() {
                self.model.temperature = temp;
            }
        }
        if let Some(level) = first("AGENT_LOG_LEVEL", "SPEC_AI_LOG_LEVEL") {
            self.logging.level = level;
        }
        if let Some(db_path) = first("AGENT_DB_PATH", "SPEC_AI_DB_PATH") {
            self.database.path = PathBuf::from(db_path);
        }
        if let Some(theme) = first("AGENT_UI_THEME", "SPEC_AI_UI_THEME") {
            self.ui.theme = theme;
        }
        if let Some(default_agent) = first("AGENT_DEFAULT_AGENT", "SPEC_AI_DEFAULT_AGENT") {
            self.default_agent = Some(default_agent);
        }
        if let Some(value) = first(
            "AGENT_MAX_MODEL_CALLS_PER_RUN",
            "SPEC_AI_MAX_MODEL_CALLS_PER_RUN",
        ) {
            if let Ok(parsed) = value.parse::<usize>() {
                self.safety.max_model_calls_per_run = parsed;
            }
        }
        if let Some(value) = first(
            "AGENT_MAX_TOOL_CALLS_PER_RUN",
            "SPEC_AI_MAX_TOOL_CALLS_PER_RUN",
        ) {
            if let Ok(parsed) = value.parse::<usize>() {
                self.safety.max_tool_calls_per_run = parsed;
            }
        }
        if let Some(value) = first(
            "AGENT_MAX_TOOL_LOOP_ITERATIONS",
            "SPEC_AI_MAX_TOOL_LOOP_ITERATIONS",
        ) {
            if let Ok(parsed) = value.parse::<usize>() {
                self.safety.max_tool_loop_iterations = parsed;
            }
        }
        if let Some(value) = first(
            "AGENT_MAX_TOTAL_TOKENS_PER_RUN",
            "SPEC_AI_MAX_TOTAL_TOKENS_PER_RUN",
        ) {
            if let Ok(parsed) = value.parse::<u64>() {
                self.safety.max_total_tokens_per_run = parsed;
            }
        }
        if let Some(value) = first(
            "AGENT_MAX_UNCACHED_TOKENS_PER_RUN",
            "SPEC_AI_MAX_UNCACHED_TOKENS_PER_RUN",
        ) {
            if let Ok(parsed) = value.parse::<u64>() {
                self.safety.max_uncached_tokens_per_run = Some(parsed);
            }
        }
        if let Some(value) = first(
            "AGENT_CACHED_TOKEN_BUDGET_WEIGHT",
            "SPEC_AI_CACHED_TOKEN_BUDGET_WEIGHT",
        ) {
            if let Ok(parsed) = value.parse::<f64>() {
                self.safety.cached_token_budget_weight = Some(parsed);
            }
        }
        if let Some(value) = first(
            "AGENT_MAX_OUTPUT_TOKENS_PER_CALL",
            "SPEC_AI_MAX_OUTPUT_TOKENS_PER_CALL",
        ) {
            if let Ok(parsed) = value.parse::<u32>() {
                self.safety.max_output_tokens_per_call = parsed;
            }
        }
    }

    /// Get a summary of the configuration
    pub fn summary(&self) -> String {
        let mut summary = String::new();
        summary.push_str("Configuration loaded:\n");
        summary.push_str(&format!("Database: {}\n", self.database.path.display()));
        summary.push_str(&format!("Model Provider: {}\n", self.model.provider));
        if let Some(model) = &self.model.model_name {
            summary.push_str(&format!("Model Name: {}\n", model));
        }
        if let Some(code_model) = &self.model.code_model {
            summary.push_str(&format!("Code Model: {}\n", code_model));
        }
        summary.push_str(&format!("Temperature: {}\n", self.model.temperature));
        if let Some(effort) = self.model.default_effort {
            summary.push_str(&format!("Default Effort: {}\n", effort));
        }
        summary.push_str(&format!("Logging Level: {}\n", self.logging.level));
        summary.push_str(&format!("Approval Mode: {}\n", self.approval.mode.as_str()));
        summary.push_str(&format!("UI Theme: {}\n", self.ui.theme));
        summary.push_str(&format!("Available Agents: {}\n", self.agents.len()));
        if let Some(default) = &self.default_agent {
            summary.push_str(&format!("Default Agent: {}\n", default));
        }
        summary
    }
}

/// Approval behavior for tool calls after capability and policy filters pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalConfig {
    /// Default approval mode for eligible tools.
    #[serde(default = "default_approval_mode")]
    pub mode: ApprovalMode,
    /// Per-tool approval overrides keyed by registered tool name.
    #[serde(default)]
    pub tools: HashMap<String, ApprovalMode>,
}

impl ApprovalConfig {
    pub fn validate(&self) -> Result<()> {
        for tool_name in self.tools.keys() {
            if tool_name.trim().is_empty() {
                return Err(anyhow::anyhow!(
                    "approval.tools contains an empty tool name"
                ));
            }
        }
        Ok(())
    }

    pub fn mode_for_tool(&self, tool_name: &str) -> ApprovalMode {
        self.tools.get(tool_name).copied().unwrap_or(self.mode)
    }
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        Self {
            mode: default_approval_mode(),
            tools: HashMap::new(),
        }
    }
}

/// Tool approval mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// Prompt the user for every eligible tool call.
    Ask,
    /// Ask the configured model to approve or deny the tool call.
    Auto,
    /// Approve the matching tool without prompting.
    Allow,
    /// Approve all eligible tools without prompting.
    AllowAll,
    /// Deny the matching tool without prompting.
    Deny,
}

impl ApprovalMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApprovalMode::Ask => "ask",
            ApprovalMode::Auto => "auto",
            ApprovalMode::Allow => "allow",
            ApprovalMode::AllowAll => "allow_all",
            ApprovalMode::Deny => "deny",
        }
    }

    pub fn is_allowing(&self) -> bool {
        matches!(self, ApprovalMode::Allow | ApprovalMode::AllowAll)
    }
}

fn default_approval_mode() -> ApprovalMode {
    ApprovalMode::Ask
}

/// Database configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// Path to the global session catalog. Project databases live in a
    /// `projects/` directory beside it.
    #[serde(default = "crate::persistence::storage::default_catalog_path")]
    pub path: PathBuf,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: crate::persistence::storage::default_catalog_path(),
        }
    }
}

/// Reasoning effort requested for model calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    #[serde(rename = "none", alias = "off")]
    None,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
}

impl Effort {
    pub const ALL: [Effort; 5] = [
        Effort::None,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Effort::None => "none",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Some(Effort::None),
            "low" => Some(Effort::Low),
            "medium" | "med" => Some(Effort::Medium),
            "high" => Some(Effort::High),
            "xhigh" | "x-high" | "extra-high" => Some(Effort::XHigh),
            _ => None,
        }
    }
}

fn deserialize_optional_effort<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Effort>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(deserializer)?;
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
                Ok(None)
            } else {
                Effort::parse(trimmed).map(Some).ok_or_else(|| {
                    serde::de::Error::custom(format!(
                        "invalid effort '{trimmed}'; expected none, off, low, medium, high, xhigh, or default"
                    ))
                })
            }
        },
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// When copy commands may fall back to the OSC 52 terminal clipboard sequence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Osc52Mode {
    /// Use OSC 52 only when the native clipboard fails and stderr is a terminal.
    #[default]
    Auto,
    /// Always emit OSC 52 as well as trying the native clipboard.
    Always,
    /// Never emit OSC 52.
    Never,
}

/// Model provider configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Provider name (e.g., "openai", "anthropic", "mlx", "lmstudio", "mock")
    pub provider: String,
    /// Model name to use (e.g., "gpt-5", "claude-opus-4-8")
    #[serde(default)]
    pub model_name: Option<String>,
    /// Dedicated text model for code generation/review tasks
    #[serde(default)]
    pub code_model: Option<String>,
    /// Embeddings model name (optional, for semantic search)
    #[serde(default)]
    pub embeddings_model: Option<String>,
    /// API key source (e.g., environment variable name or path)
    #[serde(default)]
    pub api_key_source: Option<String>,
    /// Optional base URL for OpenAI-compatible HTTP endpoints.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Default temperature for model completions (0.0 to 2.0)
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    /// Effort used by new sessions until `/effort` changes it.
    /// `"default"` or empty string omits the reasoning effort parameter.
    #[serde(default, deserialize_with = "deserialize_optional_effort")]
    pub default_effort: Option<Effort>,
    /// Send `reasoning_effort` on OpenAI-compatible requests regardless of model name.
    #[serde(default)]
    pub send_reasoning_effort: bool,
    /// Optional maximum output tokens per model call.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Per-effort model name routes used instead of native effort controls.
    #[serde(default)]
    pub effort_routes: std::collections::BTreeMap<Effort, String>,
}

/// Decoupled embeddings provider configuration (`[embeddings]` TOML section).
///
/// When present, this takes precedence over the legacy `model.embeddings_model`
/// field and keeps embeddings credentials/provider independent from the chat
/// model provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct EmbeddingsConfig {
    /// Embeddings provider (`"openai"`, `"mlx"`, `"lmstudio"`, `"model2vec"`, `"ort"`).
    pub provider: String,
    /// Model identifier (e.g. `"minishlab/blink-code-16M"`,
    /// `"ibm-granite/granite-embedding-small-english-r2"`, `"text-embedding-3-small"`,
    /// or a local directory path for local backends).
    pub model: String,
    /// Optional base URL for OpenAI-compatible HTTP endpoints.
    pub base_url: Option<String>,
    /// Optional API key source (`"ENV:VAR_NAME"` or path to key file),
    /// separate from chat `model.api_key_source`.
    pub api_key_source: Option<String>,
    /// Optional local cache directory for downloaded model artifacts.
    /// Defaults to `~/.spec-ai/models/`.
    pub cache_dir: Option<PathBuf>,
    /// Optional explicit ONNX filename within a Hugging Face repo
    /// (e.g., `"onnx/model_quantized.onnx"`). When unset, auto-detection
    /// tries `onnx/model_quantized.onnx`, `onnx/model_int8.onnx`,
    /// `onnx/model.onnx`, and `model.onnx` in order.
    pub onnx_file: Option<String>,
}

impl EmbeddingsConfig {
    /// Default local embeddings provider used when `[embeddings]` and legacy
    /// `model.embeddings_model` are unset for non-mock chat providers.
    pub const DEFAULT_LOCAL_PROVIDER: &'static str = "model2vec";

    /// Default local embeddings model (code-focused static embeddings,
    /// sub-millisecond median latency, lazy-cached in `~/.spec-ai/models/`).
    pub const DEFAULT_LOCAL_MODEL: &'static str = "minishlab/blink-code-16M";

    /// Known supported embeddings provider identifiers.
    pub const SUPPORTED_PROVIDERS: [&'static str; 7] = [
        "openai",
        "mlx",
        "lmstudio",
        "model2vec",
        "ort",
        "none",
        "off",
    ];

    /// Build the default zero-proxy local embeddings configuration.
    pub fn default_local() -> Self {
        Self {
            provider: Self::DEFAULT_LOCAL_PROVIDER.to_string(),
            model: Self::DEFAULT_LOCAL_MODEL.to_string(),
            ..Default::default()
        }
    }

    /// Returns `true` when this configuration explicitly disables embeddings
    /// (`provider = "none"` or `"off"`).
    pub fn is_disabled(&self) -> bool {
        matches!(
            self.provider.trim().to_ascii_lowercase().as_str(),
            "none" | "off"
        )
    }

    /// Validate provider and model fields.
    pub fn validate(&self) -> Result<()> {
        let provider = self.provider.trim().to_ascii_lowercase();
        if provider.is_empty() {
            return Err(anyhow::anyhow!("Embeddings provider cannot be empty"));
        }
        if !Self::SUPPORTED_PROVIDERS.contains(&provider.as_str()) {
            return Err(anyhow::anyhow!(
                "Invalid embeddings provider: '{}'. Supported providers: {}",
                self.provider,
                Self::SUPPORTED_PROVIDERS.join(", ")
            ));
        }
        if self.is_disabled() {
            return Ok(());
        }
        if self.model.trim().is_empty() {
            return Err(anyhow::anyhow!("Embeddings model cannot be empty"));
        }
        Ok(())
    }

    /// Resolve the effective cache directory, expanding a leading `~/` if present
    /// and defaulting to `~/.spec-ai/models/`.
    pub fn effective_cache_dir(&self) -> PathBuf {
        if let Some(ref dir) = self.cache_dir {
            if let Some(stripped) = dir.to_str().and_then(|s| s.strip_prefix("~/"))
                && let Some(base_dirs) = BaseDirs::new()
            {
                return base_dirs.home_dir().join(stripped);
            }
            return dir.clone();
        }
        BaseDirs::new()
            .map(|d| d.home_dir().join(".spec-ai").join("models"))
            .unwrap_or_else(|| PathBuf::from(".spec-ai/models"))
    }
}

/// Recursion and cost safety configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyConfig {
    /// Enable run-level safety guards.
    #[serde(default = "default_safety_enabled")]
    pub enabled: bool,
    /// Maximum model calls allowed in a single agent run.
    #[serde(default = "default_max_model_calls_per_run")]
    pub max_model_calls_per_run: usize,
    /// Maximum tool calls allowed in a single agent run.
    #[serde(default = "default_max_tool_calls_per_run")]
    pub max_tool_calls_per_run: usize,
    /// Maximum model/tool loop iterations allowed in a single agent run.
    #[serde(default = "default_max_tool_loop_iterations")]
    pub max_tool_loop_iterations: usize,
    /// Maximum repeated calls to the same tool with identical arguments.
    #[serde(default = "default_max_repeated_tool_calls")]
    pub max_repeated_tool_calls: usize,
    /// Maximum accumulated tokens allowed in a single agent run.
    #[serde(default = "default_max_total_tokens_per_run")]
    pub max_total_tokens_per_run: u64,
    /// Optional maximum uncached tokens (`(input - cached) + output`) allowed in a single agent run.
    #[serde(default)]
    pub max_uncached_tokens_per_run: Option<u64>,
    /// Optional weight in `[0.0, 1.0]` applied to cached input tokens when checking
    /// `max_total_tokens_per_run`. Defaults to `Some(0.25)` so high-cache coding turns
    /// are not halted prematurely while still bounding uncached spend.
    #[serde(default = "default_cached_token_budget_weight")]
    pub cached_token_budget_weight: Option<f64>,
    /// Maximum output tokens requested for any single model call.
    #[serde(default = "default_max_output_tokens_per_call")]
    pub max_output_tokens_per_call: u32,
    /// Maximum accumulated prompt bytes allowed in a single agent run.
    #[serde(default = "default_max_prompt_bytes_per_run")]
    pub max_prompt_bytes_per_run: usize,
    /// Maximum tool output bytes allowed before the run is stopped.
    #[serde(default = "default_max_tool_output_bytes")]
    pub max_tool_output_bytes: usize,
    /// Maximum delegation chain depth for mesh/collective task delegation.
    #[serde(default = "default_max_delegation_depth")]
    pub max_delegation_depth: usize,
    /// Number of most recent tool results kept verbatim in the agent tool loop.
    #[serde(default = "default_recent_tool_results_to_keep")]
    pub recent_tool_results_to_keep: usize,
    /// Older tool results beyond the recent window exceeding this char count are stubbed.
    #[serde(default = "default_stale_tool_result_max_chars")]
    pub stale_tool_result_max_chars: usize,
    /// Number of prunable tool exchanges accumulated past the recent window before
    /// advancing the pruning checkpoint (keeps the prompt prefix byte-identical
    /// for KV caching between checkpoints; `1` prunes every step).
    #[serde(default = "default_prune_checkpoint_interval")]
    pub prune_checkpoint_interval: usize,
    /// Unpruned prunable character delta threshold that triggers an early pruning
    /// checkpoint before `prune_checkpoint_interval` exchanges accumulate
    /// (`0` disables the char-delta trigger).
    #[serde(default = "default_prune_checkpoint_max_unpruned_chars")]
    pub prune_checkpoint_max_unpruned_chars: usize,
    /// Maximum total characters of historical context loaded on session resume (0 disables).
    #[serde(default = "default_max_context_chars_on_resume")]
    pub max_context_chars_on_resume: usize,
    /// Number of most recent historical messages preserved verbatim when compacting on resume.
    #[serde(default = "default_resume_recent_messages_to_keep")]
    pub resume_recent_messages_to_keep: usize,
}

fn default_safety_enabled() -> bool {
    true
}

fn default_max_model_calls_per_run() -> usize {
    32
}

fn default_max_tool_calls_per_run() -> usize {
    64
}

fn default_max_tool_loop_iterations() -> usize {
    32
}

fn default_max_repeated_tool_calls() -> usize {
    8
}

fn default_max_total_tokens_per_run() -> u64 {
    400_000
}

fn default_cached_token_budget_weight() -> Option<f64> {
    Some(0.25)
}

fn default_max_output_tokens_per_call() -> u32 {
    4_096
}

fn default_max_prompt_bytes_per_run() -> usize {
    2_000_000
}

fn default_max_tool_output_bytes() -> usize {
    128_000
}

fn default_max_delegation_depth() -> usize {
    3
}

fn default_recent_tool_results_to_keep() -> usize {
    6
}

fn default_stale_tool_result_max_chars() -> usize {
    600
}

fn default_prune_checkpoint_interval() -> usize {
    4
}

fn default_prune_checkpoint_max_unpruned_chars() -> usize {
    16_000
}

fn default_max_context_chars_on_resume() -> usize {
    48_000
}

fn default_resume_recent_messages_to_keep() -> usize {
    6
}

impl SafetyConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }

        if self.max_model_calls_per_run == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_model_calls_per_run must be greater than 0"
            ));
        }
        if self.max_tool_calls_per_run == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_tool_calls_per_run must be greater than 0"
            ));
        }
        if self.max_tool_loop_iterations == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_tool_loop_iterations must be greater than 0"
            ));
        }
        if self.max_repeated_tool_calls == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_repeated_tool_calls must be greater than 0"
            ));
        }
        if self.max_total_tokens_per_run == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_total_tokens_per_run must be greater than 0"
            ));
        }
        if let Some(0) = self.max_uncached_tokens_per_run {
            return Err(anyhow::anyhow!(
                "safety.max_uncached_tokens_per_run must be greater than 0"
            ));
        }
        if let Some(weight) = self.cached_token_budget_weight {
            if !weight.is_finite() || !(0.0..=1.0).contains(&weight) {
                return Err(anyhow::anyhow!(
                    "safety.cached_token_budget_weight must be between 0.0 and 1.0, got {}",
                    weight
                ));
            }
        }
        if self.max_output_tokens_per_call == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_output_tokens_per_call must be greater than 0"
            ));
        }
        if self.max_prompt_bytes_per_run == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_prompt_bytes_per_run must be greater than 0"
            ));
        }
        if self.max_tool_output_bytes == 0 {
            return Err(anyhow::anyhow!(
                "safety.max_tool_output_bytes must be greater than 0"
            ));
        }

        Ok(())
    }
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            enabled: default_safety_enabled(),
            max_model_calls_per_run: default_max_model_calls_per_run(),
            max_tool_calls_per_run: default_max_tool_calls_per_run(),
            max_tool_loop_iterations: default_max_tool_loop_iterations(),
            max_repeated_tool_calls: default_max_repeated_tool_calls(),
            max_total_tokens_per_run: default_max_total_tokens_per_run(),
            max_uncached_tokens_per_run: None,
            cached_token_budget_weight: default_cached_token_budget_weight(),
            max_output_tokens_per_call: default_max_output_tokens_per_call(),
            max_prompt_bytes_per_run: default_max_prompt_bytes_per_run(),
            max_tool_output_bytes: default_max_tool_output_bytes(),
            max_delegation_depth: default_max_delegation_depth(),
            recent_tool_results_to_keep: default_recent_tool_results_to_keep(),
            stale_tool_result_max_chars: default_stale_tool_result_max_chars(),
            prune_checkpoint_interval: default_prune_checkpoint_interval(),
            prune_checkpoint_max_unpruned_chars: default_prune_checkpoint_max_unpruned_chars(),
            max_context_chars_on_resume: default_max_context_chars_on_resume(),
            resume_recent_messages_to_keep: default_resume_recent_messages_to_keep(),
        }
    }
}

/// Standing goal (`/goal`) and coordination (`/coordinate`) settings.
///
/// Token budgets are enforced from the usage ledger: provider-reported usage
/// is exact, unreported usage is estimated from text sizes, so a budget is a
/// guard rail rather than an exact billing limit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalsConfig {
    /// Budget used when `/goal` or `/coordinate` is given no `--budget`.
    #[serde(default = "default_goal_budget_tokens")]
    pub default_budget_tokens: u64,
    /// Upper bound on work/verify rounds before a goal pauses for review.
    #[serde(default = "default_goal_max_turns")]
    pub max_turns: usize,
    /// Parallel tasks `/coordinate` runs at once unless `--concurrency` is given.
    #[serde(default = "default_coordinate_concurrency")]
    pub coordinate_concurrency: usize,
    /// Tokens reserved from the goal ledger before each turn or task dispatch.
    #[serde(default = "default_turn_reserve_tokens")]
    pub turn_reserve_tokens: u64,
    /// Wall-clock limit for each coordinated task job, in seconds.
    #[serde(default = "default_task_timeout_secs")]
    pub task_timeout_secs: u64,
}

fn default_goal_budget_tokens() -> u64 {
    200_000
}

fn default_goal_max_turns() -> usize {
    20
}

fn default_coordinate_concurrency() -> usize {
    2
}

fn default_turn_reserve_tokens() -> u64 {
    16_000
}

fn default_task_timeout_secs() -> u64 {
    600
}

impl Default for GoalsConfig {
    fn default() -> Self {
        Self {
            default_budget_tokens: default_goal_budget_tokens(),
            max_turns: default_goal_max_turns(),
            coordinate_concurrency: default_coordinate_concurrency(),
            turn_reserve_tokens: default_turn_reserve_tokens(),
            task_timeout_secs: default_task_timeout_secs(),
        }
    }
}

fn default_temperature() -> f32 {
    0.7
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            provider: "mock".to_string(),
            model_name: None,
            code_model: None,
            embeddings_model: None,
            api_key_source: None,
            base_url: None,
            temperature: default_temperature(),
            default_effort: None,
            send_reasoning_effort: false,
            max_output_tokens: None,
            effort_routes: Default::default(),
        }
    }
}

/// UI configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    /// Command prompt string
    pub prompt: String,
    /// UI theme name
    pub theme: String,
    /// OSC 52 clipboard fallback for /copy commands.
    #[serde(default)]
    pub osc52: Osc52Mode,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            prompt: "> ".to_string(),
            theme: "default".to_string(),
            osc52: Osc52Mode::default(),
        }
    }
}

/// Logging configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    /// Log level (trace, debug, info, warn, error)
    pub level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
        }
    }
}

/// Mesh networking configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshConfig {
    /// Enable mesh networking
    #[serde(default)]
    pub enabled: bool,
    /// Registry port for mesh coordination
    #[serde(default = "default_registry_port")]
    pub registry_port: u16,
    /// Heartbeat interval in seconds
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval_secs: u64,
    /// Leader timeout in seconds (how long before new election)
    #[serde(default = "default_leader_timeout")]
    pub leader_timeout_secs: u64,
    /// Replication factor for knowledge graph
    #[serde(default = "default_replication_factor")]
    pub replication_factor: usize,
    /// Auto-join mesh on startup
    #[serde(default)]
    pub auto_join: bool,
}

fn default_registry_port() -> u16 {
    3000
}

fn default_heartbeat_interval() -> u64 {
    5
}

fn default_leader_timeout() -> u64 {
    15
}

fn default_replication_factor() -> usize {
    2
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            registry_port: default_registry_port(),
            heartbeat_interval_secs: default_heartbeat_interval(),
            leader_timeout_secs: default_leader_timeout(),
            replication_factor: default_replication_factor(),
            auto_join: true,
        }
    }
}

/// Audio transcription configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfig {
    /// Enable audio transcription
    #[serde(default)]
    pub enabled: bool,
    /// Transcription provider (mock, vttrs)
    #[serde(default = "default_transcription_provider")]
    pub provider: String,
    /// Transcription model (e.g., "whisper-1", "whisper-large-v3")
    #[serde(default)]
    pub model: Option<String>,
    /// API key source for cloud transcription
    #[serde(default)]
    pub api_key_source: Option<String>,
    /// Use on-device transcription (offline mode)
    #[serde(default)]
    pub on_device: bool,
    /// Custom API endpoint (optional)
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Audio chunk duration in seconds
    #[serde(default = "default_chunk_duration")]
    pub chunk_duration_secs: f64,
    /// Default transcription duration in seconds
    #[serde(default = "default_duration")]
    pub default_duration_secs: u64,
    /// Default transcription duration in seconds (legacy field name)
    #[serde(default = "default_duration")]
    pub default_duration: u64,
    /// Output file path for transcripts (optional)
    #[serde(default)]
    pub out_file: Option<String>,
    /// Language code (e.g., "en", "es", "fr")
    #[serde(default)]
    pub language: Option<String>,
    /// Whether to automatically respond to transcriptions
    #[serde(default)]
    pub auto_respond: bool,
    /// Mock scenario for testing (e.g., "simple_conversation", "emotional_context")
    #[serde(default = "default_mock_scenario")]
    pub mock_scenario: String,
    /// Delay between mock transcription events in milliseconds
    #[serde(default = "default_event_delay_ms")]
    pub event_delay_ms: u64,
    /// Speak assistant responses aloud (macOS).
    #[serde(default)]
    pub speak_responses: bool,
    /// Output speech settings, independent of transcription.
    #[serde(default)]
    pub tts: TtsConfig,
}

/// Local speech synthesis settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsConfig {
    /// Speech backend: native `lfm-rust` or legacy `say`.
    pub provider: String,
    /// Native LFM voice: `female` or `male`.
    pub voice: String,
    /// TTS language/locale, e.g. `American English`.
    pub language: String,
    /// Local BF16 LFM3 snapshot for `lfm-rust`; defaults to the Hugging Face cache.
    pub model_dir: Option<PathBuf>,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            provider: "lfm-rust".to_string(),
            voice: "female".to_string(),
            language: "American English".to_string(),
            model_dir: None,
        }
    }
}

fn default_transcription_provider() -> String {
    "vttrs".to_string()
}

fn default_chunk_duration() -> f64 {
    5.0
}

fn default_duration() -> u64 {
    30
}

fn default_mock_scenario() -> String {
    "simple_conversation".to_string()
}

fn default_event_delay_ms() -> u64 {
    500
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: default_transcription_provider(),
            model: Some("whisper-1".to_string()),
            api_key_source: None,
            on_device: false,
            endpoint: None,
            chunk_duration_secs: default_chunk_duration(),
            default_duration_secs: default_duration(),
            default_duration: default_duration(),
            out_file: None,
            language: None,
            auto_respond: false,
            mock_scenario: default_mock_scenario(),
            event_delay_ms: default_event_delay_ms(),
            speak_responses: false,
            tts: TtsConfig::default(),
        }
    }
}

/// Plugin configuration for custom tools
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Enable plugin loading
    #[serde(default)]
    pub enabled: bool,

    /// Directory containing plugin libraries (.dylib/.so/.dll)
    #[serde(default = "default_plugins_dir")]
    pub custom_tools_dir: PathBuf,

    /// Continue startup even if some plugins fail to load
    #[serde(default = "default_continue_on_error")]
    pub continue_on_error: bool,

    /// Allow plugins to override built-in tools
    #[serde(default)]
    pub allow_override_builtin: bool,
}

fn default_plugins_dir() -> PathBuf {
    PathBuf::from("~/.spec-ai/tools")
}

fn default_continue_on_error() -> bool {
    true
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            custom_tools_dir: default_plugins_dir(),
            continue_on_error: true,
            allow_override_builtin: false,
        }
    }
}

/// HTTP API authentication configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    /// Enable authentication for the HTTP API
    #[serde(default)]
    pub enabled: bool,

    /// Path to JSON file containing user credentials
    /// The file should contain an array of objects with "username" and "password_hash" fields
    /// Password hashes should be created using bcrypt
    #[serde(default)]
    pub credentials_file: Option<PathBuf>,

    /// Token expiration time in seconds (default: 24 hours)
    #[serde(default = "default_token_expiry")]
    pub token_expiry_secs: u64,

    /// Secret key for signing tokens (if not set, a random key is generated at startup)
    /// Can be set via environment variable for consistency across restarts
    #[serde(default)]
    pub token_secret: Option<String>,
}

fn default_token_expiry() -> u64 {
    86400 // 24 hours
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            credentials_file: None,
            token_expiry_secs: default_token_expiry(),
            token_secret: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_audio_config_defaults_to_lfm_without_changing_transcription() {
        let audio: AudioConfig = toml::from_str(
            "provider = 'mock'\nendpoint = 'http://localhost:9000'\nspeak_responses = true",
        )
        .unwrap();
        assert_eq!(audio.provider, "mock");
        assert_eq!(audio.endpoint.as_deref(), Some("http://localhost:9000"));
        assert!(audio.speak_responses);
        assert_eq!(audio.tts.provider, "lfm-rust");
        assert_eq!(audio.tts.voice, "female");
    }

    #[test]
    fn tts_settings_round_trip_and_allow_partial_configuration() {
        let audio: AudioConfig = toml::from_str("[tts]\nvoice = 'male'").unwrap();
        assert_eq!(audio.tts.voice, "male");
        assert_eq!(audio.tts.provider, "lfm-rust");
        let parsed: AudioConfig = toml::from_str(&toml::to_string(&audio).unwrap()).unwrap();
        assert_eq!(parsed.tts.voice, "male");
        assert_eq!(parsed.tts.language, "American English");
        assert!(!AudioConfig::default().speak_responses);
    }

    #[test]
    fn native_model_path_round_trips() {
        let audio: AudioConfig = toml::from_str("[tts]\nmodel_dir = '/tmp/lfm-bf16'").unwrap();
        assert_eq!(audio.tts.model_dir, Some(PathBuf::from("/tmp/lfm-bf16")));
        let parsed: AudioConfig = toml::from_str(&toml::to_string(&audio).unwrap()).unwrap();
        assert_eq!(parsed.tts.model_dir, audio.tts.model_dir);
    }

    #[test]
    fn removed_python_service_settings_still_parse() {
        let audio: AudioConfig = toml::from_str(
            "[tts]\nendpoint = 'http://127.0.0.1:7862'\nauto_start = false\nservice_dir = '/tmp/voice'",
        )
        .unwrap();
        assert_eq!(audio.tts.provider, "lfm-rust");
        assert!(!toml::to_string(&audio).unwrap().contains("auto_start"));
    }

    #[test]
    fn safety_config_defaults_are_strict() {
        let safety = SafetyConfig::default();

        assert!(safety.enabled);
        assert_eq!(safety.max_model_calls_per_run, 32);
        assert_eq!(safety.max_tool_calls_per_run, 64);
        assert_eq!(safety.max_tool_loop_iterations, 32);
        assert_eq!(safety.max_repeated_tool_calls, 8);
        assert_eq!(safety.max_total_tokens_per_run, 400_000);
        assert_eq!(safety.max_uncached_tokens_per_run, None);
        assert_eq!(safety.cached_token_budget_weight, Some(0.25));
        assert_eq!(safety.max_output_tokens_per_call, 4_096);
        assert_eq!(safety.max_prompt_bytes_per_run, 2_000_000);
        assert_eq!(safety.max_tool_output_bytes, 128_000);
        assert_eq!(safety.recent_tool_results_to_keep, 6);
        assert_eq!(safety.stale_tool_result_max_chars, 600);
        assert_eq!(safety.prune_checkpoint_interval, 4);
        assert_eq!(safety.prune_checkpoint_max_unpruned_chars, 16_000);
        assert_eq!(safety.max_context_chars_on_resume, 48_000);
        assert_eq!(safety.resume_recent_messages_to_keep, 6);
        assert!(safety.validate().is_ok());

        // Existing partial TOML configs without pruning or cache-budget fields deserialize with defaults.
        let parsed: SafetyConfig = toml::from_str("max_model_calls_per_run = 10\n").unwrap();
        assert_eq!(parsed.max_model_calls_per_run, 10);
        assert_eq!(parsed.max_uncached_tokens_per_run, None);
        assert_eq!(parsed.cached_token_budget_weight, Some(0.25));
        assert_eq!(parsed.recent_tool_results_to_keep, 6);
        assert_eq!(parsed.stale_tool_result_max_chars, 600);
        assert_eq!(parsed.prune_checkpoint_interval, 4);
        assert_eq!(parsed.prune_checkpoint_max_unpruned_chars, 16_000);
        assert_eq!(parsed.max_context_chars_on_resume, 48_000);
        assert_eq!(parsed.resume_recent_messages_to_keep, 6);
    }

    #[test]
    fn safety_config_parses_and_validates_uncached_and_weighted_budget_fields() {
        let toml = r#"
[model]
provider = "mock"

[safety]
max_total_tokens_per_run = 800000
max_uncached_tokens_per_run = 300000
cached_token_budget_weight = 0.25
"#;

        let config: AppConfig = toml::from_str(toml).unwrap();
        assert_eq!(config.safety.max_total_tokens_per_run, 800_000);
        assert_eq!(config.safety.max_uncached_tokens_per_run, Some(300_000));
        assert_eq!(config.safety.cached_token_budget_weight, Some(0.25));
        assert!(config.validate().is_ok());

        // Boundary weights 0.0 and 1.0 are valid.
        for weight in [0.0, 1.0] {
            let safety = SafetyConfig {
                cached_token_budget_weight: Some(weight),
                ..SafetyConfig::default()
            };
            assert!(safety.validate().is_ok());
        }

        // Zero uncached limit is rejected when enabled.
        let zero_uncached = SafetyConfig {
            max_uncached_tokens_per_run: Some(0),
            ..SafetyConfig::default()
        };
        assert!(zero_uncached.validate().is_err());

        // Out-of-range or non-finite weights are rejected when enabled.
        for bad_weight in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
            let safety = SafetyConfig {
                cached_token_budget_weight: Some(bad_weight),
                ..SafetyConfig::default()
            };
            assert!(safety.validate().is_err());
        }
    }

    #[test]
    fn safety_config_rejects_zero_limits_when_enabled() {
        let safety = SafetyConfig {
            max_model_calls_per_run: 0,
            ..SafetyConfig::default()
        };

        assert!(safety.validate().is_err());
    }

    #[test]
    fn mcp_and_skills_settings_default_safely() {
        let config: AppConfig =
            toml::from_str("[model]\nprovider = 'mock'\n[mcp.servers.fs]\ncommand = 'mcp-fs'\n")
                .unwrap();
        assert!(!config.mcp.trust_project_servers);
        assert!(!config.mcp.servers["fs"].disabled);
        assert!(config.skills.project_skills);

        let config: AppConfig = toml::from_str(
            "[model]\nprovider = 'mock'\n[mcp]\ntrust_project_servers = true\n[mcp.servers.fs]\ncommand = 'mcp-fs'\ndisabled = true\n[skills]\nproject_skills = false\n",
        )
        .unwrap();
        assert!(config.mcp.trust_project_servers);
        assert!(config.mcp.servers["fs"].disabled);
        assert!(!config.skills.project_skills);
    }

    #[test]
    fn app_config_parses_safety_section() {
        let toml = r#"
[model]
provider = "mock"

[safety]
max_model_calls_per_run = 9
max_tool_calls_per_run = 20
"#;

        let config: AppConfig = toml::from_str(toml).unwrap();

        assert_eq!(config.safety.max_model_calls_per_run, 9);
        assert_eq!(config.safety.max_tool_calls_per_run, 20);
        assert!(config.safety.enabled);
    }
}

/// Graph synchronization configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    /// Enable graph synchronization
    #[serde(default)]
    pub enabled: bool,

    /// How often to check for sync opportunities (in seconds)
    #[serde(default = "default_sync_interval")]
    pub interval_secs: u64,

    /// Maximum number of concurrent sync operations
    #[serde(default = "default_max_concurrent_syncs")]
    pub max_concurrent_syncs: usize,

    /// Retry interval for failed syncs (in seconds)
    #[serde(default = "default_retry_interval")]
    pub retry_interval_secs: u64,

    /// Maximum number of retry attempts
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,

    /// Graph namespaces to sync automatically on startup
    #[serde(default)]
    pub namespaces: Vec<SyncNamespace>,
}

/// A graph namespace to participate in synchronization
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncNamespace {
    /// Session ID (namespace) for the graph
    pub session_id: String,
    /// Graph name within the session (defaults to "default")
    #[serde(default = "default_graph_name")]
    pub graph_name: String,
}

fn default_sync_interval() -> u64 {
    60
}

fn default_max_concurrent_syncs() -> usize {
    3
}

fn default_retry_interval() -> u64 {
    300
}

fn default_max_retries() -> usize {
    3
}

fn default_graph_name() -> String {
    "default".to_string()
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: default_sync_interval(),
            max_concurrent_syncs: default_max_concurrent_syncs(),
            retry_interval_secs: default_retry_interval(),
            max_retries: default_max_retries(),
            namespaces: Vec::new(),
        }
    }
}

/// Agent Skills Protocol configuration (https://agentskills.io)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillsConfig {
    /// Enable Agent Skills Protocol support
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Directories to scan for skills (SKILL.md files)
    #[serde(default = "default_skills_dirs")]
    pub skills_dirs: Vec<PathBuf>,

    /// Also scan `<project root>/.agents/skills`
    #[serde(default = "default_true")]
    pub project_skills: bool,
}

fn default_skills_dirs() -> Vec<PathBuf> {
    vec![PathBuf::from("~/.agents/skills")]
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            skills_dirs: default_skills_dirs(),
            project_skills: true,
        }
    }
}

/// Model Context Protocol (MCP) configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpConfig {
    /// Enable MCP support
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Configuration for MCP servers
    #[serde(default)]
    pub servers: HashMap<String, McpServerConfig>,

    /// Launch servers from `<project root>/.agents/mcp.json` without asking.
    /// When false, each project server must be approved with `/mcp trust`.
    #[serde(default)]
    pub trust_project_servers: bool,
}

/// Configuration for an individual MCP server
#[derive(Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Command to execute (stdio transport)
    #[serde(default)]
    pub command: String,

    /// Arguments to pass to the command
    #[serde(default)]
    pub args: Vec<String>,

    /// Environment variables for the server process
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Keep the server configured but never launch it
    #[serde(default)]
    pub disabled: bool,
    /// Streamable HTTP endpoint; mutually exclusive with command.
    #[serde(default)]
    pub url: Option<String>,
    /// Header values may be credential references (`env:NAME`).
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Environment variable containing a bearer token, resolved at connect time.
    #[serde(default)]
    pub bearer_token_env: Option<String>,
    /// Deadline for connection and each RPC.
    #[serde(default = "default_mcp_timeout")]
    pub timeout_secs: u64,
}

fn default_mcp_timeout() -> u64 {
    30
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            disabled: false,
            url: None,
            headers: HashMap::new(),
            bearer_token_env: None,
            timeout_secs: default_mcp_timeout(),
        }
    }
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field(
                "transport",
                &if self.url.is_some() { "http" } else { "stdio" },
            )
            .field("credentials", &"[redacted]")
            .field("timeout_secs", &self.timeout_secs)
            .field("disabled", &self.disabled)
            .finish()
    }
}

impl McpServerConfig {
    pub fn validate(&self) -> Result<()> {
        let stdio = !self.command.trim().is_empty();
        let http = self.url.as_ref().is_some_and(|u| !u.trim().is_empty());
        if stdio == http {
            anyhow::bail!("exactly one transport (command or url) is required");
        }
        if self.timeout_secs == 0 || self.timeout_secs > 3600 {
            anyhow::bail!("timeout_secs must be in 1..=3600");
        }
        if http && (!self.args.is_empty() || !self.env.is_empty()) {
            anyhow::bail!("args/env are only valid for stdio transport");
        }
        if stdio && (!self.headers.is_empty() || self.bearer_token_env.is_some()) {
            anyhow::bail!("headers/bearer_token_env are only valid for HTTP transport");
        }
        if let Some(url) = &self.url
            && !(url.starts_with("https://") || url.starts_with("http://"))
        {
            anyhow::bail!("url must use http or https");
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod mcp_config_tests {
    use super::*;

    #[test]
    fn validates_exactly_one_transport_and_timeout() {
        assert!(McpServerConfig::default().validate().is_err());
        let mut config = McpServerConfig {
            command: "fixture".into(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
        config.url = Some("https://example.com/mcp".into());
        assert!(config.validate().is_err());
        config.command.clear();
        assert!(config.validate().is_ok());
        config.timeout_secs = 0;
        assert!(config.validate().is_err());
        config.timeout_secs = 3601;
        assert!(config.validate().is_err());
        config.timeout_secs = 1;
        config.args.push("invalid-for-http".into());
        assert!(config.validate().is_err());
        config.args.clear();
        config.url = Some("file:///tmp/mcp".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn credentials_are_redacted_from_debug_and_defaults_parse() {
        let config: McpServerConfig = toml::from_str("url = 'https://example.com/mcp'\nheaders = { Authorization = 'secret-value' }\nbearer_token_env = 'SECRET_ENV'").unwrap();
        assert_eq!(config.timeout_secs, 30);
        assert!(!format!("{config:?}").contains("secret-value"));
        assert!(!format!("{config:?}").contains("SECRET_ENV"));
        for sample in [
            include_str!("../../spec-ai.config.toml"),
            include_str!("../../../../spec-ai.config.toml"),
            include_str!("../../../spec-ai/spec-ai.config.toml"),
            include_str!("../../../spec-ai-tui-app/spec-ai.config.toml"),
        ] {
            let defaults: AppConfig = toml::from_str(sample).unwrap();
            assert!(defaults.mcp.enabled);
        }
    }
}

#[cfg(test)]
mod embeddings_config_tests {
    use super::*;

    #[test]
    fn parses_full_embeddings_section() {
        let toml_str = r#"
[model]
provider = "anthropic"
api_key_source = "env:ANTHROPIC_API_KEY"

[embeddings]
provider = "ort"
model = "ibm-granite/granite-embedding-small-english-r2"
base_url = "http://localhost:8080/v1"
api_key_source = "env:EMBEDDINGS_API_KEY"
cache_dir = "/tmp/custom-models"
onnx_file = "onnx/model_quantized.onnx"
"#;
        let config: AppConfig = toml::from_str(toml_str).unwrap();
        let emb = config.embeddings.as_ref().expect("embeddings section");
        assert_eq!(emb.provider, "ort");
        assert_eq!(emb.model, "ibm-granite/granite-embedding-small-english-r2");
        assert_eq!(emb.base_url.as_deref(), Some("http://localhost:8080/v1"));
        assert_eq!(
            emb.api_key_source.as_deref(),
            Some("env:EMBEDDINGS_API_KEY")
        );
        assert_eq!(emb.cache_dir, Some(PathBuf::from("/tmp/custom-models")));
        assert_eq!(emb.onnx_file.as_deref(), Some("onnx/model_quantized.onnx"));
        assert_eq!(
            emb.effective_cache_dir(),
            PathBuf::from("/tmp/custom-models")
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn parses_minimal_model2vec_embeddings_and_defaults_cache_dir() {
        let toml_str = r#"
[model]
provider = "mock"

[embeddings]
provider = "model2vec"
model = "minishlab/blink-code-16M"
"#;
        let config: AppConfig = toml::from_str(toml_str).unwrap();
        let emb = config.embeddings.as_ref().expect("embeddings section");
        assert_eq!(emb.provider, "model2vec");
        assert_eq!(emb.model, "minishlab/blink-code-16M");
        assert!(emb.base_url.is_none());
        assert!(emb.api_key_source.is_none());
        assert!(emb.cache_dir.is_none());
        assert!(emb.onnx_file.is_none());
        assert!(
            emb.effective_cache_dir()
                .ends_with(PathBuf::from(".spec-ai").join("models"))
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn preserves_legacy_model_embeddings_model_backwards_compatibility() {
        let toml_str = r#"
[model]
provider = "openai"
embeddings_model = "text-embedding-3-small"
"#;
        let config: AppConfig = toml::from_str(toml_str).unwrap();
        assert!(config.embeddings.is_none());
        assert_eq!(
            config.model.embeddings_model.as_deref(),
            Some("text-embedding-3-small")
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validates_embeddings_provider_and_model() {
        for provider in ["openai", "mlx", "lmstudio", "model2vec", "ort"] {
            let cfg = EmbeddingsConfig {
                provider: provider.to_string(),
                model: "test-model".to_string(),
                ..Default::default()
            };
            assert!(cfg.validate().is_ok(), "provider={provider}");
            assert!(!cfg.is_disabled(), "provider={provider}");
        }

        for provider in ["none", "off", "NONE", "Off"] {
            let cfg = EmbeddingsConfig {
                provider: provider.to_string(),
                ..Default::default()
            };
            assert!(cfg.validate().is_ok(), "provider={provider}");
            assert!(cfg.is_disabled(), "provider={provider}");
        }

        let local_default = EmbeddingsConfig::default_local();
        assert_eq!(local_default.provider, "model2vec");
        assert_eq!(local_default.model, "minishlab/blink-code-16M");
        assert!(local_default.validate().is_ok());

        let unknown = EmbeddingsConfig {
            provider: "unknown-provider".to_string(),
            model: "test-model".to_string(),
            ..Default::default()
        };
        assert!(unknown.validate().is_err());

        let empty_provider = EmbeddingsConfig {
            provider: "  ".to_string(),
            model: "test-model".to_string(),
            ..Default::default()
        };
        assert!(empty_provider.validate().is_err());

        let empty_model = EmbeddingsConfig {
            provider: "model2vec".to_string(),
            model: "".to_string(),
            ..Default::default()
        };
        assert!(empty_model.validate().is_err());
    }

    #[test]
    fn load_from_file_creates_default_for_bare_relative_filename() {
        const CHILD_ENV: &str = "SPEC_AI_BARE_CONFIG_LOAD_SUBPROCESS";
        if std::env::var_os(CHILD_ENV).is_some() {
            let bare = std::path::Path::new("bare-relative-config.toml");
            let loaded = AppConfig::load_from_file(bare).unwrap();
            assert!(!loaded.model.provider.is_empty());
            assert!(bare.is_file());
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::agent_config::embeddings_config_tests::load_from_file_creates_default_for_bare_relative_filename",
                "--nocapture",
            ])
            .current_dir(dir.path())
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(dir.path().join("bare-relative-config.toml").is_file());
    }
}
