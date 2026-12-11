//! Agent2Agent (A2A) protocol settings: the optional local server and the
//! remote agents this project may call.
//!
//! Credentials are never stored in the configuration file. Token and auth
//! values are credential references (`env:NAME`) resolved when used.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct A2aConfig {
    /// The local A2A server; disabled unless `enabled = true`.
    #[serde(default)]
    pub server: A2aServerConfig,
    /// Remote agents by name (`[a2a.remotes.<name>]`).
    #[serde(default)]
    pub remotes: HashMap<String, A2aRemoteConfig>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct A2aServerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Base URL advertised in the agent card; derived from host and port
    /// when unset.
    #[serde(default)]
    pub public_url: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Agent profile that runs served tasks; defaults to `default_agent`.
    #[serde(default)]
    pub agent: Option<String>,
    /// Static bearer tokens: principal name -> credential reference.
    #[serde(default)]
    pub tokens: HashMap<String, String>,
    /// Also accept tokens signed with `[auth] token_secret` (the API server's
    /// `/auth/token` tokens); the principal is the token subject.
    #[serde(default = "default_true")]
    pub accept_auth_tokens: bool,
    /// Serve without authentication. Only honored for loopback binds.
    #[serde(default)]
    pub allow_unauthenticated_loopback: bool,
    /// PEM certificate and key. Required for non-loopback binds.
    #[serde(default)]
    pub tls_cert: Option<PathBuf>,
    #[serde(default)]
    pub tls_key: Option<PathBuf>,
    #[serde(default = "default_max_tasks")]
    pub max_concurrent_tasks: usize,
    #[serde(default = "default_task_timeout")]
    pub task_timeout_secs: u64,
    #[serde(default)]
    pub push: A2aPushConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A2aPushConfig {
    /// Advertise and accept push notification configs.
    #[serde(default)]
    pub enabled: bool,
    /// Callback destinations: URL prefixes such as `https://hooks.example.com/a2a`
    /// or `https://*.example.com`. A callback must match one entry.
    #[serde(default)]
    pub allowed_destinations: Vec<String>,
    #[serde(default = "default_push_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_push_attempts")]
    pub max_attempts: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct A2aRemoteConfig {
    /// Agent base URL (the agent card is read from
    /// `<url>/.well-known/agent-card.json`) or the card URL itself.
    pub url: String,
    /// Credential reference (`env:NAME`) sent as a bearer token.
    #[serde(default)]
    pub auth: Option<String>,
    /// Send the credential in this header (an API key) instead of
    /// `Authorization: Bearer`.
    #[serde(default)]
    pub api_key_header: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_remote_timeout")]
    pub timeout_secs: u64,
}

fn default_true() -> bool {
    true
}
fn default_host() -> String {
    "127.0.0.1".into()
}
fn default_port() -> u16 {
    8790
}
fn default_max_tasks() -> usize {
    4
}
fn default_task_timeout() -> u64 {
    600
}
fn default_push_timeout() -> u64 {
    10
}
fn default_push_attempts() -> u32 {
    3
}
fn default_remote_timeout() -> u64 {
    120
}

impl Default for A2aServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: default_host(),
            port: default_port(),
            public_url: None,
            name: None,
            description: None,
            agent: None,
            tokens: HashMap::new(),
            accept_auth_tokens: true,
            allow_unauthenticated_loopback: false,
            tls_cert: None,
            tls_key: None,
            max_concurrent_tasks: default_max_tasks(),
            task_timeout_secs: default_task_timeout(),
            push: A2aPushConfig::default(),
        }
    }
}

impl Default for A2aPushConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_destinations: Vec::new(),
            timeout_secs: default_push_timeout(),
            max_attempts: default_push_attempts(),
        }
    }
}

impl std::fmt::Debug for A2aServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut principals: Vec<&String> = self.tokens.keys().collect();
        principals.sort();
        f.debug_struct("A2aServerConfig")
            .field("enabled", &self.enabled)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("public_url", &self.public_url)
            .field("agent", &self.agent)
            .field("token_principals", &principals)
            .field("accept_auth_tokens", &self.accept_auth_tokens)
            .field(
                "allow_unauthenticated_loopback",
                &self.allow_unauthenticated_loopback,
            )
            .field("tls", &self.tls_cert.is_some())
            .field("push", &self.push)
            .finish()
    }
}

impl std::fmt::Debug for A2aRemoteConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2aRemoteConfig")
            .field("url", &self.url)
            .field("auth", &self.auth.as_ref().map(|_| "[redacted]"))
            .field("api_key_header", &self.api_key_header)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// Whether `host` names the local machine.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Resolve a credential reference. Only `env:NAME` is supported, so secrets
/// stay out of configuration files. The value is never logged.
pub fn resolve_credential(reference: &str) -> Result<String> {
    let Some(name) = reference.strip_prefix("env:") else {
        bail!("credentials must be references of the form env:NAME");
    };
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => bail!("environment variable {name} is not set"),
    }
}

impl A2aConfig {
    pub fn validate(&self) -> Result<()> {
        for (name, remote) in &self.remotes {
            if name.trim().is_empty() || name.contains(char::is_whitespace) {
                bail!("a2a remote names must be non-empty and contain no spaces");
            }
            if !(remote.url.starts_with("https://") || remote.url.starts_with("http://")) {
                bail!("a2a remote '{name}': url must use http or https");
            }
            if let Some(auth) = &remote.auth
                && !auth.starts_with("env:")
            {
                bail!("a2a remote '{name}': auth must be a credential reference (env:NAME)");
            }
            if remote.timeout_secs == 0 || remote.timeout_secs > 3600 {
                bail!("a2a remote '{name}': timeout_secs must be in 1..=3600");
            }
        }
        let server = &self.server;
        for (principal, reference) in &server.tokens {
            if principal.trim().is_empty() {
                bail!("a2a.server.tokens contains an empty principal");
            }
            if !reference.starts_with("env:") {
                bail!("a2a.server.tokens.{principal} must be a credential reference (env:NAME)");
            }
        }
        if server.enabled {
            let loopback = is_loopback_host(&server.host);
            if !loopback && (server.tls_cert.is_none() || server.tls_key.is_none()) {
                bail!(
                    "a2a.server binds {} which is not loopback; tls_cert and tls_key are required",
                    server.host
                );
            }
            if server.allow_unauthenticated_loopback && !loopback {
                bail!("allow_unauthenticated_loopback is only valid for loopback binds");
            }
            if server.tls_cert.is_some() != server.tls_key.is_some() {
                bail!("a2a.server needs both tls_cert and tls_key");
            }
            if server.max_concurrent_tasks == 0 {
                bail!("a2a.server.max_concurrent_tasks must be at least 1");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_and_credentials_are_redacted() {
        let config: A2aConfig = toml::from_str(
            "[server]\ntokens = { alice = 'env:ALICE_TOKEN' }\n[remotes.peer]\nurl = 'http://127.0.0.1:9'\nauth = 'env:PEER_TOKEN'\n",
        )
        .unwrap();
        assert!(!config.server.enabled);
        assert_eq!(config.server.host, "127.0.0.1");
        config.validate().unwrap();
        let debug = format!("{config:?}");
        assert!(!debug.contains("PEER_TOKEN"));
        assert!(!debug.contains("ALICE_TOKEN"));
    }

    #[test]
    fn unsafe_settings_are_rejected() {
        let mut config = A2aConfig::default();
        config.server.enabled = true;
        config.server.host = "0.0.0.0".into();
        assert!(config.validate().is_err(), "public bind without TLS");
        config.server.host = "127.0.0.1".into();
        config
            .server
            .tokens
            .insert("alice".into(), "literal-secret".into());
        assert!(config.validate().is_err(), "literal secrets are refused");
        config.server.tokens.clear();
        config.validate().unwrap();
        config.remotes.insert(
            "x".into(),
            A2aRemoteConfig {
                url: "ftp://example.com".into(),
                auth: None,
                api_key_header: None,
                description: None,
                timeout_secs: 10,
            },
        );
        assert!(config.validate().is_err());
    }

    #[test]
    fn loopback_detection() {
        for host in ["127.0.0.1", "localhost", "::1", "[::1]"] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in ["0.0.0.0", "10.0.0.1", "example.com"] {
            assert!(!is_loopback_host(host), "{host}");
        }
        assert!(resolve_credential("plain").is_err());
        assert!(resolve_credential("env:SPEC_AI_A2A_SURELY_UNSET_VAR").is_err());
    }
}
