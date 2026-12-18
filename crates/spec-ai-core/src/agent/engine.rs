//! Agent Engine Abstraction
//!
//! Defines a common interface for different agent reasoning engines
//! (LLM-based AgentCore, Neocortex SNN, etc.)

use crate::agent::model::{ImageAttachment, ModelProvider, ModelStreamItem, TokenUsage};
use crate::agent::output::{AgentOutput, RunEvent};
use crate::config::agent::AgentProfile;
use crate::config::{ApprovalConfig, ApprovalMode, SafetyConfig};
use crate::embeddings::EmbeddingsClient;
use crate::persistence::Persistence;
use crate::policy::PolicyEngine;
use crate::spec::AgentSpec;
use crate::tools::ToolRegistry;
use anyhow::Result;
use futures::Stream;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Trait for agent reasoning engines
#[async_trait::async_trait]
pub trait AgentEngine: Send + Sync {
    /// Bind the parent-only job supervisor. Unsupported parent engines keep
    /// their existing behavior and do not expose worker spawning.
    fn configure_jobs(
        &mut self,
        _config: crate::config::AppConfig,
        _runtime: Arc<crate::jobs::JobRuntime>,
    ) -> Result<()> {
        Ok(())
    }
    /// Supervisor authority bound by `configure_jobs`, used to dispatch jobs on
    /// the engine's behalf (for example coordinated goal tasks).
    fn job_services(&self) -> Option<Arc<crate::jobs::ParentServices>> {
        None
    }
    /// The language model behind the engine, for callers that need a plain
    /// tool-free completion. Engines without one return none.
    fn model_provider(&self) -> Option<Arc<dyn ModelProvider>> {
        None
    }
    /// Toggle the execution-boundary read-only restriction.
    fn set_plan_mode(&mut self, _enabled: bool) {}

    fn plan_mode(&self) -> bool {
        false
    }

    /// Enable or disable heuristic auto-tool short-circuiting (disabled in headless/one-shot runs).
    fn set_auto_tool_enabled(&mut self, _enabled: bool) {}

    fn set_effort(&mut self, _effort: Option<crate::config::Effort>) {}
    fn effort(&self) -> Option<crate::config::Effort> {
        None
    }
    fn effort_control(&self) -> Option<String> {
        None
    }
    fn set_usage_purpose(&mut self, _purpose: crate::persistence::usage::UsagePurpose) {}
    fn set_working_dir(&mut self, _cwd: Option<std::path::PathBuf>) {}
    async fn compact(&mut self, _instructions: Option<&str>) -> Result<String> {
        anyhow::bail!("This engine does not support context compaction")
    }

    /// Run a single interaction step
    async fn run_step(&mut self, input: &str) -> Result<AgentOutput>;

    /// Run with image attachments
    async fn run_step_with_attachments(
        &mut self,
        input: &str,
        attachments: &[crate::agent::model::ImageAttachment],
    ) -> Result<AgentOutput> {
        self.run_step(input).await
    }

    /// Run a spec
    async fn run_spec(&mut self, spec: &AgentSpec) -> Result<AgentOutput>;

    /// Load conversation history
    fn load_history(&mut self, limit: i64) -> Result<()>;

    /// Get conversation history
    fn conversation_history(&self) -> &[crate::types::Message];

    /// Get session ID
    fn session_id(&self) -> &str;

    /// Get agent profile
    fn profile(&self) -> &AgentProfile;

    /// Last sidecar telemetry; standalone engines return none.
    fn cortex_record(&self) -> Option<&crate::agent::core::cortex::CortexTurnRecord> {
        None
    }

    /// Accumulated token usage from the most recent turn, including partial
    /// usage recorded before a mid-flight error or cancellation.
    fn last_turn_usage(&self) -> Option<TokenUsage> {
        None
    }

    /// Flush a sidecar snapshot when the caller can explicitly await shutdown.
    async fn save_cortex_snapshot(&mut self) {}

    /// Set safety config
    fn set_safety_config(&mut self, config: SafetyConfig);

    /// Set approval config
    fn set_approval_config(&mut self, config: ApprovalConfig);

    /// Set approval override
    fn set_approval_override(&mut self, override_mode: Option<ApprovalMode>);

    /// Set event sender for one-shot mode
    fn set_event_sender(&mut self, sender: Option<mpsc::UnboundedSender<RunEvent>>);

    /// Send ask-mode approval requests to the frontend.
    fn set_approval_sender(
        &mut self,
        _sender: Option<mpsc::UnboundedSender<crate::agent::output::ToolApprovalRequest>>,
    ) {
    }

    fn mcp_manager(&self) -> Option<Arc<crate::tools::mcp::McpManager>> {
        None
    }

    /// Load MCP tools
    async fn load_mcp(&mut self, mcp_config: &crate::config::McpConfig) -> Result<()>;

    /// Enable or disable speech-oriented responses.
    fn set_speak_responses(&mut self, _enabled: bool) {}

    /// Replace the policy engine used for tool approval.
    fn set_policy_engine(&mut self, _policy_engine: Arc<PolicyEngine>) {}

    /// Set the fast model provider for hierarchical reasoning.
    fn set_fast_provider(&mut self, _provider: Arc<dyn ModelProvider>) {}

    /// Generate and persist an embedding when the engine supports it.
    async fn generate_embedding(&self, _text: &str) -> Option<i64> {
        None
    }

    /// Whether this engine supports token streaming.
    fn supports_streaming(&self) -> bool {
        false
    }

    /// Execute a streaming interaction step.
    async fn run_step_streaming(
        &mut self,
        _input: &str,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("The selected agent engine does not support streaming")
    }

    /// Execute a streaming interaction step with image attachments.
    async fn run_step_streaming_with_attachments(
        &mut self,
        input: &str,
        _attachments: &[ImageAttachment],
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        self.run_step_streaming(input).await
    }

    /// Persist a completed streaming response.
    async fn finalize_streaming_step(
        &mut self,
        _content: &str,
        _token_usage: Option<TokenUsage>,
        _finish_reason: Option<String>,
    ) -> Result<AgentOutput> {
        anyhow::bail!("The selected agent engine does not support streaming")
    }

    /// Persist a completed streaming response while observing cancellation during
    /// interruptible pre-commit work (such as reasoning summarization).
    ///
    /// Returns `Ok(None)` when cancelled prior to the storage commit point.
    async fn finalize_streaming_step_with_cancel(
        &mut self,
        content: &str,
        token_usage: Option<TokenUsage>,
        finish_reason: Option<String>,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
        _wait_cancel: Pin<&mut (dyn std::future::Future<Output = ()> + Send)>,
    ) -> Result<Option<AgentOutput>> {
        if is_cancelled() {
            return Ok(None);
        }
        self.finalize_streaming_step(content, token_usage, finish_reason)
            .await
            .map(Some)
    }
}

/// Engine type identifier
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineType {
    /// LLM-based AgentCore (default)
    #[default]
    Llm,
    /// Neocortex SNN engine
    Neocortex,
}

/// Factory for creating agent engines
pub struct AgentEngineFactory;

impl AgentEngineFactory {
    /// Create an agent engine based on profile configuration
    pub fn create(
        profile: &AgentProfile,
        provider: Option<Arc<dyn crate::agent::model::ModelProvider>>,
        embeddings_client: Option<EmbeddingsClient>,
        persistence: Persistence,
        session_id: String,
        agent_name: Option<String>,
        tool_registry: Arc<ToolRegistry>,
        policy_engine: Arc<PolicyEngine>,
        speak_responses: bool,
        available_skills: Vec<crate::agent::skills::SkillMetadata>,
    ) -> Result<Box<dyn AgentEngine>> {
        // A09: engine selection counter (bounded engine kind).
        let standalone = profile.cortex_mode == crate::config::agent::CortexMode::Standalone;
        let engine_kind = if standalone && profile.unified_cortex.is_some() {
            "unified"
        } else if standalone {
            "neocortex"
        } else {
            "llm"
        };
        spec_ai_otel::instrument::record_counter(
            "agent.engine.selected",
            1,
            &[spec_ai_otel::KeyValue::new("engine", engine_kind)],
        );

        // Check if unified cortex is configured in profile
        if let Some(unified_config) = profile.unified_cortex.as_ref().filter(|_| standalone) {
            // Create UnifiedCortexAgent
            let agent_config = crate::neocortex::unified_agent::UnifiedCortexAgentConfig {
                unified_config: unified_config.clone(),
                ..Default::default()
            };

            let agent = crate::neocortex::UnifiedCortexAgent::new(
                profile.clone(),
                agent_config,
                embeddings_client,
                persistence,
                session_id,
                agent_name,
                tool_registry,
            )?;

            return Ok(Box::new(crate::neocortex::UnifiedCortexAgentEngine::new(
                agent,
            )));
        }

        // Check if legacy neocortex is enabled in profile
        if standalone {
            // Create NeocortexAgent
            let neocortex_config = crate::neocortex::agent_adapter::NeocortexAgentConfig {
                neocortex: profile.neocortex.clone().unwrap_or_default(),
                ..Default::default()
            };

            let agent = crate::neocortex::NeocortexAgent::new(
                profile.clone(),
                neocortex_config,
                embeddings_client,
                persistence,
                session_id,
                agent_name,
                tool_registry,
            )?;

            return Ok(Box::new(crate::agent::engine::NeocortexAgentEngine::new(
                agent,
            )));
        }

        // Default to LLM-based AgentCore
        let provider =
            provider.ok_or_else(|| anyhow::anyhow!("LLM provider required for LLM engine"))?;

        let agent = crate::agent::core::AgentCore::new(
            profile.clone(),
            provider,
            embeddings_client,
            persistence,
            session_id,
            agent_name,
            tool_registry,
            policy_engine,
            speak_responses,
            available_skills,
        );

        Ok(Box::new(AgentCoreEngine::new(agent)))
    }
}

/// Wrapper to make AgentCore implement AgentEngine
pub struct AgentCoreEngine {
    inner: crate::agent::core::AgentCore,
}

impl AgentCoreEngine {
    pub fn new(inner: crate::agent::core::AgentCore) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl AgentEngine for AgentCoreEngine {
    fn set_effort(&mut self, effort: Option<crate::config::Effort>) {
        self.inner.set_effort(effort);
    }
    fn effort(&self) -> Option<crate::config::Effort> {
        self.inner.effort()
    }
    fn effort_control(&self) -> Option<String> {
        self.inner.effort_control()
    }
    fn set_usage_purpose(&mut self, purpose: crate::persistence::usage::UsagePurpose) {
        self.inner.set_usage_purpose(purpose);
    }
    fn set_working_dir(&mut self, cwd: Option<std::path::PathBuf>) {
        self.inner.set_working_dir(cwd);
    }
    async fn compact(&mut self, instructions: Option<&str>) -> Result<String> {
        self.inner.compact(instructions).await
    }

    fn set_plan_mode(&mut self, enabled: bool) {
        self.inner.set_plan_mode(enabled);
    }
    fn plan_mode(&self) -> bool {
        self.inner.plan_mode()
    }
    fn set_auto_tool_enabled(&mut self, enabled: bool) {
        self.inner.set_auto_tool_enabled(enabled);
    }
    fn configure_jobs(
        &mut self,
        config: crate::config::AppConfig,
        runtime: Arc<crate::jobs::JobRuntime>,
    ) -> Result<()> {
        self.inner.configure_jobs(config, runtime)
    }
    fn job_services(&self) -> Option<Arc<crate::jobs::ParentServices>> {
        self.inner.job_services()
    }
    fn model_provider(&self) -> Option<Arc<dyn ModelProvider>> {
        Some(self.inner.model_provider())
    }
    fn cortex_record(&self) -> Option<&crate::agent::core::cortex::CortexTurnRecord> {
        self.inner.cortex_record()
    }

    fn last_turn_usage(&self) -> Option<TokenUsage> {
        self.inner.last_turn_usage().cloned()
    }

    async fn save_cortex_snapshot(&mut self) {
        self.inner.save_cortex_snapshot().await;
    }

    async fn run_step(&mut self, input: &str) -> Result<AgentOutput> {
        self.inner.run_step(input).await
    }

    async fn run_step_with_attachments(
        &mut self,
        input: &str,
        attachments: &[crate::agent::model::ImageAttachment],
    ) -> Result<AgentOutput> {
        self.inner
            .run_step_with_attachments(input, attachments)
            .await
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

    fn set_safety_config(&mut self, config: SafetyConfig) {
        self.inner.set_safety_config(config);
    }

    fn set_approval_config(&mut self, config: ApprovalConfig) {
        self.inner.set_approval_config(config);
    }

    fn set_approval_override(&mut self, override_mode: Option<ApprovalMode>) {
        self.inner.set_approval_override(override_mode);
    }

    fn set_event_sender(&mut self, sender: Option<mpsc::UnboundedSender<RunEvent>>) {
        self.inner.set_event_sender(sender);
    }

    fn set_approval_sender(
        &mut self,
        sender: Option<mpsc::UnboundedSender<crate::agent::output::ToolApprovalRequest>>,
    ) {
        self.inner.set_approval_sender(sender);
    }

    async fn load_mcp(&mut self, mcp_config: &crate::config::McpConfig) -> Result<()> {
        self.inner.load_mcp(mcp_config).await
    }

    fn mcp_manager(&self) -> Option<Arc<crate::tools::mcp::McpManager>> {
        self.inner.mcp_manager()
    }

    fn set_speak_responses(&mut self, enabled: bool) {
        self.inner.set_speak_responses(enabled);
    }

    fn set_policy_engine(&mut self, policy_engine: Arc<PolicyEngine>) {
        self.inner.set_policy_engine(policy_engine);
    }

    fn set_fast_provider(&mut self, provider: Arc<dyn ModelProvider>) {
        self.inner.set_fast_provider(provider);
    }

    async fn generate_embedding(&self, text: &str) -> Option<i64> {
        self.inner.generate_embedding(text).await
    }

    fn supports_streaming(&self) -> bool {
        self.inner.supports_streaming()
    }

    async fn run_step_streaming(
        &mut self,
        input: &str,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        self.inner.run_step_streaming(input).await
    }

    async fn run_step_streaming_with_attachments(
        &mut self,
        input: &str,
        attachments: &[ImageAttachment],
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        self.inner
            .run_step_streaming_with_attachments(input, attachments)
            .await
    }

    async fn finalize_streaming_step(
        &mut self,
        content: &str,
        token_usage: Option<TokenUsage>,
        finish_reason: Option<String>,
    ) -> Result<AgentOutput> {
        self.inner
            .finalize_streaming_step(content, token_usage, finish_reason)
            .await
    }

    async fn finalize_streaming_step_with_cancel(
        &mut self,
        content: &str,
        token_usage: Option<TokenUsage>,
        finish_reason: Option<String>,
        is_cancelled: &(dyn Fn() -> bool + Send + Sync),
        wait_cancel: Pin<&mut (dyn std::future::Future<Output = ()> + Send)>,
    ) -> Result<Option<AgentOutput>> {
        self.inner
            .finalize_streaming_step_with_cancel(
                content,
                token_usage,
                finish_reason,
                is_cancelled,
                wait_cancel,
            )
            .await
    }
}

/// Wrapper to make NeocortexAgent implement AgentEngine
pub struct NeocortexAgentEngine {
    inner: crate::neocortex::NeocortexAgent,
}

impl NeocortexAgentEngine {
    pub fn new(inner: crate::neocortex::NeocortexAgent) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl AgentEngine for NeocortexAgentEngine {
    fn set_plan_mode(&mut self, enabled: bool) {
        self.inner.set_plan_mode(enabled);
    }
    fn plan_mode(&self) -> bool {
        self.inner.plan_mode()
    }
    async fn run_step(&mut self, input: &str) -> Result<AgentOutput> {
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
        // Neocortex doesn't use safety config in the same way
    }

    fn set_approval_config(&mut self, _config: ApprovalConfig) {
        // Neocortex doesn't use approval config
    }

    fn set_approval_override(&mut self, _override_mode: Option<ApprovalMode>) {
        // Neocortex doesn't use approval override
    }

    fn set_event_sender(&mut self, sender: Option<mpsc::UnboundedSender<RunEvent>>) {
        self.inner.set_event_sender(sender);
    }

    async fn load_mcp(&mut self, _mcp_config: &crate::config::McpConfig) -> Result<()> {
        // Neocortex doesn't use MCP tools
        Ok(())
    }
}
