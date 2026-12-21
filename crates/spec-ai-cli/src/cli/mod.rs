//! CLI entry point and orchestration for SpecAI.
//!
//! This module declares the argument parser and dispatches to specialized
//! submodules for spec execution, one-shot mode, the API server, and the REPL.

mod a2a;
mod acp;
mod args;
mod one_shot;
mod repl;
#[cfg(feature = "api")]
mod server;
mod skills;
mod specs;
mod storage;
mod update;

#[cfg(feature = "cloud")]
pub use args::AuthCommands;
pub use args::{
    AcpCommands, Cli, CliEngine, Commands, OneShotOutputFormat, StorageCommands, TuiMode,
};

use anyhow::Result;
use clap::Parser;
use spec_ai_config::config::ApprovalMode;
use spec_ai_core::agent::EngineType;

use self::one_shot::run_one_shot;
use self::repl::run_repl_with_config;
#[cfg(feature = "api")]
use self::server::start_server;
use self::specs::{FAST_MODE, run_specs_command};

#[tokio::main]
pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    let _telemetry_shutdown = crate::telemetry::ShutdownOnDrop;
    let instance_id = uuid::Uuid::new_v4().to_string();
    let tui = cli.instruction.is_none()
        && matches!(cli.command, None | Some(Commands::Resume { .. }))
        && cli.mode == TuiMode::New;
    let telemetry_result = if tui {
        crate::telemetry::init_for_tui(Some(instance_id), cli.config.as_deref())
    } else {
        crate::telemetry::init_with_config(Some(instance_id), cli.config.as_deref())
    };
    if let Err(err) = telemetry_result {
        eprintln!("Warning: OpenTelemetry init failed: {err}");
    }

    let (surface, cmd_label) = if cli.instruction.is_some() {
        ("cli", "oneshot")
    } else {
        match &cli.command {
            Some(Commands::A2a { .. }) => ("a2a_server", "a2a_serve"),
            Some(Commands::Acp {
                command: Some(args::AcpCommands::Login),
                ..
            })
            | Some(Commands::Login) => ("cli", "login"),
            Some(Commands::Acp { .. }) => ("acp_server", "acp_serve"),
            #[cfg(feature = "cloud")]
            Some(Commands::Auth { .. }) => ("cli", "auth"),
            Some(Commands::Run { .. }) => ("cli", "run"),
            Some(Commands::Server { .. }) => ("api_server", "api_serve"),
            Some(Commands::Experiment { .. }) => ("cli", "experiment"),
            Some(Commands::Storage { .. }) => ("cli", "storage"),
            Some(Commands::InstallSkills { .. }) => ("cli", "install_skills"),
            Some(Commands::Update { .. }) => ("cli", "update"),
            Some(Commands::Resume { .. }) => (if tui { "tui" } else { "cli" }, "resume"),
            None => (
                if tui { "tui" } else { "cli" },
                if tui { "tui" } else { "repl" },
            ),
        }
    };
    anon_telemetry::track_compliance(
        env!("CARGO_PKG_VERSION"),
        "runtime_start",
        anon_telemetry::ComplianceContext::new(surface, cmd_label, anon_telemetry::LICENSE_AGPL),
    );

    let engine = cli.engine.map(EngineType::from);
    // Apply fast mode flag globally for spec discovery
    FAST_MODE
        .get_or_init(|| std::sync::atomic::AtomicBool::new(cli.fast))
        .store(cli.fast, std::sync::atomic::Ordering::Relaxed);
    let approval_override = if cli.auto {
        Some(ApprovalMode::Auto)
    } else if cli.dangerously_allow_all {
        Some(ApprovalMode::AllowAll)
    } else {
        None
    };
    // CLI11: security posture change per invocation (mode label only).
    if let Some(mode) = &approval_override {
        spec_ai_otel::instrument::record_counter(
            "cli.approval.override",
            1,
            &[spec_ai_otel::KeyValue::new("mode", format!("{:?}", mode))],
        );
    }

    if let Some(instruction) = cli.instruction {
        let exit_code = run_one_shot(
            cli.config,
            instruction,
            cli.output_format,
            approval_override,
            engine,
            cli.atif_path,
        )
        .await?;
        crate::telemetry::flush_before_exit(exit_code);
        std::process::exit(exit_code);
    }

    match cli.command {
        Some(Commands::A2a { .. }) => a2a::serve(cli.config).await,
        Some(Commands::Acp {
            command: Some(args::AcpCommands::Login),
            ..
        })
        | Some(Commands::Login) => acp::login(cli.config),
        #[cfg(feature = "cloud")]
        Some(Commands::Auth { command }) => cloud_auth(command, cli.config).await,
        Some(Commands::Acp { agent, .. }) => {
            acp::serve(cli.config, agent, engine, approval_override).await
        },
        Some(Commands::Run { specs }) => {
            let exit_code = run_specs_command(cli.config, specs, engine, approval_override).await?;
            crate::telemetry::flush_before_exit(exit_code);
            std::process::exit(exit_code);
        },
        #[cfg(feature = "api")]
        Some(Commands::Server { port, host, join }) => {
            start_server(cli.config, host, port, join).await?;
            Ok(())
        },
        #[cfg(not(feature = "api"))]
        Some(Commands::Server { .. }) => {
            eprintln!("Error: Server functionality requires the 'api' feature");
            eprintln!("Please rebuild with: cargo build --features api");
            crate::telemetry::flush_before_exit(1);
            std::process::exit(1);
        },
        Some(Commands::Experiment { command }) => {
            crate::experiments::handle_experiment_command(command).await?;
            Ok(())
        },
        Some(Commands::Storage { command }) => {
            let exit_code = storage::run_storage_command(cli.config, command)?;
            std::process::exit(exit_code);
        },
        Some(Commands::InstallSkills {
            global,
            project,
            force,
        }) => skills::run_install_skills(global, project, force),
        Some(Commands::Update {
            check,
            version,
            yes,
        }) => update::run_update(check, version, yes).await,
        Some(Commands::Resume { session_id }) => {
            spec_ai_core::persistence::sessions::validate_session_id(&session_id)?;
            run_interactive(
                cli.config,
                cli.mode,
                engine,
                approval_override,
                Some(session_id),
            )
            .await
        },
        None => run_interactive(cli.config, cli.mode, engine, approval_override, None).await,
    }
}

async fn run_interactive(
    config: Option<std::path::PathBuf>,
    mode: TuiMode,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
    resume: Option<String>,
) -> Result<()> {
    match mode {
        TuiMode::New => {
            spec_ai_tui_app::run_tui_with_options(config, engine, approval_override, resume).await
        },
        TuiMode::Legacy => run_repl_with_config(config, engine, approval_override, resume).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn parses_one_shot_instruction() {
        let cli = Cli::try_parse_from(["spec-ai", "hello"]).unwrap();
        assert_eq!(cli.instruction.as_deref(), Some("hello"));
        assert_eq!(cli.output_format, OneShotOutputFormat::Harmony);
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_one_shot_output_format_json() {
        let cli = Cli::try_parse_from(["spec-ai", "--output-format", "json", "hello"]).unwrap();
        assert_eq!(cli.instruction.as_deref(), Some("hello"));
        assert_eq!(cli.output_format, OneShotOutputFormat::Json);
    }

    #[test]
    fn parses_neocortex_engine_override() {
        let cli = Cli::try_parse_from(["spec-ai", "--engine", "neocortex", "hello"]).unwrap();
        assert_eq!(cli.engine, Some(CliEngine::Neocortex));
        assert_eq!(EngineType::from(cli.engine.unwrap()), EngineType::Neocortex);
    }

    #[test]
    fn engine_defaults_to_profile_selection() {
        let cli = Cli::try_parse_from(["spec-ai", "hello"]).unwrap();
        assert_eq!(cli.engine, None);
    }

    #[test]
    fn approval_flags_conflict() {
        let err = Cli::try_parse_from(["spec-ai", "--auto", "--dangerously-allow-all", "hello"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn existing_run_subcommand_still_parses() {
        let cli = Cli::try_parse_from(["spec-ai", "run", "task.spec"]).unwrap();
        assert!(cli.instruction.is_none());
        assert!(matches!(cli.command, Some(Commands::Run { .. })));
    }

    #[test]
    fn parses_install_skills_local_global_and_project() {
        let local = Cli::try_parse_from(["spec-ai", "install-skills"]).unwrap();
        assert!(matches!(
            local.command,
            Some(Commands::InstallSkills {
                global: false,
                project: None,
                force: false,
            })
        ));

        let global =
            Cli::try_parse_from(["spec-ai", "install-skills", "--global", "--force"]).unwrap();
        assert!(matches!(
            global.command,
            Some(Commands::InstallSkills {
                global: true,
                project: None,
                force: true,
            })
        ));

        let proj =
            Cli::try_parse_from(["spec-ai", "install-skills", "--project", "/tmp/repo"]).unwrap();
        assert!(matches!(
            proj.command,
            Some(Commands::InstallSkills {
                global: false,
                project: Some(_),
                force: false,
            })
        ));

        let conflict = Cli::try_parse_from([
            "spec-ai",
            "install-skills",
            "--global",
            "--project",
            "/tmp/repo",
        ])
        .unwrap_err();
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parses_update_subcommand() {
        let default = Cli::try_parse_from(["spec-ai", "update"]).unwrap();
        assert!(matches!(
            default.command,
            Some(Commands::Update {
                check: false,
                version: None,
                yes: false,
            })
        ));

        let check = Cli::try_parse_from(["spec-ai", "update", "--check"]).unwrap();
        assert!(matches!(
            check.command,
            Some(Commands::Update {
                check: true,
                version: None,
                yes: false,
            })
        ));

        let pinned =
            Cli::try_parse_from(["spec-ai", "update", "--version", "0.8.5", "-y"]).unwrap();
        assert!(matches!(
            pinned.command,
            Some(Commands::Update {
                check: false,
                version: Some(_),
                yes: true,
            })
        ));
    }

    #[test]
    fn supports_version_flag() {
        let err = Cli::try_parse_from(["spec-ai", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn existing_server_subcommand_still_parses() {
        let cli = Cli::try_parse_from(["spec-ai", "server", "--port", "3010"]).unwrap();
        assert!(cli.instruction.is_none());
        assert!(matches!(
            cli.command,
            Some(Commands::Server { port: 3010, .. })
        ));
    }

    #[test]
    fn parses_resume_and_storage_reset() {
        let cli = Cli::try_parse_from(["spec-ai", "resume", "0190-abc"]).unwrap();
        assert!(cli.instruction.is_none());
        assert!(matches!(
            cli.command,
            Some(Commands::Resume { ref session_id }) if session_id == "0190-abc"
        ));
        let cli = Cli::try_parse_from(["spec-ai", "--mode", "legacy", "resume", "s1"]).unwrap();
        assert_eq!(cli.mode, TuiMode::Legacy);
        let cli = Cli::try_parse_from(["spec-ai", "storage", "reset", "--yes", "old.db"]).unwrap();
        match cli.command {
            Some(Commands::Storage {
                command: StorageCommands::Reset { yes, paths },
            }) => {
                assert!(yes);
                assert_eq!(paths, vec![std::path::PathBuf::from("old.db")]);
            },
            other => panic!("unexpected {other:?}"),
        }
        let cli = Cli::try_parse_from(["spec-ai", "storage", "reset"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Storage {
                command: StorageCommands::Reset { yes: false, .. }
            })
        ));
    }

    #[test]
    fn parses_acp_subcommand_and_flags() {
        let bare = Cli::try_parse_from(["spec-ai", "acp"]).unwrap();
        assert!(bare.instruction.is_none());
        assert!(matches!(
            bare.command,
            Some(Commands::Acp {
                agent: None,
                command: None,
            })
        ));

        let with_serve = Cli::try_parse_from([
            "spec-ai",
            "acp",
            "--config",
            "/tmp/spec-ai.toml",
            "--agent",
            "coder",
            "serve",
        ])
        .unwrap();
        assert_eq!(
            with_serve.config,
            Some(std::path::PathBuf::from("/tmp/spec-ai.toml"))
        );
        assert!(matches!(
            with_serve.command,
            Some(Commands::Acp {
                agent: Some(ref name),
                command: Some(AcpCommands::Serve),
            }) if name == "coder"
        ));

        let with_auto = Cli::try_parse_from(["spec-ai", "acp", "--auto"]).unwrap();
        assert!(with_auto.auto);
        assert!(matches!(with_auto.command, Some(Commands::Acp { .. })));
    }

    #[test]
    fn clap_debug_assertions_pass() {
        Cli::command().debug_assert();
    }
}

#[cfg(feature = "cloud")]
async fn cloud_auth(command: AuthCommands, config: Option<std::path::PathBuf>) -> Result<()> {
    use spec_ai_core::cloud::{CloudAuthAction, hooks};
    let action = match command {
        AuthCommands::Login => CloudAuthAction::Login,
        AuthCommands::Logout => CloudAuthAction::Logout,
        AuthCommands::Status => CloudAuthAction::Status,
    };
    let hooks = hooks().ok_or_else(|| {
        anyhow::anyhow!(
            "this build has no hosted-cloud support (the cloud extension is not linked)"
        )
    })?;
    (hooks.run_auth)(action, config).await
}
