use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use spec_ai_acp::{AcpServer, AcpServerOptions};
use spec_ai_config::config::{AppConfig, ApprovalMode};
use spec_ai_core::agent::EngineType;

const DEFAULT_CONFIG_FILENAME: &str = "spec-ai.config.toml";

fn resolve_login_config_path_in(
    explicit: Option<PathBuf>,
    cwd: &Path,
    home_dir: Option<&Path>,
    env_config_path: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    let local = cwd.join(DEFAULT_CONFIG_FILENAME);
    if local.is_file() {
        return Ok(local);
    }
    let home_config = home_dir.map(|home| home.join(".spec-ai").join(DEFAULT_CONFIG_FILENAME));
    if let Some(ref home) = home_config
        && home.is_file()
    {
        return Ok(home.clone());
    }
    if let Some(env_path) = env_config_path
        && env_path.is_file()
    {
        return Ok(env_path.to_path_buf());
    }
    home_config.ok_or_else(|| anyhow!("Could not determine home directory for spec-ai config"))
}

fn resolve_login_config_path(config_path: Option<PathBuf>) -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let env_config = std::env::var("CONFIG_PATH").ok().map(PathBuf::from);
    resolve_login_config_path_in(
        config_path,
        Path::new(""),
        home.as_deref(),
        env_config.as_deref(),
    )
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
    if reader.read_line(&mut line)? == 0 {
        return Err(anyhow!("Unexpected end of input while reading {label}"));
    }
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
    let target = resolve_login_config_path(config_path)?;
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
        let default_base = config
            .model
            .base_url
            .as_deref()
            .filter(|_| provider == config.model.provider)
            .unwrap_or("default");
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
    } else if provider == config.model.provider {
        config.model.base_url.clone()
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

    let config = if let Some(ref path) = config_path {
        AppConfig::load_from_file(path)?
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
        config_path,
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

    #[test]
    fn login_config_path_resolution_matches_app_config_load_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let home = dir.path().join("home");
        let env_cfg = dir.path().join("env").join("custom.toml");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(home.join(".spec-ai")).unwrap();
        std::fs::create_dir_all(env_cfg.parent().unwrap()).unwrap();

        let expected_home = home.join(".spec-ai").join(DEFAULT_CONFIG_FILENAME);
        let expected_local = cwd.join(DEFAULT_CONFIG_FILENAME);

        // 1. When no config exists anywhere, falls back to ~/.spec-ai/spec-ai.config.toml.
        let resolved =
            resolve_login_config_path_in(None, &cwd, Some(&home), Some(&env_cfg)).unwrap();
        assert_eq!(resolved, expected_home);

        // 2. When only CONFIG_PATH exists on disk, updates CONFIG_PATH.
        std::fs::write(&env_cfg, "[model]\nprovider = \"ollama\"\n").unwrap();
        let resolved =
            resolve_login_config_path_in(None, &cwd, Some(&home), Some(&env_cfg)).unwrap();
        assert_eq!(resolved, env_cfg);

        // 3. Home config (~/.spec-ai/spec-ai.config.toml) takes precedence over CONFIG_PATH.
        std::fs::write(&expected_home, "[model]\nprovider = \"anthropic\"\n").unwrap();
        let resolved =
            resolve_login_config_path_in(None, &cwd, Some(&home), Some(&env_cfg)).unwrap();
        assert_eq!(resolved, expected_home);

        // 4. Project-local ./spec-ai.config.toml in CWD takes precedence over home and CONFIG_PATH.
        std::fs::write(&expected_local, "[model]\nprovider = \"openai\"\n").unwrap();
        let resolved =
            resolve_login_config_path_in(None, &cwd, Some(&home), Some(&env_cfg)).unwrap();
        assert_eq!(resolved, expected_local);

        // 5. Explicit --config <path> always wins even when the file does not exist yet.
        let explicit = dir.path().join("explicit.toml");
        let resolved =
            resolve_login_config_path_in(Some(explicit.clone()), &cwd, Some(&home), Some(&env_cfg))
                .unwrap();
        assert_eq!(resolved, explicit);
    }

    #[test]
    fn login_rejects_eof_on_stdin_without_writing_config() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("fresh.toml");
        let mut empty_reader = Cursor::new(&b""[..]);
        let mut out = Vec::new();

        let err = run_login_with_io(&fresh_path, &mut empty_reader, &mut out).unwrap_err();
        assert!(
            err.to_string().contains("Unexpected end of input"),
            "unexpected error: {err}"
        );
        assert!(!fresh_path.exists());

        // Mid-flow EOF must also abort without overwriting an existing config file.
        let existing_path = dir.path().join("existing.toml");
        let original = "[model]\nprovider = \"anthropic\"\nmodel_name = \"claude-sonnet-4-5\"\n";
        std::fs::write(&existing_path, original).unwrap();

        let mut partial_reader = Cursor::new(&b"openai\n"[..]);
        let mut out = Vec::new();
        let err = run_login_with_io(&existing_path, &mut partial_reader, &mut out).unwrap_err();
        assert!(
            err.to_string()
                .contains("Unexpected end of input while reading Model name"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read_to_string(&existing_path).unwrap(), original);
    }

    #[test]
    fn login_preserves_custom_base_url_for_same_non_openai_provider_and_clears_on_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spec-ai.config.toml");
        std::fs::write(
            &path,
            "[model]\nprovider = \"ollama\"\nmodel_name = \"qwen2.5-coder:7b\"\nbase_url = \"http://192.168.1.50:11434\"\n",
        )
        .unwrap();

        // Re-running login while keeping the same non-OpenAI provider preserves custom base_url.
        let keep_provider_input = b"\nqwen2.5-coder:14b\n\n";
        let mut reader = Cursor::new(&keep_provider_input[..]);
        let mut out = Vec::new();
        run_login_with_io(&path, &mut reader, &mut out).unwrap();

        let preserved = AppConfig::load_from_file(&path).unwrap();
        assert_eq!(preserved.model.provider, "ollama");
        assert_eq!(
            preserved.model.model_name.as_deref(),
            Some("qwen2.5-coder:14b")
        );
        assert_eq!(
            preserved.model.base_url.as_deref(),
            Some("http://192.168.1.50:11434")
        );

        // Switching to a different non-OpenAI provider clears the old provider's base_url.
        let switch_provider_input = b"anthropic\n\nenv:ANTHROPIC_API_KEY\n";
        let mut reader = Cursor::new(&switch_provider_input[..]);
        let mut out = Vec::new();
        run_login_with_io(&path, &mut reader, &mut out).unwrap();

        let switched = AppConfig::load_from_file(&path).unwrap();
        assert_eq!(switched.model.provider, "anthropic");
        assert_eq!(
            switched.model.model_name.as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(
            switched.model.api_key_source.as_deref(),
            Some("env:ANTHROPIC_API_KEY")
        );
        assert_eq!(switched.model.base_url, None);
    }
}
