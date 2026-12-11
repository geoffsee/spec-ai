//! Messages exchanged between parent, guardian, and workers.
//!
//! Worker request, event, and result bodies are opaque JSON here: the agent
//! runtime defines them. The guardian tags every worker message with the job
//! it owns the pipe for, so a worker cannot speak for another job.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::contract::{ExitInfo, JobId, JobLimits, ReasonCode};
use crate::state::JobState;

/// What to execute.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LaunchKind {
    /// A command run in its own process group.
    Command {
        /// Executable.
        program: String,
        /// Arguments.
        args: Vec<String>,
    },
    /// A worker speaking the worker protocol on stdin/stdout.
    Worker {
        /// Initialization body delivered after the worker's hello.
        init: Value,
    },
}

/// A launch order. Only sent after the parent journaled `Starting`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchRequest {
    /// Job.
    pub job_id: JobId,
    /// Agent job this command belongs to; cancelling it cancels this job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_job: Option<JobId>,
    /// What to execute.
    pub kind: LaunchKind,
    /// Working directory.
    pub cwd: PathBuf,
    /// Complete environment (the child inherits nothing else).
    pub env: BTreeMap<String, String>,
    /// Directory for this job's output logs.
    pub log_dir: PathBuf,
    /// Limits.
    pub limits: JobLimits,
}

/// Parent to guardian.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ParentMsg {
    /// First message: guardian configuration.
    Hello {
        /// Program used to start workers.
        worker_program: PathBuf,
        /// Arguments placed before nothing else (selects the worker entry).
        worker_args: Vec<String>,
        /// Heartbeat interval.
        heartbeat_ms: u64,
    },
    /// Launch a job.
    Launch(LaunchRequest),
    /// Cancel a job (idempotent).
    Cancel {
        /// Job.
        job_id: JobId,
        /// Why.
        reason: ReasonCode,
    },
    /// Reply to a worker request.
    WorkerReply {
        /// Job.
        job_id: JobId,
        /// Request being answered.
        request_id: u64,
        /// Response body.
        body: Value,
    },
    /// Cancel everything, wait for cleanup, then exit.
    Shutdown,
}

/// Guardian to parent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GuardianMsg {
    /// The guardian accepted the hello.
    Ready,
    /// The job is running (workers: handshake complete).
    Started {
        /// Job.
        job_id: JobId,
    },
    /// Output counters (progress only).
    Output {
        /// Job.
        job_id: JobId,
        /// Stdout bytes produced.
        stdout_bytes: u64,
        /// Stderr bytes produced.
        stderr_bytes: u64,
        /// Whether output was dropped at the limit.
        truncated: bool,
    },
    /// Cleanup has begun.
    Cancelling {
        /// Job.
        job_id: JobId,
        /// Why.
        reason: ReasonCode,
    },
    /// The job reached a terminal state and its process group was reaped
    /// (or `cleanup_complete` says otherwise).
    Finished {
        /// Job.
        job_id: JobId,
        /// Terminal state.
        state: JobState,
        /// Why.
        reason: ReasonCode,
        /// Detail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Exit information.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<ExitInfo>,
        /// Whether every process in the job's group is gone.
        cleanup_complete: bool,
        /// Final stdout byte count.
        stdout_bytes: u64,
        /// Final stderr byte count.
        stderr_bytes: u64,
        /// Whether output was dropped.
        truncated: bool,
    },
    /// A worker asks the parent for a model call, tool call, or similar.
    WorkerRequest {
        /// Job (assigned by the guardian from the pipe, not the worker).
        job_id: JobId,
        /// Worker-local request id.
        request_id: u64,
        /// Request body.
        body: Value,
    },
    /// A worker conversation or tool event for durable recording.
    WorkerEvent {
        /// Job.
        job_id: JobId,
        /// Event body.
        body: Value,
    },
    /// The worker's final result.
    WorkerResult {
        /// Job.
        job_id: JobId,
        /// Result body.
        body: Value,
    },
    /// Control-loop liveness.
    Heartbeat {
        /// Live jobs.
        live_jobs: u32,
    },
    /// Shutdown finished; the guardian exits next.
    ShutdownComplete,
}

/// Worker to guardian.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerMsg {
    /// Handshake.
    Hello {
        /// Protocol version the worker speaks.
        version: u16,
    },
    /// A request for the parent.
    Request {
        /// Worker-local id.
        request_id: u64,
        /// Body.
        body: Value,
    },
    /// An event to record.
    Event {
        /// Body.
        body: Value,
    },
    /// Final result; the worker exits next.
    Result {
        /// Body.
        body: Value,
    },
    /// Unrecoverable worker error; the worker exits next.
    Error {
        /// Description.
        message: String,
    },
}

/// Guardian to worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorkerMsg {
    /// Initialization after the hello.
    Init {
        /// Job.
        job_id: JobId,
        /// Body from the launch request.
        body: Value,
    },
    /// Reply to a request.
    Reply {
        /// Request id.
        request_id: u64,
        /// Body.
        body: Value,
    },
}
