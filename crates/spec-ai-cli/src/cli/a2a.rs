use anyhow::{Result, bail};
use spec_ai_a2a::{ExecutionResult, Executor, Server, Task};
use spec_ai_config::{
    config::{AppConfig, ApprovalMode},
    persistence::{Persistence, usage::UsagePurpose},
};
use std::{path::PathBuf, sync::Arc};

struct AgentExecutor {
    config: AppConfig,
    persistence: Persistence,
}
#[async_trait::async_trait]
impl Executor for AgentExecutor {
    async fn execute(&self, _owner: &str, task: &Task) -> Result<ExecutionResult> {
        let name = self
            .config
            .a2a
            .server
            .agent
            .as_deref()
            .or(self.config.default_agent.as_deref())
            .ok_or_else(|| anyhow::anyhow!("A2A needs a configured agent"))?;
        let profile = self
            .config
            .agents
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("A2A agent profile not found"))?
            .clone();
        // A unique session per task isolates model history even within a context.
        let mut engine = spec_ai_core::agent::AgentBuilder::new()
            .with_profile(profile)
            .with_config(self.config.clone())
            .with_persistence(self.persistence.clone())
            .with_agent_name(name)
            .with_session_id(format!("a2a-{}", task.id))
            .build()?;
        engine.set_safety_config(self.config.safety.clone());
        engine.set_usage_purpose(UsagePurpose::A2a);
        // A closed frontend channel fails ask approvals even when the server
        // was launched from a TTY. No stdin reads or approval inheritance.
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        drop(receiver);
        engine.set_approval_sender(Some(sender));
        engine.set_approval_override(Some(ApprovalMode::Ask));
        let prompt = task
            .history
            .iter()
            .flatten()
            .map(|m| format!("{}: {}", m.role, m.text()))
            .collect::<Vec<_>>()
            .join("\n");
        let output = engine.run_step(&prompt).await?;
        Ok(ExecutionResult::completed(output.response))
    }
}
pub async fn serve(path: Option<PathBuf>) -> Result<()> {
    let config = if let Some(path) = path {
        AppConfig::load_from_file(&path)?
    } else {
        AppConfig::load()?
    };
    config.a2a.validate()?;
    let settings = config.a2a.server.clone();
    if !settings.enabled {
        bail!("A2A server is disabled; set [a2a.server] enabled = true");
    }
    if settings.host != "127.0.0.1" {
        bail!("A2A server must bind 127.0.0.1");
    }
    let mut tokens = Vec::new();
    for (principal, reference) in &settings.tokens {
        tokens.push((
            principal.clone(),
            spec_ai_config::config::a2a::resolve_credential(reference)?,
        ));
    }
    #[cfg(feature = "api")]
    let auth = if settings.accept_auth_tokens && config.auth.enabled {
        Some(spec_ai_api::api::auth::AuthService::new(
            config.auth.credentials_file.as_deref(),
            config.auth.token_secret.as_deref(),
            Some(config.auth.token_expiry_secs),
            true,
        )?)
    } else {
        None
    };
    #[cfg(not(feature = "api"))]
    if settings.accept_auth_tokens && config.auth.enabled {
        bail!(
            "Accepting [auth] tokens requires the api feature; configure A2A bearer tokens instead"
        );
    }
    #[cfg(feature = "api")]
    let has_auth = auth.is_some();
    #[cfg(not(feature = "api"))]
    let has_auth = false;
    if !settings.allow_unauthenticated_loopback && tokens.is_empty() && !has_auth {
        bail!("A2A requires configured bearer tokens or enabled [auth]");
    }
    let (_store, persistence) = spec_ai_config::persistence::storage::open_project_for_dir(
        &config.database,
        &std::env::current_dir()?,
    )?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", settings.port)).await?;
    let base = format!("http://{}", listener.local_addr()?);
    let authenticate = Arc::new(move |token: &str| {
        tokens
            .iter()
            .find(|(_, value)| value == token)
            .map(|(owner, _)| owner.clone())
            .or_else(|| {
                #[cfg(feature = "api")]
                {
                    auth.as_ref().and_then(|auth| auth.validate_token(token))
                }
                #[cfg(not(feature = "api"))]
                {
                    None
                }
            })
    });
    let executor = Arc::new(AgentExecutor {
        config,
        persistence: persistence.clone(),
    });
    let server = Server::new(settings, persistence, executor, authenticate, &base)?;
    println!("A2A 1.0 JSONRPC server at {base}/a2a");
    axum::serve(listener, server.router()).await?;
    Ok(())
}
