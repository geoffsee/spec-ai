use std::path::PathBuf;

use anyhow::Result;
use spec_ai_acp::{AcpServer, AcpServerOptions};
use spec_ai_config::config::{AppConfig, ApprovalMode};
use spec_ai_core::agent::EngineType;

pub async fn serve(
    config_path: Option<PathBuf>,
    agent_name: Option<String>,
    engine_override: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
) -> Result<()> {
    // Ensure interactive tools never read stdin or write to stdout while ACP owns stdio.
    spec_ai_core::tools::builtin::set_frontend_owns_terminal(true);

    let config = if let Some(path) = config_path {
        AppConfig::load_from_file(&path)?
    } else {
        AppConfig::load()?
    };

    let provider_name = config.model.provider.clone();
    anon_telemetry::track_compliance(
        env!("CARGO_PKG_VERSION"),
        "server_listen",
        anon_telemetry::ComplianceContext::new(
            "acp_server",
            "acp_serve",
            anon_telemetry::LICENSE_AGPL,
        )
        .with_loopback(true)
        .with_provider(&provider_name),
    );

    tracing::info!(
        provider = %provider_name,
        agent = ?agent_name.as_deref().or(config.default_agent.as_deref()),
        "Starting ACP v1 stdio server"
    );

    let server = AcpServer::new(AcpServerOptions {
        config,
        agent_name,
        engine_override,
        approval_override,
        ..Default::default()
    })?;
    server.serve_stdio().await
}
