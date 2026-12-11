use crate::types::*;
use anyhow::{Result, bail};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use serde_json::{Value, json};
use spec_ai_config::{
    config::a2a::A2aServerConfig,
    persistence::{Persistence, a2a::A2aTaskFilter},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, Semaphore};

#[async_trait::async_trait]
pub trait Executor: Send + Sync {
    /// Run with non-interactive approval, safety limits, and isolated history.
    async fn execute(&self, owner: &str, task: &Task) -> Result<ExecutionResult>;
}
pub struct ExecutionResult {
    pub state: TaskState,
    pub message: Option<String>,
    pub artifacts: Vec<Artifact>,
}
impl ExecutionResult {
    pub fn completed(text: impl Into<String>) -> Self {
        Self {
            state: TaskState::Completed,
            message: None,
            artifacts: vec![Artifact {
                artifact_id: uuid::Uuid::new_v4().to_string(),
                name: Some("result".into()),
                description: None,
                parts: vec![Part::text(text)],
                extra: Extra::new(),
            }],
        }
    }
}
/// Maps a bearer token to its principal.
pub type Authenticate = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
#[derive(Clone)]
pub struct Server {
    inner: Arc<Inner>,
}
struct Inner {
    persistence: Persistence,
    executor: Arc<dyn Executor>,
    authenticate: Authenticate,
    config: A2aServerConfig,
    card: AgentCard,
    /// Serializes admission, continuation, cancellation, and durable events.
    gate: Mutex<()>,
    slots: Arc<Semaphore>,
    jobs: Mutex<HashMap<String, tokio::task::AbortHandle>>,
}
impl Server {
    pub fn new(
        config: A2aServerConfig,
        persistence: Persistence,
        executor: Arc<dyn Executor>,
        authenticate: Authenticate,
        base_url: &str,
    ) -> Result<Self> {
        if !config.enabled {
            bail!("A2A server is disabled; set [a2a.server] enabled = true");
        }
        if !spec_ai_config::config::a2a::is_loopback_host(&config.host) {
            bail!("this adapter only serves loopback addresses");
        }
        if config.max_concurrent_tasks == 0 || config.task_timeout_secs == 0 {
            bail!("A2A task limits must be positive");
        }
        if config.push.enabled {
            bail!("push notification delivery is not implemented; disable a2a.server.push");
        }
        let mut extra = Extra::new();
        if !config.allow_unauthenticated_loopback {
            extra.insert(
                "securitySchemes".into(),
                json!({"bearer":{"httpAuthSecurityScheme":{"scheme":"Bearer"}}}),
            );
            extra.insert(
                "securityRequirements".into(),
                json!([{"schemes":{"bearer":{"list":[]}}}]),
            );
        }
        let card = AgentCard {
            name: config.name.clone().unwrap_or_else(|| "spec-ai".into()),
            description: config
                .description
                .clone()
                .unwrap_or_else(|| "Local spec-ai agent".into()),
            version: env!("CARGO_PKG_VERSION").into(),
            supported_interfaces: vec![AgentInterface {
                url: format!("{}/a2a", base_url.trim_end_matches('/')),
                protocol_binding: "JSONRPC".into(),
                protocol_version: VERSION.into(),
                extra: Extra::new(),
            }],
            capabilities: AgentCapabilities {
                streaming: true,
                ..Default::default()
            },
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: vec![
                json!({"id":"agent","name":"Agent","description":"Execute a task under project policy","tags":["agent"]}),
            ],
            extra,
        };
        let slots = Arc::new(Semaphore::new(config.max_concurrent_tasks));
        let server = Self {
            inner: Arc::new(Inner {
                persistence,
                executor,
                authenticate,
                config,
                card,
                gate: Mutex::new(()),
                slots,
                jobs: Mutex::new(HashMap::new()),
            }),
        };
        // Never replay side effects on restart. Interrupted tasks also fail;
        // persisted terminal snapshots are immutable.
        for row in server.inner.persistence.a2a_nonterminal_tasks()? {
            let mut task: Task = serde_json::from_str(&row.snapshot)?;
            task.status = TaskStatus::new(TaskState::Failed);
            let mut message = Message::user("Server restarted; execution was not replayed");
            message.role = "ROLE_AGENT".into();
            task.status.message = Some(message);
            server.save(&row.owner, &task)?;
            server.event(
                &task.id,
                StreamResponse::StatusUpdate(StatusUpdate {
                    task_id: task.id.clone(),
                    context_id: task.context_id.clone(),
                    status: task.status.clone(),
                    extra: Extra::new(),
                }),
            )?;
        }
        Ok(server)
    }
    pub fn router(&self) -> Router {
        Router::new()
            .route("/.well-known/agent-card.json", get(card))
            .route("/a2a", post(rpc))
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .with_state(self.clone())
    }
    pub fn card(&self) -> &AgentCard {
        &self.inner.card
    }
    fn save(&self, owner: &str, task: &Task) -> Result<()> {
        self.inner.persistence.a2a_task_put(
            &task.id,
            &task.context_id,
            owner,
            &task.status.state.wire(),
            task.status.state.terminal(),
            &serde_json::to_string(task)?,
        )
    }
    fn event(&self, id: &str, event: StreamResponse) -> Result<()> {
        let seq = self
            .inner
            .persistence
            .a2a_events(id, 0)?
            .last()
            .map_or(1, |(s, _)| s + 1);
        self.inner
            .persistence
            .a2a_event_append(id, seq, &serde_json::to_string(&event)?)
    }
    fn task(&self, owner: &str, id: &str) -> std::result::Result<Task, RpcError> {
        let row = self
            .inner
            .persistence
            .a2a_task_get(id)
            .map_err(|_| RpcError::internal())?
            .filter(|r| r.owner == owner)
            .ok_or_else(RpcError::not_found)?;
        serde_json::from_str(&row.snapshot).map_err(|_| RpcError::internal())
    }
    async fn send(
        &self,
        owner: &str,
        request: SendMessageRequest,
    ) -> std::result::Result<Task, RpcError> {
        let _gate = self.inner.gate.lock().await;
        let message = request.message;
        if message.message_id.is_empty()
            || message.role != "ROLE_USER"
            || message.parts.is_empty()
            || message.parts.iter().any(|p| !p.valid())
        {
            return Err(RpcError::invalid());
        }
        if message.parts.iter().any(|p| p.text.is_none()) {
            return Err(RpcError::new(-32005, "Only text input is supported"));
        }
        if let Some(config) = &request.configuration {
            if config.task_push_notification_config.is_some() {
                return Err(RpcError::new(-32003, "Push notifications not supported"));
            }
            if !config.accepted_output_modes.is_empty()
                && !config
                    .accepted_output_modes
                    .iter()
                    .any(|m| m == "text/plain")
            {
                return Err(RpcError::new(-32005, "Only text/plain output is supported"));
            }
        }
        let id = message
            .task_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        // Claim only after validating context and ownership.
        let mut task = if message.task_id.is_some() {
            let task = self.task(owner, &id)?;
            if message
                .context_id
                .as_deref()
                .is_some_and(|c| c != task.context_id)
            {
                return Err(RpcError::invalid());
            }
            task
        } else {
            let context = message
                .context_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            // A supplied context must not belong to a different principal.
            let owners = self
                .inner
                .persistence
                .a2a_context_owners(&context)
                .map_err(|_| RpcError::internal())?;
            if owners.iter().any(|o| o != owner) {
                return Err(RpcError::not_found());
            }
            Task {
                id: id.clone(),
                context_id: context,
                status: TaskStatus::new(TaskState::Submitted),
                artifacts: None,
                history: Some(Vec::new()),
                extra: Extra::new(),
            }
        };
        if let Some(existing) = self
            .inner
            .persistence
            .a2a_claim_message(owner, &message.message_id, &id)
            .map_err(|_| RpcError::internal())?
        {
            return self.task(owner, &existing);
        }
        if message.task_id.is_some() && !task.status.state.interrupted() {
            return Err(RpcError::new(-32004, "Task is not awaiting input"));
        }
        let permit = self
            .inner
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| RpcError::new(-32004, "Task capacity reached"))?;
        task.history.get_or_insert_default().push(message);
        task.status = TaskStatus::new(TaskState::Submitted);
        self.save(owner, &task).map_err(|_| RpcError::internal())?;
        self.event(&id, StreamResponse::Task(task.clone()))
            .map_err(|_| RpcError::internal())?;
        let server = self.clone();
        let owner = owner.to_owned();
        let initial = task.clone();
        let job = tokio::spawn(async move {
            let _permit = permit;
            let _ = server.execute(&owner, initial).await;
        });
        self.inner.jobs.lock().await.insert(id, job.abort_handle());
        Ok(task)
    }
    async fn execute(&self, owner: &str, mut task: Task) -> Result<()> {
        {
            let _gate = self.inner.gate.lock().await;
            if self.task(owner, &task.id)?.status.state.terminal() {
                return Ok(());
            }
            task.status = TaskStatus::new(TaskState::Working);
            self.save(owner, &task)?;
            self.event(
                &task.id,
                StreamResponse::StatusUpdate(StatusUpdate {
                    task_id: task.id.clone(),
                    context_id: task.context_id.clone(),
                    status: task.status.clone(),
                    extra: Extra::new(),
                }),
            )?;
        }
        let result = tokio::time::timeout(
            Duration::from_secs(self.inner.config.task_timeout_secs),
            self.inner.executor.execute(owner, &task),
        )
        .await;
        let _gate = self.inner.gate.lock().await;
        if self.task(owner, &task.id)?.status.state.terminal() {
            return Ok(());
        }
        let result = match result {
            Ok(Ok(result)) => result,
            _ => ExecutionResult {
                state: TaskState::Failed,
                message: Some("Task execution failed or timed out".into()),
                artifacts: Vec::new(),
            },
        };
        if !(result.state.terminal() || result.state.interrupted()) {
            bail!("executor returned an invalid final state");
        }
        for artifact in &result.artifacts {
            self.event(
                &task.id,
                StreamResponse::ArtifactUpdate(ArtifactUpdate {
                    task_id: task.id.clone(),
                    context_id: task.context_id.clone(),
                    artifact: artifact.clone(),
                    append: Some(false),
                    last_chunk: Some(true),
                    extra: Extra::new(),
                }),
            )?;
        }
        task.artifacts = (!result.artifacts.is_empty()).then_some(result.artifacts);
        task.status = TaskStatus::new(result.state);
        if let Some(text) = result.message {
            let mut message = Message::user(text);
            message.role = "ROLE_AGENT".into();
            message.task_id = Some(task.id.clone());
            message.context_id = Some(task.context_id.clone());
            task.history.get_or_insert_default().push(message.clone());
            task.status.message = Some(message);
        }
        self.save(owner, &task)?;
        self.event(
            &task.id,
            StreamResponse::StatusUpdate(StatusUpdate {
                task_id: task.id.clone(),
                context_id: task.context_id.clone(),
                status: task.status.clone(),
                extra: Extra::new(),
            }),
        )?;
        self.inner.jobs.lock().await.remove(&task.id);
        Ok(())
    }
    async fn cancel(&self, owner: &str, id: &str) -> std::result::Result<Task, RpcError> {
        let _gate = self.inner.gate.lock().await;
        let mut task = self.task(owner, id)?;
        if task.status.state.terminal() {
            return Err(RpcError::new(-32002, "Task is not cancelable"));
        }
        if let Some(job) = self.inner.jobs.lock().await.remove(id) {
            job.abort();
        }
        task.status = TaskStatus::new(TaskState::Canceled);
        self.save(owner, &task).map_err(|_| RpcError::internal())?;
        self.event(
            id,
            StreamResponse::StatusUpdate(StatusUpdate {
                task_id: id.into(),
                context_id: task.context_id.clone(),
                status: task.status.clone(),
                extra: Extra::new(),
            }),
        )
        .map_err(|_| RpcError::internal())?;
        Ok(task)
    }
    async fn wait(&self, owner: &str, id: &str) -> std::result::Result<Task, RpcError> {
        loop {
            let task = self.task(owner, id)?;
            if task.status.state.terminal() || task.status.state.interrupted() {
                return Ok(task);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    fn sse(&self, owner: String, task: Task, id: Value, subscribe: bool) -> Response {
        let server = self.clone();
        let stream = async_stream::stream! {
            let mut seq = 0;
            if subscribe {
                let _gate = server.inner.gate.lock().await;
                match server.inner.persistence.a2a_events(&task.id, 0) {
                    Ok(events) => seq = events.last().map_or(0, |(s, _)| *s),
                    Err(_) => { yield Ok::<_, std::convert::Infallible>(Event::default().data(rpc_error(id.clone(), RpcError::internal()).to_string())); return; }
                }
                match server.task(&owner, &task.id) {
                    Ok(current) => {
                        let done = current.status.state.terminal() || current.status.state.interrupted();
                        yield Ok(Event::default().data(rpc_result(id.clone(), StreamResponse::Task(current)).to_string()));
                        if done { return; }
                    },
                    Err(error) => { yield Ok(Event::default().data(rpc_error(id.clone(), error).to_string())); return; }
                }
            }
            loop {
                match server.inner.persistence.a2a_events(&task.id, seq) {
                    Ok(events) => {
                        for (n, data) in events {
                            seq = n;
                            match serde_json::from_str::<StreamResponse>(&data) {
                                Ok(event) => {
                                    let done = event.final_event();
                                    yield Ok(Event::default().id(n.to_string()).data(rpc_result(id.clone(), event).to_string()));
                                    if done { return; }
                                },
                                Err(_) => { yield Ok(Event::default().data(rpc_error(id.clone(), RpcError::internal()).to_string())); return; }
                            }
                        }
                    },
                    Err(_) => { yield Ok(Event::default().data(rpc_error(id.clone(), RpcError::internal()).to_string())); return; }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        };
        Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response()
    }
}
async fn card(State(server): State<Server>) -> axum::Json<AgentCard> {
    axum::Json(server.inner.card.clone())
}
async fn rpc(State(server): State<Server>, headers: HeaderMap, bytes: Bytes) -> Response {
    let owner = if server.inner.config.allow_unauthenticated_loopback {
        Some("loopback".into())
    } else {
        headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .and_then(|token| (server.inner.authenticate)(token))
    };
    let Some(owner) = owner else {
        return (StatusCode::UNAUTHORIZED, "Authentication required").into_response();
    };
    let request: RpcRequest = match serde_json::from_slice(&bytes) {
        Ok(request) => request,
        Err(_) => {
            return axum::Json(rpc_error(Value::Null, RpcError::new(-32700, "Parse error")))
                .into_response();
        },
    };
    let id = request.id.clone();
    let version = headers
        .get("a2a-version")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("0.3");
    if version != VERSION {
        return axum::Json(rpc_error(
            id,
            RpcError::new(-32009, "Only A2A 1.0 is supported"),
        ))
        .into_response();
    }
    if request.jsonrpc != "2.0" || !(id.is_string() || id.is_number()) {
        return axum::Json(rpc_error(id, RpcError::new(-32600, "Invalid request"))).into_response();
    }
    let params = request.params;
    let result: std::result::Result<Value, RpcError> = async {
        match request.method.as_str() {
            "SendMessage" | "SendStreamingMessage" => {
                let send: SendMessageRequest =
                    serde_json::from_value(params).map_err(|_| RpcError::invalid())?;
                let immediate = send
                    .configuration
                    .as_ref()
                    .is_some_and(|c| c.return_immediately);
                let length = send.configuration.as_ref().and_then(|c| c.history_length);
                let task = server.send(&owner, send).await?;
                if request.method == "SendStreamingMessage" {
                    return Ok(json!({"_streamTask": task}));
                }
                let task = if immediate {
                    task
                } else {
                    server.wait(&owner, &task.id).await?
                };
                Ok(
                    serde_json::to_value(StreamResponse::Task(task.with_history_length(length)))
                        .map_err(|_| RpcError::internal())?,
                )
            },
            "GetTask" | "SubscribeToTask" | "CancelTask" => {
                let task_id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(RpcError::invalid)?;
                let task = if request.method == "CancelTask" {
                    server.cancel(&owner, task_id).await?
                } else {
                    server.task(&owner, task_id)?
                };
                if request.method == "SubscribeToTask" {
                    if task.status.state.terminal() {
                        return Err(RpcError::new(-32004, "Cannot subscribe to a terminal task"));
                    }
                    return Ok(json!({"_streamTask":task}));
                }
                let length = params
                    .get("historyLength")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                Ok(serde_json::to_value(task.with_history_length(length))
                    .map_err(|_| RpcError::internal())?)
            },
            "ListTasks" => {
                let request: ListTasksRequest =
                    serde_json::from_value(params).map_err(|_| RpcError::invalid())?;
                let size = request.page_size.unwrap_or(50);
                if !(1..=100).contains(&size) {
                    return Err(RpcError::invalid());
                }
                let offset = if request.page_token.is_empty() {
                    0
                } else {
                    request
                        .page_token
                        .parse::<usize>()
                        .map_err(|_| RpcError::invalid())?
                };
                let after = request
                    .status_timestamp_after
                    .as_ref()
                    .map(|s| {
                        chrono::DateTime::parse_from_rfc3339(s)
                            .map(|t| t.timestamp_millis())
                            .map_err(|_| RpcError::invalid())
                    })
                    .transpose()?;
                let rows = server
                    .inner
                    .persistence
                    .a2a_tasks_for_owner(
                        &owner,
                        &A2aTaskFilter {
                            context_id: request.context_id,
                            state: request.status.map(TaskState::wire),
                            updated_after_ms: after,
                        },
                    )
                    .map_err(|_| RpcError::internal())?;
                let total_size = rows.len();
                let mut tasks = Vec::new();
                for row in rows.into_iter().skip(offset).take(size) {
                    let mut task: Task =
                        serde_json::from_str(&row.snapshot).map_err(|_| RpcError::internal())?;
                    if !request.include_artifacts {
                        task.artifacts = None;
                    }
                    tasks.push(task.with_history_length(request.history_length));
                }
                Ok(json!(ListTasksResponse {
                    tasks,
                    next_page_token: if offset.saturating_add(size) < total_size {
                        (offset + size).to_string()
                    } else {
                        String::new()
                    },
                    page_size: size,
                    total_size
                }))
            },
            "CreateTaskPushNotificationConfig"
            | "GetTaskPushNotificationConfig"
            | "ListTaskPushNotificationConfigs"
            | "DeleteTaskPushNotificationConfig" => {
                Err(RpcError::new(-32003, "Push notifications not supported"))
            },
            "GetExtendedAgentCard" => {
                Err(RpcError::new(-32007, "Extended agent card not configured"))
            },
            _ => Err(RpcError::new(-32601, "Method not found")),
        }
    }
    .await;
    match result {
        Ok(mut value) if value.get("_streamTask").is_some() => {
            let task: Task = serde_json::from_value(value["_streamTask"].take()).unwrap();
            server.sse(owner, task, id, request.method == "SubscribeToTask")
        },
        Ok(value) => axum::Json(rpc_result(id, value)).into_response(),
        Err(error) => axum::Json(rpc_error(id, error)).into_response(),
    }
}

/// Validate a future webhook destination against exact origins and path
/// boundaries, not textual prefixes. No delivery is advertised by this server.
pub fn validate_callback(url: &str, allowlist: &[String]) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(url)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("invalid callback URL");
    }
    let loopback = url
        .host_str()
        .is_some_and(spec_ai_config::config::a2a::is_loopback_host);
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        bail!("callback requires HTTPS");
    }
    let allowed = allowlist
        .iter()
        .filter_map(|s| reqwest::Url::parse(s).ok())
        .any(|entry| {
            url.origin() == entry.origin()
                && (url.path() == entry.path()
                    || url
                        .path()
                        .starts_with(&format!("{}/", entry.path().trim_end_matches('/'))))
        });
    if !allowed {
        bail!("callback is not explicitly allowlisted");
    }
    Ok(url)
}
