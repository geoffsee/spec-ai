//! The parent-side job backend.
//!
//! [`LocalJobBackend`] owns the job table, writes every admission and
//! lifecycle change to the [`JobJournal`] (launching nothing whose `Starting`
//! entry was not acknowledged), and drives one guardian process. Policy,
//! credentials, and persistence stay with the parent: agent launches are
//! prepared by a [`LaunchPreparer`] and worker requests are answered by an
//! [`AuthorityHandler`], both supplied by the agent runtime.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};

use crate::contract::*;
use crate::graph::{JobGraphSubmission, topological_order};
use crate::ipc::{self, IpcError, SeqState};
use crate::journal::JobJournal;
use crate::output::{OutputPage, read_output};
use crate::protocol::*;
use crate::state::JobState;
use crate::table::{Admission, AdmissionConfig, JobTable, SupervisorError};
use crate::workspace::{JobPaths, create_private_dir};
use crate::{ENTRY_GUARDIAN, ENTRY_WORKER, ENV_SUPERVISED_ROLE, allowlisted_env, now_ms};

/// Backend configuration.
#[derive(Debug, Clone)]
pub struct BackendConfig {
    /// Program started as the guardian.
    pub guardian_program: PathBuf,
    /// Arguments selecting the guardian entry point.
    pub guardian_args: Vec<String>,
    /// Program started for agent workers.
    pub worker_program: PathBuf,
    /// Arguments selecting the worker entry point.
    pub worker_args: Vec<String>,
    /// Private directory holding per-job workspaces and logs.
    pub root: PathBuf,
    /// Admission limits.
    pub admission: AdmissionConfig,
    /// Guardian heartbeat interval.
    pub heartbeat_ms: u64,
}

impl BackendConfig {
    /// Uses the running executable for both guardian and worker roles.
    pub fn for_current_exe(root: PathBuf) -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        Ok(Self {
            guardian_program: exe.clone(),
            guardian_args: vec![ENTRY_GUARDIAN.to_string()],
            worker_program: exe,
            worker_args: vec![ENTRY_WORKER.to_string()],
            root,
            admission: AdmissionConfig::default(),
            heartbeat_ms: 2_000,
        })
    }
}

/// What the guardian should execute for a job.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    /// Command or worker.
    pub kind: LaunchKind,
    /// Working directory.
    pub cwd: PathBuf,
    /// Complete environment.
    pub env: BTreeMap<String, String>,
}

/// Turns an admitted job into a launch plan (stages inputs, builds the
/// worker initialization, resolves the command environment).
#[async_trait]
pub trait LaunchPreparer: Send + Sync {
    /// Prepares `record`. Errors fail the job with `launch_failed`.
    async fn prepare(
        &self,
        record: &JobRecord,
        payload: &JobPayload,
        paths: &JobPaths,
    ) -> Result<LaunchPlan, String>;
}

/// Prepares background commands; refuses agent jobs.
#[derive(Debug, Clone)]
pub struct ProcessPreparer {
    /// Root that relative working directories resolve against.
    pub working_root: PathBuf,
}

impl ProcessPreparer {
    /// Builds the plan for a command.
    pub fn plan(&self, task: &ProcessTask) -> Result<LaunchPlan, String> {
        let cwd = match &task.cwd {
            Some(dir) if Path::new(dir).is_absolute() => PathBuf::from(dir),
            Some(dir) => self.working_root.join(dir),
            None => self.working_root.clone(),
        };
        if !cwd.is_dir() {
            return Err(format!(
                "working directory {} does not exist",
                cwd.display()
            ));
        }
        let mut env = allowlisted_env();
        env.extend(task.env.clone());
        let kind = if task.shell {
            LaunchKind::Command {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), task.program.clone()],
            }
        } else {
            LaunchKind::Command {
                program: task.program.clone(),
                args: task.args.clone(),
            }
        };
        Ok(LaunchPlan { kind, cwd, env })
    }
}

#[async_trait]
impl LaunchPreparer for ProcessPreparer {
    async fn prepare(
        &self,
        _record: &JobRecord,
        payload: &JobPayload,
        _paths: &JobPaths,
    ) -> Result<LaunchPlan, String> {
        match payload {
            JobPayload::Process(task) => self.plan(task),
            JobPayload::Agent(_) => Err("agent jobs are not configured".into()),
        }
    }
}

/// What finalization produced for an agent job.
#[derive(Debug, Clone, Default)]
pub struct Finalized {
    /// Result to record.
    pub result: Option<JobResult>,
    /// Usage to record.
    pub usage: Option<JobUsage>,
}

/// Answers worker requests on behalf of the parent and settles agent jobs.
#[async_trait]
pub trait AuthorityHandler: Send + Sync {
    /// Handles a request from the worker of `record`.
    async fn handle_request(&self, record: &JobRecord, request: Value) -> Value;

    /// Builds the result of an agent job that is about to become terminal.
    async fn finalize(
        &self,
        _record: &JobRecord,
        worker_result: Option<Value>,
        _paths: &JobPaths,
    ) -> Finalized {
        let summary = worker_result
            .as_ref()
            .and_then(|v| v.get("summary"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        Finalized {
            result: summary.map(|summary| JobResult {
                summary: Some(summary),
                artifacts: ArtifactManifest::default(),
            }),
            usage: None,
        }
    }

    /// Called once when a job becomes terminal (release reservations).
    async fn job_terminal(&self, _record: &JobRecord) {}
}

/// Authority that refuses every worker request.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAllAuthority;

#[async_trait]
impl AuthorityHandler for DenyAllAuthority {
    async fn handle_request(&self, _record: &JobRecord, _request: Value) -> Value {
        serde_json::json!({ "error": "no authority is configured for worker requests" })
    }
}

/// A lifecycle change, broadcast to frontends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobNotice {
    /// Owning session.
    pub session_id: String,
    /// Job.
    pub job_id: JobId,
    /// Kind.
    pub kind: JobKind,
    /// Label.
    pub label: Option<String>,
    /// New state.
    pub state: JobState,
    /// Reason.
    pub reason: ReasonCode,
}

/// Result of a submission.
#[derive(Debug, Clone)]
pub struct SubmitOutcome {
    /// The job (possibly `Rejected`).
    pub record: JobRecord,
    /// Whether an identical keyed submission already existed.
    pub existing: bool,
}

/// Result of a cancel request.
#[derive(Debug, Clone)]
pub struct CancelOutcome {
    /// The job after the request.
    pub record: JobRecord,
    /// The job was already terminal; nothing changed.
    pub already_terminal: bool,
}

/// What shutdown did.
#[derive(Debug, Clone, Default)]
pub struct ShutdownReport {
    /// Jobs cancelled by shutdown.
    pub cancelled: Vec<JobId>,
    /// Jobs whose cleanup could not be confirmed.
    pub cleanup_incomplete: Vec<JobId>,
}

/// Job operations available to tools and frontends. Every operation is
/// scoped to the caller's session.
#[async_trait]
pub trait JobBackend: Send + Sync {
    /// Admits one job.
    async fn submit(&self, submission: JobSubmission) -> Result<SubmitOutcome, SupervisorError>;
    /// Admits a whole dependency network atomically; returns node keys with
    /// their jobs in submission order.
    async fn submit_graph(
        &self,
        graph: JobGraphSubmission,
    ) -> Result<Vec<(String, SubmitOutcome)>, SupervisorError>;
    /// One job.
    fn get(&self, session_id: &str, id: &JobId) -> Result<JobRecord, SupervisorError>;
    /// The session's jobs, oldest first.
    fn list(&self, session_id: &str) -> Vec<JobRecord>;
    /// The submitted payload.
    fn payload(&self, session_id: &str, id: &JobId) -> Result<JobPayload, SupervisorError>;
    /// Paths of a job's directories.
    fn paths(&self, session_id: &str, id: &JobId) -> Result<JobPaths, SupervisorError>;
    /// Reads a page of output.
    fn read_output(
        &self,
        session_id: &str,
        id: &JobId,
        cursor: Option<&str>,
        max_bytes: usize,
    ) -> Result<OutputPage, SupervisorError>;
    /// Waits until every job in `ids` (all nonterminal session jobs when
    /// empty) is terminal or `timeout` passes. Returns the records and
    /// whether all of them are terminal.
    async fn wait(
        &self,
        session_id: &str,
        ids: &[JobId],
        timeout: Duration,
    ) -> Result<(Vec<JobRecord>, bool), SupervisorError>;
    /// Requests cancellation (idempotent; commands attached to an agent job
    /// are cancelled with it).
    async fn cancel(
        &self,
        session_id: &str,
        id: &JobId,
        reason: ReasonCode,
    ) -> Result<CancelOutcome, SupervisorError>;
    /// Cancels every nonterminal job of a session.
    async fn cancel_session(&self, session_id: &str, reason: ReasonCode) -> Vec<JobId>;
    /// Updates activity metadata.
    fn set_activity(&self, id: &JobId, phase: Option<String>, awaiting_approval: Option<u32>);
    /// Subscribes to lifecycle notices.
    fn subscribe(&self) -> broadcast::Receiver<JobNotice>;
    /// Cancels everything, waits up to `timeout` for cleanup, and stops the
    /// guardian.
    async fn shutdown(&self, timeout: Duration) -> ShutdownReport;
}

struct GuardianLink {
    generation: u64,
    tx: mpsc::UnboundedSender<ParentMsg>,
    child: std::process::Child,
    ready: bool,
}

struct Inner {
    config: BackendConfig,
    table: Mutex<JobTable>,
    journal: Arc<dyn JobJournal>,
    preparer: Arc<dyn LaunchPreparer>,
    authority: Arc<dyn AuthorityHandler>,
    guardian: Mutex<Option<GuardianLink>>,
    generation: AtomicU64,
    notices: broadcast::Sender<JobNotice>,
    changes: watch::Sender<u64>,
    worker_results: Mutex<HashMap<JobId, Value>>,
    closed: Mutex<Option<String>>,
}

/// Local backend: one guardian process per parent process.
#[derive(Clone)]
pub struct LocalJobBackend {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for LocalJobBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalJobBackend")
            .field("root", &self.inner.config.root)
            .finish_non_exhaustive()
    }
}

impl LocalJobBackend {
    /// Creates the backend and marks jobs a previous process left
    /// nonterminal as `Interrupted`.
    pub fn new(
        config: BackendConfig,
        journal: Arc<dyn JobJournal>,
        preparer: Arc<dyn LaunchPreparer>,
        authority: Arc<dyn AuthorityHandler>,
    ) -> Result<Self, SupervisorError> {
        create_private_dir(&config.root)
            .map_err(|e| SupervisorError::Unavailable(format!("supervisor directory: {e}")))?;
        let mut table = JobTable::new(config.admission);
        let stale = journal
            .load_nonterminal()
            .map_err(|e| SupervisorError::Persistence(e.0))?;
        let now = now_ms();
        for mut record in stale {
            let message = "a previous spawn-ai process ended while this job was live; its \
                           processes were stopped by their guardian or are unknown"
                .replace("spawn-ai", "spec-ai");
            if let Ok(event) = record.transition(
                JobState::Interrupted,
                ReasonCode::StaleAfterRestart,
                Some(message),
                now,
            ) {
                journal
                    .record(&record, &event)
                    .map_err(|e| SupervisorError::Persistence(e.0))?;
            }
            table.restore(record);
        }
        let (notices, _) = broadcast::channel(256);
        let (changes, _) = watch::channel(0);
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                table: Mutex::new(table),
                journal,
                preparer,
                authority,
                guardian: Mutex::new(None),
                generation: AtomicU64::new(0),
                notices,
                changes,
                worker_results: Mutex::new(HashMap::new()),
                closed: Mutex::new(None),
            }),
        })
    }

    /// Loads a session's historical records from the journal so they are
    /// listable after a restart.
    pub fn load_session(&self, session_id: &str) -> Result<usize, SupervisorError> {
        let records = self
            .inner
            .journal
            .load_session(session_id)
            .map_err(|e| SupervisorError::Persistence(e.0))?;
        let mut table = self.inner.table.lock().unwrap();
        let mut loaded = 0;
        for record in records {
            if table.get_internal(&record.id).is_none() {
                table.restore(record);
                loaded += 1;
            }
        }
        Ok(loaded)
    }

    /// The configuration.
    pub fn config(&self) -> &BackendConfig {
        &self.inner.config
    }

    /// Whether admission was closed by a journal failure.
    pub fn admission_closed(&self) -> Option<String> {
        self.inner.closed.lock().unwrap().clone()
    }

    fn job_paths(&self, record: &JobRecord) -> JobPaths {
        JobPaths::new(
            &self.inner.config.root,
            &record.owner.session_id,
            &record.id,
        )
    }

    fn close_admission(&self, why: String) {
        tracing::error!(error = %why, "job journal write failed; closing job admission");
        let mut closed = self.inner.closed.lock().unwrap();
        if closed.is_none() {
            *closed = Some(why);
        }
    }

    /// Journals `event` with the current snapshot. Failures close admission.
    fn commit(&self, table: &JobTable, event: &JobEvent) -> bool {
        let Some(record) = table.get_internal(&event.job_id) else {
            return false;
        };
        match self.inner.journal.record(record, event) {
            Ok(()) => true,
            Err(e) => {
                self.close_admission(e.0);
                false
            },
        }
    }

    fn bump(&self) {
        self.inner.changes.send_modify(|v| *v += 1);
    }

    /// Notices, terminal hooks, and child cancellation for changed jobs.
    fn after_change(&self, ids: Vec<JobId>) {
        if ids.is_empty() {
            return;
        }
        self.bump();
        let mut terminal = Vec::new();
        {
            let table = self.inner.table.lock().unwrap();
            let mut seen = HashSet::new();
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Some(record) = table.get_internal(&id) else {
                    continue;
                };
                let _ = self.inner.notices.send(JobNotice {
                    session_id: record.owner.session_id.clone(),
                    job_id: record.id.clone(),
                    kind: record.kind,
                    label: record.label.clone(),
                    state: record.state,
                    reason: record.reason,
                });
                if record.is_terminal() {
                    terminal.push(record.clone());
                }
            }
        }
        for record in terminal {
            if record.kind == JobKind::Agent {
                let mut table = self.inner.table.lock().unwrap();
                let mut changed = Vec::new();
                for child in table.children_of(&record.id) {
                    self.cancel_locked(
                        &mut table,
                        &child,
                        ReasonCode::ParentJobEnded,
                        &mut changed,
                    );
                }
                drop(table);
                if !changed.is_empty() {
                    self.after_change(changed);
                }
            }
            let authority = self.inner.authority.clone();
            let handle = tokio::runtime::Handle::try_current();
            if let Ok(handle) = handle {
                handle.spawn(async move { authority.job_terminal(&record).await });
            }
        }
    }

    fn send_guardian(&self, msg: ParentMsg) -> bool {
        match self.inner.guardian.lock().unwrap().as_ref() {
            Some(link) => link.tx.send(msg).is_ok(),
            None => false,
        }
    }

    fn ensure_guardian(&self) -> Result<(), String> {
        let mut guard = self.inner.guardian.lock().unwrap();
        if guard.is_some() {
            return Ok(());
        }
        let config = &self.inner.config;
        let log = crate::output::create_private_file(&config.root.join("guardian.log"))
            .map_err(|e| format!("guardian log: {e}"))?;
        let mut env = allowlisted_env();
        env.insert(ENV_SUPERVISED_ROLE.into(), "guardian".into());
        let mut command = std::process::Command::new(&config.guardian_program);
        command
            .args(&config.guardian_args)
            .env_clear()
            .envs(&env)
            .current_dir(&config.root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(log);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Its own group keeps terminal signals aimed at the parent (for
            // example Ctrl-C) from killing the guardian before it cleans up.
            command.process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("failed to start guardian: {e}"))?;
        let stdin = child.stdin.take().ok_or("guardian stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("guardian stdout unavailable")?;
        let (tx, rx) = mpsc::unbounded_channel();
        ipc::spawn_writer_unbounded("parent-to-guardian", stdin, SeqState::new(), rx);
        let (in_tx, in_rx) = mpsc::channel::<Result<GuardianMsg, IpcError>>(1024);
        ipc::spawn_reader("parent-from-guardian", stdout, SeqState::new(), in_tx);
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = tx.send(ParentMsg::Hello {
            worker_program: config.worker_program.clone(),
            worker_args: config.worker_args.clone(),
            heartbeat_ms: config.heartbeat_ms,
        });
        *guard = Some(GuardianLink {
            generation,
            tx,
            child,
            ready: false,
        });
        drop(guard);
        let backend = self.clone();
        tokio::spawn(async move { backend.pump(generation, in_rx).await });
        Ok(())
    }

    async fn pump(self, generation: u64, mut rx: mpsc::Receiver<Result<GuardianMsg, IpcError>>) {
        while let Some(msg) = rx.recv().await {
            match msg {
                Ok(msg) => self.handle_guardian(msg).await,
                Err(e) => {
                    tracing::error!(error = %e, "guardian channel failed");
                    break;
                },
            }
        }
        self.guardian_lost(generation).await;
    }

    async fn guardian_lost(&self, generation: u64) {
        let link = {
            let mut guard = self.inner.guardian.lock().unwrap();
            match guard.as_ref() {
                Some(link) if link.generation == generation => guard.take(),
                _ => None,
            }
        };
        let Some(mut link) = link else {
            return;
        };
        let ready = link.ready;
        drop(link.tx);
        let _ = tokio::task::spawn_blocking(move || link.child.wait()).await;
        let now = now_ms();
        let mut changed = Vec::new();
        {
            let mut table = self.inner.table.lock().unwrap();
            let live: Vec<JobId> = table
                .all()
                .filter(|r| r.state.is_active())
                .map(|r| r.id.clone())
                .collect();
            for id in live {
                let state = table.get_internal(&id).map(|r| r.state);
                let (to, reason, message) = if !ready && state == Some(JobState::Starting) {
                    (
                        JobState::Failed,
                        ReasonCode::LaunchFailed,
                        "the job guardian failed to start".to_string(),
                    )
                } else {
                    (
                        JobState::Interrupted,
                        ReasonCode::SupervisionLost,
                        "the job guardian exited unexpectedly".to_string(),
                    )
                };
                if let Ok(event) = table.transition(&id, to, reason, Some(message), now) {
                    self.commit(&table, &event);
                    changed.push(id);
                }
            }
        }
        self.after_change(changed);
        self.schedule();
    }

    async fn handle_guardian(&self, msg: GuardianMsg) {
        let now = now_ms();
        match msg {
            GuardianMsg::Ready => {
                if let Some(link) = self.inner.guardian.lock().unwrap().as_mut() {
                    link.ready = true;
                }
            },
            GuardianMsg::Started { job_id } => {
                let mut table = self.inner.table.lock().unwrap();
                if table.get_internal(&job_id).map(|r| r.state) == Some(JobState::Starting)
                    && let Ok(event) =
                        table.transition(&job_id, JobState::Running, ReasonCode::Started, None, now)
                {
                    self.commit(&table, &event);
                    drop(table);
                    self.after_change(vec![job_id]);
                }
            },
            GuardianMsg::Output {
                job_id,
                stdout_bytes,
                stderr_bytes,
                truncated,
            } => {
                if let Some(record) = self.inner.table.lock().unwrap().get_internal_mut(&job_id) {
                    record.activity.stdout_bytes = stdout_bytes;
                    record.activity.stderr_bytes = stderr_bytes;
                    record.activity.output_truncated = truncated;
                }
                self.bump();
            },
            GuardianMsg::Cancelling { job_id, reason } => {
                let mut table = self.inner.table.lock().unwrap();
                let state = table.get_internal(&job_id).map(|r| r.state);
                if matches!(state, Some(JobState::Starting | JobState::Running))
                    && let Ok(event) =
                        table.transition(&job_id, JobState::Cancelling, reason, None, now)
                {
                    self.commit(&table, &event);
                    drop(table);
                    self.after_change(vec![job_id]);
                }
            },
            GuardianMsg::Finished {
                job_id,
                state,
                reason,
                message,
                exit,
                cleanup_complete,
                stdout_bytes,
                stderr_bytes,
                truncated,
            } => {
                self.finish(
                    job_id,
                    Finish {
                        state,
                        reason,
                        message,
                        exit,
                        cleanup_complete,
                        stdout_bytes,
                        stderr_bytes,
                        truncated,
                    },
                )
                .await;
            },
            GuardianMsg::WorkerRequest {
                job_id,
                request_id,
                body,
            } => {
                let record = self
                    .inner
                    .table
                    .lock()
                    .unwrap()
                    .get_internal(&job_id)
                    .cloned();
                let backend = self.clone();
                tokio::spawn(async move {
                    let reply = match record {
                        Some(record) if !record.is_terminal() => {
                            backend.inner.authority.handle_request(&record, body).await
                        },
                        _ => serde_json::json!({ "error": "job is not live" }),
                    };
                    backend.send_guardian(ParentMsg::WorkerReply {
                        job_id,
                        request_id,
                        body: reply,
                    });
                });
            },
            GuardianMsg::WorkerEvent { job_id, body } => {
                let mut table = self.inner.table.lock().unwrap();
                if let Ok(event) =
                    table.annotate(&job_id, JobEventKind::Transcript { entry: body }, now)
                {
                    self.commit(&table, &event);
                }
                drop(table);
                self.bump();
            },
            GuardianMsg::WorkerResult { job_id, body } => {
                self.inner
                    .worker_results
                    .lock()
                    .unwrap()
                    .insert(job_id, body);
            },
            GuardianMsg::Heartbeat { .. } => {
                let mut table = self.inner.table.lock().unwrap();
                let live: Vec<JobId> = table
                    .all()
                    .filter(|r| r.state.is_active())
                    .map(|r| r.id.clone())
                    .collect();
                for id in live {
                    if let Some(record) = table.get_internal_mut(&id) {
                        record.activity.last_heartbeat_ms = Some(now);
                    }
                }
            },
            GuardianMsg::ShutdownComplete => {},
        }
    }

    async fn finish(&self, job_id: JobId, finish: Finish) {
        let worker_result = self.inner.worker_results.lock().unwrap().remove(&job_id);
        let snapshot = {
            let mut table = self.inner.table.lock().unwrap();
            let Some(record) = table.get_internal_mut(&job_id) else {
                return;
            };
            if record.is_terminal() {
                return;
            }
            record.activity.stdout_bytes = finish.stdout_bytes;
            record.activity.stderr_bytes = finish.stderr_bytes;
            record.activity.output_truncated = finish.truncated;
            record.exit = finish.exit;
            record.clone()
        };
        let finalized = if snapshot.kind == JobKind::Agent {
            let paths = self.job_paths(&snapshot);
            Some(
                self.inner
                    .authority
                    .finalize(&snapshot, worker_result, &paths)
                    .await,
            )
        } else {
            None
        };
        let now = now_ms();
        let mut changed = vec![job_id.clone()];
        {
            let mut table = self.inner.table.lock().unwrap();
            if let Some(finalized) = finalized {
                if let Some(usage) = finalized.usage
                    && let Some(record) = table.get_internal_mut(&job_id)
                {
                    record.usage = usage;
                }
                if let Some(result) = finalized.result
                    && let Ok(event) =
                        table.annotate(&job_id, JobEventKind::ResultRecorded { result }, now)
                {
                    self.commit(&table, &event);
                }
            }
            let current = table.get_internal(&job_id).map(|r| (r.state, r.reason));
            let Some((current, current_reason)) = current else {
                return;
            };
            let mut target = (finish.state, finish.reason, finish.message.clone());
            if current == JobState::Cancelling {
                // Once cancelling, only cancellation outcomes remain, even if
                // the process happened to finish on its own meanwhile.
                if !matches!(target.0, JobState::Cancelled | JobState::TimedOut) {
                    target = (JobState::Cancelled, current_reason, finish.message.clone());
                }
            } else if matches!(target.0, JobState::Cancelled | JobState::TimedOut)
                && let Ok(event) =
                    table.transition(&job_id, JobState::Cancelling, target.1, None, now)
            {
                self.commit(&table, &event);
            }
            let mut message = target.2;
            if !finish.cleanup_complete {
                let note = "some processes in the job's group could not be confirmed stopped";
                message = Some(match message {
                    Some(m) => format!("{m}; {note}"),
                    None => note.to_string(),
                });
            }
            if let Some(record) = table.get_internal_mut(&job_id) {
                record.cleanup_complete = finish.cleanup_complete;
            }
            match table.transition(&job_id, target.0, target.1, message, now) {
                Ok(event) => {
                    self.commit(&table, &event);
                },
                Err(e) => tracing::warn!(job = %job_id, error = %e, "unexpected job transition"),
            }
            if finish.state == JobState::Succeeded
                && table.get_internal(&job_id).map(|r| r.state) == Some(JobState::Succeeded)
            {
                changed.extend(Vec::new());
            }
        }
        self.after_change(changed);
        self.schedule();
    }

    fn cancel_locked(
        &self,
        table: &mut JobTable,
        id: &JobId,
        reason: ReasonCode,
        changed: &mut Vec<JobId>,
    ) {
        let now = now_ms();
        let Some(state) = table.get_internal(id).map(|r| r.state) else {
            return;
        };
        match state {
            JobState::Queued => {
                if let Ok(event) = table.transition(id, JobState::Cancelling, reason, None, now) {
                    self.commit(table, &event);
                }
                if let Some(record) = table.get_internal_mut(id) {
                    record.cleanup_complete = true;
                }
                if let Ok(event) = table.transition(id, JobState::Cancelled, reason, None, now) {
                    self.commit(table, &event);
                }
                changed.push(id.clone());
            },
            JobState::Starting | JobState::Running => {
                if let Ok(event) = table.transition(id, JobState::Cancelling, reason, None, now) {
                    self.commit(table, &event);
                }
                self.send_guardian(ParentMsg::Cancel {
                    job_id: id.clone(),
                    reason,
                });
                changed.push(id.clone());
            },
            JobState::Cancelling => {
                self.send_guardian(ParentMsg::Cancel {
                    job_id: id.clone(),
                    reason,
                });
            },
            _ => return,
        }
        for child in table.children_of(id) {
            self.cancel_locked(table, &child, ReasonCode::ParentJobEnded, changed);
        }
    }

    /// Advances the dependency network and launches ready jobs.
    fn schedule(&self) {
        let mut changed = Vec::new();
        let mut launches = Vec::new();
        {
            let mut table = self.inner.table.lock().unwrap();
            let now = now_ms();
            for scheduled in table.schedule(now) {
                let id = scheduled.event.job_id.clone();
                let durable = self.commit(&table, &scheduled.event);
                changed.push(id.clone());
                if !scheduled.launch {
                    continue;
                }
                if durable {
                    launches.push(id);
                    continue;
                }
                let Ok(event) = table.transition(
                    &id,
                    JobState::Failed,
                    ReasonCode::PersistenceUnavailable,
                    Some("the launch could not be journaled".into()),
                    now,
                ) else {
                    continue;
                };
                if let Some(record) = table.get_internal_mut(&id) {
                    record.cleanup_complete = true;
                }
                self.commit(&table, &event);
            }
        }
        self.after_change(changed);
        for id in launches {
            let backend = self.clone();
            tokio::spawn(async move { backend.launch(id).await });
        }
    }

    async fn launch(&self, id: JobId) {
        let found = {
            let table = self.inner.table.lock().unwrap();
            table
                .get_internal(&id)
                .cloned()
                .zip(table.payload(&id).cloned())
        };
        let Some((record, payload)) = found else {
            return;
        };
        let paths = self.job_paths(&record);
        let prepared = match paths.create() {
            Ok(()) => match self.ensure_guardian() {
                Ok(()) => self.inner.preparer.prepare(&record, &payload, &paths).await,
                Err(e) => Err(e),
            },
            Err(e) => Err(format!("job directory: {e}")),
        };
        let now = now_ms();
        let mut table = self.inner.table.lock().unwrap();
        let state = table.get_internal(&id).map(|r| r.state);
        match (state, prepared) {
            (Some(JobState::Starting), Ok(plan)) => {
                let sent = self.send_guardian(ParentMsg::Launch(LaunchRequest {
                    job_id: id.clone(),
                    parent_job: record.owner.parent_job.clone(),
                    kind: plan.kind,
                    cwd: plan.cwd,
                    env: plan.env,
                    log_dir: paths.logs.clone(),
                    limits: record.limits.clone(),
                }));
                if sent {
                    return;
                }
                if let Ok(event) = table.transition(
                    &id,
                    JobState::Failed,
                    ReasonCode::LaunchFailed,
                    Some("the job guardian is unavailable".into()),
                    now,
                ) {
                    self.commit(&table, &event);
                }
            },
            (Some(JobState::Starting), Err(message)) => {
                if let Ok(event) = table.transition(
                    &id,
                    JobState::Failed,
                    ReasonCode::LaunchFailed,
                    Some(message),
                    now,
                ) {
                    self.commit(&table, &event);
                }
            },
            (Some(JobState::Cancelling), _) => {
                let reason = table
                    .get_internal(&id)
                    .map(|r| r.reason)
                    .unwrap_or(ReasonCode::CancelRequested);
                if let Ok(event) = table.transition(&id, JobState::Cancelled, reason, None, now) {
                    self.commit(&table, &event);
                }
            },
            _ => return,
        }
        if let Some(record) = table.get_internal_mut(&id) {
            record.cleanup_complete = true;
        }
        drop(table);
        self.after_change(vec![id]);
        self.schedule();
    }

    fn reject_unsupported(
        &self,
        submission: JobSubmission,
    ) -> Result<SubmitOutcome, SupervisorError> {
        let mut table = self.inner.table.lock().unwrap();
        match table.reject(
            submission,
            ReasonCode::UnsupportedPlatform,
            Some("managed spawning is supported on macOS and Linux only".into()),
            now_ms(),
        ) {
            Admission::Rejected(record, event) => {
                if let Err(e) = self.inner.journal.record(&record, &event) {
                    table.rollback(&record.id);
                    return Err(SupervisorError::Persistence(e.0));
                }
                Ok(SubmitOutcome {
                    record,
                    existing: false,
                })
            },
            _ => Err(SupervisorError::Unavailable("unsupported platform".into())),
        }
    }

    fn check_open(&self) -> Result<(), SupervisorError> {
        match self.inner.closed.lock().unwrap().as_ref() {
            Some(why) => Err(SupervisorError::Persistence(why.clone())),
            None => Ok(()),
        }
    }
}

struct Finish {
    state: JobState,
    reason: ReasonCode,
    message: Option<String>,
    exit: Option<ExitInfo>,
    cleanup_complete: bool,
    stdout_bytes: u64,
    stderr_bytes: u64,
    truncated: bool,
}

fn graph_node_digest(
    node: &crate::graph::JobGraphNode,
    inherited_root: Option<&std::path::Path>,
) -> String {
    let edges = serde_json::to_vec(&node.after).unwrap_or_default();
    let effective_root = node.submission.working_root.as_deref().or(inherited_root);
    let mut hasher = blake3::Hasher::new();
    hasher.update(
        node.submission
            .payload_digest_with_root(effective_root)
            .as_bytes(),
    );
    hasher.update(&edges);
    hasher.finalize().to_hex().to_string()
}

#[async_trait]
impl JobBackend for LocalJobBackend {
    async fn submit(&self, submission: JobSubmission) -> Result<SubmitOutcome, SupervisorError> {
        self.check_open()?;
        if !crate::platform_supported() {
            return self.reject_unsupported(submission);
        }
        let admitted = {
            let mut table = self.inner.table.lock().unwrap();
            if let Some(existing) = table.check_key(&submission)? {
                return Ok(SubmitOutcome {
                    record: existing,
                    existing: true,
                });
            }
            table.validate(&submission, &HashSet::new())?;
            let (record, event) = match table.admit(submission, now_ms()) {
                Admission::Admitted(r, e) | Admission::Rejected(r, e) => (r, e),
                Admission::Existing(r) => {
                    return Ok(SubmitOutcome {
                        record: r,
                        existing: true,
                    });
                },
            };
            if let Err(e) = self.inner.journal.record(&record, &event) {
                table.rollback(&record.id);
                self.close_admission(e.0.clone());
                return Err(SupervisorError::Persistence(e.0));
            }
            record
        };
        self.after_change(vec![admitted.id.clone()]);
        self.schedule();
        let record = self
            .inner
            .table
            .lock()
            .unwrap()
            .get_internal(&admitted.id)
            .cloned()
            .unwrap_or(admitted);
        Ok(SubmitOutcome {
            record,
            existing: false,
        })
    }

    async fn submit_graph(
        &self,
        graph: JobGraphSubmission,
    ) -> Result<Vec<(String, SubmitOutcome)>, SupervisorError> {
        self.check_open()?;
        if !crate::platform_supported() {
            return Err(SupervisorError::Unavailable(
                "managed spawning is supported on macOS and Linux only".into(),
            ));
        }
        let admitted: Vec<(String, JobId, bool)> = {
            let mut table = self.inner.table.lock().unwrap();
            let order = topological_order(&graph, table.config().max_graph_nodes)?;
            let session = graph.nodes[0].submission.owner.session_id.clone();
            if graph
                .nodes
                .iter()
                .any(|n| n.submission.owner.session_id != session)
            {
                return Err(SupervisorError::Invalid(
                    "every node of a graph must belong to the same session".into(),
                ));
            }
            let digests: Vec<String> = graph
                .nodes
                .iter()
                .map(|node| {
                    let inherited = node
                        .submission
                        .invocation_key
                        .as_deref()
                        .and_then(|key| table.existing_working_root(&session, key));
                    graph_node_digest(node, inherited)
                })
                .collect();
            let mut existing = Vec::new();
            for (node, digest) in graph.nodes.iter().zip(&digests) {
                if let Some(key) = &node.submission.invocation_key {
                    existing.push(table.check_key_with(&session, key, digest)?);
                } else {
                    existing.push(None);
                }
            }
            if existing.iter().all(Option::is_some) {
                graph
                    .nodes
                    .iter()
                    .zip(existing)
                    .map(|(n, r)| {
                        (
                            n.key.clone(),
                            r.map(|r| r.id).unwrap_or_else(JobId::generate),
                            true,
                        )
                    })
                    .collect()
            } else {
                if existing.iter().any(Option::is_some) {
                    return Err(SupervisorError::Invalid(
                        "part of this graph was already submitted with a different shape".into(),
                    ));
                }
                if table.free_capacity() < graph.nodes.len() {
                    return Err(SupervisorError::Unavailable(format!(
                        "the graph needs {} job slots but only {} are free",
                        graph.nodes.len(),
                        table.free_capacity()
                    )));
                }
                let mut ids: HashMap<String, JobId> = HashMap::new();
                let mut pending = HashSet::new();
                let mut events = Vec::new();
                let now = now_ms();
                let mut failure = None;
                let mut invocation_keys = HashSet::new();
                for node in &graph.nodes {
                    if let Some(key) = &node.submission.invocation_key
                        && !invocation_keys.insert(key.clone())
                    {
                        return Err(SupervisorError::IdempotencyConflict(key.clone()));
                    }
                }
                for &i in &order {
                    let node = &graph.nodes[i];
                    let mut submission = node.submission.clone();
                    for edge in &node.after {
                        submission.depends_on.push(Dependency {
                            job_id: ids[&edge.key].clone(),
                            condition: edge.condition,
                        });
                    }
                    if let Err(e) = table.validate(&submission, &pending) {
                        failure = Some(SupervisorError::Invalid(format!(
                            "node '{}': {e}",
                            node.key
                        )));
                        break;
                    }
                    match table.admit_with_digest(submission, digests[i].clone(), now) {
                        Admission::Admitted(record, event) => {
                            pending.insert(record.id.clone());
                            ids.insert(node.key.clone(), record.id.clone());
                            events.push((record, event));
                        },
                        Admission::Rejected(record, _) => {
                            table.rollback(&record.id);
                            failure = Some(SupervisorError::Unavailable(
                                "capacity changed during graph admission".into(),
                            ));
                            break;
                        },
                        Admission::Existing(_) => {},
                    }
                }
                if failure.is_none() {
                    if let Err(e) = self.inner.journal.record_batch(&events) {
                        self.close_admission(e.0.clone());
                        failure = Some(SupervisorError::Persistence(e.0));
                    }
                }
                if let Some(err) = failure {
                    for (record, _) in &events {
                        table.rollback(&record.id);
                    }
                    return Err(err);
                }
                graph
                    .nodes
                    .iter()
                    .map(|n| (n.key.clone(), ids[&n.key].clone(), false))
                    .collect()
            }
        };
        self.after_change(admitted.iter().map(|(_, id, _)| id.clone()).collect());
        self.schedule();
        let table = self.inner.table.lock().unwrap();
        Ok(admitted
            .into_iter()
            .filter_map(|(key, id, existing)| {
                table
                    .get_internal(&id)
                    .cloned()
                    .map(|record| (key, SubmitOutcome { record, existing }))
            })
            .collect())
    }

    fn get(&self, session_id: &str, id: &JobId) -> Result<JobRecord, SupervisorError> {
        self.inner
            .table
            .lock()
            .unwrap()
            .get(session_id, id)
            .cloned()
    }

    fn list(&self, session_id: &str) -> Vec<JobRecord> {
        self.inner.table.lock().unwrap().list(session_id)
    }

    fn payload(&self, session_id: &str, id: &JobId) -> Result<JobPayload, SupervisorError> {
        let table = self.inner.table.lock().unwrap();
        table.get(session_id, id)?;
        table
            .payload(id)
            .cloned()
            .ok_or_else(|| SupervisorError::NotFound(id.clone()))
    }

    fn paths(&self, session_id: &str, id: &JobId) -> Result<JobPaths, SupervisorError> {
        let record = self.get(session_id, id)?;
        Ok(self.job_paths(&record))
    }

    fn read_output(
        &self,
        session_id: &str,
        id: &JobId,
        cursor: Option<&str>,
        max_bytes: usize,
    ) -> Result<OutputPage, SupervisorError> {
        let record = self.get(session_id, id)?;
        let paths = self.job_paths(&record);
        read_output(
            &paths.logs,
            cursor,
            max_bytes,
            (record.activity.stdout_bytes, record.activity.stderr_bytes),
        )
        .map_err(SupervisorError::Invalid)
    }

    async fn wait(
        &self,
        session_id: &str,
        ids: &[JobId],
        timeout: Duration,
    ) -> Result<(Vec<JobRecord>, bool), SupervisorError> {
        let mut changes = self.inner.changes.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        let targets: Vec<JobId> = if ids.is_empty() {
            self.list(session_id)
                .into_iter()
                .filter(|r| !r.is_terminal())
                .map(|r| r.id)
                .collect()
        } else {
            ids.to_vec()
        };
        loop {
            changes.borrow_and_update();
            let records = {
                let table = self.inner.table.lock().unwrap();
                targets
                    .iter()
                    .map(|id| table.get(session_id, id).cloned())
                    .collect::<Result<Vec<_>, _>>()?
            };
            if records.iter().all(JobRecord::is_terminal) {
                return Ok((records, true));
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => continue,
                _ => return Ok((records, false)),
            }
        }
    }

    async fn cancel(
        &self,
        session_id: &str,
        id: &JobId,
        reason: ReasonCode,
    ) -> Result<CancelOutcome, SupervisorError> {
        let mut changed = Vec::new();
        let already_terminal = {
            let mut table = self.inner.table.lock().unwrap();
            let terminal = table.get(session_id, id)?.is_terminal();
            if !terminal {
                self.cancel_locked(&mut table, id, reason, &mut changed);
            }
            terminal
        };
        self.after_change(changed);
        self.schedule();
        Ok(CancelOutcome {
            record: self.get(session_id, id)?,
            already_terminal,
        })
    }

    async fn cancel_session(&self, session_id: &str, reason: ReasonCode) -> Vec<JobId> {
        let mut changed = Vec::new();
        {
            let mut table = self.inner.table.lock().unwrap();
            let ids: Vec<JobId> = table
                .list(session_id)
                .into_iter()
                .filter(|r| !r.is_terminal())
                .map(|r| r.id)
                .collect();
            for id in ids {
                self.cancel_locked(&mut table, &id, reason, &mut changed);
            }
        }
        self.after_change(changed.clone());
        self.schedule();
        changed
    }

    fn set_activity(&self, id: &JobId, phase: Option<String>, awaiting_approval: Option<u32>) {
        if let Some(record) = self.inner.table.lock().unwrap().get_internal_mut(id) {
            if phase.is_some() {
                record.activity.phase = phase;
            }
            if let Some(n) = awaiting_approval {
                record.activity.awaiting_approval = n;
            }
        }
        self.bump();
    }

    fn subscribe(&self) -> broadcast::Receiver<JobNotice> {
        self.inner.notices.subscribe()
    }

    async fn shutdown(&self, timeout: Duration) -> ShutdownReport {
        let mut changed = Vec::new();
        let targets: Vec<JobId> = {
            let mut table = self.inner.table.lock().unwrap();
            let ids: Vec<JobId> = table
                .all()
                .filter(|r| !r.is_terminal())
                .map(|r| r.id.clone())
                .collect();
            for id in &ids {
                self.cancel_locked(&mut table, id, ReasonCode::Shutdown, &mut changed);
            }
            ids
        };
        self.after_change(changed);
        let mut changes = self.inner.changes.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            changes.borrow_and_update();
            let pending = {
                let table = self.inner.table.lock().unwrap();
                targets
                    .iter()
                    .any(|id| table.get_internal(id).is_some_and(|r| !r.is_terminal()))
            };
            if !pending {
                break;
            }
            if !matches!(
                tokio::time::timeout_at(deadline, changes.changed()).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        self.send_guardian(ParentMsg::Shutdown);
        let link = self.inner.guardian.lock().unwrap().take();
        if let Some(mut link) = link {
            // Closing the guardian's stdin is its lifeline signal.
            drop(link.tx);
            let _ = tokio::task::spawn_blocking(move || {
                let until = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    match link.child.try_wait() {
                        Ok(Some(_)) | Err(_) => return,
                        Ok(None) if std::time::Instant::now() >= until => {
                            let _ = link.child.kill();
                            let _ = link.child.wait();
                            return;
                        },
                        Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            })
            .await;
        }
        let now = now_ms();
        let mut report = ShutdownReport::default();
        let mut changed = Vec::new();
        {
            let mut table = self.inner.table.lock().unwrap();
            for id in &targets {
                let Some(record) = table.get_internal(id) else {
                    continue;
                };
                if !record.is_terminal() {
                    if let Ok(event) = table.transition(
                        id,
                        JobState::Interrupted,
                        ReasonCode::SupervisionLost,
                        Some("shutdown timed out before the job stopped".into()),
                        now,
                    ) {
                        self.commit(&table, &event);
                        changed.push(id.clone());
                    }
                }
                if let Some(record) = table.get_internal(id) {
                    if matches!(record.state, JobState::Cancelled) {
                        report.cancelled.push(id.clone());
                    }
                    if !record.cleanup_complete {
                        report.cleanup_incomplete.push(id.clone());
                    }
                }
            }
        }
        self.after_change(changed);
        report
    }
}
