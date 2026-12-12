use crate::agent::model::{GenerationConfig, ModelProvider, ModelResponse};
use crate::agent::output::{RunEvent, ToolApprovalRequest};
use crate::agent::safety::{ChildBudget, RunSafetyBudget};
use crate::config::{AgentProfile, AppConfig, ApprovalMode};
use crate::persistence::Persistence;
use crate::policy::{PolicyDecision, PolicyEngine};
use crate::tools::{ToolExecutionContext, ToolRegistry, ToolResult};
use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;
use serde_json::{Value, json};
use spec_ai_supervisor::backend::{
    AuthorityHandler, Finalized, LaunchPlan, LaunchPreparer, ProcessPreparer,
};
use spec_ai_supervisor::graph::JobGraphSubmission;
use spec_ai_supervisor::protocol::LaunchKind;
use spec_ai_supervisor::workspace::{self, JobPaths, StagedManifest, WorkspaceLimits};
use spec_ai_supervisor::{
    BackendConfig, BudgetAllowance, JobBackend, JobId, JobJournal, JobPayload, JobRecord,
    JobResult, JobState, JobSubmission, LocalJobBackend, Owner, ProcessTask, ReasonCode,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;
use tokio::sync::mpsc;

/// Terminal states in which a job did not do its work, so the parent agent must hear about it.
/// Cancellation is excluded because it is always requested by someone.
pub fn is_reportable_failure(state: JobState) -> bool {
    matches!(
        state,
        JobState::Failed | JobState::TimedOut | JobState::Interrupted | JobState::Skipped
    )
}

impl JobRuntime {
    pub fn set_session_working_dir(&self, session_id: &str, cwd: Option<PathBuf>) {
        let mut dirs = self.session_working_dirs.lock().unwrap();
        match cwd {
            Some(dir) => {
                let resolved = dir.canonicalize().unwrap_or(dir);
                dirs.insert(session_id.to_string(), resolved);
            },
            None => {
                dirs.remove(session_id);
            },
        }
    }

    pub fn working_root_for(&self, session_id: &str) -> PathBuf {
        self.session_working_dirs
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| self.working_root.clone())
    }

    /// Failed jobs of `session` that the parent agent has not been told about.
    /// Each failure is returned once.
    pub fn take_unreported_failures(&self, session: &str) -> Vec<JobRecord> {
        let mut reported = self.reported_failures.lock().unwrap();
        self.backend
            .list(session)
            .into_iter()
            .filter(|record| is_reportable_failure(record.state))
            .filter(|record| reported.insert(record.id.clone()))
            .collect()
    }

    /// Whether the session has a failure not yet delivered to the parent.
    pub fn has_unreported_failures(&self, session: &str) -> bool {
        let reported = self.reported_failures.lock().unwrap();
        self.backend
            .list(session)
            .iter()
            .any(|record| is_reportable_failure(record.state) && !reported.contains(&record.id))
    }

    /// Snapshot already-reported failure IDs for `session` so a failed engine
    /// replacement can roll back without consuming pending `JOB_FAILURE` notices.
    pub fn reported_failures_for(&self, session: &str) -> HashSet<JobId> {
        let reported = self.reported_failures.lock().unwrap();
        self.backend
            .list(session)
            .into_iter()
            .filter_map(|record| reported.contains(&record.id).then_some(record.id))
            .collect()
    }

    /// Restore a session's bound tool-registry authority (and optionally its
    /// prior reported-failure snapshot) without marking newly failed jobs as
    /// reported.
    pub fn restore_session_authority(
        &self,
        session: &str,
        services: Option<&ParentServices>,
        prior_reported_failures: Option<&HashSet<JobId>>,
    ) {
        {
            let mut authorities = self.authorities.lock().unwrap();
            match services {
                Some(svc) => {
                    authorities.insert(session.to_string(), Arc::downgrade(&svc.tools));
                },
                None => {
                    authorities.remove(session);
                },
            }
        }
        let Some(prior) = prior_reported_failures else {
            return;
        };
        let mut reported = self.reported_failures.lock().unwrap();
        for record in self.backend.list(session) {
            if prior.contains(&record.id) {
                reported.insert(record.id);
            } else {
                reported.remove(&record.id);
            }
        }
    }

    pub(crate) fn mark_failure_reported(&self, id: &JobId) {
        self.reported_failures.lock().unwrap().insert(id.clone());
    }

    /// Failures already terminal when a session is (re)bound belong to earlier
    /// runs and are not reported again.
    fn mark_existing_failures_reported(&self, session: &str) {
        let mut reported = self.reported_failures.lock().unwrap();
        for record in self.backend.list(session) {
            if is_reportable_failure(record.state) {
                reported.insert(record.id);
            }
        }
    }

    /// Plain-text description of failed jobs, written for the parent model.
    pub fn describe_failures(&self, session: &str, records: &[JobRecord]) -> String {
        const STDERR_LINES: usize = 10;
        let mut text = String::new();
        for record in records {
            text.push_str(&format!(
                "- job {} ({}{}) ended {}, reason {}",
                record.id.as_str(),
                record.kind.as_str(),
                record
                    .label
                    .as_deref()
                    .map(|label| format!(", label {label:?}"))
                    .unwrap_or_default(),
                record.state.as_str(),
                record.reason.as_str(),
            ));
            if let Some(message) = &record.message {
                text.push_str(&format!(": {message}"));
            }
            if let Some(code) = record.exit.as_ref().and_then(|exit| exit.code) {
                text.push_str(&format!(" (exit code {code})"));
            }
            text.push('\n');
            if let Ok(JobPayload::Process(task)) = self.backend.payload(session, &record.id) {
                text.push_str(&format!(
                    "  command: {:?} args {:?}{} cwd {:?} PATH {:?}\n",
                    task.program,
                    task.args,
                    if task.shell { " (shell)" } else { "" },
                    task.cwd.as_deref().unwrap_or("."),
                    task.env.get("PATH"),
                ));
            }
            let cursor = spec_ai_supervisor::output::OutputCursor {
                stdout: record
                    .activity
                    .stdout_bytes
                    .min(record.limits.output_limit_bytes),
                stderr: record
                    .activity
                    .stderr_bytes
                    .min(record.limits.output_limit_bytes)
                    .saturating_sub(4096),
            }
            .encode();
            let Ok(page) = self
                .backend
                .read_output(session, &record.id, Some(&cursor), 4096)
            else {
                continue;
            };
            let lines: Vec<&str> = page.stderr.lines().collect();
            let tail = &lines[lines.len().saturating_sub(STDERR_LINES)..];
            if tail.is_empty() {
                continue;
            }
            text.push_str("  stderr:\n");
            for line in tail {
                text.push_str(&format!("    {line}\n"));
            }
        }
        text.push_str(
            "Environment values are passed literally: $VAR is not expanded and the base PATH \
             is replaced when env.PATH is set. Fix the cause before retrying; do not resubmit \
             the same job unchanged.",
        );
        text
    }
}

/// Authority belonging to a parent agent, shared with jobs it admitted.
pub struct ParentServices {
    pub config: AppConfig,
    pub profile: AgentProfile,
    pub agent_name: String,
    pub session_id: String,
    pub provider: Arc<dyn ModelProvider>,
    pub persistence: Persistence,
    pub effort: RwLock<Option<crate::config::Effort>>,
    pub tools: Arc<ToolRegistry>,
    pub policy: RwLock<Arc<PolicyEngine>>,
    pub approval_override: RwLock<Option<ApprovalMode>>,
    pub approval_sender: RwLock<Option<mpsc::UnboundedSender<ToolApprovalRequest>>>,
    pub event_sender: RwLock<Option<mpsc::UnboundedSender<RunEvent>>>,
}

struct Grant {
    services: Arc<ParentServices>,
    profile: AgentProfile,
    scope: Vec<String>,
    budget: Arc<ChildBudget>,
    staged: Mutex<StagedManifest>,
    sensitive_approved: bool,
    rpc: tokio::sync::Mutex<()>,
}

type GrantKey = (String, String);

/// One session-bound local supervisor, reused when the active agent changes.
pub struct JobRuntime {
    pub backend: LocalJobBackend,
    pub working_root: PathBuf,
    persistence: Persistence,
    grants: Mutex<HashMap<GrantKey, Arc<Grant>>>,
    submissions: tokio::sync::Mutex<()>,
    reported_failures: Mutex<HashSet<JobId>>,
    authorities: Mutex<HashMap<String, Weak<ToolRegistry>>>,
    session_working_dirs: Mutex<HashMap<String, PathBuf>>,
}

impl JobRuntime {
    pub fn new(persistence: Persistence, root: PathBuf) -> Result<Arc<Self>> {
        Self::with_backend_config(
            persistence,
            std::env::current_dir()?,
            BackendConfig::for_current_exe(root)?,
        )
    }

    pub fn with_working_root(
        persistence: Persistence,
        working_root: PathBuf,
        jobs_root: PathBuf,
    ) -> Result<Arc<Self>> {
        Self::with_backend_config(
            persistence,
            working_root,
            BackendConfig::for_current_exe(jobs_root)?,
        )
    }

    pub fn with_backend_config(
        persistence: Persistence,
        working_root: PathBuf,
        config: BackendConfig,
    ) -> Result<Arc<Self>> {
        // Construct the ports before the runtime without an owning reference cycle.
        let slot = Arc::new(Mutex::new(Weak::new()));
        let ports = Arc::new(DeferredPorts(slot.clone()));
        let backend =
            LocalJobBackend::new(config, Arc::new(persistence.clone()), ports.clone(), ports)?;
        let runtime = Arc::new(Self {
            backend,
            working_root: working_root.canonicalize()?,
            persistence,
            grants: Mutex::new(HashMap::new()),
            submissions: tokio::sync::Mutex::new(()),
            reported_failures: Mutex::new(HashSet::new()),
            authorities: Mutex::new(HashMap::new()),
            session_working_dirs: Mutex::new(HashMap::new()),
        });
        *slot.lock().unwrap() = Arc::downgrade(&runtime);
        Ok(runtime)
    }

    pub fn bind(self: &Arc<Self>, services: Arc<ParentServices>) -> Result<()> {
        self.authorities
            .lock()
            .unwrap()
            .insert(services.session_id.clone(), Arc::downgrade(&services.tools));
        self.backend.load_session(&services.session_id)?;
        self.mark_existing_failures_reported(&services.session_id);
        for name in super::JOB_TOOLS {
            services.tools.register(Arc::new(super::JobTool::bound(
                name,
                self.clone(),
                services.clone(),
            )));
        }
        Ok(())
    }

    fn grant(&self, record: &JobRecord) -> Result<Arc<Grant>> {
        let key = (
            record.owner.session_id.clone(),
            record
                .invocation_key
                .clone()
                .context("missing invocation identity")?,
        );
        self.grants
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .context("job authority has been revoked")
    }

    pub fn replace_policy(&self, session: &str, policy: Arc<PolicyEngine>) {
        for grant in self.grants.lock().unwrap().values() {
            if grant.services.session_id == session {
                *grant.services.policy.write().unwrap() = policy.clone();
            }
        }
    }

    fn live(&self, record: &JobRecord) -> Result<JobRecord> {
        let current = self.backend.get(&record.owner.session_id, &record.id)?;
        ensure!(
            matches!(current.state, JobState::Starting | JobState::Running),
            "job authority has been revoked"
        );
        Ok(current)
    }

    fn allowed(services: &ParentServices, profile: &AgentProfile, name: &str) -> bool {
        services.profile.is_tool_allowed(name)
            && profile.is_tool_allowed(name)
            && matches!(
                services
                    .policy
                    .read()
                    .unwrap()
                    .check(&services.agent_name, "tool_call", name),
                PolicyDecision::Allow
            )
    }

    async fn approve(
        &self,
        services: &ParentServices,
        record: Option<&JobRecord>,
        name: &str,
        args: &Value,
        human_only: bool,
        budget: Option<&ChildBudget>,
    ) -> Result<bool> {
        if services.tools.check_plan_mode(name, args).is_err() {
            return Ok(false);
        }
        let mode = if human_only {
            ApprovalMode::Ask
        } else {
            services
                .approval_override
                .read()
                .unwrap()
                .unwrap_or_else(|| services.config.approval.mode_for_tool(name))
        };
        let run_id = record
            .map(|r| r.id.to_string())
            .unwrap_or_else(|| services.session_id.clone());
        if let Some(sender) = services.event_sender.read().unwrap().as_ref() {
            let _ = sender.send(RunEvent::ApprovalRequested {
                run_id: run_id.clone(),
                tool_name: name.into(),
                arguments: args.clone(),
                mode: mode.as_str().into(),
            });
        }
        let approved = match mode {
            ApprovalMode::Allow | ApprovalMode::AllowAll => true,
            ApprovalMode::Deny => false,
            ApprovalMode::Ask => {
                let sender = services.approval_sender.read().unwrap().clone();
                let Some(sender) = sender else {
                    return Ok(false);
                };
                let (response, decision) = tokio::sync::oneshot::channel();
                if let Some(record) = record {
                    self.backend
                        .set_activity(&record.id, Some("approval".into()), Some(1));
                }
                let sent = sender
                    .send(ToolApprovalRequest {
                        tool_name: name.into(),
                        description: format!(
                            "Job {} / agent {}: {}",
                            run_id, services.agent_name, name
                        ),
                        arguments: args.clone(),
                        cacheable: !human_only,
                        response,
                    })
                    .is_ok();
                let accepted = sent
                    && tokio::time::timeout(Duration::from_secs(120), decision)
                        .await
                        .is_ok_and(|r| r.unwrap_or(false));
                if let Some(record) = record {
                    self.backend
                        .set_activity(&record.id, Some("working".into()), Some(0));
                    accepted && self.live(record).is_ok()
                } else {
                    accepted
                }
            },
            ApprovalMode::Auto => {
                let Some(budget) = budget else {
                    return Ok(false);
                };
                let prompt = format!(
                    "Approve this scoped tool call? Return only JSON with approve (boolean). Tool: {name}\nArguments: {args}"
                );
                let response = Self::model(
                    services,
                    budget,
                    &prompt,
                    GenerationConfig {
                        max_tokens: Some(128),
                        temperature: Some(0.0),
                        ..Default::default()
                    },
                    Some(&run_id),
                    crate::persistence::usage::UsagePurpose::AutoApproval,
                )
                .await?;
                response.tool_calls.as_ref().is_none_or(Vec::is_empty)
                    && serde_json::from_str::<Value>(&response.content)
                        .ok()
                        .and_then(|v| v["approve"].as_bool())
                        .unwrap_or(false)
            },
        };
        if let Some(sender) = services.event_sender.read().unwrap().as_ref() {
            let _ = sender.send(RunEvent::ApprovalDecision {
                run_id,
                tool_name: name.into(),
                approved,
                reason: if approved {
                    "approved"
                } else {
                    "denied or disconnected"
                }
                .into(),
                mode: mode.as_str().into(),
            });
        }
        Ok(approved)
    }

    async fn model(
        services: &ParentServices,
        budget: &ChildBudget,
        prompt: &str,
        config: GenerationConfig,
        run_id: Option<&str>,
        purpose: crate::persistence::usage::UsagePurpose,
    ) -> Result<ModelResponse> {
        let mut config = budget_config(config, &services.config);
        config.effort = *services.effort.read().unwrap();
        let estimate = budget.model_call(prompt, &config)?;
        let response = crate::agent::usage::generate(
            &services.persistence,
            &services.session_id,
            run_id,
            services.provider.as_ref(),
            purpose,
            prompt,
            &config,
        )
        .await?;
        budget.reconcile_tokens(estimate, response.usage.as_ref())?;
        Ok(response)
    }

    async fn prepare_grant(
        &self,
        services: Arc<ParentServices>,
        sub: &mut JobSubmission,
        context: &ToolExecutionContext,
    ) -> Result<Option<Arc<Grant>>> {
        sub.owner = Owner {
            session_id: services.session_id.clone(),
            run_id: context.run_id.clone(),
            parent_job: None,
        };
        if sub.working_root.is_none() {
            sub.working_root = Some(self.working_root_for(&services.session_id));
        }
        let tool = match sub.payload {
            JobPayload::Agent(_) => "spawn_agent",
            JobPayload::Process(_) => "start_process",
        };
        services
            .tools
            .check_plan_mode(tool, &Value::Null)
            .map_err(|reason| anyhow!(reason))?;
        ensure!(
            Self::allowed(&services, &services.profile, tool),
            "job submission exceeds parent tool authority"
        );
        ensure!(
            services
                .approval_override
                .read()
                .unwrap()
                .unwrap_or_else(|| services.config.approval.mode_for_tool(tool))
                != ApprovalMode::Deny,
            "job submission denied by approval configuration"
        );
        if let JobPayload::Process(_) = &sub.payload {
            return Ok(None);
        }
        let JobPayload::Agent(task) = &sub.payload else {
            unreachable!()
        };
        let profile = services
            .config
            .agents
            .get(&task.profile)
            .cloned()
            .or_else(|| (task.profile == services.agent_name).then(|| services.profile.clone()))
            .context("unknown agent profile")?;
        ensure!(
            !profile.neocortex_enabled
                && profile.cortex_mode != crate::config::agent::CortexMode::Standalone
                && profile.unified_cortex.is_none(),
            "only LLM worker profiles are supported"
        );
        // Profile model overrides cannot silently become a different worker engine/model.
        ensure!(
            profile
                .model_provider
                .as_ref()
                .is_none_or(|p| p == &services.config.model.provider)
                && profile
                    .model_name
                    .as_ref()
                    .is_none_or(|m| Some(m) == services.config.model.model_name.as_ref()),
            "worker model overrides need a registered parent provider"
        );
        let mut scope = Vec::new();
        for name in &task.tools {
            ensure!(
                supported_tool(name)
                    && services.tools.has(name)
                    && Self::allowed(&services, &profile, name),
                "tool '{name}' is outside parent/worker authority or has no scoped adapter"
            );
            ensure!(
                !matches!(name.as_str(), "bash" | "shell") || task.allow_shell,
                "shell requires explicit allow_shell capability"
            );
            scope.push(name.clone());
        }
        let sensitive = task.inputs.iter().any(|i| i.sensitive);
        let sensitive_approved = sensitive
            && self
                .approve(
                    &services,
                    None,
                    "spawn_agent",
                    &serde_json::to_value(task)?,
                    true,
                    None,
                )
                .await?;
        ensure!(
            !sensitive || sensitive_approved,
            "sensitive inputs require human approval"
        );
        let allowance = sub.limits.budget.unwrap_or(BudgetAllowance {
            model_calls: 2,
            tool_calls: 4,
            total_tokens: 16_000,
            prompt_bytes: 32_000,
        });
        sub.limits.budget = Some(allowance);
        let budget = Arc::new(
            context
                .safety
                .as_ref()
                .context("spawn_agent requires a parent run safety budget")?
                .reserve_child(allowance)
                .map_err(|e| anyhow!(e.message))?,
        );
        Ok(Some(Arc::new(Grant {
            services,
            profile,
            scope,
            budget,
            staged: Mutex::new(Default::default()),
            sensitive_approved,
            rpc: tokio::sync::Mutex::new(()),
        })))
    }

    /// Admits a submission with parent-owned identity, scope and reservations.
    pub async fn submit(
        &self,
        services: Arc<ParentServices>,
        mut sub: JobSubmission,
        context: &ToolExecutionContext,
    ) -> Result<Value> {
        ensure!(
            context.delegation_depth == 0,
            "children cannot spawn/delegate"
        );
        let _serial = self.submissions.lock().await;
        sub.owner = Owner {
            session_id: services.session_id.clone(),
            run_id: context.run_id.clone(),
            parent_job: None,
        };
        sub.invocation_key = Some(
            context
                .invocation_key
                .clone()
                .or(sub.invocation_key.clone())
                .context("submission requires invocation identity")?,
        );
        // Normalize default limits before asking the backend to detect replay.
        if matches!(sub.payload, JobPayload::Agent(_)) && sub.limits.budget.is_none() {
            sub.limits.budget = Some(BudgetAllowance {
                model_calls: 2,
                tool_calls: 4,
                total_tokens: 16_000,
                prompt_bytes: 32_000,
            });
        }
        if let Some(existing) = self
            .backend
            .list(&services.session_id)
            .into_iter()
            .find(|r| r.invocation_key == sub.invocation_key)
        {
            if sub.working_root.is_none() {
                sub.working_root = existing.working_root;
            }
            let out = self.backend.submit(sub).await?;
            return Ok(json!({"job":out.record,"existing":out.existing}));
        }
        if sub.working_root.is_none() {
            sub.working_root = Some(self.working_root_for(&services.session_id));
        }
        let grant = self
            .prepare_grant(services.clone(), &mut sub, context)
            .await?;
        let key = (
            services.session_id.clone(),
            sub.invocation_key.clone().unwrap(),
        );
        if let Some(grant) = grant {
            self.grants.lock().unwrap().insert(key.clone(), grant);
        }
        match self.backend.submit(sub).await {
            Ok(out) => {
                if out.record.is_terminal() {
                    self.grants.lock().unwrap().remove(&key);
                }
                Ok(json!({"job":out.record,"existing":out.existing}))
            },
            Err(e) => {
                self.grants.lock().unwrap().remove(&key);
                Err(e.into())
            },
        }
    }

    pub async fn submit_graph(
        &self,
        services: Arc<ParentServices>,
        mut graph: JobGraphSubmission,
        context: &ToolExecutionContext,
    ) -> Result<Value> {
        ensure!(
            context.delegation_depth == 0,
            "children cannot spawn/delegate"
        );
        services
            .tools
            .check_plan_mode("submit_job_graph", &Value::Null)
            .map_err(|reason| anyhow!(reason))?;
        spec_ai_supervisor::graph::topological_order(&graph, 128)?;
        let identity = context
            .invocation_key
            .as_ref()
            .context("graph requires invocation identity")?;
        let _serial = self.submissions.lock().await;
        let mut keys = Vec::new();
        let preparation = self
            .prepare_graph(&services, &mut graph, context, identity, &mut keys)
            .await;
        if let Err(e) = preparation {
            for key in keys {
                self.grants.lock().unwrap().remove(&key);
            }
            return Err(e);
        }
        match self.backend.submit_graph(graph).await {
            Ok(out) => {
                for (_, outcome) in &out {
                    if !outcome.record.is_terminal() {
                        continue;
                    }
                    if let Some(key) = &outcome.record.invocation_key {
                        self.grants
                            .lock()
                            .unwrap()
                            .remove(&(services.session_id.clone(), key.clone()));
                    }
                }
                Ok(Value::Array(
                    out.into_iter()
                        .map(|(key, o)| json!({"key":key,"job":o.record,"existing":o.existing}))
                        .collect(),
                ))
            },
            Err(e) => {
                for key in keys {
                    self.grants.lock().unwrap().remove(&key);
                }
                Err(e.into())
            },
        }
    }

    async fn prepare_graph(
        &self,
        services: &Arc<ParentServices>,
        graph: &mut JobGraphSubmission,
        context: &ToolExecutionContext,
        identity: &str,
        keys: &mut Vec<(String, String)>,
    ) -> Result<()> {
        let existing_jobs = self.backend.list(&services.session_id);
        for node in &mut graph.nodes {
            node.submission.invocation_key = Some(format!("{identity}:{}", node.key));
            node.submission.owner = Owner {
                session_id: services.session_id.clone(),
                run_id: context.run_id.clone(),
                parent_job: None,
            };
            if let Some(existing) = existing_jobs
                .iter()
                .find(|r| r.invocation_key == node.submission.invocation_key)
            {
                if node.submission.working_root.is_none() {
                    node.submission.working_root = existing.working_root.clone();
                }
                if matches!(node.submission.payload, JobPayload::Agent(_))
                    && node.submission.limits.budget.is_none()
                {
                    node.submission.limits.budget = Some(BudgetAllowance {
                        model_calls: 2,
                        tool_calls: 4,
                        total_tokens: 16_000,
                        prompt_bytes: 32_000,
                    });
                }
                continue;
            }
            if node.submission.working_root.is_none() {
                node.submission.working_root = Some(self.working_root_for(&services.session_id));
            }
            let tool = match node.submission.payload {
                JobPayload::Agent(_) => "spawn_agent",
                JobPayload::Process(_) => "start_process",
            };
            ensure!(
                self.approve(
                    services,
                    None,
                    tool,
                    &serde_json::to_value(&node.submission.payload)?,
                    false,
                    None
                )
                .await?,
                "graph node approval denied"
            );
            if let Some(grant) = self
                .prepare_grant(services.clone(), &mut node.submission, context)
                .await?
            {
                let key = (
                    services.session_id.clone(),
                    node.submission.invocation_key.clone().unwrap(),
                );
                self.grants.lock().unwrap().insert(key.clone(), grant);
                keys.push(key);
            }
        }
        Ok(())
    }

    pub async fn apply(
        &self,
        services: &ParentServices,
        id: &JobId,
        path: &str,
        force: bool,
    ) -> Result<Value> {
        let record = self.backend.get(&services.session_id, id)?;
        ensure!(
            record.is_terminal() && record.cleanup_complete,
            "artifacts require terminal job cleanup"
        );
        let result = record.result.as_ref().context("job has no artifacts")?;
        let entry = result
            .artifacts
            .entries
            .iter()
            .find(|e| e.path == path)
            .context("artifact is not in the manifest")?;
        ensure!(
            Self::allowed(services, &services.profile, "file_write"),
            "file_write is not allowed by parent policy"
        );
        let args = json!({"job_id":id,"artifact":entry,"force":force});
        ensure!(
            self.approve(services, None, "file_write", &args, force, None)
                .await?,
            "artifact application denied"
        );
        let paths = self.backend.paths(&services.session_id, id)?;
        let target_root = record
            .working_root
            .clone()
            .unwrap_or_else(|| self.working_root.clone());
        let outcome = workspace::apply_artifact(&paths.workspace, entry, &target_root, force)?;
        Ok(json!({"path":outcome.path,"action":outcome.action,"bytes":outcome.bytes}))
    }

    async fn rpc(&self, record: &JobRecord, request: Value) -> Result<Value> {
        let current = self.live(record)?;
        // Persistence failure revokes consequential authority before dispatch.
        self.persistence.snapshot(&current)?;
        let grant = self.grant(record)?;
        let _serial = grant.rpc.lock().await;
        self.live(record)?;
        match request["op"].as_str() {
            Some("model") => {
                self.backend
                    .set_activity(&record.id, Some("model".into()), None);
                let prompt = request["prompt"].as_str().context("missing prompt")?;
                let config: GenerationConfig = serde_json::from_value(request["config"].clone())?;
                let response = Self::model(
                    &grant.services,
                    &grant.budget,
                    prompt,
                    config,
                    record.owner.run_id.as_deref(),
                    crate::persistence::usage::UsagePurpose::Delegated,
                )
                .await?;
                Ok(serde_json::to_value(response)?)
            },
            Some("tool") => {
                let name = request["name"].as_str().context("missing tool name")?;
                let mut args = request["args"].clone();
                ensure!(
                    grant.scope.iter().any(|s| s == name)
                        && supported_tool(name)
                        && Self::allowed(&grant.services, &grant.profile, name),
                    "tool '{name}' is outside current job authority"
                );
                ensure!(
                    self.approve(
                        &grant.services,
                        Some(record),
                        name,
                        &args,
                        false,
                        Some(&grant.budget)
                    )
                    .await?,
                    "tool call denied"
                );
                self.live(record)?;
                ensure!(
                    Self::allowed(&grant.services, &grant.profile, name),
                    "policy changed while awaiting approval"
                );
                grant.budget.tool_call()?;
                self.backend
                    .set_activity(&record.id, Some(format!("tool:{name}")), None);
                let paths = self.backend.paths(&record.owner.session_id, &record.id)?;
                let result = if matches!(name, "shell" | "bash") {
                    let command = args["command"].as_str().context("shell requires command")?;
                    let mut sub = JobSubmission::new(
                        Owner {
                            session_id: record.owner.session_id.clone(),
                            run_id: record.owner.run_id.clone(),
                            parent_job: Some(record.id.clone()),
                        },
                        JobPayload::Process(ProcessTask {
                            program: command.into(),
                            args: vec![],
                            shell: true,
                            cwd: Some(paths.workspace.to_string_lossy().into_owned()),
                            env: Default::default(),
                        }),
                    );
                    sub.invocation_key = Some(format!(
                        "{}:{}",
                        record.id,
                        request["invocation_key"]
                            .as_str()
                            .context("tool requires invocation identity")?
                    ));
                    sub.limits.timeout_ms = Some(
                        args["timeout_ms"]
                            .as_u64()
                            .unwrap_or(30_000)
                            .min(record.limits.timeout_ms.unwrap_or(300_000)),
                    );
                    let out = self.backend.submit(sub).await?;
                    let (records, done) = self
                        .backend
                        .wait(
                            &record.owner.session_id,
                            std::slice::from_ref(&out.record.id),
                            Duration::from_secs(360),
                        )
                        .await?;
                    ensure!(done, "managed shell wait timed out");
                    let page = self.backend.read_output(
                        &record.owner.session_id,
                        &out.record.id,
                        None,
                        64_000,
                    )?;
                    let mut result = ToolResult::success(serde_json::to_string(&page)?);
                    result.success = records[0].state == JobState::Succeeded;
                    if !result.success {
                        result.error =
                            Some(format!("managed command ended: {:?}", records[0].state));
                    }
                    result
                } else if name == "generate_code" {
                    let prompt = args["prompt"]
                        .as_str()
                        .context("generate_code requires prompt")?;
                    ToolResult::success(
                        Self::model(
                            &grant.services,
                            &grant.budget,
                            prompt,
                            GenerationConfig::default(),
                            record.owner.run_id.as_deref(),
                            crate::persistence::usage::UsagePurpose::Code,
                        )
                        .await?
                        .content,
                    )
                } else {
                    if matches!(
                        name,
                        "file_read" | "file_write" | "file_edit" | "file_extract"
                    ) {
                        let path = args["path"].as_str().context("file tool requires path")?;
                        args["path"] = Value::String(
                            scoped_path(&paths.workspace, path)?
                                .to_string_lossy()
                                .into_owned(),
                        );
                    }
                    grant
                        .services
                        .tools
                        .execute_with_context(
                            name,
                            args.clone(),
                            ToolExecutionContext {
                                delegation_depth: 1,
                                session_id: Some(format!("job:{}", record.id)),
                                file_root: Some(paths.workspace.clone()),
                                ..Default::default()
                            },
                        )
                        .await?
                };
                self.persistence.log_tool(
                    &format!("job:{}", record.id),
                    &grant.services.agent_name,
                    &record.id.to_string(),
                    name,
                    &args,
                    &serde_json::to_value(&result)?,
                    result.success,
                    result.error.as_deref(),
                )?;
                Ok(serde_json::to_value(result)?)
            },
            _ => Err(anyhow!("unsupported worker RPC")),
        }
    }
}

fn budget_config(mut config: GenerationConfig, app: &AppConfig) -> GenerationConfig {
    config.max_tokens = Some(
        config
            .max_tokens
            .unwrap_or(2048)
            .min(app.safety.max_output_tokens_per_call),
    );
    config
}

fn supported_tool(name: &str) -> bool {
    matches!(
        name,
        "echo"
            | "calculator"
            | "file_read"
            | "file_write"
            | "file_edit"
            | "file_extract"
            | "shell"
            | "bash"
            | "generate_code"
    )
}

/// Resolve filesystem-tool paths without changing the parent's process-wide cwd.
fn scoped_path(root: &Path, path: &str) -> Result<PathBuf> {
    let rel = workspace::validate_relative(path)?;
    let root = root.canonicalize()?;
    let target = root.join(rel);
    let mut ancestor = target.as_path();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                ensure!(
                    ancestor.canonicalize()?.starts_with(&root),
                    "path escapes worker workspace"
                );
                break;
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().context("invalid workspace path")?;
            },
            Err(e) => return Err(e.into()),
        }
    }
    Ok(target)
}

// The indirection is initialized once, before any submission.
struct DeferredPorts(Arc<Mutex<Weak<JobRuntime>>>);
impl DeferredPorts {
    fn runtime(&self) -> Result<Arc<JobRuntime>> {
        self.0
            .lock()
            .unwrap()
            .upgrade()
            .context("parent runtime ended")
    }
}

#[async_trait]
impl LaunchPreparer for DeferredPorts {
    async fn prepare(
        &self,
        record: &JobRecord,
        payload: &JobPayload,
        paths: &JobPaths,
    ) -> std::result::Result<LaunchPlan, String> {
        let result: Result<LaunchPlan> = async {
            let runtime = self.runtime()?;
            let authority = runtime.authorities.lock().unwrap().get(&record.owner.session_id).and_then(Weak::upgrade).context("job authority has ended")?;
            let tool = match payload { JobPayload::Process(_) => "start_process", JobPayload::Agent(_) => "spawn_agent" };
            authority.check_plan_mode(tool, &Value::Null).map_err(|reason| anyhow!(reason))?;
            let job_root = record
                .working_root
                .clone()
                .unwrap_or_else(|| runtime.working_root.clone());
            match payload {
                JobPayload::Process(task) => ProcessPreparer { working_root: job_root }.plan(task).map_err(|e| anyhow!(e)),
                JobPayload::Agent(task) => {
                    let grant = runtime.grant(record)?;
                    let manifest = workspace::stage_inputs(&job_root, &task.inputs, &paths.workspace, WorkspaceLimits::default(), grant.sensitive_approved)?;
                    let file = spec_ai_supervisor::output::create_private_file(&paths.dir.join("inputs.json"))?;
                    serde_json::to_writer(file, &manifest)?;
                    *grant.staged.lock().unwrap() = manifest;
                    let mut profile = AgentProfile {
                        prompt: grant.profile.prompt.clone(), style: grant.profile.style.clone(),
                        temperature: grant.profile.temperature, allowed_tools: Some(grant.scope.clone()),
                        memory_k: 0, cortex_mode: crate::config::agent::CortexMode::Off,
                        ..Default::default()
                    };
                    profile.enable_graph = false;
                    let mut safety = grant.services.config.safety.clone();
                    safety.enabled = true;
                    safety.max_model_calls_per_run = grant.budget.allowance.model_calls as usize;
                    safety.max_tool_calls_per_run = grant.budget.allowance.tool_calls as usize;
                    safety.max_total_tokens_per_run = grant.budget.allowance.total_tokens;
                    safety.max_prompt_bytes_per_run = grant.budget.allowance.prompt_bytes as usize;
                    let tools: Vec<_> = grant.scope.iter().filter_map(|name| grant.services.tools.get(name).map(|t| json!({"name":name,"description":t.description(),"parameters":t.parameters()}))).collect();
                    Ok(LaunchPlan { kind: LaunchKind::Worker { init: json!({"profile":profile,"task":task.task,"context":task.context,"safety":safety,"tools":tools}) },
                        cwd: paths.workspace.clone(), env: spec_ai_supervisor::allowlisted_env() })
                }
            }
        }.await;
        result.map_err(|e| e.to_string())
    }
}

#[async_trait]
impl AuthorityHandler for DeferredPorts {
    async fn handle_request(&self, record: &JobRecord, request: Value) -> Value {
        let result: Result<Value> = async {
            let runtime = self.runtime()?;
            let mut notices = runtime.backend.subscribe();
            tokio::select! {
                result = runtime.rpc(record, request) => result,
                _ = async {
                    loop {
                        if runtime.live(record).is_err() { break; }
                        match notices.recv().await {
                            Ok(n) if n.job_id == record.id && matches!(n.state, JobState::Cancelling) || n.state.is_terminal() && n.job_id == record.id => break,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            _ => {}
                        }
                    }
                } => Err(anyhow!("job authority revoked")),
            }
        }.await;
        match result {
            Ok(value) => json!({"ok":value}),
            Err(e) => json!({"error":e.to_string()}),
        }
    }

    async fn finalize(
        &self,
        record: &JobRecord,
        worker_result: Option<Value>,
        paths: &JobPaths,
    ) -> Finalized {
        let Ok(runtime) = self.runtime() else {
            return Finalized::default();
        };
        let Ok(grant) = runtime.grant(record) else {
            return Finalized::default();
        };
        let staged = grant.staged.lock().unwrap().clone();
        let artifacts = match workspace::collect_artifacts(
            &paths.workspace,
            &staged.files,
            WorkspaceLimits::default(),
        ) {
            Ok(m) => m,
            Err(_) => spec_ai_supervisor::ArtifactManifest {
                truncated: true,
                ..Default::default()
            },
        };
        let summary = worker_result
            .as_ref()
            .and_then(|r| r["summary"].as_str())
            .map(|s| s.chars().take(32_000).collect());
        Finalized {
            result: Some(JobResult { summary, artifacts }),
            usage: Some(grant.budget.usage()),
        }
    }

    async fn job_terminal(&self, record: &JobRecord) {
        if let Ok(runtime) = self.runtime() {
            if let Some(key) = &record.invocation_key {
                runtime
                    .grants
                    .lock()
                    .unwrap()
                    .remove(&(record.owner.session_id.clone(), key.clone()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::providers::mock::MockProvider;
    use crate::policy::{PolicyEffect, PolicyRule};

    fn test_runtime_and_services(dir: &Path) -> (Arc<JobRuntime>, Arc<ParentServices>) {
        let root = dir.join("root");
        let jobs = dir.join("jobs");
        std::fs::create_dir_all(&root).unwrap();
        let persistence = Persistence::new(dir.join("jobs.duckdb")).unwrap();
        let runtime = JobRuntime::with_working_root(persistence.clone(), root, jobs).unwrap();
        let mut policy = PolicyEngine::new();
        policy.add_rule(PolicyRule {
            agent: "*".into(),
            action: "tool_call".into(),
            resource: "*".into(),
            effect: PolicyEffect::Allow,
        });
        let services = Arc::new(ParentServices {
            config: AppConfig::default(),
            profile: AgentProfile::default(),
            agent_name: "default".into(),
            session_id: "s1".into(),
            provider: Arc::new(MockProvider::new("ok")),
            persistence,
            effort: RwLock::new(None),
            tools: Arc::new(ToolRegistry::with_builtin_tools(None, None, None, vec![])),
            policy: RwLock::new(Arc::new(policy)),
            approval_override: RwLock::new(Some(ApprovalMode::AllowAll)),
            approval_sender: RwLock::new(None),
            event_sender: RwLock::new(None),
        });
        runtime.bind(services.clone()).unwrap();
        (runtime, services)
    }

    #[tokio::test]
    async fn test_restore_session_authority_preserves_pending_failures() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, services) = test_runtime_and_services(dir.path());
        let prior_reported = runtime.reported_failures_for("s1");

        // Inject a terminal failure that occurs before/during replacement setup.
        let failed: JobRecord = serde_json::from_value(json!({
            "id": "job_pending_fail",
            "owner": {"session_id": "s1"},
            "kind": "process",
            "state": "failed",
            "revision": 1,
            "reason": "non_zero_exit",
            "created_at_ms": 1,
            "updated_at_ms": 2,
            "required": true,
            "limits": {},
            "payload_digest": "digest"
        }))
        .unwrap();
        runtime.persistence.snapshot(&failed).unwrap();
        runtime.backend.load_session("s1").unwrap();
        assert!(runtime.has_unreported_failures("s1"));

        // Candidate replacement bind marks existing failures reported...
        let candidate_services = Arc::new(ParentServices {
            config: services.config.clone(),
            profile: services.profile.clone(),
            agent_name: services.agent_name.clone(),
            session_id: "s1".into(),
            provider: services.provider.clone(),
            persistence: services.persistence.clone(),
            effort: RwLock::new(None),
            tools: Arc::new(ToolRegistry::new()),
            policy: RwLock::new(services.policy.read().unwrap().clone()),
            approval_override: RwLock::new(Some(ApprovalMode::AllowAll)),
            approval_sender: RwLock::new(None),
            event_sender: RwLock::new(None),
        });
        runtime.bind(candidate_services).unwrap();
        assert!(!runtime.has_unreported_failures("s1"));

        // ...and rollback restores both prior authority and pending failure reporting.
        runtime.restore_session_authority("s1", Some(&services), Some(&prior_reported));
        assert!(runtime.has_unreported_failures("s1"));
        runtime.backend.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn test_legacy_record_without_working_root_applies_to_runtime_root() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, services) = test_runtime_and_services(dir.path());
        let override_dir = dir.path().join("override");
        std::fs::create_dir_all(&override_dir).unwrap();
        runtime.set_session_working_dir("s1", Some(override_dir.clone()));

        let id = JobId::new("job_legacy_apply");
        let artifact_bytes = b"legacy-content";
        let digest = blake3::hash(artifact_bytes).to_hex().to_string();
        let legacy: JobRecord = serde_json::from_value(json!({
            "id": id,
            "owner": {"session_id": "s1"},
            "kind": "agent",
            "state": "succeeded",
            "revision": 2,
            "reason": "completed",
            "created_at_ms": 1,
            "updated_at_ms": 2,
            "finished_at_ms": 2,
            "cleanup_complete": true,
            "required": true,
            "limits": {},
            "payload_digest": "legacy",
            "result": {
                "summary": "done",
                "artifacts": {
                    "entries": [{
                        "path": "out.txt",
                        "change": "added",
                        "size": artifact_bytes.len(),
                        "digest": digest
                    }],
                    "total_bytes": artifact_bytes.len(),
                    "truncated": false
                }
            }
        }))
        .unwrap();
        assert!(legacy.working_root.is_none());
        runtime.persistence.snapshot(&legacy).unwrap();
        runtime.backend.load_session("s1").unwrap();
        let paths = runtime.backend.paths("s1", &id).unwrap();
        std::fs::create_dir_all(&paths.workspace).unwrap();
        std::fs::write(paths.workspace.join("out.txt"), artifact_bytes).unwrap();

        runtime
            .apply(&services, &id, "out.txt", false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(runtime.working_root.join("out.txt")).unwrap(),
            artifact_bytes
        );
        assert!(!override_dir.join("out.txt").exists());
        runtime.backend.shutdown(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn test_submit_retains_root_on_omitted_retry_and_rejects_conflicting_root() {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, services) = test_runtime_and_services(dir.path());
        let root_a = dir.path().join("root-a");
        let root_b = dir.path().join("root-b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let root_a = root_a.canonicalize().unwrap();
        let root_b = root_b.canonicalize().unwrap();
        runtime.set_session_working_dir("s1", Some(root_a.clone()));

        let base_sub = || {
            JobSubmission::new(
                Owner {
                    session_id: "s1".into(),
                    run_id: None,
                    parent_job: None,
                },
                JobPayload::Process(ProcessTask {
                    program: "/usr/bin/true".into(),
                    args: vec![],
                    shell: false,
                    cwd: None,
                    env: Default::default(),
                }),
            )
        };
        let ctx = ToolExecutionContext {
            invocation_key: Some("k-root".into()),
            ..Default::default()
        };

        let first = runtime
            .submit(services.clone(), base_sub(), &ctx)
            .await
            .unwrap();
        assert_eq!(first["existing"], false);
        let first_id = first["job"]["id"].as_str().unwrap().to_string();

        // Even after changing the session override, a retry that omits working_root
        // retains the original captured root and replays cleanly.
        runtime.set_session_working_dir("s1", Some(root_b.clone()));
        let replay = runtime
            .submit(services.clone(), base_sub(), &ctx)
            .await
            .unwrap();
        assert_eq!(replay["existing"], true);
        assert_eq!(replay["job"]["id"], first_id);

        // An explicit conflicting working_root fails with IdempotencyConflict.
        let mut conflicting = base_sub();
        conflicting.working_root = Some(root_b);
        let err = runtime
            .submit(services, conflicting, &ctx)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("invocation key") || err.to_string().contains("k-root"),
            "unexpected error: {err:#}"
        );
        runtime.backend.shutdown(Duration::from_secs(2)).await;
    }
}
