//! Unified Cortex Agent Adapter
//!
//! Adapts UnifiedCortex to the AgentEngine interface for use as a reasoning engine.

use crate::agent::engine::AgentEngine;
use crate::agent::model::{ImageAttachment, ModelProvider};
use crate::agent::output::{AgentOutput, RunEvent};
use crate::agent::safety::SafetyStats;
use crate::config::agent::AgentProfile;
use crate::config::{ApprovalConfig, ApprovalMode, SafetyConfig};
use crate::embeddings::EmbeddingsClient;
use crate::neocortex::EmbeddingProvider;
use crate::neocortex::unified::UnifiedCortex;
use crate::neocortex::{
    CorticalConfiguration, ExperimentMetadata, MechanismSwitches, TimingConfig,
    UnifiedCorticalConfig,
};
use crate::persistence::Persistence;
use crate::spec::AgentSpec;
use crate::tools::ToolRegistry;
use anyhow::Result;
use futures::Stream;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::Instrument;
use uuid::Uuid;

/// Configuration for UnifiedCortexAgent
#[derive(Debug, Clone)]
pub struct UnifiedCortexAgentConfig {
    /// Unified cortical configuration
    pub unified_config: UnifiedCorticalConfig,

    /// Simulation steps per agent step
    pub sim_steps_per_run: usize,

    /// Feedforward drive strength
    pub ff_drive_strength: f32,

    /// Whether to use embeddings for input encoding
    pub use_embeddings: bool,

    /// Embedding dimension (if using embeddings)
    pub embedding_dim: usize,
}

impl Default for UnifiedCortexAgentConfig {
    fn default() -> Self {
        Self {
            unified_config: UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid),
            sim_steps_per_run: 10,
            ff_drive_strength: 1.0,
            use_embeddings: false,
            embedding_dim: 768,
        }
    }
}

/// Unified Cortex Agent implementing AgentEngine
pub struct UnifiedCortexAgent {
    cortex: UnifiedCortex,
    profile: AgentProfile,
    config: UnifiedCortexAgentConfig,
    embeddings_client: Option<EmbeddingsClient>,
    persistence: Persistence,
    session_id: String,
    agent_name: Option<String>,
    conversation_history: Vec<crate::types::Message>,
    tool_registry: Arc<ToolRegistry>,
    event_sender: Option<mpsc::UnboundedSender<RunEvent>>,
    current_run_step: u64,
}

impl UnifiedCortexAgent {
    /// Create a new UnifiedCortexAgent
    pub fn new(
        profile: AgentProfile,
        config: UnifiedCortexAgentConfig,
        embeddings_client: Option<EmbeddingsClient>,
        persistence: Persistence,
        session_id: String,
        agent_name: Option<String>,
        tool_registry: Arc<ToolRegistry>,
    ) -> Result<Self> {
        let cortex = UnifiedCortex::new(config.unified_config.clone())?;

        Ok(Self {
            cortex,
            profile,
            config,
            embeddings_client,
            persistence,
            session_id,
            agent_name,
            conversation_history: Vec::new(),
            tool_registry,
            event_sender: None,
            current_run_step: 0,
        })
    }

    pub fn set_plan_mode(&self, enabled: bool) {
        self.tool_registry.set_plan_mode(enabled);
    }

    pub fn plan_mode(&self) -> bool {
        self.tool_registry.plan_mode()
    }

    /// Encode input string to neural drive vector
    async fn encode_input(
        input: &str,
        embeddings_client: Option<&EmbeddingsClient>,
        cortex: &UnifiedCortex,
    ) -> Result<Vec<f32>> {
        // Get input dimension from cortex
        let input_dim = cortex.config().discrete.sdr_dimensions;

        if let Some(embeddings) = embeddings_client {
            // Use semantic embeddings
            let embedding = embeddings.embed_batch(&[input]).await?;
            if let Some(vec) = embedding.first() {
                // Resize to input dimension
                let mut drive = vec![0.0; input_dim];
                let copy_len = vec.len().min(input_dim);
                drive[..copy_len].copy_from_slice(&vec[..copy_len]);
                return Ok(drive);
            }
        }

        // Fallback: hash-based encoding
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        input.hash(&mut hasher);
        let hash = hasher.finish();

        // Generate pseudo-random drive from hash
        let mut drive = vec![0.0; input_dim];
        let mut state = hash;
        for value in drive.iter_mut() {
            state = state.wrapping_mul(1103515245).wrapping_add(12345);
            *value = ((state >> 16) & 0x7FFF) as f32 / 32767.0;
        }

        Ok(drive)
    }

    /// Run a single interaction step
    pub async fn run_step(&mut self, input: &str) -> Result<AgentOutput> {
        // A48: unified cortex turn latency (distinct from the laminar adapter).
        let started = std::time::Instant::now();
        let span = tracing::info_span!("neocortex.unified.run_step");
        let result = self.run_step_inner(input).instrument(span).await;
        spec_ai_otel::instrument::record_histogram(
            "neocortex.unified.run_step",
            started.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if result.is_ok() { "success" } else { "error" },
            )],
        );
        result
    }

    async fn run_step_inner(&mut self, input: &str) -> Result<AgentOutput> {
        self.current_run_step += 1;
        let run_id = format!("run-{}", Uuid::new_v4().simple());

        // Delegate to UnifiedCortex which handles the full discrete+continuous step
        let cortex_output = self
            .cortex
            .run_step(
                input,
                self.embeddings_client
                    .as_ref()
                    .map(|client| client as &dyn EmbeddingProvider),
            )
            .await?;

        // Send events if sender is configured
        if let Some(sender) = &self.event_sender {
            let _ = sender.send(RunEvent::RunStarted {
                run_id: run_id.clone(),
                instruction: input.to_string(),
            });
            let _ = sender.send(RunEvent::MessageFinal {
                run_id: run_id.clone(),
                content: cortex_output.response.clone(),
                finish_reason: Some("unified_cortex_step".to_string()),
            });
            let _ = sender.send(RunEvent::RunCompleted {
                run_id: run_id.clone(),
                success: true,
                finish_reason: Some("unified_cortex_step".to_string()),
            });
        }

        Ok(AgentOutput {
            response: cortex_output.response,
            response_message_id: None,
            token_usage: None,
            tool_invocations: Vec::new(),
            finish_reason: Some("unified_cortex_step".to_string()),
            recall_stats: None,
            run_id,
            next_action: None,
            reasoning: None,
            reasoning_summary: None,
            graph_debug: None,
            safety: SafetyStats::default(),
            cortex: None,
        })
    }

    /// Run a spec
    pub async fn run_spec(&mut self, spec: &AgentSpec) -> Result<AgentOutput> {
        // For now, just run the goal as a single step
        self.run_step(&spec.goal).await
    }

    /// Load conversation history
    pub fn load_history(&mut self, limit: i64) -> Result<()> {
        self.conversation_history = self.persistence.list_messages(&self.session_id, limit)?;
        Ok(())
    }

    /// Get conversation history
    pub fn conversation_history(&self) -> &[crate::types::Message] {
        &self.conversation_history
    }

    /// Get session ID
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Get agent profile
    pub fn profile(&self) -> &AgentProfile {
        &self.profile
    }

    /// Set event sender
    pub fn set_event_sender(&mut self, sender: Option<mpsc::UnboundedSender<RunEvent>>) {
        self.event_sender = sender;
    }

    /// Set reward signal (for neuromodulation)
    pub fn set_reward(&mut self, reward: f32) {
        self.cortex.set_reward(reward);
    }

    /// Get current telemetry
    pub fn telemetry(&self) -> Option<crate::neocortex::UnifiedTelemetrySample> {
        self.cortex.telemetry()
    }
}

/// Engine wrapper for UnifiedCortexAgent
pub struct UnifiedCortexAgentEngine {
    inner: UnifiedCortexAgent,
}

impl UnifiedCortexAgentEngine {
    pub fn new(inner: UnifiedCortexAgent) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl AgentEngine for UnifiedCortexAgentEngine {
    fn set_plan_mode(&mut self, enabled: bool) {
        self.inner.set_plan_mode(enabled);
    }
    fn plan_mode(&self) -> bool {
        self.inner.plan_mode()
    }
    async fn run_step(&mut self, input: &str) -> Result<AgentOutput> {
        self.inner.run_step(input).await
    }

    async fn run_step_with_attachments(
        &mut self,
        input: &str,
        _attachments: &[ImageAttachment],
    ) -> Result<AgentOutput> {
        self.inner.run_step(input).await
    }

    async fn run_spec(&mut self, spec: &AgentSpec) -> Result<AgentOutput> {
        self.inner.run_spec(spec).await
    }

    fn load_history(&mut self, limit: i64) -> Result<()> {
        self.inner.load_history(limit)
    }

    fn conversation_history(&self) -> &[crate::types::Message] {
        self.inner.conversation_history()
    }

    fn session_id(&self) -> &str {
        self.inner.session_id()
    }

    fn profile(&self) -> &AgentProfile {
        self.inner.profile()
    }

    fn set_safety_config(&mut self, _config: SafetyConfig) {
        // Unified cortex doesn't use safety config
    }

    fn set_approval_config(&mut self, _config: ApprovalConfig) {
        // Unified cortex doesn't use approval config
    }

    fn set_approval_override(&mut self, _override_mode: Option<ApprovalMode>) {
        // Unified cortex doesn't use approval override
    }

    fn set_event_sender(&mut self, sender: Option<mpsc::UnboundedSender<RunEvent>>) {
        self.inner.set_event_sender(sender);
    }

    async fn load_mcp(&mut self, _mcp_config: &crate::config::McpConfig) -> Result<()> {
        // Unified cortex doesn't use MCP tools
        Ok(())
    }
}
