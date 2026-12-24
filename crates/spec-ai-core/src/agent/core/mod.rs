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

pub(crate) mod bm25;
mod compact;
pub mod cortex;
mod execution;
mod goals;
mod graph_extract;
mod memory;
mod prompt;
mod pruning;
mod salience_rerank;
mod tools;
pub(crate) mod worktree_index;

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
    streaming_prompt: Option<String>,
    effort: Option<crate::config::Effort>,
    current_run_id: Option<String>,
    usage_purpose: crate::persistence::usage::UsagePurpose,
    working_dir: Option<std::path::PathBuf>,
    /// Available Agent Skills (https://agentskills.io)
    available_skills: Vec<crate::agent::skills::SkillMetadata>,
    job_services: Option<Arc<crate::jobs::ParentServices>>,
    job_runtime: Option<Arc<crate::jobs::JobRuntime>>,
    tool_sequence: std::sync::atomic::AtomicU64,
    /// AGENTS.md instructions of the project this agent works in.
    instructions: Option<Arc<crate::instructions::ProjectInstructions>>,
    /// Accumulated token usage from the most recent turn, preserved across
    /// mid-flight errors and cancellations.
    last_turn_usage: Option<TokenUsage>,
    /// Calibrated 10d `tinymind` salience reranker for `[Repo Graph]` recall
    /// (online updates gated on `CortexConfig::graph_salience_enabled`, default `false`).
    graph_salience: Arc<std::sync::Mutex<crate::neocortex::GraphSalienceHead>>,
    /// Canonical graph hub keys recalled on the active turn (key -> 10d feature vector)
    /// for opt-in self-supervised feedback when tools touch those files/symbols.
    recalled_graph_hubs:
        Arc<std::sync::Mutex<HashMap<String, [f32; crate::neocortex::SALIENCE_DIM]>>>,
    /// Cached whole-worktree `W_decl` Stage-1 index for `[Repo Graph]` recall.
    worktree_index: Arc<tokio::sync::Mutex<Option<worktree_index::WorktreeIndex>>>,
    /// Cached bounded `git log -n 80` touch/recency stats keyed by `(root, HEAD)`.
    git_history_cache: Arc<std::sync::Mutex<Option<salience_rerank::GitHistoryStats>>>,
    /// Whether heuristic auto-tool short-circuiting is allowed (disabled for headless/one-shot runs).
    auto_tool_enabled: bool,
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

        let test_mismatch_weight = profile
            .cortex
            .as_ref()
            .map_or(0.0, |c| c.graph_salience_test_mismatch_weight);
        let mut graph_salience_head =
            crate::neocortex::GraphSalienceHead::with_test_mismatch_weight(
                0.15,
                test_mismatch_weight,
            );
        if let Some(snap) = cortex.as_ref().and_then(|c| c.graph_salience_snapshot())
            && snap.updates > 0
            && let Err(error) = graph_salience_head.restore(snap)
        {
            warn!(
                %error,
                "Ignoring incompatible persisted graph salience snapshot; using calibrated 10d weights"
            );
        }

        let instructions = persistence
            .project_root()
            .map(|root| Arc::new(crate::instructions::ProjectInstructions::new(root)));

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
            streaming_prompt: None,
            effort: None,
            current_run_id: None,
            usage_purpose: crate::persistence::usage::UsagePurpose::Main,
            working_dir: None,
            available_skills,
            job_services: None,
            job_runtime: None,
            tool_sequence: std::sync::atomic::AtomicU64::new(1),
            instructions,
            last_turn_usage: None,
            graph_salience: Arc::new(std::sync::Mutex::new(graph_salience_head)),
            recalled_graph_hubs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            worktree_index: Arc::new(tokio::sync::Mutex::new(None)),
            git_history_cache: Arc::new(std::sync::Mutex::new(None)),
            auto_tool_enabled: true,
        }
    }

    /// Enable or disable heuristic auto-tool short-circuiting.
    /// Headless, one-shot, and non-interactive callers should disable this so
    /// prompts always reach the LLM.
    pub fn set_auto_tool_enabled(&mut self, enabled: bool) {
        self.auto_tool_enabled = enabled;
    }

    /// Whether heuristic auto-tool short-circuiting is enabled for this agent.
    pub fn auto_tool_enabled(&self) -> bool {
        self.auto_tool_enabled
    }

    /// Accumulated token usage from the most recent turn, including partial
    /// usage recorded before a mid-flight error or cancellation.
    pub fn last_turn_usage(&self) -> Option<&TokenUsage> {
        self.last_turn_usage.as_ref()
    }

    /// Turn read-only planning mode on or off. Enforced for every tool call
    /// made through this agent's registry, including background jobs.
    pub fn set_plan_mode(&mut self, enabled: bool) {
        self.tool_registry.set_plan_mode(enabled);
    }

    pub fn mcp_manager(&self) -> Option<Arc<crate::tools::mcp::McpManager>> {
        self.tool_registry.mcp_manager()
    }

    pub fn plan_mode(&self) -> bool {
        self.tool_registry.plan_mode()
    }

    /// AGENTS.md tracking for this agent's project, when it has one.
    pub fn project_instructions(&self) -> Option<&crate::instructions::ProjectInstructions> {
        self.instructions.as_deref()
    }

    /// Most recent cortex telemetry, separate from the unchanged LLM payload.
    pub fn cortex_record(&self) -> Option<&cortex::CortexTurnRecord> {
        self.cortex.as_ref().and_then(|c| c.last_record.as_ref())
    }

    fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.working_dir
            .clone()
            .or_else(|| self.persistence.project_root().map(Path::to_path_buf))
    }

    fn graph_salience_enabled(&self) -> bool {
        self.cortex
            .as_ref()
            .is_some_and(|c| c.config.graph_salience_enabled)
    }

    fn snapshot_graph_salience(&self) -> Option<crate::neocortex::GraphSalienceSnapshot> {
        if !self.graph_salience_enabled() {
            return None;
        }
        let head = self.graph_salience.lock().ok()?;
        (head.updates() > 0).then(|| head.snapshot())
    }

    /// Save learned sidecar state explicitly; Drop also schedules a save.
    pub async fn save_cortex_snapshot(&mut self) {
        let salience = self.snapshot_graph_salience();
        if let Some(cortex) = self.cortex.as_mut() {
            cortex.set_graph_salience(salience);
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
        let salience = self.snapshot_graph_salience();
        if let Some(cortex) = self.cortex.as_mut() {
            cortex.set_graph_salience(salience);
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
            persistence: self.persistence.clone(),
            effort: std::sync::RwLock::new(self.effort),
            tools: self.tool_registry.clone(),
            policy: std::sync::RwLock::new(self.policy_engine.clone()),
            approval_override: std::sync::RwLock::new(self.approval_override),
            approval_sender: std::sync::RwLock::new(self.approval_sender.clone()),
            event_sender: std::sync::RwLock::new(self.event_sender.clone()),
        });
        runtime.bind(services.clone())?;
        if let Some(updated_provider) = self.provider.with_synced_tools(&self.tool_registry) {
            self.provider = updated_provider;
        }
        runtime.set_session_working_dir(&self.session_id, self.working_dir.clone());
        self.job_services = Some(services);
        self.job_runtime = Some(runtime);
        Ok(())
    }

    /// The main model provider.
    pub fn model_provider(&self) -> Arc<dyn ModelProvider> {
        self.provider.clone()
    }

    /// Supervisor authority bound by `configure_jobs`, if any.
    pub fn job_services(&self) -> Option<Arc<crate::jobs::ParentServices>> {
        self.job_services.clone()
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

    pub fn effort(&self) -> Option<crate::config::Effort> {
        self.effort
    }

    pub fn set_effort(&mut self, effort: Option<crate::config::Effort>) {
        self.effort = effort;
        if let Some(services) = &self.job_services {
            *services.effort.write().unwrap() = effort;
        }
    }

    pub fn effort_control(&self) -> Option<String> {
        self.provider.effort_control()
    }

    pub fn set_usage_purpose(&mut self, purpose: crate::persistence::usage::UsagePurpose) {
        self.usage_purpose = purpose;
    }

    pub fn set_working_dir(&mut self, cwd: Option<std::path::PathBuf>) {
        if let Some(runtime) = &self.job_runtime {
            runtime.set_session_working_dir(&self.session_id, cwd.clone());
        }
        self.working_dir = cwd;
    }

    fn record_response(
        &self,
        provider: &dyn ModelProvider,
        purpose: crate::persistence::usage::UsagePurpose,
        prompt: &str,
        response: &crate::agent::model::ModelResponse,
    ) {
        crate::agent::usage::response(
            &self.persistence,
            &self.session_id,
            self.current_run_id.as_deref(),
            provider,
            purpose,
            prompt,
            response,
        );
    }

    /// Load conversation history from persistence, compacting older turns
    /// deterministically when the active context exceeds the configured resume
    /// character budget.
    pub fn load_history(&mut self, limit: i64) -> Result<()> {
        let (mut compaction, mut messages) =
            self.persistence.active_context(&self.session_id, limit)?;
        if let Some(plan) = pruning::plan_resume_compaction(
            compaction.as_ref(),
            &messages,
            self.safety_config.max_context_chars_on_resume,
            self.safety_config.resume_recent_messages_to_keep,
        ) {
            let mut record = crate::persistence::compactions::CompactionRecord::new(
                &self.session_id,
                plan.summary,
            );
            record.last_summarized_message_id = plan.last_summarized_message_id;
            record.first_kept_message_id = plan.first_kept_message_id;
            record.instructions = Some("auto-compact on session resume".to_string());
            record.provenance = compaction.as_ref().and_then(|c| c.provenance.clone());
            self.persistence.insert_compaction(&record)?;
            debug!(
                session_id = %self.session_id,
                summarized_messages = plan.summarized_count,
                kept_messages = plan.kept_count,
                "Auto-compacted long session history on load/resume"
            );
            let reloaded = self.persistence.active_context(&self.session_id, limit)?;
            compaction = reloaded.0;
            messages = reloaded.1;
        }
        let mut history = messages;
        if let Some(c) = compaction {
            history.insert(
                0,
                Message {
                    id: 0,
                    session_id: self.session_id.clone(),
                    role: MessageRole::System,
                    content: format!(
                        "Context compaction summary:\n{}\nPreserved instruction provenance and goal state:\n{}",
                        c.summary,
                        c.provenance.as_deref().unwrap_or("{}")
                    ),
                    created_at: Utc::now(),
                },
            );
        }
        self.conversation_history = pruning::bound_context_messages(
            &history,
            self.safety_config.max_context_chars_on_resume,
        );
        if let Some(record) = self.persistence.get_session(&self.session_id)? {
            self.set_effort(
                record
                    .effort
                    .as_deref()
                    .and_then(crate::config::Effort::parse)
                    .or(self.effort),
            );
        }
        Ok(())
    }

    #[spec_ai_otel::dataflow_span(
        name = "agent.safety.start_budget",
        kind = "internal",
        flow = "boundary",
        parent = "agent.turn",
        writes = ["safety_budget"],
        state = "budget_initialized",
        trigger = "turn_start"
    )]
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
            effort: self.effort,
            ..Default::default()
        };

        match crate::agent::usage::generate(
            &self.persistence,
            &self.session_id,
            self.current_run_id.as_deref(),
            provider.as_ref(),
            crate::persistence::usage::UsagePurpose::Summarizer,
            &prompt,
            &config,
        )
        .await
        {
            Ok(response) => {
                if let Some(u) = &response.usage {
                    crate::agent::telemetry::record_llm_tokens(
                        provider.kind().as_str(),
                        u.prompt_tokens as u64,
                        u.completion_tokens as u64,
                        u.cached_tokens as u64,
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
