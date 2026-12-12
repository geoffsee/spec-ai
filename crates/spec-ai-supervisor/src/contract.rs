//! Transport-neutral job contracts.
//!
//! Agent task state, context, progress, and artifacts are kept separate from
//! local process details: nothing here exposes a PID or file descriptor, and
//! job identifiers are opaque. Authority always comes from the owning session
//! checked by the backend, never from a handle.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

use crate::state::JobState;

/// Opaque, unguessable job identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(String);

impl JobId {
    /// Generates a fresh, time-ordered identifier.
    pub fn generate() -> Self {
        Self(format!("job_{}", uuid::Uuid::now_v7().simple()))
    }

    /// Wraps an identifier received from a caller or the journal.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The identifier as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Short prefix for display.
    pub fn short(&self) -> &str {
        let len = self.0.len().min(16);
        &self.0[..len]
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who owns a job. Every operation is checked against `session_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    /// Session that owns the job; jobs never outlive it.
    pub session_id: String,
    /// Parent run that submitted the job, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Agent job on whose behalf a command runs. Agents cannot have a parent
    /// job: only the parent agent spawns agents (flat supervision).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_job: Option<JobId>,
}

/// Kind of job, without payload details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// A supervised agent worker.
    Agent,
    /// A background command.
    Process,
}

impl JobKind {
    /// Stable label.
    pub fn as_str(&self) -> &'static str {
        match self {
            JobKind::Agent => "agent",
            JobKind::Process => "process",
        }
    }
}

/// One explicit input file or directory for an agent workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputSpec {
    /// Path relative to the parent's working root.
    pub path: String,
    /// The caller acknowledges this input is sensitive (credentials, `.git`,
    /// build outputs). Sensitive inputs also need a human decision.
    #[serde(default)]
    pub sensitive: bool,
}

/// An agent task submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTask {
    /// Configured agent profile name.
    pub profile: String,
    /// The task instruction.
    pub task: String,
    /// Explicit context the child receives. Nothing else from the parent's
    /// history or graph is shared.
    #[serde(default)]
    pub context: Vec<String>,
    /// Explicit input manifest staged into the child's workspace.
    #[serde(default)]
    pub inputs: Vec<InputSpec>,
    /// Requested tool scope; the effective scope is the intersection with
    /// parent authority and the child profile.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Grant shell execution in the workspace. Shell is not filesystem
    /// confined, so this is an explicit broader capability.
    #[serde(default)]
    pub allow_shell: bool,
}

/// A background command submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessTask {
    /// Executable, or the shell command text when `shell` is true.
    pub program: String,
    /// Arguments (ignored for shell commands).
    #[serde(default)]
    pub args: Vec<String>,
    /// Run `program` through `/bin/sh -c`. Shell syntax is never inferred.
    #[serde(default)]
    pub shell: bool,
    /// Working directory, relative to the parent's working root or absolute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Explicit environment, added to the allowlisted base environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// What a job runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobPayload {
    /// A supervised agent worker.
    Agent(AgentTask),
    /// A background command.
    Process(ProcessTask),
}

impl JobPayload {
    /// The kind of this payload.
    pub fn kind(&self) -> JobKind {
        match self {
            JobPayload::Agent(_) => JobKind::Agent,
            JobPayload::Process(_) => JobKind::Process,
        }
    }
}

/// When a dependency counts as satisfied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyCondition {
    /// The dependency must succeed; otherwise the dependent is skipped.
    #[default]
    Succeeded,
    /// Any terminal state satisfies the dependency.
    Completed,
}

/// An edge in a task dependency network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    /// The job that must finish first.
    pub job_id: JobId,
    /// Condition under which the edge is satisfied.
    #[serde(default)]
    pub condition: DependencyCondition,
}

impl Dependency {
    /// Requires `job_id` to succeed.
    pub fn succeeded(job_id: JobId) -> Self {
        Self {
            job_id,
            condition: DependencyCondition::Succeeded,
        }
    }
}

/// Model/tool budget a child may spend, reserved from the parent run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetAllowance {
    /// Model calls.
    pub model_calls: u64,
    /// Tool calls.
    pub tool_calls: u64,
    /// Total tokens.
    pub total_tokens: u64,
    /// Prompt bytes.
    pub prompt_bytes: u64,
}

/// Per-job limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLimits {
    /// Wall-clock limit from launch; `None` means no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// How long a worker may take to complete its handshake.
    #[serde(default = "default_startup_timeout_ms")]
    pub startup_timeout_ms: u64,
    /// Bytes of output kept per stream; the rest is drained and counted.
    #[serde(default = "default_output_limit_bytes")]
    pub output_limit_bytes: u64,
    /// Grace period between the polite and the forced stop.
    #[serde(default = "default_cancel_grace_ms")]
    pub cancel_grace_ms: u64,
    /// Budget reserved for an agent job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetAllowance>,
}

fn default_startup_timeout_ms() -> u64 {
    10_000
}
fn default_output_limit_bytes() -> u64 {
    1024 * 1024
}
fn default_cancel_grace_ms() -> u64 {
    2_000
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            timeout_ms: None,
            startup_timeout_ms: default_startup_timeout_ms(),
            output_limit_bytes: default_output_limit_bytes(),
            cancel_grace_ms: default_cancel_grace_ms(),
            budget: None,
        }
    }
}

/// A job submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSubmission {
    /// Owner of the job.
    pub owner: Owner,
    /// Stable invocation identity. A retry with the same key and payload
    /// returns the existing job; the same key with a different payload fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_key: Option<String>,
    /// Human-readable label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What to run.
    pub payload: JobPayload,
    /// Dependency edges; all must be satisfied before launch.
    #[serde(default)]
    pub depends_on: Vec<Dependency>,
    /// Limits.
    #[serde(default)]
    pub limits: JobLimits,
    /// Whether the session's overall outcome depends on this job.
    #[serde(default = "default_true")]
    pub required: bool,
    /// Effective working root captured when the job was admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_root: Option<std::path::PathBuf>,
}

fn default_true() -> bool {
    true
}

impl JobSubmission {
    /// A submission with default limits and no dependencies.
    pub fn new(owner: Owner, payload: JobPayload) -> Self {
        Self {
            owner,
            invocation_key: None,
            label: None,
            payload,
            depends_on: Vec::new(),
            limits: JobLimits::default(),
            required: true,
            working_root: None,
        }
    }

    /// Digest of everything that defines the job (excluding the key itself),
    /// used to detect key reuse with a different payload.
    pub fn payload_digest(&self) -> String {
        self.payload_digest_with_root(self.working_root.as_deref())
    }

    /// Like [`payload_digest`](Self::payload_digest), substituting an inherited
    /// working root when a retry omits `working_root`.
    pub fn payload_digest_with_root(&self, working_root: Option<&std::path::Path>) -> String {
        #[derive(Serialize)]
        struct Canonical<'a> {
            parent_job: &'a Option<JobId>,
            label: &'a Option<String>,
            payload: &'a JobPayload,
            depends_on: &'a [Dependency],
            limits: &'a JobLimits,
            required: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            working_root: Option<&'a std::path::Path>,
        }
        let canonical = Canonical {
            parent_job: &self.owner.parent_job,
            label: &self.label,
            payload: &self.payload,
            depends_on: &self.depends_on,
            limits: &self.limits,
            required: self.required,
            working_root,
        };
        let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
        blake3::hash(&bytes).to_hex().to_string()
    }
}

/// Why a job is in its current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// Admitted and waiting.
    Admitted,
    /// Waiting for dependencies.
    WaitingOnDependencies,
    /// Launch was requested.
    Launching,
    /// Process or worker is running.
    Started,
    /// Exited successfully.
    Completed,
    /// Exited with a non-zero status.
    NonZeroExit,
    /// Terminated by a signal it did not ask for.
    Signaled,
    /// Could not be launched.
    LaunchFailed,
    /// Worker did not finish its handshake in time.
    StartupTimeout,
    /// Wall-clock limit reached.
    WallClockTimeout,
    /// The owner asked to cancel.
    CancelRequested,
    /// The parent process went away.
    ParentLost,
    /// The owning session ended or was switched away from.
    SessionEnded,
    /// The parent agent job was cancelled or finished.
    ParentJobEnded,
    /// The worker sent a frame that violated the protocol.
    MalformedIpc,
    /// The worker exited without a result.
    WorkerCrashed,
    /// The worker reported an error.
    WorkerError,
    /// The control channel to the worker closed while it was alive.
    ControlChannelLost,
    /// The guardian was lost; the job's fate is unknown.
    SupervisionLost,
    /// A previous process left this job nonterminal.
    StaleAfterRestart,
    /// A dependency did not satisfy its condition.
    DependencyFailed,
    /// Concurrency or queue limit reached.
    CapacityExceeded,
    /// The required journal entry could not be written.
    PersistenceUnavailable,
    /// Managed spawning is unavailable on this platform.
    UnsupportedPlatform,
    /// The requested profile or capability cannot be honoured.
    Unsupported,
    /// The run budget could not cover the reservation.
    BudgetExhausted,
    /// Cleanup of the process group did not complete.
    CleanupFailed,
    /// Orderly shutdown.
    Shutdown,
}

impl ReasonCode {
    /// Stable label (also used as a bounded metric label).
    pub fn as_str(&self) -> &'static str {
        match self {
            ReasonCode::Admitted => "admitted",
            ReasonCode::WaitingOnDependencies => "waiting_on_dependencies",
            ReasonCode::Launching => "launching",
            ReasonCode::Started => "started",
            ReasonCode::Completed => "completed",
            ReasonCode::NonZeroExit => "non_zero_exit",
            ReasonCode::Signaled => "signaled",
            ReasonCode::LaunchFailed => "launch_failed",
            ReasonCode::StartupTimeout => "startup_timeout",
            ReasonCode::WallClockTimeout => "wall_clock_timeout",
            ReasonCode::CancelRequested => "cancel_requested",
            ReasonCode::ParentLost => "parent_lost",
            ReasonCode::SessionEnded => "session_ended",
            ReasonCode::ParentJobEnded => "parent_job_ended",
            ReasonCode::MalformedIpc => "malformed_ipc",
            ReasonCode::WorkerCrashed => "worker_crashed",
            ReasonCode::WorkerError => "worker_error",
            ReasonCode::ControlChannelLost => "control_channel_lost",
            ReasonCode::SupervisionLost => "supervision_lost",
            ReasonCode::StaleAfterRestart => "stale_after_restart",
            ReasonCode::DependencyFailed => "dependency_failed",
            ReasonCode::CapacityExceeded => "capacity_exceeded",
            ReasonCode::PersistenceUnavailable => "persistence_unavailable",
            ReasonCode::UnsupportedPlatform => "unsupported_platform",
            ReasonCode::Unsupported => "unsupported",
            ReasonCode::BudgetExhausted => "budget_exhausted",
            ReasonCode::CleanupFailed => "cleanup_failed",
            ReasonCode::Shutdown => "shutdown",
        }
    }
}

/// How a process ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    /// Exit status code, if it exited normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    /// Terminating signal, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

/// Activity metadata. Not part of the state machine: an agent waiting for an
/// approval is still `Running`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    /// Short phase description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Pending approval requests for this job.
    #[serde(default)]
    pub awaiting_approval: u32,
    /// Last guardian heartbeat while the job was live. Shows control-loop
    /// health, not task progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_ms: Option<u64>,
    /// Bytes produced on stdout (including dropped bytes).
    #[serde(default)]
    pub stdout_bytes: u64,
    /// Bytes produced on stderr (including dropped bytes).
    #[serde(default)]
    pub stderr_bytes: u64,
    /// Whether any output was dropped because of the output limit.
    #[serde(default)]
    pub output_truncated: bool,
}

/// Usage charged to a job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobUsage {
    /// Model calls.
    pub model_calls: u64,
    /// Tool calls.
    pub tool_calls: u64,
    /// Total tokens (conservative estimates included).
    pub total_tokens: u64,
    /// Prompt bytes.
    pub prompt_bytes: u64,
}

/// Kind of change an artifact represents relative to the staged inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactChange {
    /// New file.
    Added,
    /// A staged input whose content changed.
    Modified,
    /// A staged input that was removed.
    Deleted,
}

/// One entry in an artifact manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactEntry {
    /// Path relative to the workspace root.
    pub path: String,
    /// Size in bytes (0 for deletions).
    pub size: u64,
    /// BLAKE3 digest of the content (empty for deletions).
    pub digest: String,
    /// Change kind.
    pub change: ArtifactChange,
    /// Digest of the staged input this replaces, used to detect stale
    /// destinations before applying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_digest: Option<String>,
}

/// Files a job produced. Results are never copied back implicitly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactManifest {
    /// Entries, sorted by path.
    pub entries: Vec<ArtifactEntry>,
    /// Total bytes of added/modified files listed.
    pub total_bytes: u64,
    /// Whether the manifest stopped at the artifact limit.
    pub truncated: bool,
}

/// Result of a finished job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResult {
    /// Final answer of an agent, bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Artifact manifest.
    #[serde(default)]
    pub artifacts: ArtifactManifest,
}

/// The durable view of one job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    /// Identifier.
    pub id: JobId,
    /// Owner.
    pub owner: Owner,
    /// Kind.
    pub kind: JobKind,
    /// Optional label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Current state.
    pub state: JobState,
    /// Monotonic revision; bumps on every recorded event.
    pub revision: u64,
    /// Reason for the current state.
    pub reason: ReasonCode,
    /// Human-readable detail for the current state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Creation time (ms since epoch).
    pub created_at_ms: u64,
    /// Last update time.
    pub updated_at_ms: u64,
    /// Launch time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// Terminal time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// Dependency edges.
    #[serde(default)]
    pub depends_on: Vec<Dependency>,
    /// Whether the session outcome depends on this job.
    pub required: bool,
    /// Limits.
    pub limits: JobLimits,
    /// Activity metadata.
    #[serde(default)]
    pub activity: Activity,
    /// Usage.
    #[serde(default)]
    pub usage: JobUsage,
    /// Exit information for processes and workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<ExitInfo>,
    /// Result and artifact references.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JobResult>,
    /// Whether every process the job owned has been reaped. Only meaningful
    /// in terminal states.
    #[serde(default)]
    pub cleanup_complete: bool,
    /// Stable invocation identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_key: Option<String>,
    /// Effective working root captured at job admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_root: Option<std::path::PathBuf>,
    /// Digest of the submission.
    pub payload_digest: String,
}

impl JobRecord {
    /// Whether the job is in a terminal state.
    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }
}

/// What happened to a job. Every event bumps the record revision; `seq`
/// equals the revision it produced, so replays are idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEvent {
    /// Job.
    pub job_id: JobId,
    /// Sequence number (= resulting revision).
    pub seq: u64,
    /// Time recorded.
    pub at_ms: u64,
    /// What happened.
    pub kind: JobEventKind,
}

/// Event payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobEventKind {
    /// The job was admitted (or rejected at admission).
    Submitted {
        /// Initial state.
        state: JobState,
        /// Reason.
        reason: ReasonCode,
        /// Serialized payload (for durable audit).
        payload: JobPayload,
    },
    /// A lifecycle transition.
    StateChanged {
        /// Previous state.
        from: JobState,
        /// New state.
        to: JobState,
        /// Reason.
        reason: ReasonCode,
        /// Detail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// A worker conversation or tool event, for durable recording.
    Transcript {
        /// Event body as produced by the worker.
        entry: serde_json::Value,
    },
    /// The job's result became available.
    ResultRecorded {
        /// The result.
        result: JobResult,
    },
}
