//! Parent side of the sidecar contract.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::config::SidecarConfig;
use crate::{ENV_NAME, ENV_PARENT_PID, ENV_SUPERVISED, READY_PREFIX};

/// Everything needed to start one sidecar.
#[derive(Debug, Clone)]
pub struct SidecarSpec {
    /// Logical name, used in logs and passed to the child.
    pub name: String,
    /// Binary file name used for lookup when no explicit path is set.
    pub binary: String,
    /// Explicit binary path that skips lookup.
    pub path: Option<PathBuf>,
    /// Arguments passed to the child.
    pub args: Vec<String>,
    /// Environment variables passed to the child.
    pub env: Vec<(String, String)>,
    /// File receiving the child's stderr; discarded when unset.
    pub log_file: Option<PathBuf>,
    /// How long [`Sidecar::wait_ready`] callers should wait by default.
    pub ready_timeout: Duration,
}

impl SidecarSpec {
    /// Creates a spec for `binary` with no arguments.
    pub fn new(name: impl Into<String>, binary: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            binary: binary.into(),
            path: None,
            args: Vec::new(),
            env: Vec::new(),
            log_file: None,
            ready_timeout: Duration::from_secs(2),
        }
    }

    /// Appends an argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Adds an environment variable.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Applies the user's `[sidecars.<name>]` overrides; configured arguments
    /// come after the ones the caller already added.
    pub fn with_config(mut self, config: &SidecarConfig) -> Self {
        if config.path.is_some() {
            self.path = config.path.clone();
        }
        self.args.extend(config.args.iter().cloned());
        self.env
            .extend(config.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        self.log_file = config.log_file.clone();
        self.ready_timeout = Duration::from_millis(config.ready_timeout_ms);
        self
    }

    /// The binary that [`Sidecar::spawn`] will run.
    ///
    /// Order: explicit path, a file next to the current executable, then the
    /// bare name so the OS searches `PATH`.
    pub fn resolve_binary(&self) -> PathBuf {
        if let Some(path) = &self.path {
            return path.clone();
        }
        let file_name = format!("{}{}", self.binary, std::env::consts::EXE_SUFFIX);
        if let Some(sibling) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(&file_name)))
            .filter(|candidate| candidate.is_file())
        {
            return sibling;
        }
        PathBuf::from(file_name)
    }
}

/// Errors while starting a sidecar.
#[derive(Debug, Error)]
pub enum SidecarError {
    /// The binary could not be started.
    #[error("failed to spawn sidecar {name} ({path}): {source}")]
    Spawn {
        /// Sidecar name.
        name: String,
        /// Resolved binary path.
        path: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// The stderr log file could not be opened.
    #[error("failed to open log file {path} for sidecar {name}: {source}")]
    LogFile {
        /// Sidecar name.
        name: String,
        /// Log file path.
        path: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
}

/// Result of waiting for a sidecar's ready line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// The child announced readiness with this JSON payload.
    Ready(String),
    /// The child exited before announcing readiness.
    Exited(Option<i32>),
    /// The child is still running but did not announce in time.
    TimedOut,
}

/// A running sidecar owned by this process.
///
/// Dropping the handle closes the lifeline and stops the child.
#[derive(Debug)]
pub struct Sidecar {
    name: String,
    child: Child,
    lifeline: Option<ChildStdin>,
    ready_rx: mpsc::Receiver<String>,
    ready_timeout: Duration,
}

impl Sidecar {
    /// Spawns the sidecar described by `spec`.
    pub fn spawn(spec: &SidecarSpec) -> Result<Self, SidecarError> {
        let path = spec.resolve_binary();
        let stderr = match &spec.log_file {
            Some(log) => Stdio::from(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log)
                    .map_err(|source| SidecarError::LogFile {
                        name: spec.name.clone(),
                        path: log.display().to_string(),
                        source,
                    })?,
            ),
            None => Stdio::null(),
        };

        let mut child = Command::new(&path)
            .args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env(ENV_SUPERVISED, "1")
            .env(ENV_NAME, &spec.name)
            .env(ENV_PARENT_PID, std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|source| SidecarError::Spawn {
                name: spec.name.clone(),
                path: path.display().to_string(),
                source,
            })?;

        let lifeline = child.stdin.take();
        let (ready_tx, ready_rx) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            // Keep draining stdout after the ready line so a chatty child can
            // never block on a full pipe.
            std::thread::Builder::new()
                .name(format!("sidecar-{}-stdout", spec.name))
                .spawn(move || {
                    let mut announced = false;
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        if !announced {
                            if let Some(payload) = line.strip_prefix(READY_PREFIX) {
                                announced = true;
                                let _ = ready_tx.send(payload.to_string());
                            }
                        }
                    }
                })
                .expect("spawn sidecar stdout thread");
        }

        Ok(Self {
            name: spec.name.clone(),
            child,
            lifeline,
            ready_rx,
            ready_timeout: spec.ready_timeout,
        })
    }

    /// Waits up to the spec's ready timeout for the child's ready line.
    pub fn wait_ready(&mut self) -> Readiness {
        self.wait_ready_for(self.ready_timeout)
    }

    /// Waits up to `timeout` for the child's ready line.
    pub fn wait_ready_for(&mut self, timeout: Duration) -> Readiness {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(payload) = self.ready_rx.try_recv() {
                return Readiness::Ready(payload);
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                // The ready line may have raced the exit.
                if let Ok(payload) = self.ready_rx.try_recv() {
                    return Readiness::Ready(payload);
                }
                return Readiness::Exited(status.code());
            }
            let now = Instant::now();
            if now >= deadline {
                return Readiness::TimedOut;
            }
            let slice = (deadline - now).min(Duration::from_millis(20));
            if let Ok(payload) = self.ready_rx.recv_timeout(slice) {
                return Readiness::Ready(payload);
            }
        }
    }

    /// The sidecar's configured name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The child's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The exit status if the child has already exited.
    pub fn try_status(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Closes the lifeline, waits briefly for a clean exit, then kills.
    pub fn stop(&mut self) {
        self.lifeline.take();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The sidecars a process owns, stopped together.
#[derive(Debug, Default)]
pub struct SidecarSet {
    sidecars: Vec<Sidecar>,
}

impl SidecarSet {
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes ownership of a running sidecar.
    pub fn push(&mut self, sidecar: Sidecar) {
        self.sidecars.push(sidecar);
    }

    /// Names of the sidecars in the set.
    pub fn names(&self) -> Vec<&str> {
        self.sidecars.iter().map(Sidecar::name).collect()
    }

    /// Stops every sidecar in reverse start order.
    pub fn stop_all(&mut self) {
        while let Some(mut sidecar) = self.sidecars.pop() {
            sidecar.stop();
        }
    }
}

impl Drop for SidecarSet {
    fn drop(&mut self) {
        self.stop_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_binary_prefers_explicit_path() {
        let spec = SidecarSpec::new("x", "missing-binary").with_config(&SidecarConfig {
            path: Some(PathBuf::from("/opt/x")),
            ..SidecarConfig::default()
        });
        assert_eq!(spec.resolve_binary(), PathBuf::from("/opt/x"));
    }

    #[test]
    fn test_resolve_binary_falls_back_to_path_lookup() {
        let spec = SidecarSpec::new("x", "definitely-not-a-sibling-binary");
        assert_eq!(
            spec.resolve_binary(),
            PathBuf::from(format!(
                "definitely-not-a-sibling-binary{}",
                std::env::consts::EXE_SUFFIX
            ))
        );
    }

    #[test]
    fn test_with_config_appends_args_after_caller_args() {
        let spec = SidecarSpec::new("x", "bin")
            .arg("--a")
            .with_config(&SidecarConfig {
                args: vec!["--b".into()],
                ..SidecarConfig::default()
            });
        assert_eq!(spec.args, vec!["--a", "--b"]);
    }

    #[cfg(unix)]
    #[test]
    fn test_spawn_reports_ready_payload_and_stops_on_lifeline_close() {
        let script = format!(
            "echo '{READY_PREFIX}{{\"ok\":true}}'; [ \"${ENV_SUPERVISED}\" = 1 ] || exit 9; cat >/dev/null"
        );
        let mut spec = SidecarSpec::new("echo", "sh").arg("-c").arg(script);
        spec.path = Some(PathBuf::from("/bin/sh"));
        let mut sidecar = Sidecar::spawn(&spec).unwrap();
        assert_eq!(
            sidecar.wait_ready_for(Duration::from_secs(5)),
            Readiness::Ready("{\"ok\":true}".into())
        );
        sidecar.stop();
        assert!(sidecar.try_status().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn test_spawn_reports_early_exit_code() {
        let mut spec = SidecarSpec::new("fail", "sh").arg("-c").arg("exit 3");
        spec.path = Some(PathBuf::from("/bin/sh"));
        let mut sidecar = Sidecar::spawn(&spec).unwrap();
        assert_eq!(
            sidecar.wait_ready_for(Duration::from_secs(5)),
            Readiness::Exited(Some(crate::EXIT_ALREADY_RUNNING))
        );
    }
}
