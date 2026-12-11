//! Governed local job supervision for spec-ai.
//!
//! This crate owns everything about background work that does not need the
//! agent runtime:
//!
//! * [`contract`]: transport-neutral job submissions, records, events, and
//!   result/artifact references. These are the types a future remote (for
//!   example A2A) adapter would map; they carry no process details.
//! * [`state`]: the lifecycle state machine with immutable terminal states.
//! * [`graph`]: task dependency networks (validation, cycle detection,
//!   topological admission of whole graphs).
//! * [`table`]: admission, idempotency, ownership, and scheduling.
//! * [`journal`]: the persistence port the parent implements.
//! * [`ipc`] and [`protocol`]: versioned, length-prefixed, sequenced frames
//!   over private inherited pipes.
//! * [`workspace`] and [`output`]: per-job directories, input staging,
//!   artifact manifests, and bounded output logs.
//! * [`guardian`]: the session-bound process that owns worker processes and
//!   command process groups (Unix only).
//! * [`backend`]: the parent-side [`backend::JobBackend`] implementation that
//!   drives the guardian.
//! * [`worker`]: the worker side of the guardian protocol.
//!
//! The crate deliberately depends on no other spec-ai crate, so core and
//! config can depend on its contracts without a cycle.
//!
//! # Guarantees and non-goals
//!
//! Cleanup is guaranteed for normal shutdown and for abrupt *parent* loss
//! while the guardian stays alive. Processes that deliberately escape their
//! process group (`setsid`, daemonizing), simultaneous guardian termination,
//! and host failure are out of scope. This is lifecycle supervision, not an
//! OS sandbox.

pub mod backend;
pub mod contract;
pub mod graph;
#[cfg(unix)]
pub mod guardian;
pub mod ipc;
pub mod journal;
pub mod output;
#[cfg(unix)]
mod process;
pub mod protocol;
pub mod state;
pub mod table;
pub mod worker;
pub mod workspace;

pub use backend::{
    AuthorityHandler, BackendConfig, CancelOutcome, JobBackend, JobNotice, LaunchPlan,
    LaunchPreparer, LocalJobBackend, ShutdownReport, SubmitOutcome,
};
pub use contract::*;
pub use journal::{JobJournal, JournalError, MemoryJournal};
pub use state::{JobState, TransitionError};

/// First argument that selects the guardian entry point of the packaged binary.
pub const ENTRY_GUARDIAN: &str = "__spec-ai-guardian";

/// First argument that selects the worker entry point of the packaged binary.
pub const ENTRY_WORKER: &str = "__spec-ai-worker";

/// Environment marker set for guardian and worker processes.
pub const ENV_SUPERVISED_ROLE: &str = "SPEC_AI_SUPERVISED_ROLE";

/// IPC protocol version spoken between parent, guardian, and workers.
pub const PROTOCOL_VERSION: u16 = 1;

/// Whether managed spawning is supported on this platform.
///
/// Process-tree supervision relies on POSIX process groups and is
/// implemented for macOS and Linux only.
pub const fn platform_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

/// Current wall-clock time in milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Environment variables a supervised child may inherit from its parent.
///
/// Anything else (API keys, tokens, proxy credentials) is withheld unless the
/// submission names it explicitly.
pub const ENV_ALLOWLIST: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "TMPDIR",
    "TZ",
];

/// The allowlisted subset of the current environment.
pub fn allowlisted_env() -> std::collections::BTreeMap<String, String> {
    ENV_ALLOWLIST
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|v| (key.to_string(), v)))
        .collect()
}
