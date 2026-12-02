//! Neocortex Agent Adapter - AgentCore-compatible Interface
//!
//! Implements the `NeocortexAgent` adapter that provides an AgentCore-like
//! interface for the neocortex SNN engine.

use crate::agent::model::TokenUsage;
use crate::agent::output::{AgentOutput, RunEvent, ToolInvocation};
use crate::agent::safety::SafetyStats;
use crate::config::agent::AgentProfile;
use crate::embeddings::EmbeddingsClient;
use crate::neocortex::config::{BiophysicalConfig, Layer, NeocortexConfig, NeuronType};
use crate::neocortex::core::Neocortex;
use crate::neocortex::decoder::OnlineDecoder;
use crate::neocortex::telemetry::TelemetrySample;
use crate::neocortex::views::PopulationViews;
use crate::persistence::Persistence;
use crate::spec::AgentSpec;
use crate::tools::{ToolExecutionContext, ToolRegistry, ToolResult};
use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{Value, json};
use spec_ai_neocortex::encoding::SparseProjection;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{Instrument, debug, info, warn};
use uuid::Uuid;

/// Configuration for neocortex agent profile extensions
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct NeocortexAgentConfig {
    /// Neocortex simulation configuration
    pub neocortex: NeocortexConfig,

    /// Stimulation protocol for converting text to neural drive
    #[serde(default)]
    pub stimulation: StimulationProtocol,

    /// Input encoding settings
    #[serde(default)]
    pub encoding: EncodingConfig,

    /// Output decoding settings
    #[serde(default)]
    pub decoding: DecodingConfig,
}

/// How to convert input text to neural stimulation
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct StimulationProtocol {
    /// Number of simulation steps per run_step call
    #[serde(default = "default_sim_steps")]
    pub sim_steps_per_run: usize,

    /// Feedforward drive strength (nS)
    #[serde(default = "default_ff_strength")]
    pub ff_drive_strength: f32,

    /// Feedback drive strength (nS)
    #[serde(default = "default_fb_strength")]
    pub fb_drive_strength: f32,

    /// Use embeddings for input projection
    #[serde(default = "default_use_embeddings")]
    pub use_embeddings: bool,

    /// Embedding dimension
    #[serde(default = "default_embedding_dim")]
    pub embedding_dim: usize,
}

fn default_sim_steps() -> usize {
    100
}
fn default_ff_strength() -> f32 {
    5.0
}
fn default_fb_strength() -> f32 {
    3.0
}
fn default_use_embeddings() -> bool {
    true
}
fn default_embedding_dim() -> usize {
    384
}

impl Default for StimulationProtocol {
    fn default() -> Self {
        Self {
            sim_steps_per_run: default_sim_steps(),
            ff_drive_strength: default_ff_strength(),
            fb_drive_strength: default_fb_strength(),
            use_embeddings: default_use_embeddings(),
            embedding_dim: default_embedding_dim(),
        }
    }
}

/// Input encoding configuration
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct EncodingConfig {
    /// Project embedding to L4 excitatory pattern
    #[serde(default = "default_project_to_l4")]
    pub project_to_l4: bool,

    /// Normalization method
    #[serde(default = "default_normalization")]
    pub normalization: String,

    /// Sparsity target (fraction of L4 neurons active)
    #[serde(default = "default_sparsity")]
    pub sparsity: f32,
}

fn default_project_to_l4() -> bool {
    true
}
fn default_normalization() -> String {
    "softmax".to_string()
}
fn default_sparsity() -> f32 {
    0.1
}

impl Default for EncodingConfig {
    fn default() -> Self {
        Self {
            project_to_l4: default_project_to_l4(),
            normalization: default_normalization(),
            sparsity: default_sparsity(),
        }
    }
}

/// Output decoding configuration
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct DecodingConfig {
    /// Readout from L5 excitatory population
    #[serde(default = "default_readout_l5")]
    pub readout_l5: bool,

    /// Decoder learning rate
    #[serde(default = "default_decoder_lr")]
    pub decoder_lr: f32,

    /// Confidence threshold for response
    #[serde(default = "default_confidence_threshold")]
    pub confidence_threshold: f32,

    /// Map class indices to text responses
    #[serde(default)]
    pub class_labels: Vec<String>,
}

fn default_readout_l5() -> bool {
    true
}
fn default_decoder_lr() -> f32 {
    0.01
}
fn default_confidence_threshold() -> f32 {
    0.5
}

impl Default for DecodingConfig {
    fn default() -> Self {
        Self {
            readout_l5: default_readout_l5(),
            decoder_lr: default_decoder_lr(),
            confidence_threshold: default_confidence_threshold(),
            class_labels: Vec::new(),
        }
    }
}

/// Neocortex Agent - wraps Neocortex simulation with AgentCore-compatible interface
pub struct NeocortexAgent {
    /// The neocortex simulation
    neocortex: Neocortex,

    /// Agent profile
    profile: AgentProfile,

    /// Neocortex-specific configuration
    neocortex_config: NeocortexAgentConfig,

    /// Embeddings client for input encoding
    embeddings_client: Option<EmbeddingsClient>,

    /// Persistence layer
    persistence: Persistence,

    /// Session ID
    session_id: String,

    /// Agent name
    agent_name: Option<String>,

    /// Conversation history
    conversation_history: Vec<crate::types::Message>,

    /// Tool registry
    tool_registry: Arc<ToolRegistry>,

    /// Population views for observables
    views: PopulationViews,

    /// Online decoder
    decoder: OnlineDecoder,

    /// Run ID for event correlation
    run_id: String,

    /// Event sender for one-shot mode
    event_sender: Option<mpsc::UnboundedSender<RunEvent>>,

    /// Safety budget
    safety_budget: crate::agent::safety::RunSafetyBudget,

    /// Current step within run
    current_run_step: u64,
}

impl NeocortexAgent {
    /// Create a new NeocortexAgent
    pub fn new(
        profile: AgentProfile,
        neocortex_config: NeocortexAgentConfig,
        embeddings_client: Option<EmbeddingsClient>,
        persistence: Persistence,
        session_id: String,
        agent_name: Option<String>,
        tool_registry: Arc<ToolRegistry>,
    ) -> Result<Self> {
        // Create neocortex simulation
        let mut neocortex = Neocortex::from_config(neocortex_config.neocortex.clone())?;
        neocortex.build_column();

        // Create population views
        let views = PopulationViews::new(&neocortex);

        // Create decoder
        let decoder = OnlineDecoder::from_config(&neocortex.config, &neocortex_config.neocortex);

        Ok(Self {
            neocortex,
            profile,
            neocortex_config,
            embeddings_client,
            persistence,
            session_id,
            agent_name,
            conversation_history: Vec::new(),
            tool_registry,
            views,
            decoder,
            run_id: String::new(),
            event_sender: None,
            safety_budget: crate::agent::safety::RunSafetyBudget::new(
                crate::config::SafetyConfig::default(),
            ),
            current_run_step: 0,
        })
    }

    pub fn set_plan_mode(&self, enabled: bool) {
        self.tool_registry.set_plan_mode(enabled);
    }

    pub fn plan_mode(&self) -> bool {
        self.tool_registry.plan_mode()
    }

    /// Get agent profile
    pub fn profile(&self) -> &AgentProfile {
        &self.profile
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn conversation_history(&self) -> &[crate::types::Message] {
        &self.conversation_history
    }

    pub fn load_history(&mut self, limit: i64) -> Result<()> {
        self.conversation_history = self.persistence.list_messages(&self.session_id, limit)?;
        Ok(())
    }

    pub fn set_event_sender(&mut self, sender: Option<mpsc::UnboundedSender<RunEvent>>) {
        self.event_sender = sender;
    }

    /// Run a single interaction step (AgentCore-compatible)
    pub async fn run_step(&mut self, input: &str) -> Result<AgentOutput> {
        // N01: SNN engine turn latency vs LLM path.
        let started = std::time::Instant::now();
        let span = tracing::info_span!("neocortex.agent.run", turn = self.current_run_step + 1);
        let result = self.run_step_in_span(input).instrument(span).await;
        spec_ai_otel::instrument::record_histogram(
            "neocortex.agent.run",
            started.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if result.is_ok() { "success" } else { "error" },
            )],
        );
        result
    }

    async fn run_step_in_span(&mut self, input: &str) -> Result<AgentOutput> {
        self.current_run_step += 1;
        let turn = self.current_run_step as i64;

        // Encode input to neural drive
        let ff_drive =
            Self::encode_input(input, self.embeddings_client.as_ref(), &self.neocortex).await?;

        self.neocortex.set_sustained_ff_drive(&ff_drive);

        // Run simulation steps and collect telemetry
        let sim_steps = self.neocortex_config.stimulation.sim_steps_per_run;
        let mut final_result = crate::neocortex::core::StepResult::default();

        for sim_step in 0..sim_steps {
            final_result = self.neocortex.step();

            // Update views with the step result
            self.views.update(&self.neocortex, &final_result);

            // Save telemetry for this simulation step
            let telemetry = crate::persistence::models::NeocortexTelemetry::new(
                self.session_id.clone(),
                turn,
                sim_step as u64,
                self.neocortex.time_ms,
                self.views.lfp(),
                self.views.kuramoto_r(),
                self.views.population_rate(),
                final_result.mean_v_soma,
                final_result.mean_v_apical,
                self.views.fano_factor(),
                self.neocortex.decode(),
                self.neocortex.dopamine,
                self.neocortex.astrocyte.state.k_out_mm,
                self.neocortex.astrocyte.e_leak_ghk(),
            );

            // Save telemetry (non-blocking, ignore errors to not disrupt the main flow)
            if let Err(e) = self.persistence.insert_neocortex_telemetry(&telemetry) {
                // N04: telemetry persist failures (already warned).
                spec_ai_otel::instrument::record_counter(
                    "neocortex.telemetry.persist_error",
                    1,
                    &[spec_ai_otel::KeyValue::new("outcome", "error")],
                );
                tracing::warn!("Failed to save neocortex telemetry: {}", e);
            }
        }
        self.neocortex.clear_sustained_drive();

        // Decode output
        let response = Self::decode_output(&self.neocortex, &final_result).await?;

        let run_id = format!("run-{}", Utc::now().timestamp_micros());

        // Send events if sender is configured
        if let Some(sender) = &self.event_sender {
            let _ = sender.send(RunEvent::RunStarted {
                run_id: run_id.clone(),
                instruction: input.to_string(),
            });
            let _ = sender.send(RunEvent::MessageFinal {
                run_id: run_id.clone(),
                content: response.clone(),
                finish_reason: Some("neocortex_step".to_string()),
            });
            let _ = sender.send(RunEvent::RunCompleted {
                run_id: run_id.clone(),
                success: true,
                finish_reason: Some("neocortex_step".to_string()),
            });
        }

        Ok(AgentOutput {
            response,
            response_message_id: None,
            token_usage: None,
            tool_invocations: Vec::new(),
            finish_reason: Some("neocortex_step".to_string()),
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

    /// Static version for use without &mut self (does not save telemetry)
    pub async fn run_step_static(
        neocortex: &mut Neocortex,
        input: &str,
        embeddings_client: Option<&EmbeddingsClient>,
    ) -> Result<AgentOutput> {
        let run_id = format!("run-{}", Utc::now().timestamp_micros());

        // Encode input to neural drive
        let ff_drive = Self::encode_input(input, embeddings_client, neocortex).await?;

        neocortex.set_sustained_ff_drive(&ff_drive);

        // Run simulation steps
        let sim_steps = 100; // Default, would come from config
        let mut final_result = crate::neocortex::core::StepResult::default();
        for _ in 0..sim_steps {
            final_result = neocortex.step();
        }
        neocortex.clear_sustained_drive();

        // Decode output
        let response = Self::decode_output(neocortex, &final_result).await?;

        Ok(AgentOutput {
            response,
            response_message_id: None,
            token_usage: None,
            tool_invocations: Vec::new(),
            finish_reason: Some("neocortex_step".to_string()),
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

    /// Fixed seeded projection from an input vector onto this column's L4
    /// excitatory population.
    fn input_projection(neocortex: &Neocortex) -> SparseProjection {
        SparseProjection::new(neocortex.config.l4_excitatory, neocortex.config.seed)
    }

    /// Encode text input to L4 feedforward drive pattern. The whole embedding
    /// goes through a seeded random projection, so no dimension is dropped
    /// and similar inputs land on overlapping cells.
    async fn encode_input(
        input: &str,
        embeddings_client: Option<&EmbeddingsClient>,
        neocortex: &Neocortex,
    ) -> Result<Vec<f32>> {
        let projection = Self::input_projection(neocortex);
        match embeddings_client {
            Some(client) => {
                let embedding = client.embed(input).await?;
                Ok(projection.encode(&embedding))
            },
            // Without an embeddings model the input becomes a feature-hashed
            // bag of words through the same projection. Texts sharing tokens
            // then share active cells, which a plain string hash cannot do.
            None => Ok(projection.encode_text(input)),
        }
    }

    /// Decode L5 population activity to text response
    async fn decode_output(
        neocortex: &Neocortex,
        step_result: &crate::neocortex::core::StepResult,
    ) -> Result<String> {
        let probs = neocortex.decode();
        let predicted = probs
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
            .map(|(i, _)| i)
            .unwrap_or(0);

        let confidence = probs[predicted];

        // Generate response based on decoded class
        let response = if confidence > 0.5 {
            format!(
                "Neocortex classification: class {} (confidence: {:.2})",
                predicted, confidence
            )
        } else {
            format!(
                "Neocortex uncertain: top class {} (confidence: {:.2}). Population rate: {:.1}Hz, LFP: {:.3}nA, Sync(R): {:.3}",
                predicted,
                confidence,
                step_result.population_rate_hz,
                step_result.lfp_proxy,
                step_result.kuramoto_r
            )
        };

        Ok(response)
    }

    /// Run a spec (AgentCore-compatible)
    pub async fn run_spec(&mut self, spec: &AgentSpec) -> Result<AgentOutput> {
        // Convert spec to stimulation protocol
        let input = format!("Goal: {}\nTasks: {}", spec.goal, spec.tasks.join("\n"));
        self.run_step(&input).await
    }

    /// Train decoder with labeled example
    pub fn train_decoder(&mut self, target_label: usize) {
        self.neocortex
            .train_decoder(target_label, self.neocortex_config.decoding.decoder_lr);
    }

    /// Set dopamine signal (for reinforcement learning)
    pub fn set_reward(&mut self, reward: f32) {
        if reward > 0.0 {
            self.neocortex.dopamine = (self.neocortex.dopamine + reward).min(1.0);
        } else {
            self.neocortex.dopamine = (self.neocortex.dopamine + reward * 0.5).max(0.0);
        }
    }

    /// Get current telemetry
    pub fn telemetry(&self) -> TelemetrySample {
        let step_result = crate::neocortex::core::StepResult {
            population_rate_hz: self.views.population_rate(),
            lfp_proxy: self.views.lfp(),
            kuramoto_r: self.views.kuramoto_r(),
            mean_v_soma: self.views.mean_v_soma(&self.neocortex),
            mean_v_apical: self.views.mean_v_apical(&self.neocortex),
            ..Default::default()
        };
        TelemetrySample::from_neocortex(&self.neocortex, &self.views, &step_result)
    }

    /// Get population views
    pub fn views(&self) -> &PopulationViews {
        &self.views
    }

    /// Get mutable population views
    pub fn views_mut(&mut self) -> &mut PopulationViews {
        &mut self.views
    }

    /// Get neocortex reference
    pub fn neocortex(&self) -> &Neocortex {
        &self.neocortex
    }

    /// Get mutable neocortex reference
    pub fn neocortex_mut(&mut self) -> &mut Neocortex {
        &mut self.neocortex
    }
}

/// Extension trait for AgentProfile to access neocortex config
pub trait NeocortexProfileExt {
    fn neocortex_config(&self) -> Option<&NeocortexAgentConfig>;
    fn set_neocortex_config(&mut self, config: NeocortexAgentConfig);
}

impl NeocortexProfileExt for AgentProfile {
    fn neocortex_config(&self) -> Option<&NeocortexAgentConfig> {
        // In a real implementation, this would be stored in the profile
        // For now, return None (use defaults)
        None
    }

    fn set_neocortex_config(&mut self, _config: NeocortexAgentConfig) {
        // Would store in profile extensions
    }
}

/// Builder for NeocortexAgent
pub struct NeocortexAgentBuilder {
    profile: Option<AgentProfile>,
    neocortex_config: Option<NeocortexAgentConfig>,
    embeddings_client: Option<EmbeddingsClient>,
    persistence: Option<Persistence>,
    session_id: Option<String>,
    agent_name: Option<String>,
    tool_registry: Option<Arc<ToolRegistry>>,
}

impl NeocortexAgentBuilder {
    pub fn new() -> Self {
        Self {
            profile: None,
            neocortex_config: None,
            embeddings_client: None,
            persistence: None,
            session_id: None,
            agent_name: None,
            tool_registry: None,
        }
    }

    pub fn with_profile(mut self, profile: AgentProfile) -> Self {
        self.profile = Some(profile);
        self
    }

    pub fn with_neocortex_config(mut self, config: NeocortexAgentConfig) -> Self {
        self.neocortex_config = Some(config);
        self
    }

    pub fn with_embeddings_client(mut self, client: EmbeddingsClient) -> Self {
        self.embeddings_client = Some(client);
        self
    }

    pub fn with_persistence(mut self, persistence: Persistence) -> Self {
        self.persistence = Some(persistence);
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_agent_name(mut self, name: impl Into<String>) -> Self {
        self.agent_name = Some(name.into());
        self
    }

    pub fn with_tool_registry(mut self, registry: Arc<ToolRegistry>) -> Self {
        self.tool_registry = Some(registry);
        self
    }

    pub fn build(self) -> Result<NeocortexAgent> {
        let profile = self
            .profile
            .ok_or_else(|| anyhow::anyhow!("Profile required"))?;
        let neocortex_config = self.neocortex_config.unwrap_or_default();
        let session_id = self
            .session_id
            .unwrap_or_else(|| format!("session-{}", Utc::now().timestamp_millis()));
        let tool_registry = self
            .tool_registry
            .unwrap_or_else(|| Arc::new(ToolRegistry::new()));

        NeocortexAgent::new(
            profile,
            neocortex_config,
            self.embeddings_client,
            self.persistence
                .ok_or_else(|| anyhow::anyhow!("Persistence required"))?,
            session_id,
            self.agent_name,
            tool_registry,
        )
    }
}

impl Default for NeocortexAgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::agent::AgentProfile;
    use crate::persistence::Persistence;
    use tempfile::tempdir;

    #[test]
    fn test_agent_creation() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("test.db")).unwrap();
        let profile = AgentProfile::default();

        let agent = NeocortexAgentBuilder::new()
            .with_profile(profile)
            .with_persistence(persistence)
            .build();

        assert!(agent.is_ok());
    }

    #[tokio::test]
    async fn test_run_step() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("test.db")).unwrap();
        let profile = AgentProfile::default();

        let mut agent = NeocortexAgentBuilder::new()
            .with_profile(profile)
            .with_persistence(persistence)
            .build()
            .unwrap();

        let output = agent.run_step("Hello").await;
        assert!(output.is_ok());

        let output = output.unwrap();
        assert!(!output.response.is_empty());
        assert_eq!(output.finish_reason, Some("neocortex_step".to_string()));
    }

    #[tokio::test]
    async fn run_step_text_input_makes_the_network_fire() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("test.db")).unwrap();
        let mut agent = NeocortexAgentBuilder::new()
            .with_profile(AgentProfile::default())
            .with_persistence(persistence)
            .build()
            .unwrap();

        let output = agent.run_step("hello there").await.unwrap();
        let rate: f32 = output
            .response
            .split("Population rate: ")
            .nth(1)
            .and_then(|rest| rest.split("Hz").next())
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or_else(|| panic!("no population rate in {:?}", output.response));
        assert!(rate > 0.0, "silent network: {}", output.response);
    }

    #[tokio::test]
    async fn run_step_static_makes_the_network_fire() {
        let mut neocortex =
            Neocortex::new(BiophysicalConfig::default(), NeocortexConfig::default()).unwrap();
        let output = NeocortexAgent::run_step_static(&mut neocortex, "hello there", None)
            .await
            .unwrap();
        assert!(
            !output.response.contains("Population rate: 0.0Hz"),
            "silent network: {}",
            output.response
        );
    }

    #[tokio::test]
    async fn run_step_emits_one_shot_events() {
        let dir = tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("test.db")).unwrap();
        let mut agent = NeocortexAgentBuilder::new()
            .with_profile(AgentProfile::default())
            .with_persistence(Persistence::new(dir.path().join("events.db")).unwrap())
            .build()
            .unwrap();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        agent.set_event_sender(Some(sender));

        let output = agent.run_step("hello").await.unwrap();
        let started = receiver.recv().await.unwrap();
        let final_message = receiver.recv().await.unwrap();
        let completed = receiver.recv().await.unwrap();

        assert!(matches!(started, RunEvent::RunStarted { .. }));
        assert!(matches!(
            final_message,
            RunEvent::MessageFinal { ref content, .. } if content == &output.response
        ));
        assert!(matches!(
            completed,
            RunEvent::RunCompleted { success: true, .. }
        ));
    }

    #[test]
    fn test_input_encoding() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();

        // Test fallback encoding (no embeddings client)
        let drive = futures::executor::block_on(NeocortexAgent::encode_input(
            "test input",
            None,
            &neocortex,
        ))
        .unwrap();

        assert_eq!(drive.len(), 64); // l4_excitatory
        let active: usize = drive.iter().filter(|&&v| v > 0.0).count();
        assert!(active > 0);
    }

    fn active_units(drive: &[f32]) -> Vec<usize> {
        drive
            .iter()
            .enumerate()
            .filter(|&(_, &v)| v > 0.0)
            .map(|(i, _)| i)
            .collect()
    }

    fn overlap(a: &[usize], b: &[usize]) -> usize {
        a.iter().filter(|i| b.contains(i)).count()
    }

    #[test]
    fn test_fallback_encoding_overlaps_on_shared_tokens() {
        let neocortex =
            Neocortex::new(BiophysicalConfig::default(), NeocortexConfig::default()).unwrap();
        let encode = |text: &str| {
            active_units(
                &futures::executor::block_on(NeocortexAgent::encode_input(text, None, &neocortex))
                    .unwrap(),
            )
        };
        let a = encode("list the files in the project directory");
        let b = encode("list the files in the project folder");
        let c = encode("explain quantum chromodynamics to a cat");
        assert!(
            overlap(&a, &b) > overlap(&a, &c),
            "shared-token overlap {} should beat unrelated overlap {}",
            overlap(&a, &b),
            overlap(&a, &c)
        );
    }

    #[test]
    fn test_embedding_encoding_uses_every_dimension() {
        let neocortex =
            Neocortex::new(BiophysicalConfig::default(), NeocortexConfig::default()).unwrap();
        let projection = NeocortexAgent::input_projection(&neocortex);

        let mut rng = fastrand::Rng::with_seed(9);
        let head: Vec<f32> = (0..64).map(|_| rng.f32() * 2.0 - 1.0).collect();
        let mut first = head.clone();
        let mut second = head.clone();
        for i in 0..320 {
            first.push(rng.f32() * 2.0 - 1.0);
            second.push(if i % 2 == 0 { 1.0 } else { -1.0 });
        }

        let a = active_units(&projection.encode(&first));
        let b = active_units(&projection.encode(&second));
        assert_ne!(
            a, b,
            "dimensions past the L4 count were ignored by the encoder"
        );
    }
}
