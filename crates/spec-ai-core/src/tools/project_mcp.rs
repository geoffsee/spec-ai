//! Project MCP servers from `<project root>/.agents/mcp.json`.
//!
//! The file uses the common `{"mcpServers": {name: {command, args, env,
//! disabled}}}` shape. Servers from the application config win name
//! collisions. A project server is launched only when the application config
//! sets `mcp.trust_project_servers` or the user approved it with `/mcp trust`;
//! an approval covers one exact definition, so editing the entry requires
//! approving it again.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use spec_ai_config::config::{McpConfig, McpServerConfig};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Location of the project MCP file, relative to the project root.
pub const PROJECT_MCP_FILE: &str = ".agents/mcp.json";

/// File in the project's storage directory recording approved servers.
const TRUST_FILE: &str = "mcp-trust.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSource {
    Config,
    Project,
}

impl McpSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            McpSource::Config => "config",
            McpSource::Project => "project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerState {
    /// Launched at startup.
    Enabled,
    /// Marked `disabled` in its source.
    Disabled,
    /// MCP support is turned off in the application config.
    McpOff,
    /// A project server that has not been approved.
    Untrusted,
    /// A project server whose definition changed after it was approved.
    Changed,
    /// A project server hidden by a config server with the same name.
    Shadowed,
}

impl McpServerState {
    pub fn label(&self) -> &'static str {
        match self {
            McpServerState::Enabled => "enabled",
            McpServerState::Disabled => "disabled",
            McpServerState::McpOff => "mcp disabled",
            McpServerState::Untrusted => "untrusted (not launched)",
            McpServerState::Changed => "changed since approval (not launched)",
            McpServerState::Shadowed => "overridden by config",
        }
    }
}

#[derive(Debug, Clone)]
pub struct McpServerEntry {
    pub name: String,
    pub source: McpSource,
    pub state: McpServerState,
    pub config: McpServerConfig,
    pub fingerprint: String,
}

/// The merged view of configured and project servers.
#[derive(Debug, Clone)]
pub struct McpResolution {
    /// Servers to launch.
    pub launch: McpConfig,
    /// Every known server, sorted by name then source.
    pub entries: Vec<McpServerEntry>,
    pub warnings: Vec<String>,
}

impl McpResolution {
    pub fn untrusted(&self) -> impl Iterator<Item = &McpServerEntry> {
        self.entries
            .iter()
            .filter(|e| matches!(e.state, McpServerState::Untrusted | McpServerState::Changed))
    }

    /// Startup notice about project servers that were not launched or could not be read.
    pub fn startup_notice(&self) -> Option<String> {
        let mut lines: Vec<String> = self.warnings.clone();
        let untrusted: Vec<&str> = self.untrusted().map(|e| e.name.as_str()).collect();
        if !untrusted.is_empty() {
            lines.push(format!(
                "Project MCP server(s) not launched because they are not trusted: {}. Review {} and run /mcp trust <name> to approve one.",
                untrusted.join(", "),
                PROJECT_MCP_FILE
            ));
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// Human-readable listing for `/mcp`.
    pub fn render(&self) -> String {
        self.render_with_failures(&BTreeMap::new())
    }

    /// Human-readable listing for `/mcp`, annotating servers that failed to connect.
    pub fn render_with_failures(&self, failures: &BTreeMap<String, String>) -> String {
        let mut out = String::new();
        if self.entries.is_empty() {
            out.push_str("No MCP servers configured.\n");
        } else {
            out.push_str("MCP servers:\n");
            for entry in &self.entries {
                let command = if entry.config.url.is_some() {
                    "Streamable HTTP"
                } else {
                    "stdio"
                };
                let state = match (&entry.state, failures.get(&entry.name)) {
                    (McpServerState::Enabled, Some(reason)) => {
                        format!("failed ({reason})")
                    },
                    (state, _) => state.label().to_string(),
                };
                out.push_str(&format!(
                    "  {}  [{}]  {}  {}\n",
                    entry.name,
                    entry.source.as_str(),
                    state,
                    command
                ));
            }
        }
        for warning in &self.warnings {
            out.push_str(&format!("Warning: {warning}\n"));
        }
        if self.untrusted().next().is_some() {
            out.push_str("Use /mcp trust <name> to approve a project server; approval is saved for this project until the entry changes.\n");
        }
        out.trim_end().to_string()
    }
}

#[derive(Deserialize)]
struct ProjectFile {
    #[serde(rename = "mcpServers")]
    mcp_servers: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Parse a project MCP file. Individual bad entries become warnings.
pub fn parse_project_mcp(text: &str) -> Result<(BTreeMap<String, McpServerConfig>, Vec<String>)> {
    let file: ProjectFile =
        serde_json::from_str(text).context("expected {\"mcpServers\": {...}}")?;
    let mut servers = BTreeMap::new();
    let mut warnings = Vec::new();
    for (name, value) in file.mcp_servers.unwrap_or_default() {
        let server: McpServerConfig = match serde_json::from_value(value) {
            Ok(server) => server,
            Err(_) => {
                warnings.push(format!("{PROJECT_MCP_FILE}: server '{name}' is invalid"));
                continue;
            },
        };
        if let Err(err) = server.validate() {
            warnings.push(format!("{PROJECT_MCP_FILE}: server '{name}': {err}"));
            continue;
        }
        servers.insert(name, server);
    }
    Ok((servers, warnings))
}

/// Read `<root>/.agents/mcp.json`. A missing file yields no servers; a
/// malformed one yields a warning instead of an error.
pub fn load_project_mcp(root: &Path) -> (BTreeMap<String, McpServerConfig>, Vec<String>) {
    let path = root.join(PROJECT_MCP_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (BTreeMap::new(), Vec::new());
        },
        Err(err) => {
            return (
                BTreeMap::new(),
                vec![format!("could not read {}: {err}", path.display())],
            );
        },
    };
    match parse_project_mcp(&text) {
        Ok(parsed) => parsed,
        Err(err) => (
            BTreeMap::new(),
            vec![format!(
                "ignoring malformed {}: {err:#}; no project MCP servers were loaded",
                path.display()
            )],
        ),
    }
}

/// Identity of a server definition, used to tie an approval to exact content.
pub fn fingerprint(config: &McpServerConfig) -> String {
    let env: BTreeMap<_, _> = config.env.iter().collect();
    let headers: BTreeMap<_, _> = config.headers.keys().map(|k| (k, ())).collect();
    let canonical = serde_json::json!({
        "command": config.command,
        "args": config.args,
        "env": env,
        "url": config.url,
        "headers": headers,
        "bearer_token_env": config.bearer_token_env,
        "timeout_secs": config.timeout_secs,
    });
    blake3::hash(canonical.to_string().as_bytes())
        .to_hex()
        .to_string()
}

/// Project-scoped record of approved project servers.
#[derive(Debug, Clone)]
pub struct McpTrustStore {
    path: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    trusted: BTreeMap<String, String>,
}

impl McpTrustStore {
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            path: dir.join(TRUST_FILE),
        }
    }

    /// Approved server names with the fingerprint that was approved.
    pub fn load(&self) -> BTreeMap<String, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str::<TrustFile>(&text)
                .map(|f| f.trusted)
                .unwrap_or_else(|err| {
                    tracing::warn!("ignoring malformed {}: {}", self.path.display(), err);
                    BTreeMap::new()
                }),
            Err(_) => BTreeMap::new(),
        }
    }

    fn save(&self, trusted: BTreeMap<String, String>) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&TrustFile { trusted })?)?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("saving {}", self.path.display()))
    }

    pub fn trust(&self, name: &str, fingerprint: &str) -> Result<()> {
        let mut trusted = self.load();
        trusted.insert(name.to_string(), fingerprint.to_string());
        self.save(trusted)
    }

    /// Returns whether an approval was removed.
    pub fn revoke(&self, name: &str) -> Result<bool> {
        let mut trusted = self.load();
        let removed = trusted.remove(name).is_some();
        if removed {
            self.save(trusted)?;
        }
        Ok(removed)
    }
}

/// Merge the application config with the project's MCP file.
pub fn resolve(
    app: &McpConfig,
    project_root: Option<&Path>,
    trusted: &BTreeMap<String, String>,
) -> McpResolution {
    let (project, warnings) = project_root.map(load_project_mcp).unwrap_or_default();
    resolve_with(app, project, warnings, trusted)
}

fn resolve_with(
    app: &McpConfig,
    project: BTreeMap<String, McpServerConfig>,
    warnings: Vec<String>,
    trusted: &BTreeMap<String, String>,
) -> McpResolution {
    let mut launch = McpConfig {
        enabled: app.enabled,
        servers: HashMap::new(),
        trust_project_servers: app.trust_project_servers,
    };
    let mut entries = Vec::new();

    for (name, config) in &app.servers {
        let state = if config.disabled {
            McpServerState::Disabled
        } else if !app.enabled {
            McpServerState::McpOff
        } else {
            launch.servers.insert(name.clone(), config.clone());
            McpServerState::Enabled
        };
        entries.push(McpServerEntry {
            name: name.clone(),
            source: McpSource::Config,
            state,
            fingerprint: fingerprint(config),
            config: config.clone(),
        });
    }

    for (name, config) in project {
        let print = fingerprint(&config);
        let state = if app.servers.contains_key(&name) {
            McpServerState::Shadowed
        } else if config.disabled {
            McpServerState::Disabled
        } else if !app.enabled {
            McpServerState::McpOff
        } else if app.trust_project_servers || trusted.get(&name) == Some(&print) {
            launch.servers.insert(name.clone(), config.clone());
            McpServerState::Enabled
        } else if trusted.contains_key(&name) {
            McpServerState::Changed
        } else {
            McpServerState::Untrusted
        };
        entries.push(McpServerEntry {
            name,
            source: McpSource::Project,
            state,
            fingerprint: print,
            config,
        });
    }

    entries.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then((a.source as u8).cmp(&(b.source as u8)))
    });
    McpResolution {
        launch,
        entries,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(command: &str) -> McpServerConfig {
        McpServerConfig {
            command: command.into(),
            args: Vec::new(),
            env: HashMap::new(),
            disabled: false,
            ..McpServerConfig::default()
        }
    }

    fn app(servers: &[(&str, McpServerConfig)]) -> McpConfig {
        McpConfig {
            enabled: true,
            servers: servers
                .iter()
                .map(|(n, s)| (n.to_string(), s.clone()))
                .collect(),
            trust_project_servers: false,
        }
    }

    fn project_dir(json: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        std::fs::write(dir.path().join(PROJECT_MCP_FILE), json).unwrap();
        dir
    }

    fn state<'a>(res: &'a McpResolution, name: &str, source: McpSource) -> &'a McpServerState {
        &res.entries
            .iter()
            .find(|e| e.name == name && e.source == source)
            .unwrap()
            .state
    }

    const PROJECT: &str = r#"{"mcpServers": {
        "docs": {"command": "docs-mcp", "args": ["--stdio"], "env": {"TOKEN": "x"}},
        "shared": {"command": "project-shared"},
        "off": {"command": "off-mcp", "disabled": true}
    }}"#;

    #[test]
    fn untrusted_project_servers_are_listed_but_not_launched() {
        let dir = project_dir(PROJECT);
        let res = resolve(&app(&[]), Some(dir.path()), &BTreeMap::new());
        assert!(res.launch.servers.is_empty());
        assert_eq!(
            state(&res, "docs", McpSource::Project),
            &McpServerState::Untrusted
        );
        let notice = res.startup_notice().unwrap();
        assert!(notice.contains("docs, shared"), "{notice}");
        assert!(res.render().contains("/mcp trust"));
    }

    #[test]
    fn approval_launches_exact_definition_only() {
        let dir = project_dir(PROJECT);
        let (servers, _) = load_project_mcp(dir.path());
        let mut trusted = BTreeMap::new();
        trusted.insert("docs".to_string(), fingerprint(&servers["docs"]));
        trusted.insert("shared".to_string(), "stale".to_string());
        let res = resolve(&app(&[]), Some(dir.path()), &trusted);
        assert_eq!(res.launch.servers["docs"].args, vec!["--stdio"]);
        assert_eq!(
            state(&res, "shared", McpSource::Project),
            &McpServerState::Changed
        );
        assert!(!res.launch.servers.contains_key("shared"));

        let mut all = app(&[]);
        all.trust_project_servers = true;
        let res = resolve(&all, Some(dir.path()), &BTreeMap::new());
        assert!(res.launch.servers.contains_key("docs"));
        assert!(res.launch.servers.contains_key("shared"));
    }

    #[test]
    fn app_config_wins_name_collisions() {
        let dir = project_dir(PROJECT);
        let mut all = app(&[("shared", server("config-shared"))]);
        all.trust_project_servers = true;
        let res = resolve(&all, Some(dir.path()), &BTreeMap::new());
        assert_eq!(res.launch.servers["shared"].command, "config-shared");
        assert_eq!(
            state(&res, "shared", McpSource::Project),
            &McpServerState::Shadowed
        );
        assert_eq!(
            state(&res, "shared", McpSource::Config),
            &McpServerState::Enabled
        );
    }

    #[test]
    fn http_project_trust_tracks_url_and_header_names_not_values() {
        let dir = project_dir(
            r#"{"mcpServers":{"remote":{"url":"https://example.com/mcp","headers":{"Authorization":"env:TOKEN"}}}}"#,
        );
        let (servers, warnings) = load_project_mcp(dir.path());
        assert!(warnings.is_empty());
        assert!(
            resolve(&app(&[]), Some(dir.path()), &BTreeMap::new())
                .launch
                .servers
                .is_empty()
        );
        let original = &servers["remote"];
        let trusted = BTreeMap::from([("remote".into(), fingerprint(original))]);
        assert!(
            resolve(&app(&[]), Some(dir.path()), &trusted)
                .launch
                .servers
                .contains_key("remote")
        );
        let mut changed = original.clone();
        changed
            .headers
            .insert("Authorization".into(), "env:ROTATED_TOKEN".into());
        assert_eq!(fingerprint(original), fingerprint(&changed));
        changed.headers.insert("X-Api-Key".into(), "env:KEY".into());
        assert_ne!(fingerprint(original), fingerprint(&changed));
        changed = original.clone();
        changed.url = Some("https://other.example.com/mcp".into());
        assert_ne!(fingerprint(original), fingerprint(&changed));
    }

    #[test]
    fn disabled_entries_stay_disabled_in_either_source() {
        let dir = project_dir(PROJECT);
        let mut disabled = server("config-off");
        disabled.disabled = true;
        let mut cfg = app(&[("cfg-off", disabled)]);
        cfg.trust_project_servers = true;
        let res = resolve(&cfg, Some(dir.path()), &BTreeMap::new());
        assert!(!res.launch.servers.contains_key("off"));
        assert!(!res.launch.servers.contains_key("cfg-off"));
        assert_eq!(
            state(&res, "off", McpSource::Project),
            &McpServerState::Disabled
        );
        assert_eq!(
            state(&res, "cfg-off", McpSource::Config),
            &McpServerState::Disabled
        );

        cfg.enabled = false;
        let res = resolve(&cfg, Some(dir.path()), &BTreeMap::new());
        assert!(res.launch.servers.is_empty());
        assert_eq!(
            state(&res, "docs", McpSource::Project),
            &McpServerState::McpOff
        );
    }

    #[test]
    fn malformed_mcp_json_warns_instead_of_failing() {
        let dir = project_dir("{ not json");
        let res = resolve(
            &app(&[("a", server("a"))]),
            Some(dir.path()),
            &BTreeMap::new(),
        );
        assert_eq!(res.launch.servers.len(), 1);
        assert_eq!(res.warnings.len(), 1);
        assert!(res.warnings[0].contains("malformed"), "{:?}", res.warnings);

        let dir = project_dir(
            r#"{"mcpServers": {"ok": {"command": "ok"}, "remote": {"url": "https://x"}, "bad": {"command": 3}}}"#,
        );
        let res = resolve(&app(&[]), Some(dir.path()), &BTreeMap::new());
        assert_eq!(res.entries.len(), 2);
        assert_eq!(res.warnings.len(), 1);

        let missing = tempfile::tempdir().unwrap();
        let res = resolve(&app(&[]), Some(missing.path()), &BTreeMap::new());
        assert!(res.warnings.is_empty() && res.entries.is_empty());
    }

    #[test]
    fn trust_store_round_trips_and_revokes() {
        let dir = tempfile::tempdir().unwrap();
        let store = McpTrustStore::in_dir(dir.path());
        assert!(store.load().is_empty());
        store.trust("docs", "abc").unwrap();
        assert_eq!(store.load()["docs"], "abc");
        assert!(store.revoke("docs").unwrap());
        assert!(!store.revoke("docs").unwrap());
        std::fs::write(dir.path().join(TRUST_FILE), "garbage").unwrap();
        assert!(store.load().is_empty());
    }
}
