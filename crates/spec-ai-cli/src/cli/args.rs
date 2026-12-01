use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

use crate::experiments::ExperimentCommands;
use spec_ai_core::agent::EngineType;

#[derive(Debug, Parser)]
#[command(name = "spec-ai")]
#[command(about = "SpecAI - AI agent framework with spec execution", long_about = None)]
pub struct Cli {
    /// Enable fast mode (skip symlink following, limit directory depth)
    #[arg(long = "fast", global = true)]
    pub fast: bool,
    /// Path to config file
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,

    /// Launch mode. Defaults to the new TUI; use `--mode legacy` for the legacy REPL.
    #[arg(
        long = "mode",
        value_enum,
        num_args = 0..=1,
        default_value = "new",
        default_missing_value = "new",
        global = true
    )]
    pub mode: TuiMode,

    /// Override the reasoning engine configured in the active agent profile
    #[arg(long = "engine", value_enum, global = true)]
    pub engine: Option<CliEngine>,

    /// Execute a single instruction and print machine-readable events to stdout
    #[arg(value_name = "INSTRUCTION")]
    pub instruction: Option<String>,

    /// Output format for one-shot execution
    #[arg(
        long = "output-format",
        value_enum,
        default_value = "harmony",
        global = true
    )]
    pub output_format: OneShotOutputFormat,

    /// Let the configured model decide approval for each eligible tool call
    #[arg(long = "auto", conflicts_with = "dangerously_allow_all", global = true)]
    pub auto: bool,

    /// Approve every eligible registered tool call without prompting
    #[arg(long = "dangerously-allow-all", conflicts_with = "auto", global = true)]
    pub dangerously_allow_all: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run one or more spec files
    Run {
        /// Spec files or directories to run. If not provided, uses examples/spec/smoke.spec
        #[arg(value_name = "SPEC_OR_DIR")]
        specs: Vec<PathBuf>,
    },
    /// Start the API server for agent mesh functionality
    Server {
        /// Port to bind the server to
        #[arg(short, long, default_value = "3000")]
        port: u16,
        /// Host address to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Join existing mesh at specified address
        #[arg(long)]
        join: Option<String>,
    },
    /// Run neocortex experiments
    Experiment {
        #[command(subcommand)]
        command: ExperimentCommands,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum TuiMode {
    New,
    Legacy,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum CliEngine {
    Llm,
    Neocortex,
}

impl From<CliEngine> for EngineType {
    fn from(engine: CliEngine) -> Self {
        match engine {
            CliEngine::Llm => EngineType::Llm,
            CliEngine::Neocortex => EngineType::Neocortex,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum OneShotOutputFormat {
    Harmony,
    Json,
}
