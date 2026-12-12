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
use spec_ai_core::agent::model::ModelStreamItem;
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
    ConvertedPrompt, derive_session_title, extract_prompt_input, extract_tool_locations,
    format_timestamp_ms, format_tool_title, infer_tool_kind, map_stop_reason,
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
    next_sequence: AtomicU64,
}

impl SessionEntry {
    fn next_id(&self, prefix: &str) -> String {
        let seq = self.next_sequence.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{prefix}-{seq}")
    }

    fn install_turn_cancellation(&self) -> Arc<TurnCancellation> {
        let next = Arc::new(TurnCancellation::new());
        let previous = self.active_turn.lock().replace(next.clone());
        if let Some(prev) = previous {
            prev.cancel();
        }
        next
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
}

impl ServerState {
    fn new(options: AcpServerOptions) -> anyhow::Result<Self> {
        let layout = StorageLayout::from_config(&options.config.database)?;
        Ok(Self {
            options,
            layout,
            projects: AsyncMutex::new(HashMap::new()),
            sessions: SyncMutex::new(HashMap::new()),
        })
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
        let jobs = JobRuntime::new(persistence.clone(), store.jobs_root())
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
    ) -> Result<Box<dyn AgentEngine>, Error> {
        let (agent_name, profile) = self
            .select_agent_profile(&project.persistence, cwd)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;

        let record = project
            .persistence
            .ensure_session(session_id, Some(&agent_name))
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
        let _ = project.store.publish_session(&record);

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
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;

        engine
            .configure_jobs(config.clone(), project.jobs.clone())
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
        engine.set_speak_responses(false);
        engine.set_safety_config(config.safety.clone());
        engine.set_approval_config(config.approval.clone());
        engine.set_approval_override(self.options.approval_override);
        engine.set_usage_purpose(UsagePurpose::Acp);

        let mcp_config = self.build_mcp_config(project, mcp_servers);
        if mcp_config.enabled && !mcp_config.servers.is_empty() {
            engine
                .load_mcp(&mcp_config)
                .await
                .map_err(|err| Error::internal_error().data(format!("loading MCP: {err:#}")))?;
        }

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

    async fn handle_new_session(
        &self,
        request: v1::NewSessionRequest,
    ) -> Result<v1::NewSessionResponse, Error> {
        let cwd = Self::validate_cwd(&request.cwd, true)?;
        let project = self.open_or_get_project(&cwd).await?;
        let session_id = new_session_id();
        let engine = self
            .build_engine(&project, &session_id, &cwd, &request.mcp_servers)
            .await?;

        let entry = Arc::new(SessionEntry {
            session_id: session_id.clone(),
            cwd,
            project,
            engine: AsyncMutex::new(engine),
            active_turn: SyncMutex::new(None),
            remembered_permissions: SyncMutex::new(HashMap::new()),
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
    ) -> Result<(Arc<SessionEntry>, Vec<(MessageRole, i64, String)>), Error> {
        let cwd = Self::validate_cwd(cwd_raw, true)?;
        let session_id = session_id_wire.0.as_ref();
        validate_session_id(session_id)
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;

        let project = self.open_or_get_project(&cwd).await?;
        let exists = project
            .persistence
            .get_session(session_id)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?
            .is_some();
        if !exists {
            return Err(v1::Error::session_not_found(session_id_wire.clone()).into());
        }

        let mut engine = self
            .build_engine(&project, session_id, &cwd, mcp_servers)
            .await?;
        engine
            .load_history(HISTORY_REPLAY_LIMIT)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;

        let replay: Vec<(MessageRole, i64, String)> = engine
            .conversation_history()
            .iter()
            .filter(|m| {
                matches!(
                    m.role,
                    MessageRole::User | MessageRole::Assistant | MessageRole::Agent(_)
                )
            })
            .map(|m| (m.role.clone(), m.id, m.content.clone()))
            .collect();

        let entry = Arc::new(SessionEntry {
            session_id: session_id.to_string(),
            cwd,
            project,
            engine: AsyncMutex::new(engine),
            active_turn: SyncMutex::new(None),
            remembered_permissions: SyncMutex::new(HashMap::new()),
            next_sequence: AtomicU64::new(0),
        });
        if let Some(prev) = self
            .sessions
            .lock()
            .insert(session_id.to_string(), entry.clone())
        {
            prev.cancel_active_turn();
        }

        Ok((entry, replay))
    }

    async fn handle_load_session(
        &self,
        request: v1::LoadSessionRequest,
        cx: &ConnectionTo<Client>,
    ) -> Result<v1::LoadSessionResponse, Error> {
        let (_entry, replay) = self
            .restore_session_entry(&request.session_id, &request.cwd, &request.mcp_servers)
            .await?;

        for (role, id, content) in replay {
            let chunk =
                v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(content)))
                    .message_id(v1::MessageId::new(format!("history-{id}")));
            let update = match role {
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
        let (_entry, _replay) = self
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

        let root = resolve_project_root(filter_cwd)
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
                .map(|record| {
                    build_session_info(
                        record.session_id,
                        project_root.clone(),
                        record.title,
                        record.updated_at_ms,
                    )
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
            .map(|lookup| {
                build_session_info(
                    lookup.session_id,
                    lookup.project.root,
                    lookup.title,
                    lookup.updated_at_ms,
                )
            })
            .collect())
    }

    async fn handle_list_sessions(
        &self,
        request: v1::ListSessionsRequest,
    ) -> Result<v1::ListSessionsResponse, Error> {
        let offset: usize = match &request.cursor {
            Some(cursor) => cursor
                .parse::<usize>()
                .map_err(|_| Error::invalid_params().data("invalid pagination cursor"))?,
            None => 0,
        };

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
                        lookup.project.root,
                        lookup.title,
                        lookup.updated_at_ms,
                    )
                })
                .collect()
        };

        let total = all_items.len();
        let page: Vec<v1::SessionInfo> = all_items
            .into_iter()
            .skip(offset)
            .take(LIST_SESSIONS_PAGE_SIZE)
            .collect();
        let next_end = offset.saturating_add(page.len());
        let next_cursor = (next_end < total).then(|| next_end.to_string());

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
        if project
            .persistence
            .get_session(session_id)
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?
            .is_none()
        {
            return Err(v1::Error::session_not_found(request.session_id).into());
        }
        project
            .persistence
            .set_session_title(session_id, Some(&normalized))
            .map_err(|err| Error::internal_error().data(format!("{err:#}")))?;
        if let Ok(Some(record)) = project.persistence.get_session(session_id) {
            let _ = project.store.publish_session(&record);
        }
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
        entry.cancel_active_turn();
        let _ = entry.project.persistence.mark_session_exit(session_id);
        if let Ok(Some(record)) = entry.project.persistence.get_session(session_id) {
            let _ = entry.project.store.publish_session(&record);
        }
        let _ = entry.project.persistence.checkpoint();
        Ok(v1::CloseSessionResponse::new())
    }

    fn dispatch_prompt_request(
        &self,
        request: v1::PromptRequest,
        responder: Responder<v1::PromptResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let session_id_str = request.session_id.0.as_ref();
        validate_session_id(session_id_str)
            .map_err(|err| Error::invalid_params().data(format!("{err:#}")))?;

        let Some(entry) = self.sessions.lock().get(session_id_str).cloned() else {
            return responder
                .respond_with_error(v1::Error::session_not_found(request.session_id).into());
        };

        let converted = match extract_prompt_input(&request.prompt) {
            Ok(prompt) => prompt,
            Err(err) => return responder.respond_with_error(err),
        };

        // Install the cancellation token synchronously inside the dispatch loop
        // before spawning, so a subsequent `session/cancel` notification cannot race.
        let turn_cancel = entry.install_turn_cancellation();
        let session_id_wire = request.session_id;
        let spawned_cx = cx.clone();

        cx.spawn(run_spawned_prompt_turn(
            entry,
            session_id_wire,
            converted,
            turn_cancel,
            responder,
            spawned_cx,
        ))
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
    entry: Arc<SessionEntry>,
    session_id_wire: v1::SessionId,
    converted: ConvertedPrompt,
    turn_cancel: Arc<TurnCancellation>,
    responder: Responder<v1::PromptResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), Error> {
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

    match execution {
        Ok(TurnExecution::Completed(stop_reason)) => {
            responder.respond(v1::PromptResponse::new(stop_reason))
        },
        Ok(TurnExecution::Cancelled) => {
            responder.respond(v1::PromptResponse::new(v1::StopReason::Cancelled))
        },
        Err(err) => responder.respond_with_error(err),
    }
}

fn should_use_stream_step(engine: &dyn AgentEngine) -> bool {
    if !engine.supports_streaming() {
        return false;
    }
    if engine
        .profile()
        .allowed_tools
        .as_ref()
        .is_some_and(Vec::is_empty)
    {
        return true;
    }
    engine
        .model_provider()
        .is_some_and(|provider| matches!(provider.kind().as_str(), "mock" | "ollama"))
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

enum TurnExecution {
    Completed(v1::StopReason),
    Cancelled,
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
        return Ok(TurnExecution::Cancelled);
    }

    let mut engine = tokio::select! {
        biased;
        () = turn_cancel.cancelled() => return Ok(TurnExecution::Cancelled),
        () = req_cancel.cancelled() => return Ok(TurnExecution::Cancelled),
        guard = entry.engine.lock() => guard,
    };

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
        () = turn_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled)),
        () = req_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled)),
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
    let mut token_usage = None;
    let mut finish_reason = None;

    loop {
        let next_item = tokio::select! {
            biased;
            () = turn_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled)),
            () = req_cancel.cancelled() => return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled)),
            item = stream.next() => item,
        };

        let Some(item_result) = next_item else {
            break;
        };

        match item_result {
            Ok(ModelStreamItem::Content(chunk)) => {
                if !chunk.is_empty() {
                    accumulated.push_str(&chunk);
                    let content_chunk =
                        v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(chunk)))
                            .message_id(message_id.clone());
                    if let Err(err) = cx.send_notification(v1::SessionNotification::new(
                        session_id_wire.clone(),
                        v1::SessionUpdate::AgentMessageChunk(content_chunk),
                    )) {
                        return StreamingAttempt::Finished(Err(err));
                    }
                }
            },
            Ok(ModelStreamItem::Usage(usage)) => {
                token_usage = Some(usage);
            },
            Ok(ModelStreamItem::FinishReason(reason)) => {
                finish_reason = Some(reason);
            },
            Err(err) => {
                if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
                    return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled));
                }
                return StreamingAttempt::Finished(Err(
                    Error::internal_error().data(format!("{err:#}"))
                ));
            },
        }
    }

    drop(stream);

    if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
        return StreamingAttempt::Finished(Ok(TurnExecution::Cancelled));
    }

    match engine
        .finalize_streaming_step(&accumulated, token_usage, finish_reason)
        .await
    {
        Ok(output) => StreamingAttempt::Finished(Ok(TurnExecution::Completed(map_stop_reason(
            output.finish_reason.as_deref(),
        )))),
        Err(err) => {
            if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
                StreamingAttempt::Finished(Ok(TurnExecution::Cancelled))
            } else {
                StreamingAttempt::Finished(Err(Error::internal_error().data(format!("{err:#}"))))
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

struct RunEventTracker<'a> {
    entry: &'a SessionEntry,
    session_id_wire: &'a v1::SessionId,
    cx: &'a ConnectionTo<Client>,
    current_message_id: v1::MessageId,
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
            streamed_text_in_current_message: String::new(),
            pending_tools: VecDeque::new(),
        }
    }

    fn handle_event(&mut self, event: RunEvent) -> Result<(), Error> {
        match event {
            RunEvent::MessageStarted { .. } => {
                self.current_message_id = v1::MessageId::new(self.entry.next_id("msg"));
                self.streamed_text_in_current_message.clear();
            },
            RunEvent::MessageDelta { content, .. } => {
                if !content.is_empty() {
                    self.streamed_text_in_current_message.push_str(&content);
                    let chunk = v1::ContentChunk::new(v1::ContentBlock::Text(
                        v1::TextContent::new(content),
                    ))
                    .message_id(self.current_message_id.clone());
                    self.cx.send_notification(v1::SessionNotification::new(
                        self.session_id_wire.clone(),
                        v1::SessionUpdate::AgentMessageChunk(chunk),
                    ))?;
                }
            },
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
                let raw_output = serde_json::json!({
                    "success": success,
                    "output": output,
                    "error": error,
                });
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
        if self.streamed_text_in_current_message.is_empty() && !output.response.is_empty() {
            let chunk = v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(
                output.response.clone(),
            )))
            .message_id(self.current_message_id.clone());
            self.cx.send_notification(v1::SessionNotification::new(
                self.session_id_wire.clone(),
                v1::SessionUpdate::AgentMessageChunk(chunk),
            ))?;
        }
        Ok(())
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
        response,
    } = approval_req;

    if let Some(&remembered) = entry.remembered_permissions.lock().get(&tool_name) {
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

    let options = vec![
        v1::PermissionOption::new(
            PERMISSION_ALLOW_ONCE,
            "Allow once",
            v1::PermissionOptionKind::AllowOnce,
        ),
        v1::PermissionOption::new(
            PERMISSION_ALLOW_ALWAYS,
            "Always allow in this session",
            v1::PermissionOptionKind::AllowAlways,
        ),
        v1::PermissionOption::new(
            PERMISSION_REJECT_ONCE,
            "Reject once",
            v1::PermissionOptionKind::RejectOnce,
        ),
        v1::PermissionOption::new(
            PERMISSION_REJECT_ALWAYS,
            "Always reject in this session",
            v1::PermissionOptionKind::RejectAlways,
        ),
    ];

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
                        entry.remembered_permissions.lock().insert(tool_name, true);
                        true
                    },
                    Some(v1::PermissionOptionKind::RejectAlways) => {
                        entry.remembered_permissions.lock().insert(tool_name, false);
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

    let outcome = {
        let step_future = engine.run_step_with_attachments(prompt_text, images);
        tokio::pin!(step_future);

        loop {
            tokio::select! {
                biased;
                () = turn_cancel.cancelled() => {
                    break Ok(TurnExecution::Cancelled);
                }
                () = req_cancel.cancelled() => {
                    break Ok(TurnExecution::Cancelled);
                }
                Some(event) = event_rx.recv() => {
                    if let Err(err) = tracker.handle_event(event) {
                        break Err(err);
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
                        break Ok(TurnExecution::Cancelled);
                    }
                }
                res = &mut step_future => {
                    while let Ok(event) = event_rx.try_recv() {
                        tracker.handle_event(event)?;
                    }
                    match res {
                        Ok(output) => {
                            tracker.flush_final_output(&output)?;
                            break Ok(TurnExecution::Completed(map_stop_reason(
                                output.finish_reason.as_deref(),
                            )));
                        }
                        Err(err) => {
                            if turn_cancel.is_cancelled() || req_cancel.is_cancelled() {
                                break Ok(TurnExecution::Cancelled);
                            }
                            break Err(Error::internal_error().data(format!("{err:#}")));
                        }
                    }
                }
            }
        }
    };

    engine.set_event_sender(None);
    engine.set_approval_sender(None);

    outcome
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
                    let _ = &init_state;
                    let response = v1::InitializeResponse::new(initialize.protocol_version)
                        .agent_info(
                            v1::Implementation::new("spec-ai", env!("CARGO_PKG_VERSION"))
                                .title("SpecAI"),
                        )
                        .agent_capabilities(ServerState::capabilities());
                    responder.respond(response)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::NewSessionRequest, responder, _cx| {
                    let result = new_session_state.handle_new_session(request).await;
                    responder.respond_with_result(result)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::LoadSessionRequest, responder, cx| {
                    let result = load_session_state.handle_load_session(request, &cx).await;
                    responder.respond_with_result(result)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::ResumeSessionRequest, responder, _cx| {
                    let result = resume_session_state.handle_resume_session(request).await;
                    responder.respond_with_result(result)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::ListSessionsRequest, responder, _cx| {
                    let result = list_sessions_state.handle_list_sessions(request).await;
                    responder.respond_with_result(result)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::SetSessionTitleRequest, responder, _cx| {
                    let result = set_title_state.handle_set_session_title(request).await;
                    responder.respond_with_result(result)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: v1::CloseSessionRequest, responder, _cx| {
                    let result = close_session_state.handle_close_session(request).await;
                    responder.respond_with_result(result)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notification: v1::CancelNotification, _cx| {
                    let session_id = notification.session_id.0.as_ref();
                    if let Some(entry) = cancel_state.sessions.lock().get(session_id).cloned() {
                        entry.cancel_active_turn();
                    }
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
