//! Reusable sidecar processes for spec-ai.
//!
//! A *sidecar* is a helper binary that a spec-ai process spawns and keeps
//! alive for its own lifetime. This crate holds the pieces every sidecar
//! needs, so a new one only supplies its binary and a config entry:
//!
//! * [`config::SidecarConfig`]: the `[sidecars.<name>]` table in `config.toml`,
//! * [`spawn`]: the parent side (binary lookup, spawn, readiness, stop),
//! * [`lifeline`]: the child side (exit when the parent goes away, announce
//!   readiness),
//! * `bus` (feature `zmq`): non-blocking ZeroMQ PUSH/PUB sockets that carry
//!   `[topic, payload]` multipart messages, plus a shared heartbeat.
//!
//! # Lifecycle contract
//!
//! The parent spawns the child with a piped stdin and never writes to it. The
//! child treats end-of-file on stdin as "the parent is gone" and shuts down.
//! The OS closes the pipe however the parent ends, including
//! `std::process::exit` and crashes, so children are never orphaned.
//!
//! The child reports readiness by printing one line to stdout that starts
//! with [`READY_PREFIX`] followed by a JSON payload. A child that exits before
//! that line is reported as [`spawn::Readiness::Exited`] with its exit code.

pub mod config;
pub mod lifeline;
pub mod spawn;

#[cfg(feature = "zmq")]
pub mod bus;

pub use config::SidecarConfig;
pub use spawn::{Readiness, Sidecar, SidecarError, SidecarSet, SidecarSpec};

/// Prefix of the stdout line a child prints once it is ready.
pub const READY_PREFIX: &str = "SIDECAR_READY ";

/// Set to `1` in the child's environment when it runs under a parent.
pub const ENV_SUPERVISED: &str = "SPEC_AI_SIDECAR";

/// The sidecar's configured name, set in the child's environment.
pub const ENV_NAME: &str = "SPEC_AI_SIDECAR_NAME";

/// The parent's process id, set in the child's environment.
pub const ENV_PARENT_PID: &str = "SPEC_AI_PARENT_PID";

/// Exit code a child uses when another instance already owns its endpoints.
///
/// Parents treat this as "an instance is already running" rather than a failure.
pub const EXIT_ALREADY_RUNNING: i32 = 3;
