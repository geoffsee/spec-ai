//! ACP protocol v1 server implementation backed by Spec-AI's `AgentEngine`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use agent_client_protocol::v1::{ConnectionTo, Responder, schema as v1};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo, Error};
use futures::StreamExt as _;
use parking_lot::Mutex as SyncMutex;
use spec_ai_config::config::{
    AgentProfile, AgentRegistry, AppConfig, ApprovalMode, McpConfig, McpServerConfig,
};
use spec_ai_config::persistence::Persistence;
use spec_ai_config::persistence::sessions::{new_session_id, validate_session_id};
use spec_ai_config::persistence::storage::{
    ProjectStore, StorageLayout, locate_session, open_project, recover_catalog,
    resolve_project_root,
};
use spec_ai_config::persistence::usage::UsagePurpose;
use spec_ai_config::types::MessageRole;
use spec_ai_core::agent::model::{ModelStreamItem, TokenUsage};
use spec_ai_core::agent::output::ToolApprovalRequest;
use spec_ai_core::agent::{
    AgentBuilder, AgentEngine, AgentOutput, EngineType, ImageAttachment, ModelProvider, RunEvent,
};
use spec_ai_core::jobs::JobRuntime;
use spec_ai_core::tools::ToolRegistry;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use crate::convert::{
    ConvertedPrompt, derive_session_title, extract_prompt_input, extract_safety_limit_meta,
    extract_shell_exit_code, extract_tool_locations, format_timestamp_ms, format_tool_title,
    infer_tool_kind, map_stop_reason,
};

const LIST_SESSIONS_PAGE_SIZE: usize = 100;
const HISTORY_REPLAY_LIMIT: i64 = 1000;

const PERMISSION_ALLOW_ONCE: &str = "allow_once";
const PERMISSION_ALLOW_ALWAYS: &str = "allow_always";
const PERMISSION_REJECT_ONCE: &str = "reject_once";
const PERMISSION_REJECT_ALWAYS: &str = "reject_always";

/// Configuration for launching an [`AcpServer`].
#[derive(Clone, Default)]
pub struct AcpServerOptions {
    /// Application configuration used to build agent sessions and open project databases.
    pub config: AppConfig,
    /// Optional explicit configuration file path used to launch this server.
    ///
    /// When set, advertised terminal `authMethods` pass `["login", "--config", "<path>"]`
    /// so interactive authentication updates the same configuration file.
    pub config_path: Option<PathBuf>,
    /// Optional agent profile name overriding `config.default_agent`.
    pub agent_name: Option<String>,
    /// Optional reasoning engine override (`llm` or `neocortex`).
    pub engine_override: Option<EngineType>,
    /// Optional tool approval mode override (`auto`, `allow_all`, `ask`, `deny`, `allow`).
    pub approval_override: Option<ApprovalMode>,
    /// Optional model provider override (primarily used in embedded setups and tests).
    pub provider_override: Option<Arc<dyn ModelProvider>>,
    /// Optional tool registry override (primarily used in tests).
    pub tool_registry_override: Option<Arc<ToolRegistry>>,
}

impl std::fmt::Debug for AcpServerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpServerOptions")
            .field("config_path", &self.config_path)
            .field("agent_name", &self.agent_name)
            .field("engine_override", &self.engine_override)
            .field("approval_override", &self.approval_override)
            .field("has_provider_override", &self.provider_override.is_some())
            .field(
                "has_tool_registry_override",
                &self.tool_registry_override.is_some(),
            )
            .finish_non_exhaustive()
    }
}

/// Cancellation token for one in-flight `session/prompt` turn.
struct TurnCancellation {
    cancelled: AtomicBool,
    notify: Notify,
}

impl TurnCancellation {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Shared project storage handle cached per canonical project root so multiple
/// ACP sessions in the same workspace share one `owner.lock` and DuckDB handle.
struct SharedProject {
    root: PathBuf,
    store: Arc<ProjectStore>,
    persistence: Persistence,
    jobs: Arc<JobRuntime>,
}

/// One active ACP session managed by this connection.
struct SessionEntry {
    session_id: String,
    cwd: PathBuf,
    project: Arc<SharedProject>,
    engine: AsyncMutex<Box<dyn AgentEngine>>,
    active_turn: SyncMutex<Option<Arc<TurnCancellation>>>,
    remembered_permissions: SyncMutex<HashMap<String, bool>>,
    epoch: u64,
    next_sequence: AtomicU64,
}

impl SessionEntry {
    fn next_id(&self, prefix: &str) -> String {
        let seq = self.next_sequence.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{prefix}-{}-{seq}", self.epoch)
    }

    fn install_turn_cancellation(&self) -> Arc<TurnCancellation> {
        let next = Arc::new(TurnCancellation::new());
        self.install_existing_turn_cancellation(next.clone());
        next
    }

    fn install_existing_turn_cancellation(&self, next: Arc<TurnCancellation>) {
        let previous = self.active_turn.lock().replace(next);
        if let Some(prev) = previous {
            prev.cancel();
        }
    }

    fn clear_turn_cancellation(&self, token: &Arc<TurnCancellation>) {
        let mut guard = self.active_turn.lock();
        if guard
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, token))
        {
            *guard = None;
        }
    }

    fn cancel_active_turn(&self) {
        if let Some(active) = self.active_turn.lock().clone() {
            active.cancel();
        }
    }
}

struct ServerState {
    options: AcpServerOptions,
    layout: StorageLayout,
    projects: AsyncMutex<HashMap<PathBuf, Arc<SharedProject>>>,
    sessions: SyncMutex<HashMap<String, Arc<SessionEntry>>>,
    session_ops: SyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    queued_cancels: SyncMutex<HashMap<String, Vec<Arc<TurnCancellation>>>>,
    list_snapshots: SyncMutex<HashMap<String, Vec<v1::SessionInfo>>>,
    list_snapshot_order: SyncMutex<VecDeque<String>>,
    next_entry_epoch: AtomicU64,
}

const MAX_LIST_SNAPSHOTS: usize = 64;

impl ServerState {
    fn new(options: AcpServerOptions) -> anyhow::Result<Self> {
        let layout = StorageLayout::from_config(&options.config.database)?;
        Ok(Self {
            options,
            layout,
            projects: AsyncMutex::new(HashMap::new()),
            sessions: SyncMutex::new(HashMap::new()),
            session_ops: SyncMutex::new(HashMap::new()),
            queued_cancels: SyncMutex::new(HashMap::new()),
            list_snapshots: SyncMutex::new(HashMap::new()),
            list_snapshot_order: SyncMutex::new(VecDeque::new()),
            next_entry_epoch: AtomicU64::new(1),
        })
    }

    fn register_queued_cancel(&self, session_id: &str) -> Arc<TurnCancellation> {
        let token = Arc::new(TurnCancellation::new());
        self.queued_cancels
            .lock()
            .entry(session_id.to_string())
            .or_default()
            .push(token.clone());
        token
    }

    fn take_queued_cancel(&self, session_id: &str, token: &Arc<TurnCancellation>) {
        let mut map = self.queued_cancels.lock();
        if let Some(vec) = map.get_mut(session_id) {
            vec.retain(|item| !Arc::ptr_eq(item, token));
            if vec.is_empty() {
                map.remove(session_id);
            }
        }
    }

    fn cancel_session_turns(&self, session_id: &str) {
        if let Some(entry) = self.sessions.lock().get(session_id).cloned() {
            entry.cancel_active_turn();
        }
        if let Some(queued) = self.queued_cancels.lock().get(session_id).cloned() {
            for token in queued {
                token.cancel();
            }
        }
    }

    fn store_list_snapshot(&self, items: Vec<v1::SessionInfo>) -> String {
        let id = uuid::Uuid::now_v7().to_string();
        let mut snaps = self.list_snapshots.lock();
        let mut order = self.list_snapshot_order.lock();
        while order.len() >= MAX_LIST_SNAPSHOTS {
            if let Some(evicted) = order.pop_front() {
                snaps.remove(&evicted);
            }
        }
        snaps.insert(id.clone(), items);
        order.push_back(id.clone());
        id
    }

    fn next_epoch(&self) -> u64 {
        self.next_entry_epoch.fetch_add(1, Ordering::Relaxed)
    }

    fn acquire_session_op_gate(&self, session_id: &str) -> Arc<AsyncMutex<()>> {
        self.session_ops
            .lock()
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn cleanup_session_op_gate(&self, session_id: &str, gate: Arc<AsyncMutex<()>>) {
        let mut ops = self.session_ops.lock();
        drop(gate);
        if ops
            .get(session_id)
            .is_some_and(|existing| Arc::strong_count(existing) == 1)
        {
            ops.remove(session_id);
        }
    }

    async fn maybe_release_project(&self, root: &Path) {
        let mut projects = self.projects.lock().await;
        let has_session = self
            .sessions
            .lock()
            .values()
            .any(|entry| entry.project.root == root);
        if !has_session
            && projects
                .get(root)
                .is_some_and(|proj| Arc::strong_count(proj) == 1)
        {
            projects.remove(root);
        }
    }

    fn validate_cwd(cwd: &Path, require_existing_dir: bool) -> Result<PathBuf, Error> {
        if !cwd.is_absolute() {
            return Err(Error::invalid_params().data(format!(
                "cwd must be an absolute path, got '{}'",
                cwd.display()
            )));
        }
        if require_existing_dir && !cwd.is_dir() {
            return Err(Error::invalid_params()
                .data(format!("cwd directory does not exist: '{}'", cwd.display())));
        }
        Ok(cwd.to_path_buf())
    }

    async fn open_or_get_project(&self, cwd: &Path) -> Result<Arc<SharedProject>, Error> {
        let root = resolve_project_root(cwd)
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;
        let mut projects = self.projects.lock().await;
        if let Some(existing) = projects.get(&root) {
            return Ok(existing.clone());
        }
        let (store, persistence) = open_project(&self.layout, &root)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
        let store = Arc::new(store);
        let jobs =
            JobRuntime::with_working_root(persistence.clone(), root.clone(), store.jobs_root())
                .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
        let shared = Arc::new(SharedProject {
            root: root.clone(),
            store,
            persistence,
            jobs,
        });
        projects.insert(root, shared.clone());
        Ok(shared)
    }

    fn select_agent_profile(
        &self,
        persistence: &Persistence,
        cwd: &Path,
    ) -> anyhow::Result<(String, AgentProfile)> {
        let initial_agents = self.options.config.agents.clone();
        let registry = AgentRegistry::new(initial_agents.clone(), persistence.clone());
        registry.init()?;

        if let Some(explicit_name) = &self.options.agent_name {
            let profile = registry
                .get(explicit_name)
                .or_else(|| self.options.config.agents.get(explicit_name).cloned())
                .ok_or_else(|| anyhow::anyhow!("Agent profile '{explicit_name}' not found"))?;
            let _ = registry.set_active(explicit_name);
            return Ok((explicit_name.clone(), Self::with_cwd_context(profile, cwd)));
        }

        if registry.active_name().is_none()
            && let Some(default_name) = &self.options.config.default_agent
            && registry.get(default_name).is_some()
        {
            registry.set_active(default_name)?;
        }

        if registry.active_name().is_none() {
            if initial_agents.is_empty() {
                registry.upsert("default".to_string(), AgentProfile::default())?;
                registry.set_active("default")?;
            } else if let Some(first) = registry.list().first().cloned() {
                registry.set_active(&first)?;
            }
        }

        let (name, profile) = registry
            .active()?
            .unwrap_or_else(|| ("default".to_string(), AgentProfile::default()));
        Ok((name, Self::with_cwd_context(profile, cwd)))
    }

    fn with_cwd_context(mut profile: AgentProfile, cwd: &Path) -> AgentProfile {
        let note = format!("Session working directory: {}", cwd.display());
        match &mut profile.prompt {
            Some(existing) if !existing.contains(&note) => {
                existing.push_str("\n\n");
                existing.push_str(&note);
            },
            None => {
                profile.prompt = Some(note);
            },
            _ => {},
        }
        profile
    }

    fn build_mcp_config(
        &self,
        project: &SharedProject,
        client_servers: &[v1::McpServer],
    ) -> McpConfig {
        let trusted = project
            .persistence
            .project_storage_dir()
            .map(|dir| spec_ai_core::tools::project_mcp::McpTrustStore::in_dir(dir).load())
            .unwrap_or_default();
        let mut launch = spec_ai_core::tools::project_mcp::resolve(
            &self.options.config.mcp,
            project.persistence.project_root(),
            &trusted,
        )
        .launch;

        if !client_servers.is_empty() {
            launch.enabled = true;
            for server in client_servers {
                match server {
                    v1::McpServer::Stdio(stdio) => {
                        let env = stdio
                            .env
                            .iter()
                            .map(|var| (var.name.clone(), var.value.clone()))
                            .collect();
                        launch.servers.insert(
                            stdio.name.clone(),
                            McpServerConfig {
                                command: stdio.command.to_string_lossy().into_owned(),
                                args: stdio.args.clone(),
                                env,
                                disabled: false,
                                url: None,
                                headers: HashMap::new(),
                                bearer_token_env: None,
                                timeout_secs: 30,
                            },
                        );
                    },
                    v1::McpServer::Http(http) => {
                        let headers = http
                            .headers
                            .iter()
                            .map(|h| (h.name.clone(), h.value.clone()))
                            .collect();
                        launch.servers.insert(
                            http.name.clone(),
                            McpServerConfig {
                                command: String::new(),
                                args: Vec::new(),
                                env: HashMap::new(),
                                disabled: false,
                                url: Some(http.url.clone()),
                                headers,
                                bearer_token_env: None,
                                timeout_secs: 30,
                            },
                        );
                    },
                    _ => {
                        tracing::warn!("Ignoring unsupported ACP MCP server transport variant");
                    },
                }
            }
        }

        launch
    }

    async fn build_engine(
        &self,
        project: &SharedProject,
        session_id: &str,
        cwd: &Path,
        mcp_servers: &[v1::McpServer],
        is_new_session: bool,
    ) -> Result<Box<dyn AgentEngine>, Error> {
        let (agent_name, profile) = self
            .select_agent_profile(&project.persistence, cwd)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;

        let _existing_record = project
            .persistence
            .ensure_session(session_id, Some(&agent_name))
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;

        let rollback_on_err = |err: Error| -> Error {
            if is_new_session {
                let _ = project.persistence.delete_session_record(session_id);
            }
            err
        };

        let mut config = self.options.config.clone();
        config.audio.speak_responses = false;

        let mut builder = AgentBuilder::new()
            .with_profile(profile)
            .with_config(config.clone())
            .with_persistence(project.persistence.clone())
            .with_session_id(session_id.to_string())
            .with_agent_name(agent_name)
            .with_speak_responses(false);

        if let Some(engine_type) = self.options.engine_override {
            builder = builder.with_engine_type(engine_type);
        }
        if let Some(provider) = &self.options.provider_override {
            builder = builder.with_provider(provider.clone());
        }
        if let Some(registry) = &self.options.tool_registry_override {
            builder = builder.with_tool_registry(registry.clone());
        }

        let mut engine = builder
            .build()
            .map_err(|err| rollback_on_err(Error::internal_error().data(format!("{err:#}"))))?;

        engine.set_speak_responses(false);
        engine.set_safety_config(config.safety.clone());
        engine.set_approval_config(config.approval.clone());
        engine.set_approval_override(self.options.approval_override);
        engine.set_usage_purpose(UsagePurpose::Acp);
        engine.set_working_dir(Some(cwd.to_path_buf()));

        let mcp_config = self.build_mcp_config(project, mcp_servers);
        if mcp_config.enabled && !mcp_config.servers.is_empty() {
            engine.load_mcp(&mcp_config).await.map_err(|err| {
                rollback_on_err(Error::internal_error().data(format!("loading MCP: {err:#}")))
            })?;
        }

        engine
            .configure_jobs(config.clone(), project.jobs.clone())
            .map_err(|err| rollback_on_err(Error::internal_error().data(format!("{err:#}"))))?;

        let cwd_str = cwd.to_string_lossy();
        project
            .persistence
            .set_session_cwd(session_id, Some(cwd_str.as_ref()))
            .map_err(|err| {
                rollback_on_err(
                    Error::internal_error().data(format!("saving session cwd: {err:#}")),
                )
            })?;
        let record = project
            .persistence
            .get_session(session_id)
            .map_err(|err| rollback_on_err(Error::internal_error().data(format!("{err:#}"))))?
            .ok_or_else(|| {
                rollback_on_err(Error::internal_error().data("session record missing after setup"))
            })?;
        project
            .store
            .publish_session(&record)
            .map_err(|err| rollback_on_err(Error::internal_error().data(format!("{err:#}"))))?;

        Ok(engine)
    }

    fn capabilities() -> v1::AgentCapabilities {
        v1::AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(
                v1::PromptCapabilities::new()
                    .image(true)
                    .embedded_context(true),
            )
            .mcp_capabilities(v1::McpCapabilities::new().http(true))
            .session_capabilities(
                v1::SessionCapabilities::new()
                    .list(v1::SessionListCapabilities::new())
                    .resume(v1::SessionResumeCapabilities::new())
                    .close(v1::SessionCloseCapabilities::new())
                    .title(v1::SessionTitleCapabilities::new()),
            )
    }

    fn client_supports_terminal_auth(caps: &v1::ClientCapabilities) -> bool {
        if caps.auth.terminal {
            return true;
        }
        caps.meta
            .as_ref()
            .and_then(|meta| meta.get("terminal-auth"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }

    fn auth_methods(
        client_capabilities: &v1::ClientCapabilities,
        config_path: Option<&Path>,
    ) -> Vec<v1::AuthMethod> {
        if !Self::client_supports_terminal_auth(client_capabilities) {
            return Vec::new();
        }
        let mut args = vec!["login".to_string()];
        if let Some(path) = config_path {
            args.push("--config".to_string());
            args.push(path.to_string_lossy().into_owned());
        }
        let mut meta = v1::Meta::new();
        meta.insert(
            "terminal-auth".to_string(),
            serde_json::json!({
                "command": "spec-ai",
                "args": args,
                "label": "Configure SpecAI in terminal",
            }),
        );
        vec![v1::AuthMethod::Terminal(
            v1::AuthMethodTerminal::new("spec-ai-terminal-login", "Configure SpecAI in terminal")
                .description(
                    "Configure LLM provider, model, and API key for SpecAI in an interactive terminal session.",
                )
                .args(args)
                .meta(meta),
        )]
    }

    async fn handle_new_session(
        &self,
        request: v1::NewSessionRequest,
    ) -> Result<v1::NewSessionResponse, Error> {
        let cwd = Self::validate_cwd(&request.cwd, true)?;
        let project = self.open_or_get_project(&cwd).await?;
        let project_root = project.root.clone();
        let session_id = new_session_id();
        let engine = match self
            .build_engine(&project, &session_id, &cwd, &request.mcp_servers, true)
            .await
        {
            Ok(engine) => engine,
            Err(err) => {
                drop(project);
                self.maybe_release_project(&project_root).await;
                return Err(err);
            },
        };

        let entry = Arc::new(SessionEntry {
            session_id: session_id.clone(),
            cwd,
            project,
            engine: AsyncMutex::new(engine),
            active_turn: SyncMutex::new(None),
            remembered_permissions: SyncMutex::new(HashMap::new()),
            epoch: self.next_epoch(),
            next_sequence: AtomicU64::new(0),
        });
        self.sessions.lock().insert(session_id.clone(), entry);

        Ok(v1::NewSessionResponse::new(v1::SessionId::new(session_id)))
    }

    async fn restore_session_entry(
        &self,
        session_id_wire: &v1::SessionId,
        cwd_raw: &Path,
        mcp_servers: &[v1::McpServer],
    ) -> Result<Arc<SessionEntry>, Error> {
        let cwd = Self::validate_cwd(cwd_raw, true)?;
        let session_id = session_id_wire.0.as_ref();
        validate_session_id(session_id)
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;

        let project = self.open_or_get_project(&cwd).await?;
        let project_root = project.root.clone();
        let existing_record = match project.persistence.get_session(session_id) {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                drop(project);
                self.maybe_release_project(&project_root).await;
                return Err(v1::Error::session_not_found(session_id_wire.clone()).into());
            },
            Err(err) => {
                drop(project);
                self.maybe_release_project(&project_root).await;
                return Err(Error::internal_error().data(format!("{err:#}")));
            },
        };

        // Cancel and drain any replaced entry's active turn BEFORE building the replacement
        // engine so shared per-session job working directories and persisted `cwd` are not
        // mutated while the previous turn can still launch tools or finalize messages.
        let prev_entry = self.sessions.lock().get(session_id).cloned();
        if let Some(prev) = &prev_entry {
            prev.cancel_active_turn();
        }
        let prev_engine_guard = match &prev_entry {
            Some(prev) => Some(prev.engine.lock().await),
            None => None,
        };
        let prior_job_cwd = prev_entry.as_ref().map(|prev| prev.cwd.clone());
        let prior_job_services = prev_engine_guard
            .as_ref()
            .and_then(|eng| eng.job_services());
        let prior_reported_failures = prev_entry
            .is_some()
            .then(|| project.jobs.reported_failures_for(session_id));
        let prior_stored_cwd = existing_record.cwd.clone();

        let restore_prior_cwd = |proj: &SharedProject| {
            proj.jobs.restore_session_authority(
                session_id,
                prior_job_services.as_deref(),
                prior_reported_failures.as_ref(),
            );
            proj.jobs
                .set_session_working_dir(session_id, prior_job_cwd.clone());
            let _ = proj
                .persistence
                .set_session_cwd(session_id, prior_stored_cwd.as_deref());
            if let Ok(Some(rec)) = proj.persistence.get_session(session_id) {
                let _ = proj.store.publish_session(&rec);
            }
        };

        let mut engine = match self
            .build_engine(&project, session_id, &cwd, mcp_servers, false)
            .await
        {
            Ok(engine) => engine,
            Err(err) => {
                restore_prior_cwd(&project);
                drop(prev_engine_guard);
                drop(prev_entry);
                drop(project);
                self.maybe_release_project(&project_root).await;
                return Err(err);
            },
        };

        if let Err(err) = engine.load_history(HISTORY_REPLAY_LIMIT) {
            restore_prior_cwd(&project);
            drop(prev_engine_guard);
            drop(prev_entry);
            drop(project);
            self.maybe_release_project(&project_root).await;
            return Err(Error::internal_error().data(format!("{err:#}")));
        }

        let entry = Arc::new(SessionEntry {
            session_id: session_id.to_string(),
            cwd,
            project,
            engine: AsyncMutex::new(engine),
            active_turn: SyncMutex::new(None),
            remembered_permissions: SyncMutex::new(HashMap::new()),
            epoch: self.next_epoch(),
            next_sequence: AtomicU64::new(0),
        });
        if let Some(prev) = self
            .sessions
            .lock()
            .insert(session_id.to_string(), entry.clone())
        {
            prev.cancel_active_turn();
        }
        drop(prev_engine_guard);
        drop(prev_entry);

        Ok(entry)
    }

    async fn handle_load_session(
        &self,
        request: v1::LoadSessionRequest,
        cx: &ConnectionTo<Client>,
    ) -> Result<v1::LoadSessionResponse, Error> {
        let entry = self
            .restore_session_entry(&request.session_id, &request.cwd, &request.mcp_servers)
            .await?;

        let transcript = entry
            .project
            .persistence
            .list_messages(&entry.session_id, i64::MAX)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;

        for msg in transcript {
            let chunk =
                v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(msg.content)))
                    .message_id(v1::MessageId::new(format!("history-{}", msg.id)));
            let update = match msg.role {
                MessageRole::User => v1::SessionUpdate::UserMessageChunk(chunk),
                MessageRole::Assistant | MessageRole::Agent(_) => {
                    v1::SessionUpdate::AgentMessageChunk(chunk)
                },
                MessageRole::System => continue,
            };
            cx.send_notification(v1::SessionNotification::new(
                request.session_id.clone(),
                update,
            ))?;
        }

        Ok(v1::LoadSessionResponse::new())
    }

    async fn handle_resume_session(
        &self,
        request: v1::ResumeSessionRequest,
    ) -> Result<v1::ResumeSessionResponse, Error> {
        let _entry = self
            .restore_session_entry(&request.session_id, &request.cwd, &request.mcp_servers)
            .await?;
        Ok(v1::ResumeSessionResponse::new())
    }

    async fn list_sessions_for_cwd(
        &self,
        filter_cwd: &Path,
    ) -> Result<Vec<v1::SessionInfo>, Error> {
        Self::validate_cwd(filter_cwd, false)?;
        if !filter_cwd.exists() {
            return Ok(Vec::new());
        }

        let canonical_filter = filter_cwd
            .canonicalize()
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;
        let root = resolve_project_root(&canonical_filter)
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;
        let open_project = { self.projects.lock().await.get(&root).cloned() };
        if let Some(project) = open_project {
            let records = project
                .persistence
                .list_session_records()
                .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
            let project_root = project.root.clone();
            return Ok(records
                .into_iter()
                .filter_map(|record| {
                    let session_cwd = record
                        .cwd
                        .map(PathBuf::from)
                        .unwrap_or_else(|| project_root.clone());
                    matches_cwd_filter(&session_cwd, &canonical_filter).then(|| {
                        build_session_info(
                            record.session_id,
                            session_cwd,
                            record.title,
                            record.updated_at_ms,
                        )
                    })
                })
                .collect());
        }

        let Some(entry) = self
            .layout
            .catalog()
            .find_project_by_root(&root)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?
        else {
            return Ok(Vec::new());
        };

        let lookups = self
            .layout
            .catalog()
            .list_sessions(Some(&entry.project_id))
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
        Ok(lookups
            .into_iter()
            .filter_map(|lookup| {
                let session_cwd = lookup.cwd.unwrap_or(lookup.project.root);
                matches_cwd_filter(&session_cwd, &canonical_filter).then(|| {
                    build_session_info(
                        lookup.session_id,
                        session_cwd,
                        lookup.title,
                        lookup.updated_at_ms,
                    )
                })
            })
            .collect())
    }

    async fn handle_list_sessions(
        &self,
        request: v1::ListSessionsRequest,
    ) -> Result<v1::ListSessionsResponse, Error> {
        if let Some(cursor) = &request.cursor {
            let Some((snap_id, offset_str)) = cursor.split_once(':') else {
                return Err(Error::invalid_params().data("invalid pagination cursor"));
            };
            let offset = offset_str
                .parse::<usize>()
                .map_err(|_| Error::invalid_params().data("invalid pagination cursor"))?;
            let snapshot = self
                .list_snapshots
                .lock()
                .get(snap_id)
                .cloned()
                .ok_or_else(|| {
                    Error::invalid_params().data("unknown or expired pagination cursor")
                })?;
            let total = snapshot.len();
            let page: Vec<v1::SessionInfo> = snapshot
                .into_iter()
                .skip(offset)
                .take(LIST_SESSIONS_PAGE_SIZE)
                .collect();
            let next_end = offset.saturating_add(page.len());
            let next_cursor = if next_end < total {
                Some(format!("{snap_id}:{next_end}"))
            } else {
                self.list_snapshots.lock().remove(snap_id);
                None
            };
            return Ok(v1::ListSessionsResponse::new(page).next_cursor(next_cursor));
        }

        // Sync any open projects to the catalog first so catalog queries are fresh.
        {
            let projects = self.projects.lock().await;
            for project in projects.values() {
                let _ = project.store.publish_all(&project.persistence);
            }
        }
        let _ = recover_catalog(&self.layout);

        let all_items: Vec<v1::SessionInfo> = if let Some(filter_cwd) = &request.cwd {
            self.list_sessions_for_cwd(filter_cwd).await?
        } else {
            self.layout
                .catalog()
                .list_sessions(None)
                .map_err(|err| Error::internal_error().data(format!("{err:#}")))?
                .into_iter()
                .map(|lookup| {
                    build_session_info(
                        lookup.session_id,
                        lookup.cwd.unwrap_or(lookup.project.root),
                        lookup.title,
                        lookup.updated_at_ms,
                    )
                })
                .collect()
        };

        let total = all_items.len();
        let page: Vec<v1::SessionInfo> = all_items
            .iter()
            .take(LIST_SESSIONS_PAGE_SIZE)
            .cloned()
            .collect();
        let next_end = page.len();
        let next_cursor = if next_end < total {
            let snap_id = self.store_list_snapshot(all_items);
            Some(format!("{snap_id}:{next_end}"))
        } else {
            None
        };

        Ok(v1::ListSessionsResponse::new(page).next_cursor(next_cursor))
    }

    async fn handle_set_session_title(
        &self,
        request: v1::SetSessionTitleRequest,
    ) -> Result<v1::SetSessionTitleResponse, Error> {
        let session_id = request.session_id.0.as_ref();
        validate_session_id(session_id)
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;
        let normalized = request.title.trim().to_string();
        if normalized.is_empty() {
            return Err(Error::invalid_params().data("session title must not be empty"));
        }

        if let Some(active) = self.sessions.lock().get(session_id).cloned() {
            active
                .project
                .persistence
                .set_session_title(session_id, Some(&normalized))
                .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
            if let Ok(Some(record)) = active.project.persistence.get_session(session_id) {
                let _ = active.project.store.publish_session(&record);
            }
            return Ok(v1::SetSessionTitleResponse::new(normalized));
        }

        let found = locate_session(&self.layout, session_id)
            .map_err(|_| Error::from(v1::Error::session_not_found(request.session_id.clone())))?;
        let project = self.open_or_get_project(&found.project.root).await?;
        let project_root = project.root.clone();
        let exists = match project.persistence.get_session(session_id) {
            Ok(opt) => opt.is_some(),
            Err(err) => {
                drop(project);
                self.maybe_release_project(&project_root).await;
                return Err(Error::internal_error().data(format!("{err:#}")));
            },
        };
        if !exists {
            drop(project);
            self.maybe_release_project(&project_root).await;
            return Err(v1::Error::session_not_found(request.session_id).into());
        }
        if let Err(err) = project
            .persistence
            .set_session_title(session_id, Some(&normalized))
        {
            drop(project);
            self.maybe_release_project(&project_root).await;
            return Err(Error::internal_error().data(format!("{err:#}")));
        }
        if let Ok(Some(record)) = project.persistence.get_session(session_id) {
            let _ = project.store.publish_session(&record);
        }
        drop(project);
        self.maybe_release_project(&project_root).await;
        Ok(v1::SetSessionTitleResponse::new(normalized))
    }

    async fn handle_close_session(
        &self,
        request: v1::CloseSessionRequest,
    ) -> Result<v1::CloseSessionResponse, Error> {
        let session_id = request.session_id.0.as_ref();
        validate_session_id(session_id)
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;

        let removed = self.sessions.lock().remove(session_id);
        let Some(entry) = removed else {
            return Err(v1::Error::session_not_found(request.session_id).into());
        };
        let project_root = entry.project.root.clone();
        entry.cancel_active_turn();
        let _ = entry.project.persistence.mark_session_exit(session_id);
        if let Ok(Some(record)) = entry.project.persistence.get_session(session_id) {
            let _ = entry.project.store.publish_session(&record);
        }
        let _ = entry.project.persistence.checkpoint();
        drop(entry);
        self.maybe_release_project(&project_root).await;
        Ok(v1::CloseSessionResponse::new())
    }

    fn dispatch_prompt_request(
        self: &Arc<Self>,
        request: v1::PromptRequest,
        responder: Responder<v1::PromptResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let session_id_str = request.session_id.0.as_ref();
        if let Err(err) = validate_session_id(session_id_str) {
            return responder.respond_with_error(Error::invalid_params().data(format!("{err:#}")));
        }

        let converted = match extract_prompt_input(&request.prompt) {
            Ok(prompt) => prompt,
            Err(err) => return responder.respond_with_error(err),
        };

        // Fast path: if the session is already registered, install the cancellation token
        // synchronously inside the dispatch loop so an immediate `session/cancel` cannot race.
        // If a pipelined `session/load` or `session/resume` for this session_id is still
        // initializing in the background, register a queued cancellation token immediately
        // and await its per-session op gate in the spawned task.
        let ready = self
            .sessions
            .lock()
            .get(session_id_str)
            .cloned()
            .map(|entry| {
                let token = entry.install_turn_cancellation();
                (entry, token)
            });
        let pending_gate = if ready.is_none() {
            let gate = self.acquire_session_op_gate(session_id_str);
            let queued_cancel = self.register_queued_cancel(session_id_str);
            Some((gate, queued_cancel))
        } else {
            None
        };

        let state = self.clone();
        let session_id_wire = request.session_id;
        let spawned_cx = cx.clone();

        cx.spawn(run_spawned_prompt_turn(
            state,
            ready,
            pending_gate,
            session_id_wire,
            converted,
            responder,
            spawned_cx,
        ))
    }
}

fn matches_cwd_filter(session_cwd: &Path, canonical_filter: &Path) -> bool {
    match session_cwd.canonicalize() {
        Ok(canonical) => canonical == canonical_filter,
        Err(_) => session_cwd == canonical_filter,
    }
}

fn build_session_info(
    session_id: String,
    cwd: PathBuf,
    title: Option<String>,
    updated_at_ms: i64,
) -> v1::SessionInfo {
    v1::SessionInfo::new(session_id, cwd)
        .title(title)
        .updated_at(format_timestamp_ms(updated_at_ms))
}

async fn run_spawned_prompt_turn(
    state: Arc<ServerState>,
    ready: Option<(Arc<SessionEntry>, Arc<TurnCancellation>)>,
    pending_gate: Option<(Arc<AsyncMutex<()>>, Arc<TurnCancellation>)>,
    session_id_wire: v1::SessionId,
    converted: ConvertedPrompt,
    responder: Responder<v1::PromptResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), Error> {
    let (entry, turn_cancel) = match ready {
        Some(pair) => pair,
        None => {
            let Some((gate, queued_cancel)) = pending_gate else {
                return responder
                    .respond_with_error(v1::Error::session_not_found(session_id_wire).into());
            };
            let guard = gate.lock().await;
            let sid = session_id_wire.0.as_ref();
            state.take_queued_cancel(sid, &queued_cancel);
            if queued_cancel.is_cancelled() {
                drop(guard);
                state.cleanup_session_op_gate(sid, gate);
                return responder.respond(v1::PromptResponse::new(v1::StopReason::Cancelled));
            }
            let found = state.sessions.lock().get(sid).cloned().map(|e| {
                e.install_existing_turn_cancellation(queued_cancel.clone());
                (e, queued_cancel)
            });
            drop(guard);
            state.cleanup_session_op_gate(sid, gate);
            let Some(pair) = found else {
                return responder
                    .respond_with_error(v1::Error::session_not_found(session_id_wire).into());
            };
            pair
        },
    };

    let project_root = entry.project.root.clone();
    let req_cancel = responder.cancellation();
    let execution = execute_prompt_turn(
        &entry,
        &session_id_wire,
        converted,
        &turn_cancel,
        &req_cancel,
        &cx,
    )
    .await;
    entry.clear_turn_cancellation(&turn_cancel);
    drop(entry);
    state.maybe_release_project(&project_root).await;

    match execution {
        Ok(TurnExecution::Completed {
            stop_reason,
            usage,
            safety_limit,
        }) => responder.respond(prompt_response_with_meta(
            stop_reason,
            usage.as_ref(),
            safety_limit,
        )),
        Ok(TurnExecution::Cancelled { usage }) => responder.respond(prompt_response_with_meta(
            v1::StopReason::Cancelled,
            usage.as_ref(),
            None,
        )),
        Ok(TurnExecution::Failed { error, .. }) => responder.respond_with_error(error),
        Err(err) => responder.respond_with_error(err),
    }
}

fn usage_json_value(usage: &TokenUsage) -> serde_json::Value {
    serde_json::json!({
        "inputTokens": usage.prompt_tokens,
        "outputTokens": usage.completion_tokens,
        "cachedTokens": usage.cached_tokens,
        "totalTokens": usage.total_tokens,
    })
}

fn prompt_response_with_meta(
    stop_reason: v1::StopReason,
    usage: Option<&TokenUsage>,
    safety_limit: Option<serde_json::Value>,
) -> v1::PromptResponse {
    let mut response = v1::PromptResponse::new(stop_reason);
    let mut meta = serde_json::Map::new();
    if let Some(u) = usage {
        meta.insert("usage".to_string(), usage_json_value(u));
    }
    if let Some(limit) = safety_limit {
        meta.insert("safetyLimit".to_string(), limit);
    }
    if !meta.is_empty() {
        response = response.meta(meta);
    }
    response
}

fn prompt_error_with_usage(err: &anyhow::Error, usage: Option<&TokenUsage>) -> Error {
    let message = format!("{err:#}");
    match usage {
        Some(u) => Error::internal_error().data(serde_json::json!({
            "message": message,
            "usage": usage_json_value(u),
        })),
        None => Error::internal_error().data(message),
    }
}

fn should_use_stream_step(engine: &dyn AgentEngine) -> bool {
    engine.supports_streaming()
        && engine
            .profile()
            .allowed_tools
            .as_ref()
            .is_some_and(Vec::is_empty)
}

fn maybe_auto_title_session(entry: &SessionEntry, prompt_text: &str) {
    let Ok(Some(record)) = entry.project.persistence.get_session(&entry.session_id) else {
        return;
    };
    if record.title.is_some() {
        return;
    }
    let Some(title) = derive_session_title(prompt_text) else {
        return;
    };
    if entry
        .project
        .persistence
        .set_session_title(&entry.session_id, Some(&title))
        .is_ok()
        && let Ok(Some(updated)) = entry.project.persistence.get_session(&entry.session_id)
    {
        let _ = entry.project.store.publish_session(&updated);
    }
}

fn publish_session_touch(entry: &SessionEntry) {
    let _ = entry.project.persistence.touch_session(&entry.session_id);
    if let Ok(Some(record)) = entry.project.persistence.get_session(&entry.session_id) {
        let _ = entry.project.store.publish_session(&record);
    }
}

fn persist_turn_usage(entry: &SessionEntry, result: &Result<TurnExecution, Error>) {
    if let Ok(execution) = result
        && let Some(usage) = execution.usage()
        && let Err(err) = entry.project.store.record_session_token_usage(
            &entry.session_id,
            u64::from(usage.prompt_tokens),
            u64::from(usage.completion_tokens),
            u64::from(usage.cached_tokens),
        )
    {
        tracing::warn!(
            session_id = %entry.session_id,
            error = %err,
            "failed to persist session token usage to catalog"
        );
    }
}

enum TurnExecution {
    Completed {
        stop_reason: v1::StopReason,
        usage: Option<TokenUsage>,
        safety_limit: Option<serde_json::Value>,
    },
    Cancelled {
        usage: Option<TokenUsage>,
    },
    Failed {
        error: Error,
        usage: Option<TokenUsage>,
    },
}

impl TurnExecution {
    fn usage(&self) -> Option<&TokenUsage> {
        match self {
            Self::Completed { usage, .. }
            | Self::Cancelled { usage }
            | Self::Failed { usage, .. } => usage.as_ref(),
        }
    }
}

async fn execute_prompt_turn(
    entry: &Arc<SessionEntry>,
    session_id_wire: &v1::SessionId,
    prompt: ConvertedPrompt,
    turn_cancel: &Arc<TurnCancellation>,
    req_cancel: &agent_client_protocol::RequestCancellation,
    cx: &ConnectionTo<Client>,
) -> Result<TurnExecution, Error> {
    if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
        return Ok(TurnExecution::Cancelled { usage: None });
    }

    let mut engine = tokio::select! {
        biased;
        () = turn_cancel.cancelled() => return Ok(TurnExecution::Cancelled { usage: None }),
        () = req_cancel.cancelled() => return Ok(TurnExecution::Cancelled { usage: None }),
        guard = entry.engine.lock() => guard,
    };

    if !prompt.images.is_empty() {
        let supports_images = engine
            .model_provider()
            .is_some_and(|provider| provider.supports_images());
        if !supports_images {
            return Err(Error::invalid_params().data(
                "image attachments are not supported by the active model provider or engine",
            ));
        }
    }

    maybe_auto_title_session(entry, &prompt.text);

    if should_use_stream_step(&**engine) {
        match try_execute_streaming_step(
            &mut **engine,
            entry,
            session_id_wire,
            &prompt.text,
            &prompt.images,
            turn_cancel,
            req_cancel,
            cx,
        )
        .await
        {
            StreamingAttempt::Finished(result) => {
                publish_session_touch(entry);
                persist_turn_usage(entry, &result);
                return result;
            },
            StreamingAttempt::FallbackToInteractive => {
                tracing::debug!(
                    session_id = %entry.session_id,
                    "Provider stream initialization unavailable; falling back to run_step_with_attachments"
                );
            },
        }
    }

    let result = execute_interactive_step(
        &mut **engine,
        entry,
        session_id_wire,
        &prompt.text,
        &prompt.images,
        turn_cancel,
        req_cancel,
        cx,
    )
    .await;
    publish_session_touch(entry);
    persist_turn_usage(entry, &result);
    result
}

enum StreamingAttempt {
    Finished(Result<TurnExecution, Error>),
    FallbackToInteractive,
}

async fn try_execute_streaming_step(
    engine: &mut dyn AgentEngine,
    entry: &SessionEntry,
    session_id_wire: &v1::SessionId,
    prompt_text: &str,
    images: &[ImageAttachment],
    turn_cancel: &TurnCancellation,
    req_cancel: &agent_client_protocol::RequestCancellation,
    cx: &ConnectionTo<Client>,
) -> StreamingAttempt {
    let stream_start = tokio::select! {
        biased;
        () = turn_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled { usage: None })),
        () = req_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled { usage: None })),
        res = engine.run_step_streaming_with_attachments(prompt_text, images) => res,
    };

    let mut stream = match stream_start {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!(error = %err, "run_step_streaming_with_attachments failed to start");
            return StreamingAttempt::FallbackToInteractive;
        },
    };

    let message_id = v1::MessageId::new(entry.next_id("msg"));
    let mut accumulated = String::new();
    let mut streamed_text = String::new();
    let mut token_usage = None;
    let mut finish_reason = None;

    loop {
        let next_item = tokio::select! {
            biased;
            () = turn_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled { usage: token_usage })),
            () = req_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled { usage: token_usage })),
            item = stream.next() => item,
        };

        let Some(item_result) = next_item else {
            break;
        };

        match item_result {
            Ok(ModelStreamItem::Content(chunk)) if !chunk.is_empty() => {
                if let Err(err) = emit_incremental_stream_chunk(
                    cx,
                    session_id_wire,
                    &message_id,
                    &mut accumulated,
                    &mut streamed_text,
                    chunk,
                ) {
                    return StreamingAttempt::Finished(Err(err));
                }
            },
            Ok(ModelStreamItem::Content(_)) => {},
            Ok(ModelStreamItem::Usage(usage)) => {
                token_usage = Some(usage);
            },
            Ok(ModelStreamItem::FinishReason(reason)) => {
                finish_reason = Some(reason);
            },
            Err(err) => {
                if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
                    return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled {
                        usage: token_usage,
                    }));
                }
                if let Some(ref u) = token_usage {
                    tracing::warn!(
                        session_id = %entry.session_id,
                        input_tokens = u.prompt_tokens,
                        output_tokens = u.completion_tokens,
                        cached_tokens = u.cached_tokens,
                        total_tokens = u.total_tokens,
                        error = %err,
                        "ACP streaming prompt turn failed with partial token usage"
                    );
                }
                return StreamingAttempt::Finished(Ok(TurnExecution::Failed {
                    error: prompt_error_with_usage(&err, token_usage.as_ref()),
                    usage: token_usage,
                }));
            },
        }
    }

    drop(stream);

    if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
        return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled { usage: token_usage }));
    }

    let is_cancelled = || turn_cancel.is_cancelled() || req_cancel.is_cancelled();
    let wait_cancel = async {
        tokio::select! {
            biased;
            () = turn_cancel.cancelled() => {},
            () = req_cancel.cancelled() => {},
        }
    };
    tokio::pin!(wait_cancel);

    match engine
        .finalize_streaming_step_with_cancel(
            &accumulated,
            token_usage.clone(),
            finish_reason,
            &is_cancelled,
            wait_cancel,
        )
        .await
    {
        Ok(Some(output)) => {
            if let Err(err) = reconcile_final_output_notifications(
                entry,
                session_id_wire,
                cx,
                &message_id,
                &streamed_text,
                &output,
            ) {
                return StreamingAttempt::Finished(Err(err));
            }
            StreamingAttempt::Finished(Ok(TurnExecution::Completed {
                stop_reason: map_stop_reason(output.finish_reason.as_deref()),
                usage: output.token_usage,
                safety_limit: extract_safety_limit_meta(
                    output.finish_reason.as_deref(),
                    output.safety.limit_hit.as_ref(),
                ),
            }))
        },
        Ok(None) => StreamingAttempt::Finished(Ok(TurnExecution::Cancelled {
            usage: engine.last_turn_usage().or(token_usage),
        })),
        Err(err) => {
            let usage = engine.last_turn_usage().or(token_usage);
            if is_cancelled() {
                StreamingAttempt::Finished(Ok(TurnExecution::Cancelled { usage }))
            } else {
                if let Some(ref u) = usage {
                    tracing::warn!(
                        session_id = %entry.session_id,
                        input_tokens = u.prompt_tokens,
                        output_tokens = u.completion_tokens,
                        cached_tokens = u.cached_tokens,
                        total_tokens = u.total_tokens,
                        error = %err,
                        "ACP streaming finalize failed with partial token usage"
                    );
                }
                StreamingAttempt::Finished(Ok(TurnExecution::Failed {
                    error: prompt_error_with_usage(&err, usage.as_ref()),
                    usage,
                }))
            }
        },
    }
}

#[derive(Debug, Clone)]
struct TrackedToolCall {
    tool_call_id: v1::ToolCallId,
    tool_name: String,
    title: String,
    kind: v1::ToolKind,
    locations: Vec<v1::ToolCallLocation>,
    raw_input: serde_json::Value,
}

const THINK_OPEN_TAG: &str = "<think>";

fn should_buffer_for_thinking_prefix(accumulated: &str) -> bool {
    let trimmed = accumulated.trim_start();
    trimmed.is_empty() || THINK_OPEN_TAG.starts_with(trimmed) || trimmed.starts_with(THINK_OPEN_TAG)
}

fn emit_incremental_stream_chunk(
    cx: &ConnectionTo<Client>,
    session_id_wire: &v1::SessionId,
    message_id: &v1::MessageId,
    accumulated: &mut String,
    streamed_text: &mut String,
    chunk: String,
) -> Result<(), Error> {
    accumulated.push_str(&chunk);
    let payload = if streamed_text.is_empty() {
        if should_buffer_for_thinking_prefix(accumulated) {
            return Ok(());
        }
        accumulated.clone()
    } else {
        chunk
    };
    streamed_text.push_str(&payload);
    let content_chunk =
        v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(payload)))
            .message_id(message_id.clone());
    cx.send_notification(v1::SessionNotification::new(
        session_id_wire.clone(),
        v1::SessionUpdate::AgentMessageChunk(content_chunk),
    ))
}

fn reconcile_final_output_notifications(
    entry: &SessionEntry,
    session_id_wire: &v1::SessionId,
    cx: &ConnectionTo<Client>,
    current_message_id: &v1::MessageId,
    streamed_text: &str,
    output: &AgentOutput,
) -> Result<(), Error> {
    if let Some(thought) = output.reasoning.as_deref()
        && !thought.is_empty()
    {
        let thought_chunk = v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(
            thought.to_string(),
        )))
        .message_id(v1::MessageId::new(entry.next_id("thought")));
        cx.send_notification(v1::SessionNotification::new(
            session_id_wire.clone(),
            v1::SessionUpdate::AgentThoughtChunk(thought_chunk),
        ))?;
    }

    let final_text = output.response.as_str();
    if final_text.is_empty() || final_text == streamed_text {
        return Ok(());
    }

    let (target_message_id, payload) = if streamed_text.is_empty() {
        (current_message_id.clone(), final_text.to_string())
    } else if let Some(suffix) = final_text.strip_prefix(streamed_text) {
        (current_message_id.clone(), suffix.to_string())
    } else {
        // The authoritative final response replaced the streamed draft (e.g. a post-stream
        // safety limit hit). Emit it under a fresh MessageId rather than appending it as a suffix.
        (
            v1::MessageId::new(entry.next_id("msg")),
            final_text.to_string(),
        )
    };

    let chunk = v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(payload)))
        .message_id(target_message_id);
    cx.send_notification(v1::SessionNotification::new(
        session_id_wire.clone(),
        v1::SessionUpdate::AgentMessageChunk(chunk),
    ))
}

struct RunEventTracker<'a> {
    entry: &'a SessionEntry,
    session_id_wire: &'a v1::SessionId,
    cx: &'a ConnectionTo<Client>,
    current_message_id: v1::MessageId,
    raw_accumulated_in_current_message: String,
    streamed_text_in_current_message: String,
    pending_tools: VecDeque<TrackedToolCall>,
}

impl<'a> RunEventTracker<'a> {
    fn new(
        entry: &'a SessionEntry,
        session_id_wire: &'a v1::SessionId,
        cx: &'a ConnectionTo<Client>,
    ) -> Self {
        Self {
            current_message_id: v1::MessageId::new(entry.next_id("msg")),
            entry,
            session_id_wire,
            cx,
            raw_accumulated_in_current_message: String::new(),
            streamed_text_in_current_message: String::new(),
            pending_tools: VecDeque::new(),
        }
    }

    fn handle_event(&mut self, event: RunEvent) -> Result<(), Error> {
        match event {
            RunEvent::MessageStarted { .. } => {
                self.current_message_id = v1::MessageId::new(self.entry.next_id("msg"));
                self.raw_accumulated_in_current_message.clear();
                self.streamed_text_in_current_message.clear();
            },
            RunEvent::MessageDelta { content, .. } if !content.is_empty() => {
                emit_incremental_stream_chunk(
                    self.cx,
                    self.session_id_wire,
                    &self.current_message_id,
                    &mut self.raw_accumulated_in_current_message,
                    &mut self.streamed_text_in_current_message,
                    content,
                )?;
            },
            RunEvent::MessageDelta { .. } => {},
            RunEvent::ToolCall {
                tool_name,
                arguments,
                ..
            } => {
                let tool_call_id = v1::ToolCallId::new(self.entry.next_id("tool"));
                let title = format_tool_title(&tool_name, &arguments);
                let kind = infer_tool_kind(&tool_name);
                let locations = extract_tool_locations(&tool_name, &arguments, &self.entry.cwd);
                let call = v1::ToolCall::new(tool_call_id.clone(), title.clone())
                    .name(tool_name.clone())
                    .kind(kind)
                    .status(v1::ToolCallStatus::Pending)
                    .locations(locations.clone())
                    .raw_input(arguments.clone());
                self.pending_tools.push_back(TrackedToolCall {
                    tool_call_id,
                    tool_name,
                    title,
                    kind,
                    locations,
                    raw_input: arguments,
                });
                self.cx.send_notification(v1::SessionNotification::new(
                    self.session_id_wire.clone(),
                    v1::SessionUpdate::ToolCall(call),
                ))?;
            },
            RunEvent::ApprovalDecision {
                tool_name,
                approved: true,
                ..
            } => {
                if let Some(tracked) = self.pending_tools.iter().find(|t| t.tool_name == tool_name)
                {
                    let update = v1::ToolCallUpdate::new(
                        tracked.tool_call_id.clone(),
                        v1::ToolCallUpdateFields::new().status(v1::ToolCallStatus::InProgress),
                    );
                    self.cx.send_notification(v1::SessionNotification::new(
                        self.session_id_wire.clone(),
                        v1::SessionUpdate::ToolCallUpdate(update),
                    ))?;
                }
            },
            RunEvent::ToolResult {
                tool_name,
                success,
                output,
                error,
                ..
            } => {
                let tracked_idx = self
                    .pending_tools
                    .iter()
                    .position(|t| t.tool_name == tool_name);
                let tool_call_id = tracked_idx
                    .and_then(|idx| self.pending_tools.remove(idx))
                    .map(|t| t.tool_call_id)
                    .unwrap_or_else(|| v1::ToolCallId::new(self.entry.next_id("tool")));
                let status = if success {
                    v1::ToolCallStatus::Completed
                } else {
                    v1::ToolCallStatus::Failed
                };
                let display_text = if success {
                    output.clone().unwrap_or_default()
                } else {
                    error.clone().or_else(|| output.clone()).unwrap_or_default()
                };
                let content = if display_text.is_empty() {
                    Vec::new()
                } else {
                    vec![v1::ToolCallContent::from(v1::ContentBlock::Text(
                        v1::TextContent::new(display_text),
                    ))]
                };
                let mut raw_output = serde_json::json!({
                    "success": success,
                    "output": output,
                    "error": error,
                });
                if let Some(exit_code) =
                    extract_shell_exit_code(&tool_name, output.as_deref(), error.as_deref())
                {
                    raw_output["exit_code"] = serde_json::json!(exit_code);
                }
                let fields = v1::ToolCallUpdateFields::new()
                    .status(status)
                    .content(content)
                    .raw_output(raw_output);
                self.cx.send_notification(v1::SessionNotification::new(
                    self.session_id_wire.clone(),
                    v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                        tool_call_id,
                        fields,
                    )),
                ))?;
            },
            _ => {},
        }
        Ok(())
    }

    fn flush_final_output(&mut self, output: &AgentOutput) -> Result<(), Error> {
        reconcile_final_output_notifications(
            self.entry,
            self.session_id_wire,
            self.cx,
            &self.current_message_id,
            &self.streamed_text_in_current_message,
            output,
        )
    }
}

async fn request_acp_permission(
    entry: &SessionEntry,
    session_id_wire: &v1::SessionId,
    tracker: &RunEventTracker<'_>,
    approval_req: ToolApprovalRequest,
    turn_cancel: &TurnCancellation,
    req_cancel: &agent_client_protocol::RequestCancellation,
    cx: &ConnectionTo<Client>,
) -> bool {
    let ToolApprovalRequest {
        tool_name,
        description,
        arguments,
        cacheable,
        response,
    } = approval_req;

    if cacheable && let Some(&remembered) = entry.remembered_permissions.lock().get(&tool_name) {
        let _ = response.send(remembered);
        return true;
    }

    let tracked = tracker
        .pending_tools
        .iter()
        .rev()
        .find(|t| t.tool_name == tool_name)
        .cloned();

    let (tool_call_id, title, kind, locations, raw_input) = match tracked {
        Some(t) => (t.tool_call_id, t.title, t.kind, t.locations, t.raw_input),
        None => (
            v1::ToolCallId::new(entry.next_id("tool")),
            format_tool_title(&tool_name, &arguments),
            infer_tool_kind(&tool_name),
            extract_tool_locations(&tool_name, &arguments, &entry.cwd),
            arguments,
        ),
    };

    let full_title = if description.trim().is_empty() {
        title
    } else {
        format!("{title} ({})", description.trim())
    };

    let tool_call_update = v1::ToolCallUpdate::new(
        tool_call_id,
        v1::ToolCallUpdateFields::new()
            .title(full_title)
            .name(tool_name.clone())
            .kind(kind)
            .status(v1::ToolCallStatus::Pending)
            .locations(locations)
            .raw_input(raw_input),
    );

    let mut options = vec![v1::PermissionOption::new(
        PERMISSION_ALLOW_ONCE,
        "Allow once",
        v1::PermissionOptionKind::AllowOnce,
    )];
    if cacheable {
        options.push(v1::PermissionOption::new(
            PERMISSION_ALLOW_ALWAYS,
            "Always allow in this session",
            v1::PermissionOptionKind::AllowAlways,
        ));
    }
    options.push(v1::PermissionOption::new(
        PERMISSION_REJECT_ONCE,
        "Reject once",
        v1::PermissionOptionKind::RejectOnce,
    ));
    if cacheable {
        options.push(v1::PermissionOption::new(
            PERMISSION_REJECT_ALWAYS,
            "Always reject in this session",
            v1::PermissionOptionKind::RejectAlways,
        ));
    }

    let sent_request = cx.send_request(v1::RequestPermissionRequest::new(
        session_id_wire.clone(),
        tool_call_update,
        options.clone(),
    ));
    let cancel_handle = sent_request.cancellation_handle();

    let rpc_result = tokio::select! {
        biased;
        () = turn_cancel.cancelled() => {
            let _ = cancel_handle.cancel();
            let _ = response.send(false);
            return false;
        }
        () = req_cancel.cancelled() => {
            let _ = cancel_handle.cancel();
            let _ = response.send(false);
            return false;
        }
        res = sent_request.block_task() => res,
    };

    let approved = match rpc_result {
        Ok(perm_resp) => match perm_resp.outcome {
            v1::RequestPermissionOutcome::Selected(selected) => {
                let matched_kind = options
                    .iter()
                    .find(|opt| opt.option_id == selected.option_id)
                    .map(|opt| opt.kind);
                match matched_kind {
                    Some(v1::PermissionOptionKind::AllowOnce) => true,
                    Some(v1::PermissionOptionKind::AllowAlways) => {
                        if cacheable {
                            entry.remembered_permissions.lock().insert(tool_name, true);
                        }
                        true
                    },
                    Some(v1::PermissionOptionKind::RejectAlways) => {
                        if cacheable {
                            entry.remembered_permissions.lock().insert(tool_name, false);
                        }
                        false
                    },
                    Some(v1::PermissionOptionKind::RejectOnce) | None => false,
                    _ => false,
                }
            },
            v1::RequestPermissionOutcome::Cancelled => false,
            _ => false,
        },
        Err(err) => {
            tracing::warn!(error = %err, "session/request_permission failed; failing closed");
            false
        },
    };

    let _ = response.send(approved);
    true
}

async fn execute_interactive_step(
    engine: &mut dyn AgentEngine,
    entry: &SessionEntry,
    session_id_wire: &v1::SessionId,
    prompt_text: &str,
    images: &[ImageAttachment],
    turn_cancel: &TurnCancellation,
    req_cancel: &agent_client_protocol::RequestCancellation,
    cx: &ConnectionTo<Client>,
) -> Result<TurnExecution, Error> {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (approval_tx, mut approval_rx) = mpsc::unbounded_channel();

    engine.set_event_sender(Some(event_tx));
    engine.set_approval_sender(Some(approval_tx));

    let mut tracker = RunEventTracker::new(entry, session_id_wire, cx);

    enum InteractiveOutcome {
        Completed {
            stop_reason: v1::StopReason,
            usage: Option<TokenUsage>,
            safety_limit: Option<serde_json::Value>,
        },
        Cancelled,
        StepError(anyhow::Error),
        ProtocolError(Error),
    }

    let outcome = {
        let step_future = engine.run_step_with_attachments(prompt_text, images);
        tokio::pin!(step_future);

        'step: loop {
            tokio::select! {
                biased;
                () = turn_cancel.cancelled() => {
                    break InteractiveOutcome::Cancelled;
                }
                () = req_cancel.cancelled() => {
                    break InteractiveOutcome::Cancelled;
                }
                Some(event) = event_rx.recv() => {
                    if let Err(err) = tracker.handle_event(event) {
                        break InteractiveOutcome::ProtocolError(err);
                    }
                }
                Some(approval_req) = approval_rx.recv() => {
                    while let Ok(event) = event_rx.try_recv() {
                        if let Err(err) = tracker.handle_event(event) {
                            break;
                        }
                    }
                    let keep_running = request_acp_permission(
                        entry,
                        session_id_wire,
                        &tracker,
                        approval_req,
                        turn_cancel,
                        req_cancel,
                        cx,
                    )
                    .await;
                    if !keep_running {
                        break InteractiveOutcome::Cancelled;
                    }
                }
                res = &mut step_future => {
                    while let Ok(event) = event_rx.try_recv() {
                        if let Err(err) = tracker.handle_event(event) {
                            break 'step InteractiveOutcome::ProtocolError(err);
                        }
                    }
                    match res {
                        Ok(output) => {
                            if let Err(err) = tracker.flush_final_output(&output) {
                                break InteractiveOutcome::ProtocolError(err);
                            }
                            break InteractiveOutcome::Completed {
                                stop_reason: map_stop_reason(output.finish_reason.as_deref()),
                                usage: output.token_usage,
                                safety_limit: extract_safety_limit_meta(
                                    output.finish_reason.as_deref(),
                                    output.safety.limit_hit.as_ref(),
                                ),
                            };
                        }
                        Err(err) => {
                            if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
                                break InteractiveOutcome::Cancelled;
                            }
                            break InteractiveOutcome::StepError(err);
                        }
                    }
                }
            }
        }
    };

    engine.set_event_sender(None);
    engine.set_approval_sender(None);

    match outcome {
        InteractiveOutcome::Completed {
            stop_reason,
            usage,
            safety_limit,
        } => Ok(TurnExecution::Completed {
            stop_reason,
            usage,
            safety_limit,
        }),
        InteractiveOutcome::Cancelled => {
            let usage = engine.last_turn_usage();
            if let Some(ref u) = usage {
                tracing::info!(
                    session_id = %entry.session_id,
                    input_tokens = u.prompt_tokens,
                    output_tokens = u.completion_tokens,
                    cached_tokens = u.cached_tokens,
                    total_tokens = u.total_tokens,
                    "ACP prompt turn cancelled with partial token usage"
                );
            }
            Ok(TurnExecution::Cancelled { usage })
        },
        InteractiveOutcome::StepError(err) => {
            let usage = engine.last_turn_usage();
            if let Some(ref u) = usage {
                tracing::warn!(
                    session_id = %entry.session_id,
                    input_tokens = u.prompt_tokens,
                    output_tokens = u.completion_tokens,
                    cached_tokens = u.cached_tokens,
                    total_tokens = u.total_tokens,
                    error = %err,
                    "ACP prompt turn failed with partial token usage"
                );
            }
            Ok(TurnExecution::Failed {
                error: prompt_error_with_usage(&err, usage.as_ref()),
                usage,
            })
        },
        InteractiveOutcome::ProtocolError(err) => Err(err),
    }
}

/// Agent Client Protocol (ACP) v1 compatibility server for Spec-AI.
pub struct AcpServer {
    state: Arc<ServerState>,
}

impl std::fmt::Debug for AcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpServer").finish_non_exhaustive()
    }
}

impl AcpServer {
    /// Construct a new [`AcpServer`] from [`AcpServerOptions`].
    pub fn new(options: AcpServerOptions) -> anyhow::Result<Self> {
        Ok(Self {
            state: Arc::new(ServerState::new(options)?),
        })
    }

    /// Convert this server into an ACP v1 `Agent` connection component that can
    /// be connected to `Stdio`, `ByteStreams`, `Channel`, or an in-process `Client.v1()`.
    pub fn into_agent(self) -> impl ConnectTo<Client> {
        let init_state = self.state.clone();
        let new_session_state = self.state.clone();
        let load_session_state = self.state.clone();
        let resume_session_state = self.state.clone();
        let list_sessions_state = self.state.clone();
        let set_title_state = self.state.clone();
        let close_session_state = self.state.clone();
        let prompt_state = self.state.clone();
        let cancel_state = self.state;

        Agent
            .v1()
            .name("spec-ai")
            .on_receive_request(
                async move |initialize: v1::InitializeRequest, responder, _cx| {
                    let response = v1::InitializeResponse::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    )
                    .agent_info(
                        v1::Implementation::new("spec-ai", env!("CARGO_PKG_VERSION"))
                            .title("SpecAI"),
                    )
                    .agent_capabilities(ServerState::capabilities())
                    .auth_methods(ServerState::auth_methods(
                        &initialize.client_capabilities,
                        init_state.options.config_path.as_deref(),
                    ));
                    responder.respond(response)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::NewSessionRequest, responder, cx| {
                    let state = new_session_state.clone();
                    cx.spawn(async move {
                        let result = state.handle_new_session(request).await;
                        responder.respond_with_result(result)
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::LoadSessionRequest, responder, cx| {
                    let state = load_session_state.clone();
                    let sid = request.session_id.0.to_string();
                    let gate = state.acquire_session_op_gate(&sid);
                    let spawned_cx = cx.clone();
                    cx.spawn(async move {
                        let guard = gate.lock().await;
                        let result = state.handle_load_session(request, &spawned_cx).await;
                        drop(guard);
                        state.cleanup_session_op_gate(&sid, gate);
                        responder.respond_with_result(result)
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::ResumeSessionRequest, responder, cx| {
                    let state = resume_session_state.clone();
                    let sid = request.session_id.0.to_string();
                    let gate = state.acquire_session_op_gate(&sid);
                    cx.spawn(async move {
                        let guard = gate.lock().await;
                        let result = state.handle_resume_session(request).await;
                        drop(guard);
                        state.cleanup_session_op_gate(&sid, gate);
                        responder.respond_with_result(result)
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::ListSessionsRequest, responder, cx| {
                    let state = list_sessions_state.clone();
                    cx.spawn(async move {
                        let result = state.handle_list_sessions(request).await;
                        responder.respond_with_result(result)
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::SetSessionTitleRequest, responder, cx| {
                    let state = set_title_state.clone();
                    let sid = request.session_id.0.to_string();
                    let gate = state.acquire_session_op_gate(&sid);
                    cx.spawn(async move {
                        let guard = gate.lock().await;
                        let result = state.handle_set_session_title(request).await;
                        drop(guard);
                        state.cleanup_session_op_gate(&sid, gate);
                        responder.respond_with_result(result)
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::CloseSessionRequest, responder, cx| {
                    let state = close_session_state.clone();
                    let sid = request.session_id.0.to_string();
                    state.cancel_session_turns(&sid);
                    let gate = state.acquire_session_op_gate(&sid);
                    cx.spawn(async move {
                        let guard = gate.lock().await;
                        let result = state.handle_close_session(request).await;
                        drop(guard);
                        state.cleanup_session_op_gate(&sid, gate);
                        responder.respond_with_result(result)
                    })
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notification: v1::CancelNotification, _cx| {
                    let session_id = notification.session_id.0.as_ref();
                    cancel_state.cancel_session_turns(session_id);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: v1::PromptRequest,
                            responder: Responder<v1::PromptResponse>,
                            cx: ConnectionTo<Client>| {
                    prompt_state.dispatch_prompt_request(request, responder, cx)
                },
                agent_client_protocol::on_receive_request!(),
            )
    }

    /// Serve ACP JSON-RPC 2.0 frames over standard input and standard output.
    ///
    /// Marks the terminal as frontend-owned so built-in interactive tools never
    /// read `stdin` or write non-protocol bytes to `stdout`.
    pub async fn serve_stdio(self) -> anyhow::Result<()> {
        spec_ai_core::tools::builtin::set_frontend_owns_terminal(true);
        self.serve_streams(tokio::io::stdin(), tokio::io::stdout())
            .await
    }

    /// Serve ACP JSON-RPC 2.0 frames over arbitrary Tokio async byte streams.
    pub async fn serve_streams<R, W>(self, reader: R, writer: W) -> anyhow::Result<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let transport = ByteStreams::new(writer.compat_write(), reader.compat());
        self.serve_transport(transport).await
    }

    /// Serve ACP over any `agent_client_protocol` transport implementing [`ConnectTo<Agent>`].
    pub async fn serve_transport(self, transport: impl ConnectTo<Agent>) -> anyhow::Result<()> {
        self.into_agent()
            .connect_to(transport)
            .await
            .map_err(|err| anyhow::anyhow!("ACP connection failed: {err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_response_with_usage_serializes_meta_usage_camel_case() {
        let usage = TokenUsage {
            prompt_tokens: 420,
            completion_tokens: 85,
            total_tokens: 505,
            cached_tokens: 300,
        };
        let response = prompt_response_with_meta(v1::StopReason::EndTurn, Some(&usage), None);
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["stopReason"], "end_turn");
        assert_eq!(
            json["_meta"]["usage"],
            serde_json::json!({
                "inputTokens": 420,
                "outputTokens": 85,
                "cachedTokens": 300,
                "totalTokens": 505,
            })
        );
        assert!(json["_meta"].get("safetyLimit").is_none());
    }

    #[test]
    fn prompt_response_without_usage_omits_meta() {
        let response = prompt_response_with_meta(v1::StopReason::EndTurn, None, None);
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["stopReason"], "end_turn");
        assert!(json.get("_meta").is_none());
    }

    #[test]
    fn prompt_response_includes_safety_limit_meta_on_safety_stops() {
        use spec_ai_core::agent::SafetyLimitHit;

        let usage = TokenUsage {
            prompt_tokens: 1_000,
            completion_tokens: 200,
            total_tokens: 1_200,
            cached_tokens: 400,
        };

        let cases = [
            (
                "max_tool_output_bytes",
                65_536_u64,
                120_000_u64,
                "max_turn_requests",
            ),
            ("max_repeated_tool_calls", 3_u64, 4_u64, "max_turn_requests"),
            (
                "max_tool_loop_iterations",
                12_u64,
                13_u64,
                "max_turn_requests",
            ),
            (
                "max_total_tokens_per_run",
                1_000_u64,
                1_200_u64,
                "max_tokens",
            ),
        ];

        for (limit, configured, observed, expected_stop_reason) in cases {
            let hit = SafetyLimitHit {
                limit: limit.to_string(),
                configured,
                observed,
                message: format!(
                    "Stopped because recursion/cost safety limit was reached: {limit} (configured {configured}, observed {observed})."
                ),
            };
            let finish_reason = hit.finish_reason();
            let stop_reason = map_stop_reason(Some(&finish_reason));
            let safety_limit = extract_safety_limit_meta(Some(&finish_reason), Some(&hit));
            let response = prompt_response_with_meta(stop_reason, Some(&usage), safety_limit);
            let json = serde_json::to_value(&response).unwrap();

            assert_eq!(json["stopReason"], expected_stop_reason);
            assert_eq!(
                json["_meta"]["safetyLimit"],
                serde_json::json!({
                    "limit": limit,
                    "configured": configured,
                    "observed": observed,
                    "message": hit.message,
                })
            );
            assert_eq!(json["_meta"]["usage"]["totalTokens"], 1_200);
        }

        // Safety limit without usage still populates _meta.safetyLimit.
        let hit = SafetyLimitHit {
            limit: "max_tool_output_bytes".to_string(),
            configured: 8_192,
            observed: 16_384,
            message: "Stopped because recursion/cost safety limit was reached: max_tool_output_bytes (configured 8192, observed 16384).".to_string(),
        };
        let finish_reason = hit.finish_reason();
        let response = prompt_response_with_meta(
            map_stop_reason(Some(&finish_reason)),
            None,
            extract_safety_limit_meta(Some(&finish_reason), Some(&hit)),
        );
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["stopReason"], "max_turn_requests");
        assert!(json["_meta"].get("usage").is_none());
        assert_eq!(
            json["_meta"]["safetyLimit"]["limit"],
            "max_tool_output_bytes"
        );
        assert_eq!(json["_meta"]["safetyLimit"]["configured"], 8_192);
        assert_eq!(json["_meta"]["safetyLimit"]["observed"], 16_384);
    }

    #[test]
    fn prompt_error_with_usage_attaches_usage_and_message() {
        let usage = TokenUsage {
            prompt_tokens: 420,
            completion_tokens: 85,
            total_tokens: 505,
            cached_tokens: 300,
        };
        let err =
            prompt_error_with_usage(&anyhow::anyhow!("provider tool_use_failed"), Some(&usage));
        assert_eq!(err.code, agent_client_protocol::ErrorCode::INTERNAL_ERROR);
        let data = err.data.expect("error data should be populated");
        assert_eq!(data["message"], "provider tool_use_failed");
        assert_eq!(
            data["usage"],
            serde_json::json!({
                "inputTokens": 420,
                "outputTokens": 85,
                "cachedTokens": 300,
                "totalTokens": 505,
            })
        );
    }

    #[test]
    fn prompt_error_without_usage_preserves_plain_string_data() {
        let err = prompt_error_with_usage(&anyhow::anyhow!("connection refused"), None);
        assert_eq!(err.code, agent_client_protocol::ErrorCode::INTERNAL_ERROR);
        assert_eq!(err.data, Some(serde_json::json!("connection refused")));
    }

    #[test]
    fn initialize_auth_methods_advertises_terminal_auth_when_supported() {
        let mut caps_v1 = v1::ClientCapabilities::new();
        caps_v1.auth.terminal = true;
        let methods = ServerState::auth_methods(&caps_v1, None);
        assert_eq!(methods.len(), 1);
        let serialized = serde_json::to_value(&methods[0]).unwrap();
        assert_eq!(serialized["type"], "terminal");
        assert_eq!(serialized["id"], "spec-ai-terminal-login");
        assert_eq!(serialized["args"], serde_json::json!(["login"]));
        assert_eq!(serialized["_meta"]["terminal-auth"]["command"], "spec-ai");
        assert_eq!(
            serialized["_meta"]["terminal-auth"]["args"],
            serde_json::json!(["login"])
        );

        let mut meta = v1::Meta::new();
        meta.insert("terminal-auth".to_string(), serde_json::json!(true));
        let caps_meta = v1::ClientCapabilities::new().meta(meta);
        let methods_meta = ServerState::auth_methods(&caps_meta, None);
        assert_eq!(methods_meta.len(), 1);
        assert_eq!(methods_meta[0].id().0.as_ref(), "spec-ai-terminal-login");
    }

    #[test]
    fn initialize_auth_methods_forwards_explicit_config_path() {
        let mut caps = v1::ClientCapabilities::new();
        caps.auth.terminal = true;
        let methods = ServerState::auth_methods(&caps, Some(Path::new("/tmp/custom-spec-ai.toml")));
        assert_eq!(methods.len(), 1);
        let serialized = serde_json::to_value(&methods[0]).unwrap();
        let expected_args = serde_json::json!(["login", "--config", "/tmp/custom-spec-ai.toml"]);
        assert_eq!(serialized["args"], expected_args);
        assert_eq!(serialized["_meta"]["terminal-auth"]["args"], expected_args);
    }

    #[test]
    fn initialize_auth_methods_omits_terminal_auth_when_unsupported() {
        let caps = v1::ClientCapabilities::new();
        assert!(ServerState::auth_methods(&caps, None).is_empty());
        assert!(
            ServerState::auth_methods(&caps, Some(Path::new("/tmp/custom-spec-ai.toml")))
                .is_empty()
        );
    }
}
