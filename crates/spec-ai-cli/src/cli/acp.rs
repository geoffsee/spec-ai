use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use spec_ai_acp::{AcpServer, AcpServerOptions};
use spec_ai_config::config::{AppConfig, ApprovalMode};
use spec_ai_core::agent::EngineType;

const DEFAULT_CONFIG_FILENAME: &str = "spec-ai.config.toml";

fn default_user_config_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("Could not determine home directory for spec-ai config"))?;
    Ok(home.join(".spec-ai").join(DEFAULT_CONFIG_FILENAME))
}

fn default_model_for_provider(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "claude-sonnet-4-5",
        "ollama" => "qwen2.5-coder:14b",
        "lmstudio" => "local-model",
        "mlx" => "mlx-community/Qwen2.5-Coder-7B-Instruct-4bit",
        _ => "gpt-5.2",
    }
}

fn default_api_key_source_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("env:OPENAI_API_KEY"),
        "anthropic" => Some("env:ANTHROPIC_API_KEY"),
        _ => None,
    }
}

fn prompt_with_default<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    label: &str,
    default: &str,
) -> Result<String> {
    write!(writer, "{label} [{default}]: ")?;
    writer.flush()?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn write_config_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }
    std::fs::write(path, content)
        .with_context(|| format!("Failed to write configuration to {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Interactive terminal setup invoked by `spec-ai login`, `spec-ai acp login`,
/// or an ACP client's terminal authentication flow.
pub fn login(config_path: Option<PathBuf>) -> Result<()> {
    let target = match config_path {
        Some(path) => path,
        None => default_user_config_path()?,
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    run_login_with_io(&target, &mut reader, &mut writer)
}

fn run_login_with_io<R: BufRead, W: Write>(
    target: &Path,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    let mut config = if target.exists() {
        AppConfig::load_from_file(target)?
    } else {
        AppConfig::default()
    };

    writeln!(writer, "SpecAI configuration ({})", target.display())?;
    writeln!(
        writer,
        "Press Enter to keep the bracketed default. Use env:VAR_NAME for API keys."
    )?;

    let current_provider = if config.model.provider.trim().is_empty() {
        "openai"
    } else {
        config.model.provider.as_str()
    };
    let provider = prompt_with_default(
        reader,
        writer,
        "Provider (openai, anthropic, ollama, lmstudio, mlx)",
        current_provider,
    )?
    .to_lowercase();

    let default_model = config
        .model
        .model_name
        .as_deref()
        .filter(|m| provider == config.model.provider && !m.trim().is_empty())
        .unwrap_or_else(|| default_model_for_provider(&provider))
        .to_string();
    let model_name = prompt_with_default(reader, writer, "Model name", &default_model)?;

    let default_key = config
        .model
        .api_key_source
        .as_deref()
        .filter(|_| provider == config.model.provider)
        .or_else(|| default_api_key_source_for_provider(&provider))
        .unwrap_or("none");
    let key_input = prompt_with_default(
        reader,
        writer,
        "API key source (e.g. env:OPENAI_API_KEY, or 'none')",
        default_key,
    )?;
    let api_key_source = if key_input.eq_ignore_ascii_case("none") || key_input.is_empty() {
        None
    } else {
        Some(key_input)
    };

    let base_url = if provider == "openai" {
        let default_base = config.model.base_url.as_deref().unwrap_or("default");
        let base_input = prompt_with_default(
            reader,
            writer,
            "Custom OpenAI-compatible base URL (or 'default')",
            default_base,
        )?;
        if base_input.eq_ignore_ascii_case("default") || base_input.is_empty() {
            None
        } else {
            Some(base_input)
        }
    } else {
        None
    };

    config.model.provider = provider;
    config.model.model_name = Some(model_name);
    config.model.api_key_source = api_key_source;
    config.model.base_url = base_url;

    let rendered = toml::to_string_pretty(&config)
        .context("Failed to serialize updated SpecAI configuration")?;
    write_config_file(target, &rendered)?;

    writeln!(
        writer,
        "Saved SpecAI configuration to {}. You can now start or return to your ACP session.",
        target.display()
    )?;
    Ok(())
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn login_writes_new_config_file_with_openai_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("spec-ai.config.toml");
        let input = b"openai\ngpt-5.2\nenv:OPENAI_API_KEY\nhttps://example.test/v1\n";
        let mut reader = Cursor::new(&input[..]);
        let mut out = Vec::new();

        run_login_with_io(&path, &mut reader, &mut out).unwrap();

        let loaded = AppConfig::load_from_file(&path).unwrap();
        assert_eq!(loaded.model.provider, "openai");
        assert_eq!(loaded.model.model_name.as_deref(), Some("gpt-5.2"));
        assert_eq!(
            loaded.model.api_key_source.as_deref(),
            Some("env:OPENAI_API_KEY")
        );
        assert_eq!(
            loaded.model.base_url.as_deref(),
            Some("https://example.test/v1")
        );
    }

    #[test]
    fn login_updates_existing_config_for_local_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spec-ai.config.toml");
        let input = b"ollama\nqwen2.5-coder:14b\nnone\n";
        let mut reader = Cursor::new(&input[..]);
        let mut out = Vec::new();

        run_login_with_io(&path, &mut reader, &mut out).unwrap();

        let loaded = AppConfig::load_from_file(&path).unwrap();
        assert_eq!(loaded.model.provider, "ollama");
        assert_eq!(
            loaded.model.model_name.as_deref(),
            Some("qwen2.5-coder:14b")
        );
        assert_eq!(loaded.model.api_key_source, None);
        assert_eq!(loaded.model.base_url, None);
    }
}
