use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("Invalid agent configuration: {0}")]
    Invalid(String),
}

/// Configuration for a specific agent profile
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct AgentProfile {
    /// System prompt for this agent
    #[serde(default)]
    pub prompt: Option<String>,

    /// Conversational style or personality
    #[serde(default)]
    pub style: Option<String>,

    /// Temperature override for this agent (0.0 to 2.0)
    #[serde(default)]
    pub temperature: Option<f32>,

    /// Model provider override (e.g., "openai", "anthropic", "lmstudio")
    #[serde(default)]
    pub model_provider: Option<String>,

    /// Model name override (e.g., "gpt-5", "claude-opus-4-8")
    #[serde(default)]
    pub model_name: Option<String>,

    /// List of tools this agent is allowed to use
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,

    /// List of tools this agent is forbidden from using
    #[serde(default)]
    pub denied_tools: Option<Vec<String>>,

    /// Memory parameters: number of messages to recall (k for top-k)
    #[serde(default = "AgentProfile::default_memory_k")]
    pub memory_k: usize,

    /// Top-p sampling parameter for memory recall
    #[serde(default = "AgentProfile::default_top_p")]
    pub top_p: f32,

    /// Maximum context window size for this agent
    #[serde(default)]
    pub max_context_tokens: Option<usize>,

    // ========== Knowledge Graph Configuration ==========
    /// Enable knowledge graph features for this agent
    #[serde(default)]
    pub enable_graph: bool,

    /// Use graph-based memory recall (combines with embeddings)
    #[serde(default)]
    pub graph_memory: bool,

    /// Maximum graph traversal depth for context building
    #[serde(default = "AgentProfile::default_graph_depth")]
    pub graph_depth: usize,

    /// Weight for graph-based relevance vs semantic similarity (0.0 to 1.0)
    #[serde(default = "AgentProfile::default_graph_weight")]
    pub graph_weight: f32,

    /// Automatically build graph from conversations
    #[serde(default)]
    pub auto_graph: bool,

    /// Graph-based tool recommendation threshold (0.0 to 1.0)
    #[serde(default = "AgentProfile::default_graph_threshold")]
    pub graph_threshold: f32,

    /// Use graph for decision steering
    #[serde(default)]
    pub graph_steering: bool,

    // ========== Multi-Model Reasoning Configuration ==========
    /// Enable fast reasoning with a smaller model
    #[serde(default)]
    pub fast_reasoning: bool,

    /// Model provider for fast reasoning (e.g., "mlx", "ollama", "lmstudio")
    #[serde(default)]
    pub fast_model_provider: Option<String>,

    /// Model name for fast reasoning (e.g., "lmstudio-community/Llama-3.2-3B-Instruct")
    #[serde(default)]
    pub fast_model_name: Option<String>,

    /// Temperature for fast model (typically lower for consistency)
    #[serde(default = "AgentProfile::default_fast_temperature")]
    pub fast_model_temperature: f32,

    /// Tasks to delegate to fast model
    #[serde(default = "AgentProfile::default_fast_tasks")]
    pub fast_model_tasks: Vec<String>,

    /// Confidence threshold to escalate to main model
    #[serde(default = "AgentProfile::default_escalation_threshold")]
    pub escalation_threshold: f32,

    /// Display reasoning summary to user (requires fast model for summarization)
    #[serde(default)]
    pub show_reasoning: bool,

    // ========== Audio Transcription Configuration ==========
    /// Enable audio transcription for this agent
    #[serde(default)]
    pub enable_audio_transcription: bool,

    /// Audio response mode: "immediate" or "batch"
    #[serde(default = "AgentProfile::default_audio_response_mode")]
    pub audio_response_mode: String,

    /// Preferred audio transcription scenario for testing
    #[serde(default)]
    pub audio_scenario: Option<String>,

    // ========== Collective Intelligence Configuration ==========
    /// Enable collective intelligence features for this agent
    #[serde(default)]
    pub enable_collective: bool,

    /// Allow this agent to accept delegated tasks from peers
    #[serde(default = "AgentProfile::default_accept_delegations")]
    pub accept_delegations: bool,

    /// Domains this agent prefers to specialize in
    #[serde(default)]
    pub preferred_domains: Vec<String>,

    /// Maximum concurrent delegated tasks this agent can handle
    #[serde(default = "AgentProfile::default_max_concurrent_tasks")]
    pub max_concurrent_tasks: usize,

    /// Minimum capability score required to accept a delegated task
    #[serde(default = "AgentProfile::default_min_delegation_score")]
    pub min_delegation_score: f32,

    /// Enable sharing learned strategies with the mesh
    #[serde(default)]
    pub share_learnings: bool,

    /// Participate in collective decision-making (voting)
    #[serde(default = "AgentProfile::default_participate_in_voting")]
    pub participate_in_voting: bool,

    /// Sidecar policy. Defaults to observe, effectively off without embeddings.
    #[serde(default)]
    pub cortex_mode: CortexMode,

    /// Optional observer and agent-side policy configuration.
    #[serde(default)]
    pub cortex: Option<CortexConfig>,

    // ========== Neocortex SNN Configuration ==========
    /// Enable neocortex SNN engine (alternative to LLM)
    #[serde(default)]
    pub neocortex_enabled: bool,

    /// Neocortex configuration (inline)
    #[serde(default)]
    pub neocortex: Option<crate::config::NeocortexConfig>,

    // ========== Unified Cortex Configuration ==========
    /// Unified cortical architecture configuration (four configurations)
    #[serde(default)]
    pub unified_cortex: Option<crate::neocortex::UnifiedCorticalConfig>,
}

impl AgentProfile {
    const ALWAYS_ALLOWED_TOOLS: [&'static str; 1] = ["prompt_user"];
    fn default_memory_k() -> usize {
        10
    }

    fn default_top_p() -> f32 {
        0.9
    }

    fn default_graph_depth() -> usize {
        3
    }

    fn default_graph_weight() -> f32 {
        0.5 // Equal weight to graph and semantic
    }

    fn default_graph_threshold() -> f32 {
        0.7 // Recommend tools with >70% relevance
    }

    fn default_fast_temperature() -> f32 {
        0.3 // Lower temperature for consistency in fast model
    }

    fn default_fast_tasks() -> Vec<String> {
        vec![
            "entity_extraction".to_string(),
            "graph_analysis".to_string(),
            "decision_routing".to_string(),
            "tool_selection".to_string(),
            "confidence_scoring".to_string(),
        ]
    }

    fn default_escalation_threshold() -> f32 {
        0.6 // Escalate to main model if confidence < 60%
    }

    fn default_audio_response_mode() -> String {
        "immediate".to_string()
    }

    fn default_accept_delegations() -> bool {
        true
    }

    fn default_max_concurrent_tasks() -> usize {
        3
    }

    fn default_min_delegation_score() -> f32 {
        0.3
    }

    fn default_participate_in_voting() -> bool {
        true
    }

    /// Validate the agent profile configuration
    pub fn validate(&self) -> Result<()> {
        // Validate temperature if specified
        if let Some(temp) = self.temperature {
            if !(0.0..=2.0).contains(&temp) {
                return Err(AgentError::Invalid(format!(
                    "temperature must be between 0.0 and 2.0, got {}",
                    temp
                ))
                .into());
            }
        }

        // Validate top_p
        if self.top_p < 0.0 || self.top_p > 1.0 {
            return Err(AgentError::Invalid(format!(
                "top_p must be between 0.0 and 1.0, got {}",
                self.top_p
            ))
            .into());
        }

        // Validate graph_weight
        if self.graph_weight < 0.0 || self.graph_weight > 1.0 {
            return Err(AgentError::Invalid(format!(
                "graph_weight must be between 0.0 and 1.0, got {}",
                self.graph_weight
            ))
            .into());
        }

        // Validate graph_threshold
        if self.graph_threshold < 0.0 || self.graph_threshold > 1.0 {
            return Err(AgentError::Invalid(format!(
                "graph_threshold must be between 0.0 and 1.0, got {}",
                self.graph_threshold
            ))
            .into());
        }

        // Validate that allowed_tools and denied_tools don't overlap
        if let (Some(allowed), Some(denied)) = (&self.allowed_tools, &self.denied_tools) {
            let allowed_set: HashSet<_> = allowed.iter().collect();
            let denied_set: HashSet<_> = denied.iter().collect();
            let overlap: Vec<_> = allowed_set.intersection(&denied_set).collect();

            if !overlap.is_empty() {
                return Err(AgentError::Invalid(format!(
                    "tools cannot be both allowed and denied: {:?}",
                    overlap
                ))
                .into());
            }
        }

        // Validate model provider if specified
        if let Some(provider) = &self.model_provider {
            let valid_providers = ["mock", "openai", "anthropic", "ollama", "mlx", "lmstudio"];
            if !valid_providers.contains(&provider.as_str()) {
                return Err(AgentError::Invalid(format!(
                    "model_provider must be one of: {}. Got: {}",
                    valid_providers.join(", "),
                    provider
                ))
                .into());
            }
        }

        Ok(())
    }

    /// Check if a tool is allowed for this agent
    pub fn is_tool_allowed(&self, tool_name: &str) -> bool {
        // If denied list exists and contains the tool, deny it
        if let Some(denied) = &self.denied_tools {
            if denied.iter().any(|t| t == tool_name) {
                return false;
            }
        }

        if Self::ALWAYS_ALLOWED_TOOLS.contains(&tool_name) {
            return true;
        }

        // If allowed list exists, only allow tools in the list
        if let Some(allowed) = &self.allowed_tools {
            return allowed.iter().any(|t| t == tool_name);
        }

        // If no restrictions, allow all tools
        true
    }

    /// Get the effective temperature (override or default)
    pub fn effective_temperature(&self, default: f32) -> f32 {
        self.temperature.unwrap_or(default)
    }

    /// Get the effective model provider (override or default)
    pub fn effective_provider<'a>(&'a self, default: &'a str) -> &'a str {
        self.model_provider.as_deref().unwrap_or(default)
    }

    /// Get the effective model name (override or default)
    pub fn effective_model_name<'a>(&'a self, default: Option<&'a str>) -> Option<&'a str> {
        self.model_name.as_deref().or(default)
    }
}

impl Default for AgentProfile {
    fn default() -> Self {
        Self {
            prompt: None,
            style: None,
            temperature: None,
            model_provider: None,
            model_name: None,
            allowed_tools: None,
            denied_tools: None,
            memory_k: Self::default_memory_k(),
            top_p: Self::default_top_p(),
            max_context_tokens: None,
            enable_graph: true, // Enable by default
            graph_memory: true, // Enable by default
            graph_depth: Self::default_graph_depth(),
            graph_weight: Self::default_graph_weight(),
            auto_graph: true, // Enable by default
            graph_threshold: Self::default_graph_threshold(),
            graph_steering: true,  // Enable by default
            fast_reasoning: false, // Opt-in when a local fast model is configured
            fast_model_provider: None,
            fast_model_name: None,
            fast_model_temperature: Self::default_fast_temperature(),
            fast_model_tasks: Self::default_fast_tasks(),
            escalation_threshold: Self::default_escalation_threshold(),
            show_reasoning: false,             // Disabled by default
            enable_audio_transcription: false, // Disabled by default
            audio_response_mode: Self::default_audio_response_mode(),
            audio_scenario: None,
            // Collective intelligence - disabled by default until explicitly enabled
            enable_collective: false,
            accept_delegations: Self::default_accept_delegations(),
            preferred_domains: Vec::new(),
            max_concurrent_tasks: Self::default_max_concurrent_tasks(),
            min_delegation_score: Self::default_min_delegation_score(),
            share_learnings: false, // Disabled by default
            participate_in_voting: Self::default_participate_in_voting(),
            // Standalone SNN is opt-in; advise uses calibrated novelty recall when embeddings are available
            neocortex_enabled: false,
            cortex_mode: CortexMode::Advise,
            cortex: None,
            neocortex: None,
            // Unified Cortex - disabled by default
            unified_cortex: None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn cortex_defaults_and_legacy_modes() {
        let empty: AgentProfile = toml::from_str("").unwrap();
        assert_eq!(empty.cortex_mode, CortexMode::Advise);
        assert!(!empty.fast_reasoning);
        assert_eq!(
            empty.neocortex_enabled,
            AgentProfile::default().neocortex_enabled
        );
        assert_eq!(empty.cortex_mode, AgentProfile::default().cortex_mode);
        let cortex_defaults = CortexConfig::default();
        assert_eq!(cortex_defaults.timeout_ms, 100);
        assert!(cortex_defaults.recall_with_novelty);
        assert_eq!(cortex_defaults.novelty_high, 0.5);
        assert_eq!(cortex_defaults.novelty_low, 0.2);
        assert_eq!(cortex_defaults.recall_cap, 40);
        assert_eq!(cortex_defaults.save_every_turns, 2);
        for mode in ["off", "observe", "advise", "standalone"] {
            let profile: AgentProfile =
                toml::from_str(&format!("cortex_mode = \"{mode}\"")).unwrap();
            assert_eq!(serde_json::to_value(profile.cortex_mode).unwrap(), mode);
        }
        let legacy: AgentProfile = toml::from_str("neocortex_enabled = true").unwrap();
        assert_eq!(legacy.cortex_mode, CortexMode::Standalone);
        let disabled: AgentProfile = toml::from_str("neocortex_enabled = false").unwrap();
        assert_eq!(disabled.cortex_mode, CortexMode::Off);
        let explicit: AgentProfile =
            toml::from_str("neocortex_enabled = true\ncortex_mode = \"off\"").unwrap();
        assert_eq!(explicit.cortex_mode, CortexMode::Off);
    }

    #[test]
    fn cortex_subconfig_and_legacy_unified_roundtrip() {
        let profile: AgentProfile = toml::from_str(
            r#"
cortex_mode = "advise"
[cortex]
timeout_ms = 5
route_confidence = 0.9
novelty_high = 0.8
snapshot_dir = "/tmp/cortex-test"
[cortex.observer]
seed = 17
[cortex.outcome_weights]
tool_success = 0.4
"#,
        )
        .unwrap();
        let cortex = profile.cortex.as_ref().unwrap();
        assert_eq!(cortex.timeout_ms, 5);
        assert_eq!(cortex.observer.seed, 17);
        assert_eq!(cortex.observer.num_routes, 2);
        assert_eq!(cortex.outcome_weights.tool_success, 0.4);
        assert_eq!(cortex.recall_cap, 40);
        let mut value = serde_json::to_value(AgentProfile {
            unified_cortex: Some(Default::default()),
            ..Default::default()
        })
        .unwrap();
        value.as_object_mut().unwrap().remove("cortex_mode");
        let legacy: AgentProfile = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(legacy.cortex_mode, CortexMode::Standalone);
        value["cortex_mode"] = serde_json::json!("observe");
        let explicit: AgentProfile = serde_json::from_value(value).unwrap();
        assert_eq!(explicit.cortex_mode, CortexMode::Observe);
        let encoded = toml::to_string(&profile).unwrap();
        let decoded: AgentProfile = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.cortex, profile.cortex);
    }

    #[test]
    fn cortex_route_head_defaults_to_tinymind_prototype_and_switches_to_snn_linear() {
        use spec_ai_neocortex::RouteHeadKind;

        let default_cortex = CortexConfig::default();
        assert_eq!(
            default_cortex.observer.route_head.kind,
            RouteHeadKind::TinymindPrototype
        );

        let switched: AgentProfile = toml::from_str(
            r#"
[cortex.observer.route_head]
kind = "snn_linear"
"#,
        )
        .unwrap();
        assert_eq!(
            switched.cortex.unwrap().observer.route_head.kind,
            RouteHeadKind::SnnLinear
        );
    }

    #[test]
    fn graph_salience_defaults_to_off_and_can_be_enabled_in_toml() {
        let default_cortex = CortexConfig::default();
        assert!(!default_cortex.graph_salience_enabled);
        assert_eq!(default_cortex.graph_salience_test_mismatch_weight, 0.0);

        let enabled: AgentProfile = toml::from_str(
            r#"
[cortex]
graph_salience_enabled = true
"#,
        )
        .unwrap();
        let cortex = enabled.cortex.unwrap();
        assert!(cortex.graph_salience_enabled);
        assert_eq!(cortex.graph_salience_test_mismatch_weight, 0.0);

        let penalized: AgentProfile = toml::from_str(
            r#"
[cortex]
graph_salience_test_mismatch_weight = -1.2185
"#,
        )
        .unwrap();
        let cortex = penalized.cortex.unwrap();
        assert!(!cortex.graph_salience_enabled);
        assert!((cortex.graph_salience_test_mismatch_weight - (-1.2185)).abs() < 1e-6);
    }

    #[test]
    fn test_default_agent_profile() {
        let profile = AgentProfile::default();
        assert_eq!(profile.memory_k, 10);
        assert_eq!(profile.top_p, 0.9);

        // Verify multi-model fast reasoning is opt-in by default
        assert!(!profile.fast_reasoning);
        assert_eq!(profile.fast_model_provider, None);
        assert_eq!(profile.fast_model_name, None);
        assert_eq!(profile.fast_model_temperature, 0.3);
        assert_eq!(profile.escalation_threshold, 0.6);

        // Verify knowledge graph is enabled by default
        assert!(profile.enable_graph);
        assert!(profile.graph_memory);
        assert!(profile.auto_graph);
        assert!(profile.graph_steering);

        assert!(profile.validate().is_ok());
    }

    #[test]
    fn test_validate_invalid_temperature() {
        let mut profile = AgentProfile::default();
        profile.temperature = Some(3.0);
        assert!(profile.validate().is_err());
    }

    #[test]
    fn test_validate_invalid_top_p() {
        let mut profile = AgentProfile::default();
        profile.top_p = 1.5;
        assert!(profile.validate().is_err());
    }

    #[test]
    fn test_validate_tool_overlap() {
        let mut profile = AgentProfile::default();
        profile.allowed_tools = Some(vec!["tool1".to_string(), "tool2".to_string()]);
        profile.denied_tools = Some(vec!["tool2".to_string(), "tool3".to_string()]);
        assert!(profile.validate().is_err());
    }

    #[test]
    fn test_is_tool_allowed_no_restrictions() {
        let profile = AgentProfile::default();
        assert!(profile.is_tool_allowed("any_tool"));
        assert!(profile.is_tool_allowed("prompt_user"));
    }

    #[test]
    fn test_is_tool_allowed_with_allowlist() {
        let mut profile = AgentProfile::default();
        profile.allowed_tools = Some(vec!["tool1".to_string(), "tool2".to_string()]);

        assert!(profile.is_tool_allowed("tool1"));
        assert!(profile.is_tool_allowed("tool2"));
        assert!(!profile.is_tool_allowed("tool3"));
        // prompt_user should remain available even if not explicitly listed
        assert!(profile.is_tool_allowed("prompt_user"));
    }

    #[test]
    fn test_is_tool_allowed_with_denylist() {
        let mut profile = AgentProfile::default();
        profile.denied_tools = Some(vec!["tool1".to_string(), "prompt_user".to_string()]);

        assert!(!profile.is_tool_allowed("tool1"));
        assert!(profile.is_tool_allowed("tool2"));
        assert!(!profile.is_tool_allowed("prompt_user"));
    }

    #[test]
    fn test_effective_temperature() {
        let mut profile = AgentProfile::default();
        assert_eq!(profile.effective_temperature(0.7), 0.7);

        profile.temperature = Some(0.5);
        assert_eq!(profile.effective_temperature(0.7), 0.5);
    }

    #[test]
    fn test_effective_provider() {
        let mut profile = AgentProfile::default();
        assert_eq!(profile.effective_provider("mock"), "mock");

        profile.model_provider = Some("openai".to_string());
        assert_eq!(profile.effective_provider("mock"), "openai");
    }
}

// Remote-to-Self keeps derived field handling while allowing legacy mode migration,
// without maintaining a second copy of the profile schema.
impl Serialize for AgentProfile {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for AgentProfile {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let mode_absent = value.get("cortex_mode").is_none();
        let legacy_present = value.get("neocortex_enabled").is_some();
        let mut profile = Self::deserialize(value).map_err(serde::de::Error::custom)?;
        if mode_absent {
            profile.cortex_mode = if profile.neocortex_enabled || profile.unified_cortex.is_some() {
                CortexMode::Standalone
            } else if legacy_present {
                CortexMode::Off
            } else {
                CortexMode::Advise
            };
        }
        Ok(profile)
    }
}

/// How the cortex participates in agent execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CortexMode {
    /// No observer.
    Off,
    /// Observe embeddings without changing LLM behavior; skipped without embeddings.
    Observe,
    /// Use healthy signals for routing and recall (default when embeddings are available).
    #[default]
    Advise,
    /// Replace the LLM with the existing cortical engine.
    Standalone,
}

/// Weights for the agent's heuristic turn reward.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CortexOutcomeWeights {
    /// Reward per successful tool.
    pub tool_success: f32,
    /// Penalty per failed tool.
    pub tool_error: f32,
    /// Penalty for safety stops.
    pub safety_stop: f32,
    /// Penalty for provider errors.
    pub provider_error: f32,
    /// Reward for accepted fast answers.
    pub fast_accepted: f32,
    /// Penalty for escalated fast answers.
    pub fast_escalated: f32,
    /// Penalty applied to the preceding turn when the user corrects it.
    pub correction: f32,
}
impl Default for CortexOutcomeWeights {
    fn default() -> Self {
        Self {
            tool_success: 0.2,
            tool_error: -0.4,
            safety_stop: -0.6,
            provider_error: -0.6,
            fast_accepted: 0.3,
            fast_escalated: -0.2,
            correction: -0.5,
        }
    }
}

/// Observer settings and agent-side policy. All fields are optional in TOML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CortexConfig {
    /// Passthrough configuration of the observer substrate.
    pub observer: spec_ai_neocortex::ObserverConfig,
    /// Maximum wait for signals in advise mode, in milliseconds.
    pub timeout_ms: u64,
    /// Let confident cortex route predictions replace the fast/main heuristic.
    /// Off by default: in the offline routing experiment the cortex beat the
    /// heuristic but lost to logistic regression on the same inputs.
    pub route_with_cortex: bool,
    /// Minimum top-route probability to replace the heuristic.
    pub route_confidence: f32,
    /// Let high cortex novelty expand memory recall and graph depth.
    /// Off by default: in the offline novelty experiment cortex novelty did not
    /// separate repeats or paraphrases from new prompts better than chance.
    pub recall_with_novelty: bool,
    /// Novelty above this value doubles recall.
    pub novelty_high: f32,
    /// Familiarity threshold; default recall is retained below it.
    pub novelty_low: f32,
    /// Maximum semantic recall size after novelty expansion.
    pub recall_cap: usize,
    /// Enable opt-in online self-supervised `GraphSalienceHead::train` updates
    /// for `[Repo Graph]` recall. Off by default; the frozen 53-repo-calibrated
    /// 10d `DenseHead<10, 2>` reranker is used without online weight drift.
    pub graph_salience_enabled: bool,
    /// Configurable `test_mismatch` feature weight for the 10d `[Repo Graph]`
    /// `GraphSalienceHead` reranker. Defaults to `0.0` (no test-file penalty so
    /// coding agents can freely edit tests); set to `-1.2185` for the
    /// 53-repo-calibrated full-feature test-path penalty.
    pub graph_salience_test_mismatch_weight: f32,
    /// Heuristic reward weights.
    pub outcome_weights: CortexOutcomeWeights,
    /// Snapshot directory; builder defaults to the database's parent directory.
    pub snapshot_dir: Option<std::path::PathBuf>,
    /// Snapshot cadence, with zero disabling periodic saves.
    pub save_every_turns: usize,
}
impl Default for CortexConfig {
    fn default() -> Self {
        Self {
            observer: Default::default(),
            timeout_ms: 100,
            route_with_cortex: false,
            route_confidence: 0.8,
            recall_with_novelty: true,
            novelty_high: 0.5,
            novelty_low: 0.2,
            recall_cap: 40,
            graph_salience_enabled: false,
            graph_salience_test_mismatch_weight: 0.0,
            outcome_weights: Default::default(),
            snapshot_dir: None,
            save_every_turns: 2,
        }
    }
}
