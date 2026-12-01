//! The `[sidecars.<name>]` configuration table.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Configuration for one sidecar, read from `[sidecars.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarConfig {
    /// Whether the parent spawns this sidecar.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Explicit path to the binary. When unset, the binary is looked up next
    /// to the running executable, then on `PATH`.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Extra arguments appended after the arguments the parent supplies.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for the child.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// File that receives the child's stderr. When unset, stderr is discarded
    /// so the child cannot corrupt a TUI running in the parent's terminal.
    #[serde(default)]
    pub log_file: Option<PathBuf>,
    /// How long the parent waits for the ready line before continuing.
    #[serde(default = "default_ready_timeout_ms")]
    pub ready_timeout_ms: u64,
}

fn default_enabled() -> bool {
    true
}

fn default_ready_timeout_ms() -> u64 {
    2000
}

impl Default for SidecarConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            path: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            log_file: None,
            ready_timeout_ms: default_ready_timeout_ms(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sidecar_config_defaults_from_empty_table() {
        let config: SidecarConfig = toml::from_str("").unwrap();
        assert_eq!(config, SidecarConfig::default());
        assert!(config.enabled);
    }

    #[test]
    fn test_sidecar_config_parses_overrides() {
        let config: SidecarConfig = toml::from_str(
            r#"
            enabled = false
            path = "/opt/bin/relay"
            args = ["--verbose"]
            log_file = "/tmp/relay.log"
            [env]
            RUST_LOG = "debug"
            "#,
        )
        .unwrap();
        assert!(!config.enabled);
        assert_eq!(config.path, Some(PathBuf::from("/opt/bin/relay")));
        assert_eq!(config.args, vec!["--verbose"]);
        assert_eq!(
            config.env.get("RUST_LOG").map(String::as_str),
            Some("debug")
        );
    }
}
