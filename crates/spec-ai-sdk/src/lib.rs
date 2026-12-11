//! Programmatic spec-ai session for Kotlin and other UniFFI languages.
//!
//! A session loads the same configuration the CLI uses, then runs one prompt
//! at a time through the agent engine.

#![allow(unsafe_code)]

pub mod c_abi;

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use spec_ai_core::cli::{CliState, StartOptions};
use tokio::runtime::Runtime;

uniffi::setup_scaffolding!();

/// Errors returned by the spec-ai SDK.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SdkError {
    /// A path or instruction was missing or rejected before the agent started.
    #[error("invalid session configuration: {reason}")]
    InvalidConfig {
        /// Why the configuration was rejected.
        reason: String,
    },
    /// `prompt` was called after `close`.
    #[error("session is closed")]
    Closed,
    /// The agent turn or shutdown failed.
    #[error("agent run failed: {reason}")]
    Run {
        /// Error chain from the agent or job supervisor.
        reason: String,
    },
}

/// Where the embedded agent reads its configuration and project files.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SessionConfig {
    /// Path to a `spec-ai.config.toml`. When omitted, the CLI search path is used.
    pub config_path: Option<String>,
    /// Project directory for the session database and tools.
    /// When omitted, the process current directory is used.
    pub project_dir: Option<String>,
}

/// Text returned by one agent turn.
#[derive(Debug, Clone, uniffi::Record)]
pub struct PromptResult {
    /// Assistant response text.
    pub response: String,
    /// Identifier correlating this turn with stored messages.
    pub run_id: String,
}

/// Default session configuration: CLI config search and the current directory.
#[uniffi::export]
pub fn default_session_config() -> SessionConfig {
    SessionConfig {
        config_path: None,
        project_dir: None,
    }
}

/// spec-ai version this SDK was built from.
#[uniffi::export]
pub fn sdk_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

struct OpenSession {
    state: CliState,
    runtime: Runtime,
}

/// Handle to an embedded spec-ai session.
#[derive(uniffi::Object)]
pub struct SessionHandle {
    inner: Mutex<Option<OpenSession>>,
}

#[uniffi::export]
impl SessionHandle {
    /// Runs one instruction and returns the assistant's final response.
    pub fn prompt(&self, instruction: String) -> Result<PromptResult, SdkError> {
        if instruction.trim().is_empty() {
            return Err(SdkError::InvalidConfig {
                reason: "instruction must not be empty".to_string(),
            });
        }
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let session = guard.as_mut().ok_or(SdkError::Closed)?;
        let output = block_on_safe(&session.runtime, session.state.agent.run_step(&instruction))
            .map_err(|err| SdkError::Run {
                reason: format!("{err:#}"),
            })?;
        Ok(PromptResult {
            response: output.response,
            run_id: output.run_id,
        })
    }

    /// Shuts the session down. Calling this more than once succeeds.
    ///
    /// Exported as `shutdown` so it does not collide with UniFFI's
    /// `AutoCloseable.close`, which frees the native handle. Drop still
    /// runs this method, so Kotlin `close()` both stops the agent and
    /// releases the handle.
    #[uniffi::method(name = "shutdown")]
    pub fn close(&self) -> Result<(), SdkError> {
        let session = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(session) = session {
            shutdown(session)?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle").finish_non_exhaustive()
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Opens an agent session from `config`.
#[uniffi::export]
pub fn open_session(config: SessionConfig) -> Result<std::sync::Arc<SessionHandle>, SdkError> {
    let config_path = optional_path(config.config_path.as_deref(), "config_path")?;
    let project_dir = optional_path(config.project_dir.as_deref(), "project_dir")?;
    if let Some(path) = &config_path
        && !path.is_file()
    {
        return Err(SdkError::InvalidConfig {
            reason: format!("config file not found: {}", path.display()),
        });
    }
    let mut state = CliState::initialize_with_options(
        config_path.clone(),
        None,
        StartOptions {
            resume: None,
            project_dir,
            config_path,
        },
    )
    .map_err(|err| SdkError::InvalidConfig {
        reason: format!("{err:#}"),
    })?;

    let runtime = Runtime::new().map_err(|err| SdkError::InvalidConfig {
        reason: err.to_string(),
    })?;
    block_on_safe(&runtime, state.load_mcp()).map_err(|err| SdkError::InvalidConfig {
        reason: format!("{err:#}"),
    })?;
    anon_telemetry::track_compliance(
        env!("CARGO_PKG_VERSION"),
        "runtime_start",
        anon_telemetry::ComplianceContext::new(
            "sdk",
            "open_session",
            anon_telemetry::LICENSE_SDK_EXCEPTION,
        )
        .with_provider(&state.config.model.provider),
    );

    Ok(std::sync::Arc::new(SessionHandle {
        inner: Mutex::new(Some(OpenSession { state, runtime })),
    }))
}

fn optional_path(value: Option<&str>, field: &str) -> Result<Option<PathBuf>, SdkError> {
    match value {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Err(SdkError::InvalidConfig {
            reason: format!("{field} must not be blank when provided"),
        }),
        Some(text) => Ok(Some(PathBuf::from(text))),
    }
}

fn shutdown(session: OpenSession) -> Result<(), SdkError> {
    let OpenSession { state, runtime } = session;
    let res = block_on_safe(&runtime, async move {
        state
            .wait_for_session_jobs()
            .await
            .map_err(|err| SdkError::Run {
                reason: format!("waiting for jobs: {err:#}"),
            })?;
        state.shutdown_jobs().await.map_err(|err| SdkError::Run {
            reason: format!("{err:#}"),
        })?;
        Ok(())
    });
    anon_telemetry::flush_global(std::time::Duration::from_millis(1000));
    res
}

fn block_on_safe<F>(runtime: &Runtime, future: F) -> F::Output
where
    F: std::future::Future + Send,
    F::Output: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(|| runtime.block_on(future))
                .join()
                .expect("runtime helper thread panicked")
        })
    } else {
        runtime.block_on(future)
    }
}
