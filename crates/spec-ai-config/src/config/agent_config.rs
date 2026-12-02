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

/// Top-level application configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    /// Database configuration
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Model provider configuration
    #[serde(default)]
    pub model: ModelConfig,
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
                if let Some(parent) = path.parent() {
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
    /// Path to the database file
    pub path: PathBuf,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("spec-ai.duckdb"),
        }
    }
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
    /// Default temperature for model completions (0.0 to 2.0)
    #[serde(default = "default_temperature")]
    pub temperature: f32,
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
}

fn default_safety_enabled() -> bool {
    true
}

fn default_max_model_calls_per_run() -> usize {
    6
}

fn default_max_tool_calls_per_run() -> usize {
    12
}

fn default_max_tool_loop_iterations() -> usize {
    5
}

fn default_max_repeated_tool_calls() -> usize {
    3
}

fn default_max_total_tokens_per_run() -> u64 {
    50_000
}

fn default_max_output_tokens_per_call() -> u32 {
    4_096
}

fn default_max_prompt_bytes_per_run() -> usize {
    200_000
}

fn default_max_tool_output_bytes() -> usize {
    64_000
}

fn default_max_delegation_depth() -> usize {
    3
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
            max_output_tokens_per_call: default_max_output_tokens_per_call(),
            max_prompt_bytes_per_run: default_max_prompt_bytes_per_run(),
            max_tool_output_bytes: default_max_tool_output_bytes(),
            max_delegation_depth: default_max_delegation_depth(),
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
            temperature: default_temperature(),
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
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            prompt: "> ".to_string(),
            theme: "default".to_string(),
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
        assert_eq!(safety.max_model_calls_per_run, 6);
        assert_eq!(safety.max_tool_calls_per_run, 12);
        assert_eq!(safety.max_tool_loop_iterations, 5);
        assert_eq!(safety.max_repeated_tool_calls, 3);
        assert_eq!(safety.max_total_tokens_per_run, 50_000);
        assert_eq!(safety.max_output_tokens_per_call, 4_096);
        assert!(safety.validate().is_ok());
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
}

fn default_skills_dirs() -> Vec<PathBuf> {
    vec![PathBuf::from("~/.agents/skills")]
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            skills_dirs: default_skills_dirs(),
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
}

/// Configuration for an individual MCP server
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Command to execute (stdio transport)
    pub command: String,

    /// Arguments to pass to the command
    #[serde(default)]
    pub args: Vec<String>,

    /// Environment variables for the server process
    #[serde(default)]
    pub env: HashMap<String, String>,
}

fn default_true() -> bool {
    true
}
