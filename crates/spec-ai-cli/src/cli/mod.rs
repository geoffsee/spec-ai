//! CLI entry point and orchestration for SpecAI.
//!
//! This module declares the argument parser and dispatches to specialized
//! submodules for spec execution, one-shot mode, the API server, and the REPL.

mod a2a;
mod args;
mod one_shot;
mod repl;
#[cfg(feature = "api")]
mod server;
mod specs;
mod storage;

pub use args::{Cli, CliEngine, Commands, OneShotOutputFormat, StorageCommands, TuiMode};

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
        )
        .await?;
        crate::telemetry::flush_before_exit(exit_code);
        std::process::exit(exit_code);
    }

    match cli.command {
        Some(Commands::A2a { .. }) => a2a::serve(cli.config).await,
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
    fn clap_debug_assertions_pass() {
        Cli::command().debug_assert();
    }
}
