use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

use crate::experiments::ExperimentCommands;
use spec_ai_core::agent::EngineType;

#[derive(Debug, Parser)]
#[command(name = "spec-ai", version)]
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

    /// Write an ATIF-v1.6 trajectory JSON file during one-shot execution (or set SPEC_AI_ATIF_PATH)
    #[arg(long = "atif-path", value_name = "PATH", global = true)]
    pub atif_path: Option<PathBuf>,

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
    /// A2A 1.0 JSON-RPC interoperability
    A2a {
        #[command(subcommand)]
        command: A2aCommands,
    },
    /// Start the Agent Client Protocol (ACP) server over stdio
    Acp {
        /// Agent profile to serve (defaults to `default_agent` or active profile)
        #[arg(long, value_name = "AGENT")]
        agent: Option<String>,
        #[command(subcommand)]
        command: Option<AcpCommands>,
    },
    /// Interactively configure provider, model, and API key in ~/.spec-ai/spec-ai.config.toml
    Login,
    /// Sign in to hosted spec-ai cloud (private builds only)
    #[cfg(feature = "cloud")]
    Auth {
        #[command(subcommand)]
        command: AuthCommands,
    },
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
    /// Resume a saved session from any directory
    Resume {
        /// Session ID printed when the session ended (see /session list)
        #[arg(value_name = "SESSION_ID")]
        session_id: String,
    },
    /// Manage spec-ai storage
    Storage {
        #[command(subcommand)]
        command: StorageCommands,
    },
    /// Install bundled spec-ai agent skills into .agents/skills
    InstallSkills {
        /// Install globally into ~/.agents/skills instead of the current project
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Target project directory (installs into <DIR>/.agents/skills; defaults to current directory)
        #[arg(long, value_name = "DIR", conflicts_with = "global")]
        project: Option<PathBuf>,
        /// Overwrite existing SKILL.md files if they differ
        #[arg(long)]
        force: bool,
    },
    /// Check for or install the latest spec-ai release from GitHub
    Update {
        /// Check whether a newer version is available without installing
        #[arg(long)]
        check: bool,
        /// Install a specific release version or tag (e.g. 0.8.5 or v0.8.5)
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// Skip the interactive confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[cfg(feature = "cloud")]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Subcommand)]
pub enum AuthCommands {
    /// Sign in through the browser and configure the hosted provider
    Login,
    /// Remove stored credentials
    Logout,
    /// Show who is signed in
    Status,
}

#[derive(Debug, Subcommand)]
pub enum A2aCommands {
    /// Serve the configured local agent (disabled unless enabled in config)
    Serve,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Subcommand)]
pub enum AcpCommands {
    /// Serve the configured local agent over stdio (default when omitted)
    Serve,
    /// Interactively configure provider, model, and API key for ACP sessions
    Login,
}

#[derive(Debug, Subcommand)]
pub enum StorageCommands {
    /// Delete unused databases from the old single-file storage layout.
    ///
    /// Without --yes this only lists what would be deleted. Files open in
    /// another process and files that are not old spec-ai databases are kept.
    Reset {
        /// Delete the listed databases instead of only showing them
        #[arg(long)]
        yes: bool,
        /// Additional old database files to consider
        #[arg(value_name = "DB_PATH")]
        paths: Vec<PathBuf>,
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
