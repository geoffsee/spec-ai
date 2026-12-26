//! `[telemetry]` and `[sidecars.<name>]` settings.
//!
//! These tables live in the regular `spec-ai.config.toml` but are read on
//! their own, before the rest of the configuration, because telemetry and
//! sidecars must start before anything worth observing happens.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::BaseDirs;
use serde::{Deserialize, Serialize};
pub use spec_ai_sidecar::SidecarConfig;

const CONFIG_FILE_NAME: &str = "spec-ai.config.toml";

/// Name of the built-in OTel relay sidecar (`[sidecars.otel-relay]`).
pub const OTEL_RELAY_SIDECAR: &str = "otel-relay";

/// The `[telemetry]` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryConfig {
    /// Export telemetry over ZeroMQ to the relay sidecar. An explicit `false`
    /// turns telemetry export off entirely. When the key (or the config file)
    /// is absent, the standard `OTEL_*` environment variables still apply.
    #[serde(default)]
    pub enabled: bool,
    /// Endpoint the relay binds for producers; spec-ai PUSHes here.
    #[serde(default = "default_ingest_endpoint")]
    pub ingest_endpoint: String,
    /// Endpoint the relay binds for subscribers; viewers dial here.
    #[serde(default = "default_publish_endpoint")]
    pub publish_endpoint: String,
    /// Overrides the reported `service.name`.
    #[serde(default)]
    pub service_name: Option<String>,
    /// Fraction of new traces to sample (`0.0..=1.0`); all when unset.
    #[serde(default)]
    pub sample_ratio: Option<f64>,
    /// Milliseconds between metric exports.
    #[serde(default = "default_metric_export_interval_ms")]
    pub metric_export_interval_ms: u64,
}

fn default_ingest_endpoint() -> String {
    "tcp://127.0.0.1:47110".to_string()
}

fn default_publish_endpoint() -> String {
    "tcp://127.0.0.1:47111".to_string()
}

fn default_metric_export_interval_ms() -> u64 {
    5000
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ingest_endpoint: default_ingest_endpoint(),
            publish_endpoint: default_publish_endpoint(),
            service_name: None,
            sample_ratio: None,
            metric_export_interval_ms: default_metric_export_interval_ms(),
        }
    }
}

/// Telemetry and sidecar settings read from the config file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySettings {
    /// The `[telemetry]` table.
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// The `[sidecars.<name>]` tables.
    #[serde(default)]
    pub sidecars: BTreeMap<String, SidecarConfig>,
}

impl TelemetrySettings {
    /// Reads the settings from the config file spec-ai would use.
    ///
    /// Unlike `AppConfig::load`, this never creates a config file; a missing
    /// file yields defaults (telemetry off).
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        match find_config_file(explicit) {
            Some(path) => Self::from_file(&path),
            None => Ok(Self::default()),
        }
    }

    /// Reads the settings from a specific file.
    pub fn from_file(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        toml::from_str(&content).with_context(|| format!("Failed to parse {}", path.display()))
    }

    /// The `telemetry.enabled` value as written in the config file spec-ai
    /// would use: `None` when there is no config file or it does not set the
    /// key. Lets callers tell "explicitly disabled" from "not configured".
    pub fn configured_enabled(explicit: Option<&Path>) -> Result<Option<bool>> {
        let Some(path) = find_config_file(explicit) else {
            return Ok(None);
        };
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        configured_enabled_in(&content)
            .with_context(|| format!("Failed to parse {}", path.display()))
    }

    /// Settings for sidecar `name`, or defaults when it has no table.
    pub fn sidecar(&self, name: &str) -> SidecarConfig {
        self.sidecars.get(name).cloned().unwrap_or_default()
    }
}

fn configured_enabled_in(content: &str) -> Result<Option<bool>> {
    #[derive(Deserialize)]
    struct File {
        telemetry: Option<Table>,
    }
    #[derive(Deserialize)]
    struct Table {
        enabled: Option<bool>,
    }
    let file: File = toml::from_str(content)?;
    Ok(file.telemetry.and_then(|table| table.enabled))
}

/// The config file spec-ai reads, in `AppConfig::load` order: an explicit
/// path, `./spec-ai.config.toml`, `~/.spec-ai/spec-ai.config.toml`, then
/// `$CONFIG_PATH`.
pub fn find_config_file(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_path_buf());
    }
    let local = PathBuf::from(CONFIG_FILE_NAME);
    if local.is_file() {
        return Some(local);
    }
    if let Some(home) = BaseDirs::new()
        .map(|dirs| dirs.home_dir().join(".spec-ai").join(CONFIG_FILE_NAME))
        .filter(|path| path.is_file())
    {
        return Some(home);
    }
    std::env::var("CONFIG_PATH")
        .ok()
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_telemetry_settings_default_to_disabled() {
        let settings: TelemetrySettings = toml::from_str("[model]\nprovider = \"mock\"").unwrap();
        assert!(!settings.telemetry.enabled);
        assert_eq!(settings.telemetry.ingest_endpoint, "tcp://127.0.0.1:47110");
        assert!(settings.sidecar(OTEL_RELAY_SIDECAR).enabled);
    }

    #[test]
    fn test_telemetry_settings_parse_relay_overrides() {
        let settings: TelemetrySettings = toml::from_str(
            r#"
            [telemetry]
            enabled = true
            publish_endpoint = "tcp://0.0.0.0:47111"
            sample_ratio = 0.5

            [sidecars.otel-relay]
            path = "/usr/local/bin/spec-ai-otel-relay"
            log_file = "/tmp/relay.log"
            "#,
        )
        .unwrap();
        assert!(settings.telemetry.enabled);
        assert_eq!(settings.telemetry.publish_endpoint, "tcp://0.0.0.0:47111");
        assert_eq!(settings.telemetry.sample_ratio, Some(0.5));
        let relay = settings.sidecar(OTEL_RELAY_SIDECAR);
        assert_eq!(
            relay.path,
            Some(PathBuf::from("/usr/local/bin/spec-ai-otel-relay"))
        );
    }

    #[test]
    fn test_configured_enabled_distinguishes_explicit_false_from_unset() {
        for (content, expected) in [
            ("[telemetry]\nenabled = false\n", Some(false)),
            ("[telemetry]\nenabled = true\n", Some(true)),
            ("[telemetry]\nsample_ratio = 0.5\n", None),
            ("[model]\nprovider = \"mock\"\n", None),
            ("", None),
        ] {
            assert_eq!(
                configured_enabled_in(content).unwrap(),
                expected,
                "{content}"
            );
        }
        assert!(configured_enabled_in("[telemetry]\nenabled = \"no\"\n").is_err());
    }

    #[test]
    fn test_configured_enabled_reads_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE_NAME);
        std::fs::write(&path, "[telemetry]\nenabled = false\n").unwrap();
        assert_eq!(
            TelemetrySettings::configured_enabled(Some(&path)).unwrap(),
            Some(false)
        );
        assert_eq!(
            TelemetrySettings::configured_enabled(Some(&dir.path().join("missing.toml"))).unwrap(),
            None
        );
    }

    #[test]
    fn test_find_config_file_ignores_missing_explicit_path() {
        assert_eq!(
            find_config_file(Some(Path::new("/definitely/missing.toml"))),
            None
        );
    }

    #[test]
    fn test_full_config_with_telemetry_tables_still_parses_as_app_config() {
        let content = "[telemetry]\nenabled = true\n[sidecars.otel-relay]\nenabled = false\n";
        let app: crate::config::AppConfig = toml::from_str(content).unwrap();
        assert!(app.agents.is_empty());
    }
}
