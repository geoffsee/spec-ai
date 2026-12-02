use anyhow::Result;
use std::path::PathBuf;

use spec_ai_core::agent::EngineType;
use spec_ai_core::cli::CliState;
use spec_ai_core::config::ApprovalMode;
use tracing::Instrument;

pub async fn run_repl_with_config(
    config: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
) -> Result<()> {
    // CLI05: interactive session boot span.
    let started = std::time::Instant::now();
    let span = tracing::info_span!("cli.repl", mode = "repl");
    let result = run_repl_with_config_inner(config, engine, approval_override)
        .instrument(span)
        .await;
    spec_ai_otel::instrument::record_histogram(
        "cli.repl",
        started.elapsed().as_secs_f64() * 1000.0,
        &[spec_ai_otel::KeyValue::new(
            "outcome",
            if result.is_ok() { "success" } else { "error" },
        )],
    );
    result
}

async fn run_repl_with_config_inner(
    config: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
) -> Result<()> {
    let mut cli_state = match CliState::initialize_with_path_and_engine(config, engine) {
        Ok(cli) => cli,
        Err(e) => {
            let error_chain = format!("{:#}", e);
            if error_chain.contains("Could not set lock")
                || error_chain.contains("Conflicting lock")
            {
                eprintln!("Error: Another instance of spec-ai is already running.");
                eprintln!();
                eprintln!("Only one instance can access the database at a time.");
                eprintln!("Please close the other instance or wait for it to finish.");
                eprintln!();
                eprintln!("To run multiple instances, configure a different database path");
                eprintln!("in your config file: [database] path = \"~/.spec-ai/other.db\"");
                std::process::exit(1);
            }
            return Err(e);
        },
    };

    cli_state.set_approval_override(approval_override);

    // Load MCP tools if configured
    // CLI14: one-shot MCP load can abort the run on failure.
    let mcp_started = std::time::Instant::now();
    let mcp_result = cli_state.agent.load_mcp(&cli_state.config.mcp).await;
    spec_ai_otel::instrument::record_counter(
        "cli.mcp.load",
        1,
        &[spec_ai_otel::KeyValue::new(
            "outcome",
            if mcp_result.is_ok() {
                "success"
            } else {
                "error"
            },
        )],
    );
    spec_ai_otel::instrument::record_histogram(
        "cli.mcp.load",
        mcp_started.elapsed().as_secs_f64() * 1000.0,
        &[spec_ai_otel::KeyValue::new(
            "outcome",
            if mcp_result.is_ok() {
                "success"
            } else {
                "error"
            },
        )],
    );
    mcp_result?;

    cli_state.run_repl().await
}
