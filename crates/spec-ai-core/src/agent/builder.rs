//! Agent Builder
//!
//! Provides a fluent API for constructing agent instances.

use crate::agent::core::AgentCore;
use crate::agent::engine::{AgentEngine, AgentEngineFactory, EngineType};
use crate::agent::factory::{create_provider, resolve_api_key};
use crate::agent::model::ModelProvider;
#[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
use crate::agent::model::ProviderKind;
#[cfg(feature = "lmstudio")]
use crate::agent::providers::LMStudioProvider;
#[cfg(feature = "mlx")]
use crate::agent::providers::MLXProvider;
#[cfg(feature = "openai")]
use crate::agent::providers::openai::OpenAIProvider;
use crate::config::{AgentProfile, AgentRegistry, AppConfig, ModelConfig};
use crate::embeddings::{EmbeddingsClient, create_embeddings_client_from_config};
use crate::persistence::Persistence;
use crate::policy::PolicyEngine;
use crate::tools::ToolRegistry;
use anyhow::{Context, Result, anyhow};
use std::sync::Arc;
use tracing::{info, warn};

/// Builder for constructing AgentEngine instances
pub struct AgentBuilder {
    profile: Option<AgentProfile>,
    provider: Option<Arc<dyn ModelProvider>>,
    embeddings_client: Option<EmbeddingsClient>,
    persistence: Option<Persistence>,
    session_id: Option<String>,
    config: Option<AppConfig>,
    tool_registry: Option<Arc<ToolRegistry>>,
    policy_engine: Option<Arc<PolicyEngine>>,
    agent_name: Option<String>,
    speak_responses: bool,
    engine_type: Option<EngineType>,
    web_enabled: Option<bool>,
}

impl AgentBuilder {
    /// Create a new agent builder
    pub fn new() -> Self {
        Self {
            profile: None,
            provider: None,
            embeddings_client: None,
            persistence: None,
            session_id: None,
            config: None,
            tool_registry: None,
            policy_engine: None,
            agent_name: None,
            speak_responses: false,
            engine_type: None,
            web_enabled: None,
        }
    }

    /// Create an agent from the registry with the active profile
    /// This is a convenience method for CLI use
    pub fn new_with_registry(
        registry: &AgentRegistry,
        config: &AppConfig,
        session_id: Option<String>,
    ) -> Result<Box<dyn crate::agent::engine::AgentEngine>> {
        create_agent_from_registry(registry, config, session_id)
    }

    /// Create an agent with a CLI-selected engine overriding the profile.
    pub fn new_with_registry_and_engine(
        registry: &AgentRegistry,
        config: &AppConfig,
        session_id: Option<String>,
        engine_type: Option<EngineType>,
    ) -> Result<Box<dyn AgentEngine>> {
        create_agent_from_registry_with_engine(registry, config, session_id, engine_type)
    }

    /// Override the engine selected by the agent profile.
    pub fn with_engine_type(mut self, engine_type: EngineType) -> Self {
        self.engine_type = Some(engine_type);
        self
    }

    /// Set the agent profile
    pub fn with_profile(mut self, profile: AgentProfile) -> Self {
        self.profile = Some(profile);
        self
    }

    /// Set the model provider
    pub fn with_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Set a custom embeddings client
    pub fn with_embeddings_client(mut self, embeddings_client: EmbeddingsClient) -> Self {
        self.embeddings_client = Some(embeddings_client);
        self
    }

    /// Set the persistence layer
    pub fn with_persistence(mut self, persistence: Persistence) -> Self {
        self.persistence = Some(persistence);
        self
    }

    /// Set the session ID
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Set the application configuration (used to derive defaults)
    pub fn with_config(mut self, config: AppConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Set the tool registry
    pub fn with_tool_registry(mut self, tool_registry: Arc<ToolRegistry>) -> Self {
        self.tool_registry = Some(tool_registry);
        self
    }

    /// Set the policy engine
    pub fn with_policy_engine(mut self, policy_engine: Arc<PolicyEngine>) -> Self {
        self.policy_engine = Some(policy_engine);
        self
    }

    /// Set the logical agent name (used for telemetry/logging)
    pub fn with_agent_name(mut self, agent_name: impl Into<String>) -> Self {
        self.agent_name = Some(agent_name.into());
        self
    }

    /// Enable speech-friendly responses (macOS local playback).
    pub fn with_speak_responses(mut self, enabled: bool) -> Self {
        self.speak_responses = enabled;
        self
    }

    /// Explicitly enable or omit the built-in `web` tool.
    ///
    /// When unset, `web` is registered unless `SPEC_AI_OFFLINE` is truthy or the
    /// agent profile/policy denies `"web"`.
    pub fn with_web_enabled(mut self, enabled: bool) -> Self {
        self.web_enabled = Some(enabled);
        self
    }

    /// Build the agent, validating all required fields
    pub fn build(mut self) -> Result<Box<dyn crate::agent::engine::AgentEngine>> {
        // A10: cold-start span for agent construction.
        let build_span = tracing::info_span!("agent.build");
        let _guard = build_span.enter();
        // Get profile (required)
        let mut profile = self
            .profile
            .as_ref()
            .cloned()
            .ok_or_else(|| anyhow!("Agent profile is required"))?;
        if let Some(engine_type) = self.engine_type {
            profile.neocortex_enabled = engine_type == EngineType::Neocortex;
            profile.cortex_mode = match engine_type {
                EngineType::Llm => crate::config::agent::CortexMode::Off,
                EngineType::Neocortex => crate::config::agent::CortexMode::Standalone,
            };
        }

        // Precompute session and speech settings before moving fields
        let session_id = self
            .session_id
            .clone()
            .unwrap_or_else(crate::persistence::sessions::new_session_id);
        let speak_preference = self.resolve_speech_preference();
        let agent_name = self.agent_name.clone();

        // Get or create persistence (needed for tool registry)
        let persistence = if let Some(persistence) = self.persistence {
            persistence
        } else if let Some(ref config) = self.config {
            let (store, persistence) = crate::persistence::storage::open_project_for_dir(
                &config.database,
                &std::env::current_dir()?,
            )
            .context("Failed to open project persistence")?;
            let session = persistence.ensure_session(&session_id, agent_name.as_deref())?;
            store.publish_session(&session)?;
            persistence
        } else {
            return Err(anyhow!(
                "Either persistence or config must be provided to build agent"
            ));
        };

        let saved_effort = persistence
            .get_session(&session_id)?
            .and_then(|s| s.effort)
            .as_deref()
            .and_then(crate::config::Effort::parse);
        let effort =
            saved_effort.or_else(|| self.config.as_ref().and_then(|c| c.model.default_effort));
        if let (Some(config), Some(effort)) = (&mut self.config, effort) {
            if let Some(route) = config.model.effort_routes.get(&effort) {
                config.model.model_name = Some(route.clone());
            }
        }

        if let Some(config) = &self.config {
            if let Some(max_output_tokens) = config.model.max_output_tokens {
                profile.max_context_tokens = Some(max_output_tokens as usize);
            }
            let cortex = profile.cortex.get_or_insert_with(Default::default);
            if cortex.snapshot_dir.is_none() {
                cortex.snapshot_dir = persistence
                    .project_storage_dir()
                    .or_else(|| config.database.path.parent())
                    .map(|p| p.to_path_buf());
            }
        }

        // Get or create embeddings client
        let embeddings_client = if let Some(client) = self.embeddings_client {
            Some(client)
        } else if let Some(ref config) = self.config {
            create_embeddings_client_from_config(config)?
        } else {
            None
        };

        // Get or create policy engine (defaults to empty policy engine, or load from persistence)
        let policy_engine = if let Some(engine) = self.policy_engine {
            engine
        } else {
            // Try to load from persistence, or create empty engine with default allow rule
            let mut engine = PolicyEngine::load_from_persistence(&persistence)
                .unwrap_or_else(|_| PolicyEngine::new());

            // If the policy engine has no rules at all, add a default allow-all for tools
            if engine.rule_count() == 0 {
                // A43: security-relevant default when persistence has no rules.
                spec_ai_otel::instrument::record_counter(
                    "policy.default_allow_injected",
                    1,
                    &[spec_ai_otel::KeyValue::new("outcome", "injected")],
                );
                tracing::debug!(
                    "Empty policy engine detected, adding default allow-all rule for tools"
                );
                engine.add_rule(crate::policy::PolicyRule {
                    agent: "*".to_string(),
                    action: "tool_call".to_string(),
                    resource: "*".to_string(),
                    effect: crate::policy::PolicyEffect::Allow,
                });
            }

            Arc::new(engine)
        };

        // Discover skills once so both the prompt and tool registry agree on whether
        // `activate_skill` is active.
        let (available_skills, active_skills_dirs) =
            discover_active_skills(self.config.as_ref(), persistence.project_root());

        let active_model_name = self.provider.as_ref().and_then(|p| p.model_name());

        // Get or create tool registry (defaults to built-in tools)
        // Create this before the provider so OpenAI can be configured with tools
        let tool_registry = if let Some(registry) = self.tool_registry {
            registry
        } else {
            build_default_tool_registry(
                &persistence,
                self.config.as_ref(),
                &profile,
                &policy_engine,
                agent_name.as_deref(),
                active_model_name.as_deref(),
                embeddings_client.clone(),
                active_skills_dirs,
                self.web_enabled,
            )?
        };

        // The SNN engine does not require an LLM provider or provider credentials.
        let provider = if profile.cortex_mode == crate::config::agent::CortexMode::Standalone {
            self.provider
        } else {
            let provider = if let Some(provider) = self.provider {
                provider
                    .with_synced_tools(&tool_registry)
                    .unwrap_or(provider)
            } else if let Some(ref config) = self.config {
                create_provider_with_tools(config, &tool_registry)?
            } else {
                return Err(anyhow!(
                    "Either provider or config must be provided to build agent"
                ));
            };
            Some(provider)
        };

        let fast_provider = if profile.fast_reasoning {
            match (&profile.fast_model_provider, &profile.fast_model_name) {
                (Some(provider_name), Some(model_name)) => {
                    #[allow(unused_mut)]
                    let mut fast_config = ModelConfig {
                        provider: provider_name.clone(),
                        model_name: Some(model_name.clone()),
                        temperature: profile.fast_model_temperature,
                        ..ModelConfig::default()
                    };
                    // A hosted-cloud main model also serves the fast model: same endpoint,
                    // same signed-in credentials.
                    #[cfg(feature = "cloud")]
                    if let Some(main) = self.config.as_ref().map(|config| &config.model)
                        && main.provider.eq_ignore_ascii_case(provider_name)
                        && main.api_key_source.as_deref().is_some_and(|source| {
                            source.starts_with(crate::cloud::CLOUD_KEY_SOURCE_PREFIX)
                        })
                    {
                        fast_config.api_key_source = main.api_key_source.clone();
                        fast_config.base_url = main.base_url.clone();
                    }
                    match create_provider(&fast_config) {
                        Ok(provider) => Some(provider),
                        Err(err) => {
                            warn!(
                                "Failed to create fast provider {}:{} - {}",
                                provider_name, model_name, err
                            );
                            None
                        },
                    }
                },
                _ => None,
            }
        } else {
            None
        };

        // Use the factory to create the appropriate engine
        let mut engine = AgentEngineFactory::create(
            &profile,
            provider,
            embeddings_client,
            persistence,
            session_id,
            agent_name,
            tool_registry,
            policy_engine,
            speak_preference,
            available_skills,
        )?;

        engine.set_effort(effort);
        if let Some(ref config) = self.config {
            engine.set_safety_config(config.safety.clone());
            engine.set_approval_config(config.approval.clone());
        }
        if let Some(fast_provider) = fast_provider {
            engine.set_fast_provider(fast_provider);
        }

        Ok(engine)
    }

    fn resolve_speech_preference(&self) -> bool {
        let config_pref = self
            .config
            .as_ref()
            .map(|c| c.audio.speak_responses)
            .unwrap_or(false);
        let requested = self.speak_responses || config_pref;

        #[cfg(target_os = "macos")]
        {
            requested
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = requested; // silence unused warning when speech is unavailable
            false
        }
    }
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Create an agent from the active profile in the registry
pub fn create_agent_from_registry(
    registry: &AgentRegistry,
    config: &AppConfig,
    session_id: Option<String>,
) -> Result<Box<dyn crate::agent::engine::AgentEngine>> {
    create_agent_from_registry_with_engine(registry, config, session_id, None)
}

/// Create an agent from the active profile with an optional engine override.
pub fn create_agent_from_registry_with_engine(
    registry: &AgentRegistry,
    config: &AppConfig,
    session_id: Option<String>,
    engine_type: Option<EngineType>,
) -> Result<Box<dyn AgentEngine>> {
    let (agent_name, profile) = registry
        .active()
        .context("No active agent profile in registry")?
        .ok_or_else(|| anyhow!("No active agent set in registry"))?;

    let mut builder = AgentBuilder::new()
        .with_profile(profile)
        .with_config(config.clone())
        .with_persistence(registry.persistence().clone())
        .with_agent_name(agent_name.clone());

    if let Some(sid) = session_id {
        builder = builder.with_session_id(sid);
    }
    if let Some(engine_type) = engine_type {
        builder = builder.with_engine_type(engine_type);
    }

    builder.build()
}

fn create_provider_with_tools(
    config: &AppConfig,
    tool_registry: &ToolRegistry,
) -> Result<Arc<dyn ModelProvider>> {
    #[allow(unused_mut)]
    let mut base_provider =
        create_provider(&config.model).context("Failed to create provider from config")?;

    // Configure OpenAI provider with tools for native function calling
    #[cfg(feature = "openai")]
    {
        if base_provider.kind() == ProviderKind::OpenAI {
            let tools = tool_registry.to_openai_tools();
            if !tools.is_empty() {
                info!(
                    "Configuring OpenAI provider with {} tools for native function calling",
                    tools.len()
                );

                // Recreate OpenAI provider with tools
                let api_key = if let Some(source) = &config.model.api_key_source {
                    resolve_api_key(source)?
                } else {
                    // Default to OPENAI_API_KEY environment variable
                    std::env::var("OPENAI_API_KEY")
                        .context("OPENAI_API_KEY environment variable not set")?
                };

                let api_base = config
                    .model
                    .base_url
                    .clone()
                    .or_else(|| std::env::var("OPENAI_API_BASE").ok())
                    .or_else(|| std::env::var("OPENAI_BASE_URL").ok());
                let mut openai_provider = OpenAIProvider::with_api_key_and_base(api_key, api_base)
                    .with_force_reasoning_effort(config.model.send_reasoning_effort);

                // Set model if specified in config
                if let Some(model_name) = &config.model.model_name {
                    openai_provider = openai_provider.with_model(model_name.clone());
                }

                // Configure with tools and cast to trait object
                base_provider = Arc::new(openai_provider.with_tools(tools));
            }
        }
    }

    // Configure MLX provider with tools for native function calling (OpenAI-compatible API)
    #[cfg(feature = "mlx")]
    {
        if base_provider.kind() == ProviderKind::MLX {
            let tools = tool_registry.to_openai_tools();
            if !tools.is_empty() {
                info!(
                    "Configuring MLX provider with {} tools for native function calling",
                    tools.len()
                );

                // MLX requires a model name; mirror create_provider's behavior
                let model_name = config
                    .model
                    .model_name
                    .as_ref()
                    .ok_or_else(|| anyhow!("MLX provider requires a model_name to be specified"))?
                    .clone();

                let mlx_provider = if let Ok(endpoint) = std::env::var("MLX_ENDPOINT") {
                    MLXProvider::with_endpoint(endpoint, model_name)
                } else {
                    MLXProvider::new(model_name)
                };

                base_provider = Arc::new(mlx_provider.with_tools(tools));
            }
        }
    }

    #[cfg(feature = "lmstudio")]
    {
        if base_provider.kind() == ProviderKind::LMStudio {
            let tools = tool_registry.to_openai_tools();
            if !tools.is_empty() {
                info!(
                    "Configuring LM Studio provider with {} tools for native function calling",
                    tools.len()
                );

                let model_name = config
                    .model
                    .model_name
                    .as_ref()
                    .ok_or_else(|| {
                        anyhow!("LM Studio provider requires a model_name to be specified")
                    })?
                    .clone();

                let lmstudio_provider = if let Ok(endpoint) = std::env::var("LMSTUDIO_ENDPOINT") {
                    LMStudioProvider::with_endpoint(endpoint, model_name)
                } else {
                    LMStudioProvider::new(model_name)
                };

                base_provider = Arc::new(lmstudio_provider.with_tools(tools));
            }
        }
    }

    Ok(base_provider)
}

fn is_offline_env() -> bool {
    std::env::var("SPEC_AI_OFFLINE")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Return the configured `code_model` only when it is non-empty and distinct
/// from the active model name (from a caller-supplied provider when available,
/// falling back to `config.model.model_name`).
fn resolve_distinct_code_model<'a>(
    model: &'a ModelConfig,
    active_model_name: Option<&str>,
) -> Option<&'a str> {
    let code_model = model.code_model.as_deref()?.trim();
    if code_model.is_empty() {
        return None;
    }
    let active = active_model_name
        .or(model.model_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if active.is_some_and(|active| active == code_model) {
        return None;
    }
    Some(code_model)
}

fn discover_active_skills(
    config: Option<&AppConfig>,
    project_root: Option<&std::path::Path>,
) -> (
    Vec<crate::agent::skills::SkillMetadata>,
    Vec<std::path::PathBuf>,
) {
    let Some(config) = config.filter(|c| c.skills.enabled) else {
        return (Vec::new(), Vec::new());
    };
    let dirs = crate::agent::skills::effective_skills_dirs(&config.skills, project_root);
    if dirs.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let scanner = crate::agent::skills::SkillScanner::new(dirs.clone());
    let scan = scanner.scan_with_warnings();
    for warning in &scan.warnings {
        warn!("Skipping skill: {warning}");
    }
    if scan.skills.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        (scan.skills, dirs)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_default_tool_registry(
    persistence: &Persistence,
    config: Option<&AppConfig>,
    profile: &AgentProfile,
    policy_engine: &PolicyEngine,
    agent_name: Option<&str>,
    active_model_name: Option<&str>,
    embeddings_client: Option<EmbeddingsClient>,
    active_skills_dirs: Vec<std::path::PathBuf>,
    web_enabled_override: Option<bool>,
) -> Result<Arc<ToolRegistry>> {
    // Optional dedicated code model provider (exposed via the generate_code tool only when
    // configured to a distinct model from the active model name).
    let code_model_provider = config.and_then(|cfg| {
        let code_model_name = resolve_distinct_code_model(&cfg.model, active_model_name)?;
        let mut code_config = cfg.model.clone();
        code_config.model_name = Some(code_model_name.to_string());
        code_config.code_model = None;

        match create_provider(&code_config) {
            Ok(provider) => Some(provider),
            Err(err) => {
                warn!(
                    "Failed to create code model provider {}:{} - {}",
                    code_config.provider, code_model_name, err
                );
                None
            },
        }
    });

    let persistence_arc = Arc::new(persistence.clone());
    let interactive =
        config.is_none_or(|c| c.approval.mode != crate::config::ApprovalMode::AllowAll);
    let web_enabled = web_enabled_override.unwrap_or_else(|| !is_offline_env())
        && profile.is_tool_allowed("web")
        && matches!(
            policy_engine.check(agent_name.unwrap_or("agent"), "tool_call", "web"),
            crate::policy::PolicyDecision::Allow
        );

    let mut registry = ToolRegistry::with_builtin_tools_with_web(
        Some(persistence_arc),
        embeddings_client,
        code_model_provider,
        active_skills_dirs,
        crate::tools::BuiltinToolsOptions { interactive },
        web_enabled,
    );
    info!(
        "Created tool registry with {} builtin tools",
        registry.len()
    );
    for tool_name in registry.list() {
        tracing::debug!("  - Registered tool: {}", tool_name);
    }

    load_registry_plugins(&mut registry, config)?;

    Ok(Arc::new(registry))
}

fn load_registry_plugins(registry: &mut ToolRegistry, config: Option<&AppConfig>) -> Result<()> {
    let Some(config) = config.filter(|config| config.plugins.enabled) else {
        return Ok(());
    };
    match registry.load_plugins(
        &config.plugins.custom_tools_dir,
        config.plugins.allow_override_builtin,
    ) {
        Ok(stats) => {
            if stats.loaded > 0 {
                info!(
                    "Loaded {} plugins with {} tools from {}",
                    stats.loaded,
                    stats.tools_loaded,
                    config.plugins.custom_tools_dir.display()
                );
            }
            if stats.failed > 0 {
                warn!("{} plugins failed to load", stats.failed);
            }
        },
        Err(e) => {
            if config.plugins.continue_on_error {
                warn!("Plugin loading failed (continuing): {}", e);
            } else {
                // Re-wrap as anyhow error to propagate
                return Err(anyhow::anyhow!("Plugin loading failed: {}", e));
            }
        },
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::providers::MockProvider;
    use crate::config::{
        AgentProfile, AudioConfig, AuthConfig, DatabaseConfig, LoggingConfig, ModelConfig,
        PluginConfig, SafetyConfig, SyncConfig, UiConfig,
    };
    use std::collections::HashMap;
    use tempfile::tempdir;

    fn create_test_config() -> AppConfig {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");

        AppConfig {
            database: DatabaseConfig { path: db_path },
            model: ModelConfig {
                provider: "mock".to_string(),
                model_name: Some("test-model".to_string()),
                ..ModelConfig::default()
            },
            embeddings: None,
            ui: UiConfig {
                prompt: "> ".to_string(),
                theme: "default".to_string(),
                osc52: Default::default(),
            },
            logging: LoggingConfig {
                level: "info".to_string(),
            },
            audio: AudioConfig::default(),
            mesh: crate::config::MeshConfig::default(),
            plugins: PluginConfig::default(),
            sync: SyncConfig::default(),
            auth: AuthConfig::default(),
            safety: SafetyConfig::default(),
            approval: Default::default(),
            goals: Default::default(),
            a2a: Default::default(),
            skills: Default::default(),
            mcp: Default::default(),
            agents: HashMap::new(),
            default_agent: None,
        }
    }

    fn create_test_profile() -> AgentProfile {
        AgentProfile {
            prompt: Some("Test system prompt".to_string()),
            style: None,
            temperature: Some(0.8),
            model_provider: None,
            model_name: None,
            allowed_tools: None,
            denied_tools: None,
            memory_k: 10,
            top_p: 0.95,
            max_context_tokens: Some(4096),
            enable_graph: false,
            graph_memory: false,
            auto_graph: false,
            graph_steering: false,
            graph_depth: 3,
            graph_weight: 0.5,
            graph_threshold: 0.7,
            fast_reasoning: false,
            fast_model_provider: None,
            fast_model_name: None,
            fast_model_temperature: 0.3,
            fast_model_tasks: vec![],
            escalation_threshold: 0.6,
            show_reasoning: false,
            enable_audio_transcription: false,
            audio_response_mode: "immediate".to_string(),
            audio_scenario: None,
            ..Default::default()
        }
    }

    #[test]
    fn llm_override_beats_unified_cortex() {
        let dir = tempdir().unwrap();
        let mut profile = create_test_profile();
        profile.unified_cortex = Some(Default::default());
        let engine = AgentBuilder::new()
            .with_profile(profile)
            .with_provider(Arc::new(MockProvider::default()))
            .with_persistence(Persistence::new(dir.path().join("override.duckdb")).unwrap())
            .with_engine_type(EngineType::Llm)
            .build()
            .unwrap();
        assert!(engine.supports_streaming());
        assert_eq!(
            engine.profile().cortex_mode,
            crate::config::agent::CortexMode::Off
        );
    }

    #[test]
    fn neocortex_override_does_not_require_llm_provider() {
        let mut config = create_test_config();
        config.model.provider = "missing-provider".to_string();
        config.model.api_key_source = None;
        let profile = create_test_profile();

        let engine = AgentBuilder::new()
            .with_profile(profile)
            .with_config(config)
            .with_engine_type(EngineType::Neocortex)
            .build()
            .unwrap();

        assert!(engine.profile().neocortex_enabled);
        assert!(!engine.supports_streaming());
    }

    #[test]
    fn test_builder_with_all_fields() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let persistence = Persistence::new(&db_path).unwrap();

        let profile = create_test_profile();
        let provider = Arc::new(MockProvider::default());

        let agent = AgentBuilder::new()
            .with_profile(profile)
            .with_provider(provider)
            .with_persistence(persistence)
            .with_session_id("test-session")
            .build()
            .unwrap();

        assert_eq!(agent.session_id(), "test-session");
        assert_eq!(
            agent.profile().prompt,
            Some("Test system prompt".to_string())
        );
    }

    #[test]
    fn test_builder_with_config() {
        let config = create_test_config();
        let profile = create_test_profile();

        let agent = AgentBuilder::new()
            .with_profile(profile)
            .with_config(config)
            .build()
            .unwrap();

        assert!(uuid::Uuid::parse_str(agent.session_id()).is_ok());
    }

    #[test]
    fn test_builder_missing_profile() {
        let config = create_test_config();

        let result = AgentBuilder::new().with_config(config).build();

        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("profile"));
    }

    #[test]
    fn test_builder_missing_provider_and_config() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let persistence = Persistence::new(&db_path).unwrap();

        let profile = create_test_profile();

        // Profiles default to the neocortex engine, which needs no provider.
        let result = AgentBuilder::new()
            .with_profile(profile)
            .with_persistence(persistence)
            .with_engine_type(EngineType::Llm)
            .build();

        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("provider or config")
        );
    }

    #[test]
    fn test_builder_auto_session_id() {
        let config = create_test_config();
        let profile = create_test_profile();

        let agent = AgentBuilder::new()
            .with_profile(profile)
            .with_config(config)
            .build()
            .unwrap();

        // Should auto-generate session ID with timestamp
        assert!(!agent.session_id().is_empty());
    }

    #[test]
    fn test_create_agent_from_registry() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let persistence = Persistence::new(&db_path).unwrap();

        let config = create_test_config();
        let profile = create_test_profile();

        let mut agents = HashMap::new();
        agents.insert("test-agent".to_string(), profile.clone());

        let registry = AgentRegistry::new(agents, persistence.clone());
        registry.set_active("test-agent").unwrap();

        let agent =
            create_agent_from_registry(&registry, &config, Some("custom-session".to_string()))
                .unwrap();

        assert_eq!(agent.session_id(), "custom-session");
        assert_eq!(
            agent.profile().prompt,
            Some("Test system prompt".to_string())
        );
    }

    #[test]
    fn test_create_agent_from_registry_no_active() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.duckdb");
        let persistence = Persistence::new(&db_path).unwrap();

        let config = create_test_config();
        let registry = AgentRegistry::new(HashMap::new(), persistence);

        let result = create_agent_from_registry(&registry, &config, None);

        assert!(result.is_err());
        let err_msg = result.err().unwrap().to_string();
        assert!(err_msg.contains("No active") || err_msg.contains("active agent"));
    }

    fn allow_all_policy() -> PolicyEngine {
        let mut engine = PolicyEngine::new();
        engine.add_rule(crate::policy::PolicyRule {
            agent: "*".to_string(),
            action: "tool_call".to_string(),
            resource: "*".to_string(),
            effect: crate::policy::PolicyEffect::Allow,
        });
        engine
    }

    #[test]
    fn builder_omits_generate_code_when_unset_or_same_as_model_name() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("code-model.duckdb")).unwrap();
        let profile = create_test_profile();
        let policy = allow_all_policy();

        // Unset code_model -> omitted
        let mut config = create_test_config();
        config.model.model_name = Some("main-model".to_string());
        config.model.code_model = None;
        let registry = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(!registry.has("generate_code"));
        assert!(!registry.has("jobs"));

        // Identical code_model == model_name -> omitted
        config.model.code_model = Some("main-model".to_string());
        let same_registry = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(
            !same_registry.has("generate_code"),
            "generate_code should be omitted when code_model matches active model_name"
        );

        // Distinct code_model -> registered
        config.model.code_model = Some("dedicated-coder".to_string());
        let distinct_registry = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(
            distinct_registry.has("generate_code"),
            "generate_code should be registered when code_model differs from active model_name"
        );
    }

    #[test]
    fn builder_compares_code_model_against_supplied_provider_model_name() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("provider-model.duckdb")).unwrap();
        let profile = create_test_profile();
        let policy = allow_all_policy();

        // Provider's active model ("mock-model") differs from config.model.model_name ("config-model").
        let provider = Arc::new(MockProvider::default());
        let provider_model = provider.model_name();
        assert_eq!(provider_model.as_deref(), Some("mock-model"));

        // Case 1: code_model matches the supplied provider's active model (even though config.model.model_name differs)
        // -> generate_code must be omitted.
        let mut config = create_test_config();
        config.model.model_name = Some("config-model".to_string());
        config.model.code_model = Some("mock-model".to_string());
        let same_as_provider = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            provider_model.as_deref(),
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(
            !same_as_provider.has("generate_code"),
            "generate_code should be omitted when code_model matches supplied provider's model_name"
        );

        // Case 2: code_model matches config.model.model_name, but differs from the supplied provider's active model
        // -> generate_code must be registered.
        config.model.code_model = Some("config-model".to_string());
        let differs_from_provider = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            provider_model.as_deref(),
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(
            differs_from_provider.has("generate_code"),
            "generate_code should be registered when code_model differs from supplied provider's model_name"
        );
    }

    #[cfg(feature = "openai")]
    #[test]
    fn configure_jobs_syncs_bound_jobs_tool_to_native_tool_providers() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("sync-jobs.duckdb")).unwrap();
        let config = create_test_config();
        let profile = create_test_profile();

        let initial_registry = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &allow_all_policy(),
            Some("test-agent"),
            Some("gpt-5-mini"),
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        let openai = Arc::new(
            OpenAIProvider::with_api_key("test-key")
                .with_model("gpt-5-mini")
                .with_tools(initial_registry.to_openai_tools()),
        );
        assert!(
            !openai.native_tool_names().iter().any(|n| n == "jobs"),
            "jobs should be omitted from OpenAIProvider before configure_jobs: {:?}",
            openai.native_tool_names()
        );

        let mut engine = AgentBuilder::new()
            .with_profile(profile)
            .with_config(config.clone())
            .with_persistence(persistence.clone())
            .with_provider(openai)
            .with_tool_registry(initial_registry)
            .with_engine_type(EngineType::Llm)
            .build()
            .unwrap();

        let runtime = crate::jobs::JobRuntime::with_working_root(
            persistence,
            dir.path().to_path_buf(),
            dir.path().join("jobs"),
        )
        .unwrap();
        engine.configure_jobs(config, runtime).unwrap();

        let provider_tools = engine.model_provider().unwrap().native_tool_names();
        assert!(
            provider_tools.iter().any(|n| n == "jobs"),
            "jobs should be present on OpenAIProvider after configure_jobs: {provider_tools:?}"
        );

        #[cfg(feature = "mlx")]
        {
            let mlx_registry = Arc::new(ToolRegistry::with_builtin_tools_options(
                None,
                None,
                None,
                Vec::new(),
                crate::tools::BuiltinToolsOptions { interactive: false },
            ));
            let mlx =
                Arc::new(MLXProvider::new("mlx-test").with_tools(mlx_registry.to_openai_tools()));
            assert!(!mlx.native_tool_names().iter().any(|n| n == "jobs"));
            let dir2 = tempdir().unwrap();
            let p2 = Persistence::new(dir2.path().join("mlx.duckdb")).unwrap();
            let mut mlx_engine = AgentBuilder::new()
                .with_profile(create_test_profile())
                .with_config(create_test_config())
                .with_persistence(p2.clone())
                .with_provider(mlx)
                .with_tool_registry(mlx_registry)
                .with_engine_type(EngineType::Llm)
                .build()
                .unwrap();
            let rt2 = crate::jobs::JobRuntime::with_working_root(
                p2,
                dir2.path().to_path_buf(),
                dir2.path().join("jobs"),
            )
            .unwrap();
            mlx_engine
                .configure_jobs(create_test_config(), rt2)
                .unwrap();
            assert!(
                mlx_engine
                    .model_provider()
                    .unwrap()
                    .native_tool_names()
                    .iter()
                    .any(|n| n == "jobs")
            );
        }

        #[cfg(feature = "lmstudio")]
        {
            let lms_registry = Arc::new(ToolRegistry::with_builtin_tools_options(
                None,
                None,
                None,
                Vec::new(),
                crate::tools::BuiltinToolsOptions { interactive: false },
            ));
            let lms = Arc::new(
                LMStudioProvider::new("lms-test").with_tools(lms_registry.to_openai_tools()),
            );
            assert!(!lms.native_tool_names().iter().any(|n| n == "jobs"));
            let dir3 = tempdir().unwrap();
            let p3 = Persistence::new(dir3.path().join("lms.duckdb")).unwrap();
            let mut lms_engine = AgentBuilder::new()
                .with_profile(create_test_profile())
                .with_config(create_test_config())
                .with_persistence(p3.clone())
                .with_provider(lms)
                .with_tool_registry(lms_registry)
                .with_engine_type(EngineType::Llm)
                .build()
                .unwrap();
            let rt3 = crate::jobs::JobRuntime::with_working_root(
                p3,
                dir3.path().to_path_buf(),
                dir3.path().join("jobs"),
            )
            .unwrap();
            lms_engine
                .configure_jobs(create_test_config(), rt3)
                .unwrap();
            assert!(
                lms_engine
                    .model_provider()
                    .unwrap()
                    .native_tool_names()
                    .iter()
                    .any(|n| n == "jobs")
            );
        }

        #[cfg(feature = "anthropic")]
        {
            let anthropic_registry = Arc::new(ToolRegistry::with_builtin_tools_options(
                None,
                None,
                None,
                Vec::new(),
                crate::tools::BuiltinToolsOptions { interactive: false },
            ));
            let anthropic = Arc::new(
                crate::agent::providers::AnthropicProvider::with_api_key("test-key")
                    .with_tools(anthropic_registry.to_anthropic_tools()),
            );
            assert!(!anthropic.native_tool_names().iter().any(|n| n == "jobs"));
            let dir4 = tempdir().unwrap();
            let p4 = Persistence::new(dir4.path().join("anthropic.duckdb")).unwrap();
            let mut anthropic_engine = AgentBuilder::new()
                .with_profile(create_test_profile())
                .with_config(create_test_config())
                .with_persistence(p4.clone())
                .with_provider(anthropic)
                .with_tool_registry(anthropic_registry)
                .with_engine_type(EngineType::Llm)
                .build()
                .unwrap();
            let rt4 = crate::jobs::JobRuntime::with_working_root(
                p4,
                dir4.path().to_path_buf(),
                dir4.path().join("jobs"),
            )
            .unwrap();
            anthropic_engine
                .configure_jobs(create_test_config(), rt4)
                .unwrap();
            assert!(
                anthropic_engine
                    .model_provider()
                    .unwrap()
                    .native_tool_names()
                    .iter()
                    .any(|n| n == "jobs")
            );

            // Text-only AnthropicProvider (no with_tools) must NOT enable native tools after configure_jobs.
            let text_only_anthropic = Arc::new(
                crate::agent::providers::AnthropicProvider::with_api_key("test-key"),
            );
            let text_only_registry = Arc::new(ToolRegistry::with_builtin_tools_options(
                None,
                None,
                None,
                Vec::new(),
                crate::tools::BuiltinToolsOptions { interactive: false },
            ));
            assert!(
                text_only_anthropic
                    .with_synced_tools(&text_only_registry)
                    .is_none()
            );
            let dir5 = tempdir().unwrap();
            let p5 = Persistence::new(dir5.path().join("anthropic-text.duckdb")).unwrap();
            let mut text_only_engine = AgentBuilder::new()
                .with_profile(create_test_profile())
                .with_config(create_test_config())
                .with_persistence(p5.clone())
                .with_provider(text_only_anthropic)
                .with_tool_registry(text_only_registry)
                .with_engine_type(EngineType::Llm)
                .build()
                .unwrap();
            let rt5 = crate::jobs::JobRuntime::with_working_root(
                p5,
                dir5.path().to_path_buf(),
                dir5.path().join("jobs"),
            )
            .unwrap();
            text_only_engine
                .configure_jobs(create_test_config(), rt5)
                .unwrap();
            assert!(
                !text_only_engine
                    .model_provider()
                    .unwrap()
                    .has_native_tools()
            );
            assert!(
                text_only_engine
                    .model_provider()
                    .unwrap()
                    .native_tool_names()
                    .is_empty()
            );
        }
    }

    #[cfg(feature = "openai")]
    #[test]
    fn shared_provider_configure_jobs_does_not_leak_schemas_across_agents() {
        let dir = tempdir().unwrap();
        let persistence_a = Persistence::new(dir.path().join("agent-a.duckdb")).unwrap();
        let persistence_b = Persistence::new(dir.path().join("agent-b.duckdb")).unwrap();
        let config = create_test_config();

        let base_builtin = ToolRegistry::with_builtin_tools_options(
            None,
            None,
            None,
            Vec::new(),
            crate::tools::BuiltinToolsOptions { interactive: false },
        );
        let registry_a = Arc::new(base_builtin.restricted_to(&["file_read"]));
        let registry_b = Arc::new(base_builtin.restricted_to(&["file_read", "shell"]));

        // One shared provider handle passed to both agents via with_provider.
        let shared_provider: Arc<dyn ModelProvider> = Arc::new(
            OpenAIProvider::with_api_key("test-key")
                .with_model("gpt-5-mini")
                .with_tools(registry_a.to_openai_tools()),
        );

        let agent_a = AgentBuilder::new()
            .with_profile(create_test_profile())
            .with_config(config.clone())
            .with_persistence(persistence_a)
            .with_provider(shared_provider.clone())
            .with_tool_registry(registry_a)
            .with_engine_type(EngineType::Llm)
            .build()
            .unwrap();

        let mut agent_b = AgentBuilder::new()
            .with_profile(create_test_profile())
            .with_config(config.clone())
            .with_persistence(persistence_b.clone())
            .with_provider(shared_provider.clone())
            .with_tool_registry(registry_b)
            .with_engine_type(EngineType::Llm)
            .build()
            .unwrap();

        // Agent B binds jobs; this must NOT mutate the shared provider used by Agent A.
        let runtime_b = crate::jobs::JobRuntime::with_working_root(
            persistence_b,
            dir.path().to_path_buf(),
            dir.path().join("jobs-b"),
        )
        .unwrap();
        agent_b.configure_jobs(config, runtime_b).unwrap();

        let tools_a = agent_a.model_provider().unwrap().native_tool_names();
        assert_eq!(
            tools_a,
            vec!["file_read".to_string()],
            "Agent A's advertised tools must remain isolated after Agent B calls configure_jobs"
        );

        let tools_b = agent_b.model_provider().unwrap().native_tool_names();
        assert!(
            tools_b.iter().any(|n| n == "file_read")
                && tools_b.iter().any(|n| n == "shell")
                && tools_b.iter().any(|n| n == "jobs"),
            "Agent B should advertise its own tools plus bound jobs: {tools_b:?}"
        );
    }

    #[test]
    fn builder_omits_activate_skill_when_disabled_or_no_skills_discovered() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("skills.duckdb")).unwrap();
        let profile = create_test_profile();
        let policy = allow_all_policy();
        let skills_root = dir.path().join("skills");
        std::fs::create_dir_all(&skills_root).unwrap();

        // Enabled with 0 skills -> omitted
        let mut config = create_test_config();
        config.skills.enabled = true;
        config.skills.project_skills = false;
        config.skills.skills_dirs = vec![skills_root.clone()];

        let (skills, active_dirs) = discover_active_skills(Some(&config), None);
        assert!(skills.is_empty());
        assert!(active_dirs.is_empty());
        let empty_registry = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            active_dirs,
            Some(true),
        )
        .unwrap();
        assert!(!empty_registry.has("activate_skill"));

        // Add a skill, but disable skills in config -> still omitted
        let skill_dir = skills_root.join("sample");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: sample\ndescription: Sample skill\n---\n# Sample\n",
        )
        .unwrap();

        config.skills.enabled = false;
        let (disabled_skills, disabled_dirs) = discover_active_skills(Some(&config), None);
        assert!(disabled_skills.is_empty());
        assert!(disabled_dirs.is_empty());
        let disabled_registry = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            disabled_dirs,
            Some(true),
        )
        .unwrap();
        assert!(!disabled_registry.has("activate_skill"));

        // Enabled with >=1 skill -> registered
        config.skills.enabled = true;
        let (found_skills, found_dirs) = discover_active_skills(Some(&config), None);
        assert_eq!(found_skills.len(), 1);
        assert!(!found_dirs.is_empty());
        let active_registry = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            found_dirs,
            Some(true),
        )
        .unwrap();
        assert!(active_registry.has("activate_skill"));
    }

    #[cfg(any(feature = "api", feature = "web-scraping"))]
    #[test]
    fn builder_omits_web_when_disabled_or_denied_and_keeps_when_enabled() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("web.duckdb")).unwrap();
        let config = create_test_config();
        let profile = create_test_profile();
        let policy = allow_all_policy();

        // Enabled by default when allowed
        let enabled = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(enabled.has("web"));

        // Explicitly disabled (e.g. via with_web_enabled(false) / offline)
        let disabled = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            Vec::new(),
            Some(false),
        )
        .unwrap();
        assert!(!disabled.has("web"));

        // Denied via profile.denied_tools
        let mut denied_profile = create_test_profile();
        denied_profile.denied_tools = Some(vec!["web".to_string()]);
        let profile_denied = build_default_tool_registry(
            &persistence,
            Some(&config),
            &denied_profile,
            &policy,
            Some("test-agent"),
            None,
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(!profile_denied.has("web"));

        // Denied via PolicyEngine
        let mut deny_policy = PolicyEngine::new();
        deny_policy.add_rule(crate::policy::PolicyRule {
            agent: "*".to_string(),
            action: "tool_call".to_string(),
            resource: "web".to_string(),
            effect: crate::policy::PolicyEffect::Deny,
        });
        let policy_denied = build_default_tool_registry(
            &persistence,
            Some(&config),
            &profile,
            &deny_policy,
            Some("test-agent"),
            None,
            None,
            Vec::new(),
            Some(true),
        )
        .unwrap();
        assert!(!policy_denied.has("web"));
    }
}
