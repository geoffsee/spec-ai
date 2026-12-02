//! Agent Core Execution Loop
//!
//! The heart of the agent system - orchestrates reasoning, memory, and model interaction.

use crate::SYNC_GRAPH_NAMESPACE;
use crate::agent::model::{
    GenerationConfig, ImageAttachment, ModelProvider, ModelStreamItem, TokenUsage,
    parse_thinking_tokens,
};
pub use crate::agent::output::{
    AgentOutput, GraphDebugInfo, GraphDebugNode, MemoryRecallMatch, MemoryRecallStats,
    MemoryRecallStrategy, RunEvent, ToolInvocation,
};
use crate::agent::safety::{RunSafetyBudget, SafetyLimitHit, SafetyStats};
use crate::config::agent::AgentProfile;
use crate::config::{ApprovalConfig, ApprovalMode, SafetyConfig};
use crate::embeddings::EmbeddingsClient;
use crate::persistence::Persistence;
use crate::policy::{PolicyDecision, PolicyEngine};
use crate::spec::AgentSpec;
use crate::tools::{ToolExecutionContext, ToolRegistry, ToolResult};
use crate::types::{Message, MessageRole};
use anyhow::{Context, Result};
use chrono::Utc;
use futures::Stream;
use serde_json::{Value, json};
use spec_ai_knowledge_graph::{EdgeType, NodeType, TraversalDirection};
use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, info, warn};

pub mod cortex;
mod execution;
mod goals;
mod memory;
mod prompt;
mod tools;

#[cfg(test)]
mod tests;

pub(super) const DEFAULT_MAIN_TEMPERATURE: f32 = 0.7;
pub(super) const DEFAULT_TOP_P: f32 = 0.9;
const DEFAULT_FAST_TEMPERATURE: f32 = 0.3;
const DEFAULT_ESCALATION_THRESHOLD: f32 = 0.6;

struct RecallResult {
    messages: Vec<Message>,
    stats: Option<MemoryRecallStats>,
}

#[derive(Debug, Clone)]
struct ToolApproval {
    approved: bool,
    reason: String,
    mode: ApprovalMode,
}

// Entity extracted from text
struct ExtractedEntity {
    name: String,
    entity_type: String,
    confidence: f32,
}

// Concept extracted from text
struct ExtractedConcept {
    name: String,
    relevance: f32,
}

#[derive(Debug, Clone)]
struct GoalContext {
    message_id: i64,
    text: String,
    requires_tool: bool,
    satisfied: bool,
    node_id: Option<i64>,
}

impl GoalContext {
    fn new(message_id: i64, text: &str, requires_tool: bool, node_id: Option<i64>) -> Self {
        Self {
            message_id,
            text: text.to_string(),
            requires_tool,
            satisfied: !requires_tool,
            node_id,
        }
    }
}

/// Core agent execution engine
pub struct AgentCore {
    cortex: Option<cortex::CortexSidecar>,
    /// Agent profile with configuration
    profile: AgentProfile,
    /// Model provider
    provider: Arc<dyn ModelProvider>,
    /// Optional fast model provider for hierarchical reasoning
    fast_provider: Option<Arc<dyn ModelProvider>>,
    /// Optional embeddings client for semantic recall
    embeddings_client: Option<EmbeddingsClient>,
    /// Persistence layer
    persistence: Persistence,
    /// Current session ID
    session_id: String,
    /// Optional logical agent name from the registry
    agent_name: Option<String>,
    /// Conversation history (in-memory cache)
    conversation_history: Vec<Message>,
    /// Tool registry for executing tools
    tool_registry: Arc<ToolRegistry>,
    /// Policy engine for permission checks
    policy_engine: Arc<PolicyEngine>,
    /// Cache for tool permission checks to avoid repeated lookups
    tool_permission_cache: Arc<RwLock<HashMap<String, bool>>>,
    /// Whether to tailor prompts for speech playback
    speak_responses: bool,
    /// Run-level recursion/cost safety settings
    safety_config: SafetyConfig,
    /// Tool approval behavior for eligible tools
    approval_config: ApprovalConfig,
    /// Optional CLI-level approval mode override
    approval_override: Option<ApprovalMode>,
    /// Optional event sink for machine-readable one-shot output
    event_sender: Option<mpsc::UnboundedSender<RunEvent>>,
    approval_sender: Option<mpsc::UnboundedSender<crate::agent::output::ToolApprovalRequest>>,
    /// Safety budget for the currently active streaming run, if any
    streaming_safety: Option<RunSafetyBudget>,
    /// Available Agent Skills (https://agentskills.io)
    available_skills: Vec<crate::agent::skills::SkillMetadata>,
    job_services: Option<Arc<crate::jobs::ParentServices>>,
    job_runtime: Option<Arc<crate::jobs::JobRuntime>>,
    tool_sequence: std::sync::atomic::AtomicU64,
}

impl AgentCore {
    /// Ensure the agent session namespace does not collide with the sync graph namespace.
    fn sanitize_session_id(session_id: String) -> (String, bool) {
        if session_id == SYNC_GRAPH_NAMESPACE {
            (format!("{}-agent", session_id), true)
        } else {
            (session_id, false)
        }
    }

    /// Create a new agent core
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        profile: AgentProfile,
        provider: Arc<dyn ModelProvider>,
        embeddings_client: Option<EmbeddingsClient>,
        persistence: Persistence,
        session_id: String,
        agent_name: Option<String>,
        tool_registry: Arc<ToolRegistry>,
        policy_engine: Arc<PolicyEngine>,
        speak_responses: bool,
        available_skills: Vec<crate::agent::skills::SkillMetadata>,
    ) -> Self {
        let (session_id, rewrote_namespace) = Self::sanitize_session_id(session_id);
        if rewrote_namespace {
            warn!(
                "Session namespace '{}' is reserved for sync; using '{}' for agent graph state",
                SYNC_GRAPH_NAMESPACE, session_id
            );
        }

        let cortex = if embeddings_client.is_some()
            && matches!(
                profile.cortex_mode,
                crate::config::agent::CortexMode::Observe
                    | crate::config::agent::CortexMode::Advise
            ) {
            match cortex::CortexSidecar::new(
                profile.cortex_mode,
                profile.cortex.clone().unwrap_or_default(),
                agent_name.as_deref().unwrap_or("default"),
            ) {
                Ok(cortex) => Some(cortex),
                Err(error) => {
                    warn!(%error, "Cortex unavailable; continuing with LLM");
                    None
                },
            }
        } else {
            None
        };

        Self {
            cortex,
            profile,
            provider,
            fast_provider: None,
            embeddings_client,
            persistence,
            session_id,
            agent_name,
            conversation_history: Vec::new(),
            tool_registry,
            policy_engine,
            tool_permission_cache: Arc::new(RwLock::new(HashMap::new())),
            speak_responses,
            safety_config: SafetyConfig::default(),
            approval_config: ApprovalConfig::default(),
            approval_override: None,
            event_sender: None,
            approval_sender: None,
            streaming_safety: None,
            available_skills,
            job_services: None,
            job_runtime: None,
            tool_sequence: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Most recent cortex telemetry, separate from the unchanged LLM payload.
    pub fn cortex_record(&self) -> Option<&cortex::CortexTurnRecord> {
        self.cortex.as_ref().and_then(|c| c.last_record.as_ref())
    }

    /// Save learned sidecar state explicitly; Drop also schedules a save.
    pub async fn save_cortex_snapshot(&mut self) {
        if let Some(cortex) = self.cortex.as_mut() {
            cortex.save_snapshot().await;
        }
    }

    async fn begin_cortex_turn(&mut self, input: &str) -> Option<Vec<f32>> {
        self.cortex.as_ref()?;
        // A caller may abandon a stream without finalizing it. Release its
        // observation before beginning another turn rather than leaving it busy.
        if self.cortex.as_ref().is_some_and(|c| c.is_active()) {
            self.finish_cortex_turn(
                cortex::TurnOutcome {
                    provider_error: true,
                    ..Default::default()
                },
                "main",
            )
            .await;
        }
        let embedding = if let Some(client) = &self.embeddings_client {
            match client.embed_batch(&[input]).await {
                Ok(mut embeddings) => embeddings.pop().filter(|e| !e.is_empty()),
                Err(error) => {
                    warn!(%error, "Cortex input embedding unavailable");
                    None
                },
            }
        } else {
            None
        };
        if let Some(cortex) = self.cortex.as_mut() {
            cortex.begin(input, embedding.clone());
            let wait = cortex::waits_for_signals(cortex.mode, &cortex.config);
            cortex.collect(wait).await;
        }
        embedding
    }

    fn cortex_recall_limits(&self) -> (usize, usize) {
        self.cortex
            .as_ref()
            .map_or((self.profile.memory_k, self.profile.graph_depth), |c| {
                cortex::recall_limits(
                    c.mode,
                    &c.config,
                    &c.last_signals,
                    self.profile.memory_k,
                    self.profile.graph_depth,
                )
            })
    }

    async fn finish_cortex_turn(&mut self, outcome: cortex::TurnOutcome, route: &str) {
        if let Some(cortex) = self.cortex.as_mut() {
            cortex.finish(outcome, route).await;
        }
    }

    /// Set the fast model provider for hierarchical reasoning
    pub fn with_fast_provider(mut self, fast_provider: Arc<dyn ModelProvider>) -> Self {
        self.fast_provider = Some(fast_provider);
        self
    }

    pub fn set_fast_provider(&mut self, fast_provider: Arc<dyn ModelProvider>) {
        self.fast_provider = Some(fast_provider);
    }

    /// Set a new session ID and clear conversation history
    pub fn with_session(mut self, session_id: String) -> Self {
        let (session_id, rewrote_namespace) = Self::sanitize_session_id(session_id);
        if rewrote_namespace {
            warn!(
                "Session namespace '{}' is reserved for sync; using '{}' for agent graph state",
                SYNC_GRAPH_NAMESPACE, session_id
            );
        }
        self.session_id = session_id;
        self.conversation_history.clear();
        self.tool_permission_cache = Arc::new(RwLock::new(HashMap::new()));
        self.streaming_safety = None;
        self
    }

    /// Replace run-level recursion/cost safety settings.
    pub fn with_safety_config(mut self, safety_config: SafetyConfig) -> Self {
        self.safety_config = safety_config;
        self
    }

    /// Replace tool approval settings.
    pub fn with_approval_config(mut self, approval_config: ApprovalConfig) -> Self {
        self.approval_config = approval_config;
        self
    }

    /// Set a CLI-level approval override for this agent.
    pub fn with_approval_override(mut self, approval_override: Option<ApprovalMode>) -> Self {
        self.approval_override = approval_override;
        self
    }

    /// Attach a machine-readable event sink.
    pub fn with_event_sender(
        mut self,
        event_sender: Option<mpsc::UnboundedSender<RunEvent>>,
    ) -> Self {
        self.event_sender = event_sender;
        self
    }

    /// Replace run-level recursion/cost safety settings in-place.
    pub fn set_safety_config(&mut self, safety_config: SafetyConfig) {
        self.safety_config = safety_config;
    }

    /// Replace tool approval settings in-place.
    pub fn set_approval_config(&mut self, approval_config: ApprovalConfig) {
        self.approval_config = approval_config;
    }

    /// Replace CLI-level approval override in-place.
    pub fn set_approval_override(&mut self, approval_override: Option<ApprovalMode>) {
        if let Some(services) = &self.job_services {
            *services.approval_override.write().unwrap() = approval_override;
        }
        self.approval_override = approval_override;
    }

    /// Replace the machine-readable event sink in-place.
    pub fn set_event_sender(&mut self, event_sender: Option<mpsc::UnboundedSender<RunEvent>>) {
        if let Some(services) = &self.job_services {
            *services.event_sender.write().unwrap() = event_sender.clone();
        }
        self.event_sender = event_sender;
    }

    /// Route ask-mode approvals to an interactive frontend instead of stdin.
    pub fn set_approval_sender(
        &mut self,
        sender: Option<mpsc::UnboundedSender<crate::agent::output::ToolApprovalRequest>>,
    ) {
        if let Some(services) = &self.job_services {
            *services.approval_sender.write().unwrap() = sender.clone();
        }
        self.approval_sender = sender;
    }

    /// Attach the session's supervisor without changing worker or cortex ownership.
    pub fn configure_jobs(
        &mut self,
        config: crate::config::AppConfig,
        runtime: Arc<crate::jobs::JobRuntime>,
    ) -> Result<()> {
        let services = Arc::new(crate::jobs::ParentServices {
            config,
            profile: self.profile.clone(),
            agent_name: self.agent_name.clone().unwrap_or_else(|| "default".into()),
            session_id: self.session_id.clone(),
            provider: self.provider.clone(),
            tools: self.tool_registry.clone(),
            policy: std::sync::RwLock::new(self.policy_engine.clone()),
            approval_override: std::sync::RwLock::new(self.approval_override),
            approval_sender: std::sync::RwLock::new(self.approval_sender.clone()),
            event_sender: std::sync::RwLock::new(self.event_sender.clone()),
        });
        runtime.bind(services.clone())?;
        self.job_services = Some(services);
        self.job_runtime = Some(runtime);
        Ok(())
    }

    /// Current session identifier.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Active agent profile.
    pub fn profile(&self) -> &AgentProfile {
        &self.profile
    }

    /// Get conversation history.
    pub fn conversation_history(&self) -> &[Message] {
        &self.conversation_history
    }

    /// Load conversation history from persistence.
    pub fn load_history(&mut self, limit: i64) -> Result<()> {
        self.conversation_history = self.persistence.list_messages(&self.session_id, limit)?;
        Ok(())
    }

    fn start_safety_budget(&self) -> RunSafetyBudget {
        RunSafetyBudget::new(self.safety_config.clone())
    }

    fn emit_event(&self, event: RunEvent) {
        // Token chunks are transport events, not per-token telemetry.
        if matches!(
            event,
            RunEvent::MessageStarted { .. }
                | RunEvent::MessageDelta { .. }
                | RunEvent::ToolOutput { .. }
        ) {
            if let Some(sender) = &self.event_sender {
                let _ = sender.send(event);
            }
            return;
        }
        // A36: bridge machine-readable run events to OTel counters/events.
        // Only the event kind and outcome are recorded — never payload content.
        let (kind, success) = match &event {
            RunEvent::RunStarted { .. } => ("run.started", true),
            RunEvent::MessageStarted { .. }
            | RunEvent::MessageDelta { .. }
            | RunEvent::ToolOutput { .. } => unreachable!(),
            RunEvent::ToolCall { .. } => ("tool.call", true),
            RunEvent::ApprovalRequested { .. } => ("approval.requested", true),
            RunEvent::ApprovalDecision { approved, .. } => ("approval.decision", *approved),
            RunEvent::ToolResult { success, .. } => ("tool.result", *success),
            RunEvent::MessageFinal { .. } => ("message.final", true),
            RunEvent::RunCompleted { success, .. } => ("run.completed", *success),
            RunEvent::Error { .. } => ("error", false),
        };
        crate::agent::telemetry::record_run_event(kind, success);
        if let Some(sender) = &self.event_sender {
            let _ = sender.send(event);
        }
    }

    fn log_timing(&self, stage: &str, start: Instant) {
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        let agent_label = self.agent_name.as_deref().unwrap_or("unnamed");
        spec_ai_otel::instrument::record_agent_stage(stage, duration_ms);
        info!(
            target: "agent_timing",
            "stage={} duration_ms={:.2} agent={} session_id={}",
            stage,
            duration_ms,
            agent_label,
            self.session_id
        );
    }

    async fn summarize_reasoning(
        &self,
        safety: &RunSafetyBudget,
        reasoning_text: &str,
    ) -> (Option<String>, Option<TokenUsage>) {
        if !self.profile.show_reasoning {
            return (None, None);
        }

        let provider = self.fast_provider.as_ref().unwrap_or(&self.provider);
        let prompt = format!(
            "Summarize the following reasoning process into a single, concise sentence:\n\n{}",
            reasoning_text
        );

        let config = GenerationConfig {
            temperature: Some(0.3),
            max_tokens: Some(100),
            ..Default::default()
        };

        match provider.generate(&prompt, &config).await {
            Ok(response) => {
                if let Some(u) = &response.usage {
                    crate::agent::telemetry::record_llm_tokens(
                        provider.kind().as_str(),
                        u.prompt_tokens as u64,
                        u.completion_tokens as u64,
                    );
                }
                (Some(response.content.trim().to_string()), response.usage)
            },
            Err(err) => {
                warn!("Failed to summarize reasoning: {}", err);
                (None, None)
            },
        }
    }
}

fn preview_text(content: &str) -> String {
    const MAX_CHARS: usize = 80;
    let trimmed = content.trim();
    let mut preview = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= MAX_CHARS {
            preview.push_str("...");
            break;
        }
        preview.push(ch);
    }
    if preview.is_empty() {
        trimmed.to_string()
    } else {
        preview
    }
}

fn preview_json_value(value: &Value) -> String {
    match value {
        Value::String(text) => preview_text(text),
        Value::Null => "null".to_string(),
        _ => {
            let raw = value.to_string();
            if raw.len() > 80 {
                format!("{}...", &raw[..77])
            } else {
                raw
            }
        },
    }
}

fn payload_field(payload: &Value, key: &str) -> Value {
    payload.get(key).cloned().unwrap_or(Value::Null)
}
