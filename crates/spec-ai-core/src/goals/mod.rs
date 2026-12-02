//! Standing goals: a durable controller that keeps working toward an objective
//! across bounded agent turns until recorded evidence shows it is done.
//!
//! The controller runs as its own task with a control channel, so `/goal
//! status`, `/goal pause` and `/goal clear` stay responsive while a turn is
//! streaming or an approval prompt is pending. Nothing about a goal is implicit:
//! the state machine position, checklist, shared token budget, evaluator notes
//! and validation evidence all live in the project database, so a goal survives
//! a restart as a paused goal that is never relaunched on its own.

pub mod coordinate;
pub mod ledger;
#[cfg(test)]
mod tests;

use crate::agent::output::{AgentOutput, ToolApprovalRequest, ToolInvocation};
use crate::agent::{AgentBuilder, AgentEngine, EngineType};
use crate::config::{AgentProfile, AppConfig, ApprovalMode, Effort, GoalsConfig, SafetyConfig};
use crate::files::{FileScope, FileService};
use crate::persistence::Persistence;
use crate::persistence::goals::{
    ChecklistItem, EvidenceKind, GoalEvidence, GoalMode, GoalNote, GoalRecord, GoalState,
    ItemStatus, NewEvidence,
};
use crate::persistence::usage::estimate_tokens;
use anyhow::{Context, Result};
use coordinate::{
    FileMerger, StagedChange, TaskEvent, TaskGraph, TaskOutcome, TaskRunner, TaskSpec,
};
use ledger::GoalLedger;
use serde::Deserialize;
use spec_ai_supervisor::{JobBackend, JobId, JobState, ReasonCode};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};

/// How token budgets are enforced, repeated wherever a budget is shown.
pub const BUDGET_HONESTY: &str = "Budgets are enforced from the usage ledger. Calls a provider reports exactly are counted exactly; calls it does not report are estimated from text sizes. A goal budget is a guard rail, not an exact billing limit.";

/// Reason recorded when an ordinary user message interrupts autonomous work.
pub const USER_INTERVENTION: &str = "user intervention";
/// Reason recorded when the allowance runs out before the next call.
pub const BUDGET_EXHAUSTED: &str = "budget exhausted";
/// Reason recorded for goals a previous process left mid-flight.
pub const PROCESS_EXITED: &str = "the process that owned this goal exited";

/// Pause and stop requests the controller observes at its next safe point.
#[derive(Debug, Default)]
struct ControlFlags {
    pause: AtomicBool,
    stop: AtomicBool,
    reason: Mutex<Option<String>>,
    wake: Notify,
}

impl ControlFlags {
    fn request_pause(&self, reason: &str) {
        *self.reason.lock().expect("goal control poisoned") = Some(reason.to_string());
        self.pause.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn request_stop(&self, reason: &str) {
        *self.reason.lock().expect("goal control poisoned") = Some(reason.to_string());
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn requested(&self) -> bool {
        self.pause.load(Ordering::SeqCst) || self.stop.load(Ordering::SeqCst)
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn reason(&self) -> String {
        self.reason
            .lock()
            .expect("goal control poisoned")
            .clone()
            .unwrap_or_else(|| "paused".to_string())
    }

    /// Resolves as soon as a pause or stop has been requested.
    async fn requested_soon(&self) {
        while !self.requested() {
            self.wake.notified().await;
        }
    }
}

/// Everything the controller needs to build its own agent and run bounded turns.
pub struct GoalSetup {
    pub persistence: Persistence,
    pub config: AppConfig,
    pub profile: AgentProfile,
    pub agent_name: Option<String>,
    pub session_id: String,
    pub engine_type: Option<EngineType>,
    /// Injected provider; tests use a scripted one.
    pub provider: Option<Arc<dyn crate::agent::model::ModelProvider>>,
    pub jobs: Option<Arc<crate::jobs::JobRuntime>>,
    /// Supervisor authority of the session's main agent. Coordinated tasks are
    /// submitted under it so approvals and questions reach the same frontend.
    pub job_services: Option<Arc<crate::jobs::ParentServices>>,
    pub plan_mode: bool,
    pub approval_override: Option<ApprovalMode>,
    pub effort: Option<Effort>,
    pub approval_sender: Option<mpsc::UnboundedSender<ToolApprovalRequest>>,
    pub project_root: Option<PathBuf>,
}

/// Live view of a goal, read from the database so it is correct even while the
/// controller is inside a turn.
#[derive(Debug, Clone)]
pub struct GoalSnapshot {
    pub goal: GoalRecord,
    pub items: Vec<ChecklistItem>,
    pub notes: Vec<GoalNote>,
    pub evidence: Vec<GoalEvidence>,
}

/// Read a goal and everything attached to it.
pub fn snapshot(persistence: &Persistence, goal_id: &str) -> Result<Option<GoalSnapshot>> {
    let Some(goal) = persistence.get_goal(goal_id)? else {
        return Ok(None);
    };
    Ok(Some(GoalSnapshot {
        items: persistence.checklist(goal_id)?,
        notes: persistence.goal_notes(goal_id, 5)?,
        evidence: persistence.goal_evidence(goal_id)?,
        goal,
    }))
}

/// Read the session's active goal, if it has one.
pub fn active_snapshot(
    persistence: &Persistence,
    session_id: &str,
) -> Result<Option<GoalSnapshot>> {
    match persistence.active_goal(session_id)? {
        Some(goal) => snapshot(persistence, &goal.goal_id),
        None => Ok(None),
    }
}

fn duration_label(ms: i64) -> String {
    let seconds = (ms / 1000).max(0);
    let (hours, minutes, seconds) = (seconds / 3600, (seconds % 3600) / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

impl GoalSnapshot {
    pub fn elapsed_label(&self) -> String {
        duration_label(self.goal.active_ms)
    }

    /// Usage against the budget, with the estimated share called out.
    pub fn budget_label(&self) -> String {
        let goal = &self.goal;
        let estimated = if goal.estimated_tokens > 0 {
            format!(" ({} estimated)", goal.estimated_tokens)
        } else {
            String::new()
        };
        format!(
            "{} / {} tokens{estimated}",
            goal.consumed_tokens, goal.budget_total_tokens
        )
    }

    pub fn headline(&self) -> String {
        let state = self.goal.state.as_str();
        let reason = self
            .goal
            .pause_reason
            .as_deref()
            .filter(|_| self.goal.state == GoalState::Paused)
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        let done = self
            .items
            .iter()
            .filter(|item| item.status == ItemStatus::Done)
            .count();
        format!(
            "{} {state}{reason} — {done}/{} steps, {}, {}",
            match self.goal.mode {
                GoalMode::Goal => "Goal",
                GoalMode::Coordinate => "Coordinated goal",
            },
            self.items.len(),
            self.budget_label(),
            self.elapsed_label(),
        )
    }

    /// Compact lines for the TUI goal panel.
    pub fn panel_lines(&self) -> Vec<String> {
        let mut lines = vec![self.goal.objective.clone(), self.headline()];
        for item in &self.items {
            let agent = item
                .agent
                .as_deref()
                .map(|agent| format!(" @{agent}"))
                .unwrap_or_default();
            lines.push(format!(
                "{} {}{agent}",
                item.status.symbol(),
                item.title.trim()
            ));
        }
        for note in self.notes.iter().rev().take(2).rev() {
            lines.push(format!("note: {}", note.text.trim()));
        }
        lines
    }

    /// Full `/goal status` text.
    pub fn status_text(&self) -> String {
        let mut text = format!(
            "Goal {}\n  objective: {}\n  state: {}\n",
            self.goal.goal_id,
            self.goal.objective,
            self.goal.state.as_str()
        );
        if let Some(reason) = &self.goal.pause_reason {
            text.push_str(&format!("  pause reason: {reason}\n"));
        }
        text.push_str(&format!(
            "  usage: {}\n  active time: {}\n",
            self.budget_label(),
            self.elapsed_label()
        ));
        if let Some(concurrency) = self.goal.concurrency {
            text.push_str(&format!("  concurrency: {concurrency}\n"));
        }
        text.push_str("  checklist:\n");
        if self.items.is_empty() {
            text.push_str("    (not planned yet)\n");
        }
        for item in &self.items {
            text.push_str(&format!(
                "    {} {}{}{}\n",
                item.status.symbol(),
                item.title,
                item.agent
                    .as_deref()
                    .map(|a| format!(" @{a}"))
                    .unwrap_or_default(),
                item.validate_command
                    .as_deref()
                    .map(|c| format!(" [validate: {c}]"))
                    .unwrap_or_default(),
            ));
            if let Some(note) = &item.note {
                text.push_str(&format!("        {note}\n"));
            }
        }
        text.push_str("  evidence:\n");
        if self.evidence.is_empty() {
            text.push_str("    (none recorded)\n");
        }
        for item in self.evidence.iter().rev().take(5).rev() {
            text.push_str(&format!(
                "    [{}] {} -> {}\n",
                item.kind.as_str(),
                item.command.as_deref().unwrap_or("(tool result)"),
                item.outcome
            ));
            if let Some(excerpt) = &item.excerpt {
                text.push_str(&format!("        {}\n", excerpt.replace('\n', " ")));
            }
        }
        if !self.notes.is_empty() {
            text.push_str("  recent notes:\n");
            for note in &self.notes {
                text.push_str(&format!("    [{}] {}\n", note.kind, note.text));
            }
        }
        text.push_str(BUDGET_HONESTY);
        text
    }
}

/// Handle the frontend keeps while a controller runs. Every method here is
/// cheap: it touches flags and the database, never the controller task, so
/// controls answer immediately during a streaming turn.
pub struct GoalHandle {
    goal_id: String,
    mode: GoalMode,
    session_id: String,
    persistence: Persistence,
    flags: Arc<ControlFlags>,
    progress: Arc<Mutex<VecDeque<String>>>,
    owned_jobs: Arc<Mutex<Vec<JobId>>>,
    jobs: Option<Arc<crate::jobs::JobRuntime>>,
    ledger: GoalLedger,
    task: tokio::task::JoinHandle<()>,
}

impl GoalHandle {
    pub fn goal_id(&self) -> &str {
        &self.goal_id
    }

    pub fn mode(&self) -> GoalMode {
        self.mode
    }

    pub fn ledger(&self) -> &GoalLedger {
        &self.ledger
    }

    /// Whether the controller task has stopped (paused, completed or cleared).
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Progress lines produced since the last drain.
    pub fn drain_progress(&self) -> Vec<String> {
        let mut queue = self.progress.lock().expect("goal progress poisoned");
        queue.drain(..).collect()
    }

    /// Stop new dispatch and record the pause. Owned jobs are cancelled; the
    /// current turn settles or is abandoned at its next safe point.
    pub async fn pause(&self, reason: &str) -> Result<GoalRecord> {
        self.flags.request_pause(reason);
        self.cancel_owned_jobs().await;
        self.persist_pause(reason)
    }

    fn persist_pause(&self, reason: &str) -> Result<GoalRecord> {
        let record = self
            .persistence
            .get_goal(&self.goal_id)?
            .context("goal disappeared")?;
        if record.state.is_working() {
            let record =
                self.persistence
                    .set_goal_state(&self.goal_id, GoalState::Paused, Some(reason))?;
            let _ = self.persistence.add_goal_note(
                &self.goal_id,
                "pause",
                &format!("paused: {reason}"),
            );
            return Ok(record);
        }
        Ok(record)
    }

    /// Leave active goal mode but keep the audit history.
    pub async fn clear(&self) -> Result<GoalRecord> {
        self.flags.request_stop("cleared by the user");
        self.cancel_owned_jobs().await;
        // Cleared is only reachable from Paused or Completed; pause again after
        // settling in case the controller moved the goal before it saw the stop.
        self.persist_pause("cleared by the user")?;
        self.settle(SETTLE).await;
        self.persist_pause("cleared by the user")?;
        self.persistence
            .set_goal_state(&self.goal_id, GoalState::Cleared, None)
    }

    /// Stop the controller and its jobs without changing the goal state, used
    /// when a replacement goal takes over.
    pub async fn stop(&self, reason: &str) -> Result<()> {
        self.flags.request_stop(reason);
        self.cancel_owned_jobs().await;
        Ok(())
    }

    /// Wait briefly for the controller task to notice a stop request.
    pub async fn settle(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !self.task.is_finished() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn cancel_owned_jobs(&self) {
        let Some(jobs) = &self.jobs else { return };
        let owned: Vec<JobId> = {
            let mut guard = self.owned_jobs.lock().expect("goal jobs poisoned");
            guard.drain(..).collect()
        };
        for id in owned {
            let _ = jobs
                .backend
                .cancel(&self.session_id, &id, ReasonCode::CancelRequested)
                .await;
        }
    }
}

impl Drop for GoalHandle {
    fn drop(&mut self) {
        // A dropped handle means nobody is left to observe the goal; stop
        // dispatching rather than leaving a controller running unattended.
        self.flags.request_stop("the goal controller was dropped");
    }
}

/// Start a controller for `goal`. The goal row must already exist.
pub fn spawn(setup: GoalSetup, goal: &GoalRecord) -> Result<GoalHandle> {
    let goals_config = setup.config.goals.clone();
    let tagged = setup.persistence.tagged_for_goal(&goal.goal_id);
    let mut builder = AgentBuilder::new()
        .with_profile(setup.profile.clone())
        .with_config(setup.config.clone())
        .with_persistence(tagged.clone())
        .with_session_id(setup.session_id.clone());
    if let Some(provider) = setup.provider.clone() {
        builder = builder.with_provider(provider);
    }
    if let Some(name) = setup.agent_name.clone() {
        builder = builder.with_agent_name(name);
    }
    if let Some(engine_type) = setup.engine_type {
        builder = builder.with_engine_type(engine_type);
    }
    let mut engine = builder.build()?;
    engine.set_plan_mode(setup.plan_mode);
    engine.set_approval_override(setup.approval_override);
    engine.set_effort(setup.effort);
    engine.set_approval_sender(setup.approval_sender.clone());
    engine.set_safety_config(setup.config.safety.clone());
    engine.load_history(200)?;

    let flags = Arc::new(ControlFlags::default());
    let progress = Arc::new(Mutex::new(VecDeque::new()));
    let owned_jobs = Arc::new(Mutex::new(Vec::new()));
    let ledger = GoalLedger::restored(
        goal.budget_total_tokens.max(0) as u64,
        goal.consumed_tokens.max(0) as u64,
        goal.estimated_tokens.max(0) as u64,
    );
    let controller = Controller {
        engine,
        persistence: tagged,
        session_id: setup.session_id.clone(),
        goal_id: goal.goal_id.clone(),
        objective: goal.objective.clone(),
        mode: goal.mode,
        concurrency: goal
            .concurrency
            .map(|value| value.max(1) as usize)
            .unwrap_or(goals_config.coordinate_concurrency.max(1)),
        goals_config,
        base_safety: setup.config.safety.clone(),
        agents: setup.config.agents.clone(),
        default_agent: setup
            .agent_name
            .clone()
            .or_else(|| setup.config.default_agent.clone())
            .unwrap_or_else(|| "default".to_string()),
        plan_mode: setup.plan_mode,
        jobs: setup.jobs.clone(),
        job_services: setup.job_services.clone(),
        project_root: setup.project_root.clone(),
        flags: flags.clone(),
        progress: progress.clone(),
        owned_jobs: owned_jobs.clone(),
        ledger: ledger.clone(),
    };
    let task = tokio::spawn(controller.run());
    Ok(GoalHandle {
        goal_id: goal.goal_id.clone(),
        mode: goal.mode,
        session_id: setup.session_id,
        persistence: setup.persistence,
        flags,
        progress,
        owned_jobs,
        jobs: setup.jobs,
        ledger,
        task,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Verified,
    Failed(String),
    /// The turn did not finish because the goal is pausing or stopping.
    Stopped,
}

struct Controller {
    engine: Box<dyn AgentEngine>,
    persistence: Persistence,
    session_id: String,
    goal_id: String,
    objective: String,
    mode: GoalMode,
    concurrency: usize,
    goals_config: GoalsConfig,
    base_safety: SafetyConfig,
    agents: std::collections::HashMap<String, AgentProfile>,
    default_agent: String,
    plan_mode: bool,
    jobs: Option<Arc<crate::jobs::JobRuntime>>,
    job_services: Option<Arc<crate::jobs::ParentServices>>,
    project_root: Option<PathBuf>,
    flags: Arc<ControlFlags>,
    progress: Arc<Mutex<VecDeque<String>>>,
    owned_jobs: Arc<Mutex<Vec<JobId>>>,
    ledger: GoalLedger,
}

impl Controller {
    async fn run(mut self) {
        let result = self.drive().await;
        if let Err(error) = result {
            if self.flags.requested() {
                // The pause or clear that raced this step already recorded the
                // goal's state; the failed transition is a consequence of it.
                let _ = self.settle_control();
                return;
            }
            let message = format!("{error:#}");
            self.note("error", &message);
            let _ = self.persistence.set_goal_state(
                &self.goal_id,
                GoalState::Paused,
                Some(&format!("error: {message}")),
            );
        }
    }

    fn note(&self, kind: &str, text: &str) {
        if let Err(error) = self.persistence.add_goal_note(&self.goal_id, kind, text) {
            tracing::warn!(%error, "recording goal note");
        }
        push_progress(&self.progress, text);
    }

    fn goal(&self) -> Result<GoalRecord> {
        self.persistence
            .get_goal(&self.goal_id)?
            .context("goal record disappeared")
    }

    fn set_state(&self, next: GoalState, reason: Option<&str>) -> Result<()> {
        self.persistence
            .set_goal_state(&self.goal_id, next, reason)?;
        Ok(())
    }

    /// Record the pause the control flags asked for and stop dispatching.
    fn settle_control(&self) -> Result<()> {
        let reason = self.flags.reason();
        if self.flags.stopping() {
            // Clearing already recorded the final state; a plain stop leaves the
            // goal as it is so a replacement or shutdown can decide.
            return Ok(());
        }
        let goal = self.goal()?;
        if goal.state.is_working() {
            self.set_state(GoalState::Paused, Some(&reason))?;
            self.note("pause", &format!("paused: {reason}"));
        }
        Ok(())
    }

    async fn drive(&mut self) -> Result<()> {
        if self.flags.requested() {
            return self.settle_control();
        }
        let goal = self.goal()?;
        if goal.state == GoalState::Paused {
            // Only an explicit resume starts a controller for a paused goal.
            self.set_state(GoalState::Running, None)?;
        }
        if self.persistence.checklist(&self.goal_id)?.is_empty() {
            if !self.plan().await? {
                return Ok(());
            }
        }
        self.set_state(GoalState::Running, None)?;
        match self.mode {
            GoalMode::Goal => self.run_turns().await,
            GoalMode::Coordinate => self.run_coordination().await,
        }
    }

    /// Ask the model for a checklist (or a task graph) and persist it.
    /// Returns false when the goal stopped instead.
    async fn plan(&mut self) -> Result<bool> {
        let prompt = match self.mode {
            GoalMode::Goal => plan_prompt(&self.objective),
            GoalMode::Coordinate => coordinate_plan_prompt(&self.objective, &self.agent_names()),
        };
        let Some(response) = self.plan_call(&prompt).await? else {
            return Ok(false);
        };
        let items = match self.mode {
            GoalMode::Goal => parse_checklist(&response),
            GoalMode::Coordinate => TaskGraph::parse(&response).and_then(|graph| {
                graph.waves()?;
                Ok(checklist_from_graph(&graph))
            }),
        };
        match items {
            Ok(items) => {
                self.persistence.replace_checklist(&self.goal_id, &items)?;
                self.note(
                    "plan",
                    &format!("planned {} step(s) for the goal", items.len()),
                );
                Ok(true)
            },
            Err(error) => {
                let message = format!("planning failed: {error:#}");
                self.note("plan", &message);
                // A user pause that landed during planning keeps its reason.
                if self.flags.requested() {
                    self.settle_control()?;
                } else {
                    self.set_state(GoalState::Paused, Some(&message))?;
                }
                Ok(false)
            },
        }
    }

    fn agent_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.agents.keys().cloned().collect();
        if let Some(services) = &self.job_services {
            names.extend(services.config.a2a.remotes.keys().cloned());
        }
        names.sort();
        names.dedup();
        names
    }

    /// Reserve the next call's share of the budget, or pause the goal when
    /// nothing is left so no call is dispatched.
    fn reserve_or_pause(&self) -> Result<Option<ledger::Reservation>> {
        let want = self.goals_config.turn_reserve_tokens.max(1);
        match self.ledger.reserve(want) {
            Ok(reservation) => Ok(Some(reservation)),
            Err(_) => {
                self.note(
                    "budget",
                    &format!(
                        "stopping before the next model call: {}",
                        self.ledger_summary()
                    ),
                );
                self.set_state(GoalState::Paused, Some(BUDGET_EXHAUSTED))?;
                Ok(None)
            },
        }
    }

    /// A plain model call with no tools, used for planning. Running it as an
    /// agent turn would let the agent's tool-forcing heuristics act on the
    /// planning instructions.
    async fn plan_call(&mut self, prompt: &str) -> Result<Option<String>> {
        if self.flags.requested() {
            self.settle_control()?;
            return Ok(None);
        }
        let Some(provider) = self.engine.model_provider() else {
            // Engines without a language model plan through an ordinary turn.
            return Ok(self.turn(prompt).await?.map(|output| output.response));
        };
        let Some(reservation) = self.reserve_or_pause()? else {
            return Ok(None);
        };
        let limit = self
            .ledger
            .clamp_safety(&self.base_safety)
            .max_output_tokens_per_call;
        let config = crate::agent::model::GenerationConfig {
            temperature: Some(0.2),
            max_tokens: Some(limit),
            stop_sequences: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            effort: None,
        };
        let run_id = format!("goal-{}-plan", self.goal_id);
        let flags = self.flags.clone();
        let began = Instant::now();
        let outcome = {
            let call = crate::agent::usage::generate(
                &self.persistence,
                &self.session_id,
                Some(&run_id),
                provider.as_ref(),
                crate::persistence::usage::UsagePurpose::Main,
                prompt,
                &config,
            );
            tokio::pin!(call);
            tokio::select! {
                result = &mut call => Some(result),
                () = flags.requested_soon() => None,
            }
        };
        let elapsed = began.elapsed().as_millis() as i64;
        if let Err(error) = self.persistence.add_goal_active_ms(&self.goal_id, elapsed) {
            tracing::warn!(%error, "recording goal active time");
        }
        match outcome {
            None => {
                let spent = estimate_tokens(prompt.len()) as u64;
                self.ledger.settle(reservation, spent, true);
                self.persistence
                    .add_goal_usage(&self.goal_id, spent as i64, spent as i64)?;
                self.settle_control()?;
                Ok(None)
            },
            Some(Err(error)) => {
                self.ledger.settle(reservation, 0, false);
                let message = format!("planning call failed: {error:#}");
                self.note("error", &message);
                self.set_state(GoalState::Paused, Some(&message))?;
                Ok(None)
            },
            Some(Ok(response)) => {
                let (tokens, estimated) = match &response.usage {
                    Some(usage) if usage.total_tokens > 0 => (u64::from(usage.total_tokens), false),
                    _ => (
                        estimate_tokens(prompt.len() + response.content.len()) as u64,
                        true,
                    ),
                };
                self.ledger.settle(reservation, tokens, estimated);
                self.persistence.add_goal_usage(
                    &self.goal_id,
                    tokens as i64,
                    if estimated { tokens as i64 } else { 0 },
                )?;
                Ok(Some(response.content))
            },
        }
    }
    /// One bounded agent turn. `None` means the goal stopped: either the budget
    /// is gone, a control request arrived, or the turn failed.
    async fn turn(&mut self, prompt: &str) -> Result<Option<AgentOutput>> {
        if self.flags.requested() {
            self.settle_control()?;
            return Ok(None);
        }
        let Some(reservation) = self.reserve_or_pause()? else {
            return Ok(None);
        };
        self.engine
            .set_safety_config(self.ledger.clamp_safety(&self.base_safety));

        let flags = self.flags.clone();
        let prompt_bytes = prompt.len();
        let began = Instant::now();
        let outcome = {
            let run = self.engine.run_step(prompt);
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => Some(result),
                () = flags.requested_soon() => None,
            }
        };
        let elapsed = began.elapsed().as_millis() as i64;
        if let Err(error) = self.persistence.add_goal_active_ms(&self.goal_id, elapsed) {
            tracing::warn!(%error, "recording goal active time");
        }

        match outcome {
            None => {
                // The turn was abandoned at an await point, so a tool call it had
                // started may or may not have taken effect. Say so instead of
                // replaying the step blindly after a resume.
                let spent = estimate_tokens(prompt_bytes) as u64;
                self.ledger.settle(reservation, spent, true);
                self.persistence
                    .add_goal_usage(&self.goal_id, spent as i64, spent as i64)?;
                self.note(
                    "uncertain",
                    "A turn was interrupted before it reported back. A tool call it had started may have taken effect; inspect the work before continuing instead of repeating the step.",
                );
                self.settle_control()?;
                Ok(None)
            },
            Some(Err(error)) => {
                self.ledger.settle(reservation, 0, false);
                let message = format!("turn failed: {error:#}");
                self.note("error", &message);
                self.set_state(GoalState::Paused, Some(&message))?;
                Ok(None)
            },
            Some(Ok(output)) => {
                let (tokens, estimated) = turn_usage(&output, prompt_bytes);
                self.ledger.settle(reservation, tokens, estimated);
                self.persistence.add_goal_usage(
                    &self.goal_id,
                    tokens as i64,
                    if estimated { tokens as i64 } else { 0 },
                )?;
                Ok(Some(output))
            },
        }
    }

    fn ledger_summary(&self) -> String {
        let snapshot = self.ledger.snapshot();
        format!(
            "{} of {} tokens used ({} estimated)",
            snapshot.consumed, snapshot.total, snapshot.estimated
        )
    }

    /// Store evidence for every tool result of a turn and report how many
    /// succeeded, which is what a completion claim has to be backed by.
    fn record_evidence(&self, output: &AgentOutput, item: Option<i64>) -> Result<usize> {
        let mut successes = 0;
        for invocation in &output.tool_invocations {
            if invocation.success {
                successes += 1;
            }
            self.persistence
                .add_goal_evidence(&self.goal_id, &evidence_from(invocation, item))?;
        }
        Ok(successes)
    }

    async fn run_turns(&mut self) -> Result<()> {
        // A step still marked active when this controller starts was cut off by
        // a pause or restart; its effects are checked before any new work.
        let mut first_round = true;
        for _ in 0..self.goals_config.max_turns.max(1) {
            if self.flags.requested() {
                return self.settle_control();
            }
            let items = self.persistence.checklist(&self.goal_id)?;
            let Some(item) = next_item(&items) else { break };

            let interrupted =
                first_round && item.status == ItemStatus::Active && item.note.is_none();
            first_round = false;
            self.persistence.set_item_status(
                &self.goal_id,
                item.position,
                ItemStatus::Active,
                None,
            )?;
            if !interrupted {
                self.note("step", &format!("working on: {}", item.title));
                let prompt = work_prompt(&self.objective, &items, &item);
                let Some(output) = self.turn(&prompt).await? else {
                    return Ok(());
                };
                self.record_evidence(&output, Some(item.position))?;
            } else {
                self.note(
                    "step",
                    &format!(
                        "re-checking an interrupted step before doing more work: {}",
                        item.title
                    ),
                );
            }

            self.set_state(GoalState::Verifying, None)?;
            match self.verify(Some(&item)).await? {
                Verdict::Stopped => return Ok(()),
                Verdict::Verified => {
                    self.persistence.set_item_status(
                        &self.goal_id,
                        item.position,
                        ItemStatus::Done,
                        Some("verified with recorded evidence"),
                    )?;
                    self.note("verify", &format!("verified: {}", item.title));
                    self.set_state(GoalState::Running, None)?;
                },
                Verdict::Failed(reason) => {
                    self.persistence.set_item_status(
                        &self.goal_id,
                        item.position,
                        ItemStatus::Active,
                        Some(&reason),
                    )?;
                    self.note(
                        "verify",
                        &format!("not verified: {} — {reason}", item.title),
                    );
                    self.set_state(GoalState::Running, None)?;
                },
            }
        }

        let items = self.persistence.checklist(&self.goal_id)?;
        let unfinished = items
            .iter()
            .filter(|item| item.status != ItemStatus::Done)
            .count();
        if unfinished > 0 {
            let reason = format!(
                "{unfinished} step(s) are still open after {} turn(s)",
                self.goals_config.max_turns
            );
            self.note("limit", &reason);
            self.set_state(GoalState::Paused, Some(&reason))?;
            return Ok(());
        }
        self.finish().await
    }

    /// Final verification of the whole objective; only evidence completes it.
    async fn finish(&mut self) -> Result<()> {
        self.set_state(GoalState::Verifying, None)?;
        match self.verify(None).await? {
            Verdict::Stopped => Ok(()),
            Verdict::Verified => {
                self.set_state(GoalState::Completed, None)?;
                self.note("complete", "goal completed with recorded evidence");
                Ok(())
            },
            Verdict::Failed(reason) => {
                self.note(
                    "verify",
                    &format!("the objective is not verified yet: {reason}"),
                );
                self.set_state(GoalState::Running, None)?;
                self.set_state(
                    GoalState::Paused,
                    Some(&format!("verification failed: {reason}")),
                )?;
                Ok(())
            },
        }
    }

    async fn verify(&mut self, item: Option<&ChecklistItem>) -> Result<Verdict> {
        let items = self.persistence.checklist(&self.goal_id)?;
        let prompt = verify_prompt(&self.objective, &items, item, self.plan_mode);
        self.engine
            .set_usage_purpose(crate::persistence::usage::UsagePurpose::Evaluator);
        let output = self.turn(&prompt).await;
        self.engine
            .set_usage_purpose(crate::persistence::usage::UsagePurpose::Main);
        let Some(output) = output? else {
            return Ok(Verdict::Stopped);
        };
        let successes = self.record_evidence(&output, item.map(|i| i.position))?;
        let verdict = judge(&output.response, successes);
        if let Verdict::Failed(reason) = &verdict
            && reason == UNBACKED_CLAIM
        {
            self.note(
                "evidence",
                "the agent reported the work as done but no tool call succeeded, so it does not count as verified",
            );
        }
        Ok(verdict)
    }

    fn file_service(&self) -> FileService {
        FileService::new(
            self.project_root
                .clone()
                .or_else(|| self.persistence.project_root().map(PathBuf::from)),
            Some(self.persistence.clone()),
        )
    }

    async fn run_coordination(&mut self) -> Result<()> {
        if self.plan_mode {
            let reason = "plan mode is on: coordinated tasks cannot merge changes; turn plan mode off and resume";
            self.note("plan-mode", reason);
            self.set_state(GoalState::Paused, Some(reason))?;
            return Ok(());
        }
        let items = self.persistence.checklist(&self.goal_id)?;
        let graph = graph_from_checklist(&items)?;
        let completed: std::collections::HashSet<String> = items
            .iter()
            .filter(|item| item.status == ItemStatus::Done)
            .map(|item| item.title.clone())
            .collect();
        let Some(jobs) = self.jobs.clone() else {
            let reason = "coordination needs the job supervisor, which this session has not bound";
            self.note("error", reason);
            self.set_state(GoalState::Paused, Some(reason))?;
            return Ok(());
        };
        let Some(services) = self.job_services.clone() else {
            let reason = "coordination needs supervisor authority from the agent engine";
            self.note("error", reason);
            self.set_state(GoalState::Paused, Some(reason))?;
            return Ok(());
        };
        let root = self
            .project_root
            .clone()
            .or_else(|| self.persistence.project_root().map(PathBuf::from))
            .unwrap_or(jobs.working_root.clone());
        let runner = JobTaskRunner {
            jobs: jobs.clone(),
            services,
            owned: self.owned_jobs.clone(),
            flags: self.flags.clone(),
            goal_id: self.goal_id.clone(),
            session_id: self.session_id.clone(),
            default_agent: self.default_agent.clone(),
            // A fresh key per resume: the supervisor returns the existing job
            // for a repeated key, which is what keeps a retried dispatch from
            // running twice within one attempt.
            attempt: self
                .persistence
                .goal_notes(&self.goal_id, 1_000)?
                .iter()
                .filter(|note| note.kind == "resume")
                .count(),
            timeout: Duration::from_secs(self.goals_config.task_timeout_secs.max(1)),
        };
        let merger = FileMerger::new(
            self.file_service(),
            FileScope {
                session_id: Some(self.session_id.clone()),
                run_id: Some(format!("goal-{}", self.goal_id)),
                root: Some(root),
            },
        );
        let per_task = self.goals_config.turn_reserve_tokens.max(1);
        let concurrency = self.concurrency;
        let goal_id = self.goal_id.clone();
        let persistence = self.persistence.clone();
        let progress = self.progress.clone();
        let positions: std::collections::HashMap<String, i64> = items
            .iter()
            .map(|item| (item.title.clone(), item.position))
            .collect();
        let before = self.ledger.snapshot();
        let run = coordinate::run_graph(
            &graph,
            &completed,
            &runner,
            &merger,
            &self.ledger,
            concurrency,
            per_task,
            move |event| {
                // Item notes hold each task's instruction so the graph can be
                // rebuilt after a restart; events go to the goal notes instead.
                let (id, status, note) = match event {
                    TaskEvent::Started(id) => (id, Some(ItemStatus::Active), None),
                    TaskEvent::Finished(id, state) => match state {
                        coordinate::TaskState::Done => {
                            (id, Some(ItemStatus::Done), Some(format!("task {id} done")))
                        },
                        coordinate::TaskState::Failed(reason) => (
                            id,
                            Some(ItemStatus::Failed),
                            Some(format!("task {id} failed: {reason}")),
                        ),
                        coordinate::TaskState::Blocked(reason) => (
                            id,
                            Some(ItemStatus::Blocked),
                            Some(format!("task {id} blocked: {reason}")),
                        ),
                    },
                    TaskEvent::Merged(id, path) => {
                        (id, None, Some(format!("task {id} merged {path}")))
                    },
                    TaskEvent::Conflict(id, text) => (
                        id,
                        Some(ItemStatus::Blocked),
                        Some(format!(
                            "merge conflict in task {id}: {text}; nothing was overwritten"
                        )),
                    ),
                };
                if let (Some(position), Some(status)) = (positions.get(id), status) {
                    let _ = persistence.set_item_status(&goal_id, *position, status, None);
                }
                if let Some(note) = note {
                    let _ = persistence.add_goal_note(&goal_id, "task", &note);
                    push_progress(&progress, &note);
                }
            },
        )
        .await?;
        let after = self.ledger.snapshot();
        let spent = after.consumed.saturating_sub(before.consumed);
        let estimated = after.estimated.saturating_sub(before.estimated);
        self.persistence
            .add_goal_usage(&self.goal_id, spent as i64, estimated as i64)?;

        // Mark tasks the graph never started (blocked by a dependency or the
        // budget) so the checklist explains why they did not run.
        for report in &run.reports {
            if let coordinate::TaskState::Blocked(reason) = &report.state
                && let Some(position) = items
                    .iter()
                    .find(|i| i.title == report.id)
                    .map(|i| i.position)
            {
                self.persistence.set_item_status(
                    &self.goal_id,
                    position,
                    ItemStatus::Blocked,
                    None,
                )?;
                self.note("task", &format!("task {} blocked: {reason}", report.id));
            }
        }
        if self.flags.requested() {
            return self.settle_control();
        }
        if let Some(reason) = run.pause_reason {
            self.set_state(GoalState::Paused, Some(&reason))?;
            return Ok(());
        }
        self.finish().await
    }
}

fn push_progress(progress: &Mutex<VecDeque<String>>, text: &str) {
    let mut queue = progress.lock().expect("goal progress poisoned");
    if queue.len() >= 50 {
        queue.pop_front();
    }
    queue.push_back(format!("[goal] {text}"));
}
/// Frontend-facing owner of the session's goal controller. The REPL and the
/// TUI backend both drive goals through this, so the commands behave the same.
#[derive(Default)]
pub struct GoalManager {
    handle: Option<Arc<GoalHandle>>,
}

/// Cheap, cloneable access to the goal controls that must keep working while
/// the frontend is busy with something else (a streaming user turn).
#[derive(Clone)]
pub struct GoalControl {
    persistence: Persistence,
    session_id: String,
    handle: Option<Arc<GoalHandle>>,
}

impl GoalControl {
    pub async fn clear(&self) -> Result<String> {
        if let Some(handle) = &self.handle {
            let record = handle.clear().await?;
            return Ok(format!(
                "Goal {} cleared; its history is kept.",
                record.goal_id
            ));
        }
        let mut manager = GoalManager::default();
        manager.clear(&self.persistence, &self.session_id).await
    }

    pub fn status(&self) -> Result<String> {
        status(&self.persistence, &self.session_id)
    }

    /// Live panel lines for the session's goal, if it has one.
    pub fn panel(&self) -> Option<Vec<String>> {
        panel_lines(&self.persistence, &self.session_id)
    }

    pub async fn pause(&self, reason: &str) -> Result<String> {
        match &self.handle {
            Some(handle) if !handle.is_finished() => {
                handle.pause(reason).await?;
                Ok(format!(
                    "Goal paused ({reason}). /goal resume continues it."
                ))
            },
            _ => Ok("No goal is running.".to_string()),
        }
    }
}

/// Live panel lines for the session's goal: the active goal, or the latest
/// one when it completed, until it is cleared.
pub fn panel_lines(persistence: &Persistence, session_id: &str) -> Option<Vec<String>> {
    let goal = persistence
        .list_goals(session_id)
        .ok()?
        .into_iter()
        .filter(|goal| goal.state != GoalState::Cleared)
        .max_by_key(|goal| goal.created_at_ms)?;
    snapshot(persistence, &goal.goal_id)
        .ok()
        .flatten()
        .map(|snapshot| snapshot.panel_lines())
}

/// How long a stop waits for the controller to reach a safe point.
const SETTLE: Duration = Duration::from_secs(2);

impl GoalManager {
    pub fn handle(&self) -> Option<&GoalHandle> {
        self.handle.as_deref()
    }

    pub fn control(&self, persistence: &Persistence, session_id: &str) -> GoalControl {
        GoalControl {
            persistence: persistence.clone(),
            session_id: session_id.to_string(),
            handle: self.handle.clone(),
        }
    }

    /// Whether a controller is currently dispatching work.
    pub fn is_running(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    pub fn drain_progress(&self) -> Vec<String> {
        self.handle
            .as_ref()
            .map(|handle| handle.drain_progress())
            .unwrap_or_default()
    }

    /// Start a new goal, replacing whatever goal the session had.
    pub async fn start(
        &mut self,
        setup: GoalSetup,
        objective: &str,
        mode: GoalMode,
        budget: Option<u64>,
        concurrency: Option<usize>,
    ) -> Result<String> {
        let objective = objective.trim();
        if objective.is_empty() {
            anyhow::bail!("a goal needs an objective");
        }
        if setup.plan_mode && mode == GoalMode::Coordinate {
            anyhow::bail!(
                "plan mode is on: /coordinate merges task changes into the project, which plan mode refuses. Run /plan off first."
            );
        }
        let persistence = setup.persistence.clone();
        let session_id = setup.session_id.clone();
        let mut message = String::new();
        if let Some(handle) = self.handle.take() {
            handle.stop("replaced by a new goal").await?;
            handle.settle(SETTLE).await;
        }
        let mut record = GoalRecord::new(
            session_id.clone(),
            objective,
            mode,
            budget.unwrap_or(setup.config.goals.default_budget_tokens) as i64,
        );
        if let Some(prior) = persistence.active_goal(&session_id)? {
            if prior.state.is_working() {
                persistence.set_goal_state(&prior.goal_id, GoalState::Paused, Some("replaced"))?;
            }
            persistence.set_goal_state(&prior.goal_id, GoalState::Cleared, None)?;
            persistence.add_goal_note(
                &prior.goal_id,
                "replaced",
                &format!("replaced by goal {}", record.goal_id),
            )?;
            message.push_str(&format!(
                "Stopped the previous goal ({}) and kept its history.\n",
                prior.objective
            ));
        }
        if mode == GoalMode::Coordinate {
            record.concurrency = Some(
                concurrency
                    .unwrap_or(setup.config.goals.coordinate_concurrency)
                    .max(1) as i64,
            );
        }
        let record = persistence.create_goal(&record)?;
        let plan_note = if setup.plan_mode {
            " Plan mode is on, so the goal can only use read-only tools."
        } else {
            ""
        };
        self.handle = Some(Arc::new(spawn(setup, &record)?));
        message.push_str(&format!(
            "{} {} started with a budget of {} tokens.{plan_note} Use /goal status, /goal pause or /goal clear at any time.",
            match mode {
                GoalMode::Goal => "Goal",
                GoalMode::Coordinate => "Coordinated goal",
            },
            record.goal_id,
            record.budget_total_tokens
        ));
        Ok(message)
    }

    /// Pause the session's goal. Answers immediately even mid-turn.
    pub async fn pause(
        &mut self,
        persistence: &Persistence,
        session_id: &str,
        reason: &str,
    ) -> Result<String> {
        if let Some(handle) = &self.handle
            && !handle.is_finished()
        {
            let record = handle.pause(reason).await?;
            return Ok(format!(
                "Goal paused ({reason}). Nothing new will be dispatched; /goal resume continues it.\n{}",
                describe(persistence, &record.goal_id)?
            ));
        }
        match persistence.active_goal(session_id)? {
            None => Ok("No active goal.".to_string()),
            Some(goal) if goal.state == GoalState::Paused => Ok(format!(
                "The goal is already paused ({}).",
                goal.pause_reason.as_deref().unwrap_or("no reason recorded")
            )),
            Some(goal) => {
                if goal.state.is_working() {
                    persistence.set_goal_state(
                        &goal.goal_id,
                        GoalState::Paused,
                        Some("cleared"),
                    )?;
                }
                persistence.set_goal_state(&goal.goal_id, GoalState::Paused, Some(reason))?;
                Ok(format!("Goal paused ({reason})."))
            },
        }
    }

    /// Pause autonomous work because the user typed an ordinary message.
    /// Returns a notice when something was actually paused.
    pub async fn intervene(&mut self) -> Option<String> {
        let handle = self
            .handle
            .as_ref()
            .filter(|handle| !handle.is_finished())?;
        match handle.pause(USER_INTERVENTION).await {
            Ok(record) => Some(format!(
                "Goal {} paused ({USER_INTERVENTION}). Use /goal resume to continue it.",
                record.goal_id
            )),
            Err(error) => Some(format!("Could not pause the goal: {error:#}")),
        }
    }

    /// Resume a paused goal, optionally raising its total budget.
    pub async fn resume(&mut self, setup: GoalSetup, budget: Option<u64>) -> Result<String> {
        if self.is_running() {
            return Ok("The goal is already running.".to_string());
        }
        let persistence = setup.persistence.clone();
        let Some(goal) = persistence.active_goal(&setup.session_id)? else {
            return Ok("No paused goal to resume. Start one with /goal <objective>.".to_string());
        };
        if goal.state != GoalState::Paused {
            return Ok(format!("The goal is {}, not paused.", goal.state.as_str()));
        }
        if goal.mode == GoalMode::Coordinate && setup.plan_mode {
            anyhow::bail!(
                "plan mode is on: a coordinated goal merges task changes, which plan mode refuses. Run /plan off first."
            );
        }
        if let Some(total) = budget {
            if total as i64 <= goal.budget_total_tokens {
                anyhow::bail!(
                    "the new budget ({total}) must be higher than the current total ({} tokens); consumption is never reset",
                    goal.budget_total_tokens
                );
            }
            persistence.set_goal_budget(&goal.goal_id, total as i64)?;
            persistence.add_goal_note(
                &goal.goal_id,
                "budget",
                &format!(
                    "budget raised from {} to {total} tokens ({} already used)",
                    goal.budget_total_tokens, goal.consumed_tokens
                ),
            )?;
        }
        let goal = persistence
            .get_goal(&goal.goal_id)?
            .context("goal disappeared")?;
        if goal.remaining_tokens() == 0 {
            anyhow::bail!(
                "the goal's budget is exhausted ({} of {} tokens used). Resume with a higher total: /goal resume --budget <tokens>",
                goal.consumed_tokens,
                goal.budget_total_tokens
            );
        }
        let warnings = uncertain_effects(&persistence, &goal.goal_id)?;
        persistence.add_goal_note(&goal.goal_id, "resume", "resumed by the user")?;
        self.handle = Some(Arc::new(spawn(setup, &goal)?));
        let mut message = format!(
            "Goal resumed: {} ({} of {} tokens used).",
            goal.objective, goal.consumed_tokens, goal.budget_total_tokens
        );
        if !warnings.is_empty() {
            message.push_str("\nBefore it was paused:");
            for warning in warnings {
                message.push_str(&format!("\n  - {warning}"));
            }
            message.push_str(
                "\nThe interrupted step is re-checked before any new work, so it is not replayed blindly.",
            );
        }
        Ok(message)
    }

    /// Leave goal mode. The goal and its history stay in the database.
    pub async fn clear(&mut self, persistence: &Persistence, session_id: &str) -> Result<String> {
        if let Some(handle) = self.handle.take() {
            let record = handle.clear().await?;
            handle.settle(SETTLE).await;
            return Ok(format!(
                "Goal {} cleared; its history is kept.",
                record.goal_id
            ));
        }
        let latest = persistence
            .list_goals(session_id)?
            .into_iter()
            .filter(|goal| goal.state != GoalState::Cleared)
            .max_by_key(|goal| goal.created_at_ms);
        match latest {
            Some(goal) => {
                persistence.set_goal_state(&goal.goal_id, GoalState::Cleared, None)?;
                Ok(format!(
                    "Goal {} cleared; its history is kept.",
                    goal.goal_id
                ))
            },
            None => Ok("No goal to clear.".to_string()),
        }
    }

    /// Pause a running controller because the process is going away.
    pub async fn shutdown(&self) {
        if let Some(handle) = &self.handle {
            if !handle.is_finished() {
                let _ = handle.pause(PROCESS_EXITED).await;
            }
            handle.settle(SETTLE).await;
        }
    }

    /// Pause and forget the controller, used when the frontend leaves the
    /// session so the goal never keeps running unobserved.
    pub async fn detach(&mut self, reason: &str) {
        if let Some(handle) = self.handle.take() {
            if !handle.is_finished() {
                let _ = handle.pause(reason).await;
            }
            handle.settle(SETTLE).await;
        }
    }
}

/// `/goal status` text for the session.
pub fn status(persistence: &Persistence, session_id: &str) -> Result<String> {
    if let Some(snapshot) = active_snapshot(persistence, session_id)? {
        return Ok(snapshot.status_text());
    }
    let latest = persistence
        .list_goals(session_id)?
        .into_iter()
        .max_by_key(|goal| goal.created_at_ms);
    match latest {
        Some(goal) => Ok(format!(
            "No active goal. The last goal is {}: {}\n{}",
            goal.state.as_str(),
            goal.objective,
            snapshot(persistence, &goal.goal_id)?
                .map(|snapshot| snapshot.status_text())
                .unwrap_or_default()
        )),
        None => Ok(
            "No goal in this session. Start one with /goal <objective> [--budget <tokens>]."
                .to_string(),
        ),
    }
}

fn describe(persistence: &Persistence, goal_id: &str) -> Result<String> {
    Ok(snapshot(persistence, goal_id)?
        .map(|snapshot| snapshot.headline())
        .unwrap_or_default())
}

/// Notes about work whose effect is unknown because a turn was cut off.
pub fn uncertain_effects(persistence: &Persistence, goal_id: &str) -> Result<Vec<String>> {
    let notes = persistence.goal_notes(goal_id, 50)?;
    let since_resume = notes
        .iter()
        .rposition(|note| note.kind == "resume")
        .map(|index| index + 1)
        .unwrap_or(0);
    Ok(notes[since_resume..]
        .iter()
        .filter(|note| note.kind == "uncertain")
        .map(|note| note.text.clone())
        .collect())
}

/// Pause goals a previous process left mid-flight and describe them for the
/// resume notice. A restored goal is never relaunched on its own.
pub fn restore_after_restart(
    persistence: &Persistence,
    session_id: &str,
) -> Result<Option<String>> {
    let interrupted = persistence.pause_interrupted_goals(session_id, PROCESS_EXITED)?;
    let Some(goal) = persistence.active_goal(session_id)? else {
        return Ok(None);
    };
    if interrupted > 0 {
        persistence.add_goal_note(
            &goal.goal_id,
            "uncertain",
            "The process exited while the goal was working; the last step may be partly done.",
        )?;
    }
    Ok(Some(format!(
        "Goal paused ({}): {} — /goal status to inspect, /goal resume to continue.",
        goal.pause_reason.as_deref().unwrap_or("paused"),
        goal.objective
    )))
}
/// Dispatches coordinated tasks as supervised agent jobs with their own
/// workspaces, and reads back what each one staged.
struct JobTaskRunner {
    jobs: Arc<crate::jobs::JobRuntime>,
    services: Arc<crate::jobs::ParentServices>,
    owned: Arc<Mutex<Vec<JobId>>>,
    flags: Arc<ControlFlags>,
    goal_id: String,
    session_id: String,
    default_agent: String,
    attempt: usize,
    timeout: Duration,
}

#[async_trait::async_trait]
impl TaskRunner for JobTaskRunner {
    async fn run(&self, task: &TaskSpec, allowance: u64) -> Result<TaskOutcome> {
        use spec_ai_supervisor::{AgentTask, BudgetAllowance, JobPayload, JobSubmission, Owner};
        if self.flags.requested() {
            anyhow::bail!(
                "the goal is pausing, so task {} was not dispatched",
                task.id
            );
        }
        if let Some(name) = task.agent.as_deref()
            && self.services.config.a2a.remotes.contains_key(name)
        {
            // The coordinator reserved `allowance` in its shared GoalLedger
            // before invoking this runner; its dispatcher settles this usage.
            let (remote, tokens) =
                crate::a2a::delegate(&self.services, name, &task.instruction, allowance, false)
                    .await?;
            return Ok(TaskOutcome {
                success: remote.status.state == spec_ai_a2a::TaskState::Completed
                    && tokens <= allowance,
                summary: format!(
                    "A2A task {}: {} (estimated usage; remote billing is unverified)",
                    remote.id,
                    remote.text()
                ),
                tokens,
                estimated: true,
                changes: Vec::new(),
            });
        }
        let payload = JobPayload::Agent(AgentTask {
            profile: task
                .agent
                .clone()
                .unwrap_or_else(|| self.default_agent.clone()),
            task: task.instruction.clone(),
            context: vec![format!("This task is part of the goal: {}", self.goal_id)],
            inputs: Vec::new(),
            tools: Vec::new(),
            allow_shell: false,
        });
        let mut submission = JobSubmission::new(
            Owner {
                session_id: self.session_id.clone(),
                run_id: Some(format!("goal-{}", self.goal_id)),
                parent_job: None,
            },
            payload,
        );
        submission.label = Some(task.id.clone());
        submission.limits.budget = Some(BudgetAllowance {
            model_calls: 2,
            tool_calls: 8,
            total_tokens: allowance,
            prompt_bytes: 64_000,
        });
        let context = crate::tools::ToolExecutionContext {
            run_id: Some(format!("goal-{}", self.goal_id)),
            session_id: Some(self.session_id.clone()),
            invocation_key: Some(format!(
                "goal:{}:{}:{}",
                self.goal_id, task.id, self.attempt
            )),
            persistence: Some(self.services.persistence.clone()),
            ..Default::default()
        };
        let submitted = self
            .jobs
            .submit(self.services.clone(), submission, &context)
            .await?;
        let id: JobId = serde_json::from_value(
            submitted
                .get("job")
                .and_then(|job| job.get("id"))
                .cloned()
                .context("the supervisor returned no job id")?,
        )?;
        self.owned
            .lock()
            .expect("goal jobs poisoned")
            .push(id.clone());

        let (records, all_terminal) = self
            .jobs
            .backend
            .wait(&self.session_id, std::slice::from_ref(&id), self.timeout)
            .await?;
        let record = records
            .into_iter()
            .find(|record| record.id == id)
            .context("the supervisor lost the job record")?;
        if !all_terminal {
            return Ok(TaskOutcome {
                success: false,
                summary: format!("task {} did not finish within its time limit", task.id),
                tokens: record.usage.total_tokens,
                estimated: true,
                changes: Vec::new(),
            });
        }
        let success = record.state == JobState::Succeeded;
        let summary = record
            .result
            .as_ref()
            .and_then(|result| result.summary.clone())
            .or_else(|| record.message.clone())
            .unwrap_or_else(|| record.state.as_str().to_string());
        let changes = if success {
            self.staged_changes(&id, &record)?
        } else {
            Vec::new()
        };
        Ok(TaskOutcome {
            success,
            summary,
            tokens: record.usage.total_tokens,
            estimated: true,
            changes,
        })
    }
}

impl JobTaskRunner {
    fn staged_changes(
        &self,
        id: &JobId,
        record: &spec_ai_supervisor::JobRecord,
    ) -> Result<Vec<StagedChange>> {
        let Some(result) = &record.result else {
            return Ok(Vec::new());
        };
        let paths = self.jobs.backend.paths(&self.session_id, id)?;
        let mut changes = Vec::new();
        for entry in &result.artifacts.entries {
            let source = paths.workspace.join(&entry.path);
            let content = match std::fs::read(&source) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("reading staged {}", source.display()));
                },
            };
            changes.push(StagedChange {
                path: entry.path.clone(),
                baseline_hash: entry.base_digest.clone(),
                content,
            });
        }
        Ok(changes)
    }
}

fn next_item(items: &[ChecklistItem]) -> Option<ChecklistItem> {
    items
        .iter()
        .find(|item| item.status == ItemStatus::Active)
        .or_else(|| items.iter().find(|item| item.status == ItemStatus::Pending))
        .cloned()
}

fn turn_usage(output: &AgentOutput, prompt_bytes: usize) -> (u64, bool) {
    if let Some(usage) = &output.token_usage
        && usage.total_tokens > 0
    {
        return (u64::from(usage.total_tokens), false);
    }
    if output.safety.total_tokens > 0 {
        return (output.safety.total_tokens, false);
    }
    (
        estimate_tokens(prompt_bytes + output.response.len()) as u64,
        true,
    )
}

/// Classify a tool result so evidence says what kind of check it was.
fn evidence_from(invocation: &ToolInvocation, item: Option<i64>) -> NewEvidence {
    const EXCERPT: usize = 400;
    let arguments = invocation.arguments.to_string();
    let lowered = format!("{} {}", invocation.name, arguments).to_lowercase();
    let kind = if lowered.contains("test") || lowered.contains("nextest") {
        EvidenceKind::Test
    } else if invocation.name.contains("browser")
        || lowered.contains("screenshot")
        || lowered.contains("page")
    {
        EvidenceKind::PageInspection
    } else if matches!(invocation.name.as_str(), "shell" | "bash" | "process") {
        EvidenceKind::Script
    } else if invocation.name.starts_with("file_")
        || matches!(invocation.name.as_str(), "grep" | "rg" | "search")
    {
        EvidenceKind::Review
    } else {
        EvidenceKind::Other
    };
    let excerpt = invocation
        .output
        .as_deref()
        .or(invocation.error.as_deref())
        .map(|text| {
            let mut excerpt: String = text.chars().take(EXCERPT).collect();
            if text.chars().count() > EXCERPT {
                excerpt.push('…');
            }
            excerpt
        });
    NewEvidence {
        item_position: item,
        kind,
        command: Some(format!(
            "{} {}",
            invocation.name,
            arguments.chars().take(200).collect::<String>()
        )),
        outcome: if invocation.success {
            "success".to_string()
        } else {
            "failure".to_string()
        },
        excerpt,
    }
}

const UNBACKED_CLAIM: &str = "no successful tool result backs this verification";

/// Decide a verification turn. A "verified" claim only counts when at least
/// one tool call of that turn succeeded; what the model says is not evidence.
fn judge(response: &str, successful_tool_results: usize) -> Verdict {
    if !claims_verified(response) {
        return Verdict::Failed(failure_reason(response));
    }
    if successful_tool_results == 0 {
        return Verdict::Failed(UNBACKED_CLAIM.to_string());
    }
    Verdict::Verified
}

fn claims_verified(response: &str) -> bool {
    let upper = response.to_uppercase();
    upper.contains("VERDICT: VERIFIED") || upper.contains("VERDICT:VERIFIED")
}

fn failure_reason(response: &str) -> String {
    let upper = response.to_uppercase();
    if let Some(index) = upper.find("VERDICT: FAILED") {
        let rest = response[index + "VERDICT: FAILED".len()..].trim();
        let line = rest.lines().next().unwrap_or("").trim();
        if !line.is_empty() {
            return line.trim_start_matches([':', '-', ' ']).to_string();
        }
    }
    let tail: String = response.trim().chars().take(200).collect();
    if tail.is_empty() {
        "the verification turn said nothing".to_string()
    } else {
        tail
    }
}

#[derive(Deserialize)]
struct PlannedItem {
    #[serde(alias = "step", alias = "name")]
    title: String,
    #[serde(default, alias = "validation", alias = "validate_command")]
    validate: Option<String>,
}

#[derive(Deserialize)]
struct PlannedChecklist {
    #[serde(alias = "steps", alias = "items", alias = "plan")]
    checklist: Vec<PlannedItem>,
}

/// Parse the planning response into checklist items.
pub fn parse_checklist(text: &str) -> Result<Vec<ChecklistItem>> {
    let json = coordinate::extract_json(text).context("the plan is not JSON")?;
    let plan: PlannedChecklist = serde_json::from_str(&json)
        .with_context(|| format!("the plan is not a checklist object: {json}"))?;
    if plan.checklist.is_empty() {
        anyhow::bail!("the plan contains no steps");
    }
    Ok(plan
        .checklist
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let mut stored = ChecklistItem::new(index as i64, item.title.trim());
            stored.validate_command = item
                .validate
                .map(|command| command.trim().to_string())
                .filter(|command| !command.is_empty());
            stored
        })
        .collect())
}

/// Checklist rows for a coordinated task graph; the task id is the title so
/// the graph can be rebuilt after a restart.
pub fn checklist_from_graph(graph: &TaskGraph) -> Vec<ChecklistItem> {
    graph
        .tasks
        .iter()
        .enumerate()
        .map(|(index, task)| ChecklistItem {
            position: index as i64,
            title: task.id.clone(),
            status: ItemStatus::Pending,
            agent: task.agent.clone(),
            depends_on: (!task.depends_on.is_empty()).then(|| task.depends_on.join(",")),
            validate_command: task.validate.clone(),
            note: Some(task.instruction.clone()),
            updated_at_ms: crate::persistence::sessions::now_ms(),
        })
        .collect()
}

/// Rebuild the task graph that was stored as a checklist.
pub fn graph_from_checklist(items: &[ChecklistItem]) -> Result<TaskGraph> {
    let tasks = items
        .iter()
        .map(|item| TaskSpec {
            id: item.title.clone(),
            agent: item.agent.clone(),
            instruction: item
                .note
                .clone()
                .unwrap_or_else(|| format!("Complete task {}", item.title)),
            depends_on: item
                .depends_on
                .as_deref()
                .map(|deps| {
                    deps.split(',')
                        .map(str::trim)
                        .filter(|dep| !dep.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            validate: item.validate_command.clone(),
        })
        .collect();
    TaskGraph::new(tasks)
}

fn checklist_text(items: &[ChecklistItem]) -> String {
    items
        .iter()
        .map(|item| {
            format!(
                "{} {}{}",
                item.status.symbol(),
                item.title,
                item.validate_command
                    .as_deref()
                    .map(|c| format!(" [validate: {c}]"))
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn plan_prompt(objective: &str) -> String {
    format!(
        "You are the controller of a standing goal and this is the planning step.\n\
         Objective: {objective}\n\n\
         Break the objective into the smallest ordered list of steps that can each be finished and \
         then checked. For every step give a validation command that proves it works when it can be \
         run with the tools you have (tests, a build, a script); leave it out when no command applies.\n\
         Reply with JSON only, no prose:\n\
         {{\"checklist\":[{{\"title\":\"...\",\"validate\":\"cargo test -p crate\"}}]}}"
    )
}

fn coordinate_plan_prompt(objective: &str, agents: &[String]) -> String {
    format!(
        "You are planning a coordinated goal that runs tasks in parallel.\n\
         Objective: {objective}\n\
         Configured agents you may assign: {}\n\n\
         Produce a task dependency graph. Tasks with no dependency between them run at the same \
         time, so keep their file changes apart. Every id must be unique, every dependency must \
         name another task, and the graph must be acyclic.\n\
         Reply with JSON only, no prose:\n\
         {{\"tasks\":[{{\"id\":\"api\",\"agent\":\"backend\",\"instruction\":\"...\",\"depends_on\":[],\"validate\":\"cargo test\"}}]}}",
        if agents.is_empty() {
            "(none configured; leave agent out)".to_string()
        } else {
            agents.join(", ")
        }
    )
}

fn work_prompt(objective: &str, items: &[ChecklistItem], item: &ChecklistItem) -> String {
    format!(
        "You are working on a standing goal, one step at a time.\n\
         Objective: {objective}\n\n\
         Checklist:\n{}\n\n\
         Do this step now, and only this step: {}\n\
         Use your tools to make the change. Do not claim the step is finished unless a tool result \
         shows it; the next turn verifies it{}.",
        checklist_text(items),
        item.title,
        item.validate_command
            .as_deref()
            .map(|command| format!(" by running `{command}`"))
            .unwrap_or_default()
    )
}

fn verify_prompt(
    objective: &str,
    items: &[ChecklistItem],
    item: Option<&ChecklistItem>,
    plan_mode: bool,
) -> String {
    let target = match item {
        Some(item) => format!("the step: {}", item.title),
        None => format!("the whole objective: {objective}"),
    };
    let command = item
        .and_then(|item| item.validate_command.clone())
        .or_else(|| {
            items
                .iter()
                .filter_map(|item| item.validate_command.clone())
                .next()
        });
    let instruction = match &command {
        Some(command) => format!(
            "Run `{command}` with your tools and judge the result. If the command cannot run, say so."
        ),
        None => "Inspect the work with read-only tools and judge what you find.".to_string(),
    };
    let plan_note = if plan_mode {
        "\nPlan mode is on, so only read-only tools are available: if the check needs more than \
         reading, report VERDICT: FAILED and explain that plan mode blocks it."
    } else {
        ""
    };
    format!(
        "You are the evaluator for a standing goal. Verify {target}.\n\n\
         Checklist:\n{}\n\n\
         {instruction}{plan_note}\n\n\
         Cite the tool results you relied on. End your reply with exactly one line:\n\
         VERDICT: VERIFIED\n\
         or\n\
         VERDICT: FAILED <short reason>\n\
         A claim without a tool result behind it is not accepted.",
        checklist_text(items)
    )
}
