//! CLI module for Epic 4 — minimal REPL and command parser

pub mod formatting;
#[cfg(test)]
mod session_tests;

use anyhow::{Context, Result, anyhow};
use crossterm::event::{Event, EventStream, KeyCode, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures::StreamExt;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::agent::core::MemoryRecallStrategy;
use crate::agent::model::{ProviderKind, TokenUsage};
use crate::agent::{AgentBuilder, AgentEngine, AgentOutput, EngineType};
use crate::agent::{
    TranscriptionProvider, create_transcription_provider, create_transcription_provider_simple,
};
use crate::bootstrap_self::BootstrapSelf;
use crate::config::{AgentProfile, AgentRegistry, AppConfig, ApprovalMode};
use crate::persistence::Persistence;
use crate::persistence::sessions::{SessionRecord, new_session_id, validate_session_id};
use crate::persistence::storage::{
    ProjectStore, StorageError, StorageLayout, locate_session, open_project, resolve_project_root,
    resume_command,
};
use crate::policy::PolicyEngine;
use crate::spec::AgentSpec;
use spec_ai_supervisor::{JobBackend, JobId, ReasonCode};
use std::time::Duration;
use terminal_size::terminal_size;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    A2a(String),
    Help,
    Error(String),
    Usage(String),
    Effort(Option<crate::config::Effort>),
    Compact(Option<String>),
    Fork(Option<String>),
    Export {
        path: PathBuf,
        format: String,
        force: bool,
    },
    CopyLast,
    CopyConversation,
    Plan(Option<String>),
    PlanOff,
    Mcp,
    /// `/mcp tools|prompts|resources|prompt|read ...`
    McpInspect {
        operation: String,
        server: Option<String>,
        name: Option<String>,
        arguments: Vec<(String, String)>,
    },
    McpTrust(String),
    McpUntrust(String),
    Skills,
    Quit,
    ConfigReload,
    ConfigShow,
    PolicyReload,
    SwitchAgent(String),
    ListAgents,
    MemoryShow(Option<usize>),
    SessionNew(Option<String>),
    SessionList,
    SessionSwitch(String),
    /// Resume a saved session; without an id, list resumable sessions.
    Resume(Option<String>),
    /// Revert the latest (or the named) file checkpoint of this session.
    Undo(Option<String>),
    /// List this session's file checkpoints.
    Checkpoints,
    /// Show tracked file changes and repository changes.
    Diff,
    /// Review changes, a path, or a git revision range with a read-only agent run.
    Review(Option<String>),
    Jobs,
    Job(String),
    JobOutput(String),
    CancelJob(String),
    /// Standing goal controls.
    Goal(GoalCommand),
    /// Plan a task graph and run it across configured agents.
    Coordinate {
        objective: String,
        budget: Option<u64>,
        concurrency: Option<usize>,
    },
    // Graph commands
    GraphEnable,
    GraphDisable,
    GraphStatus,
    GraphShow(Option<usize>),
    GraphClear,
    // Sync commands
    SyncList,
    // Audio commands
    ListenStart(Option<u64>), // duration in seconds
    ListenStop,
    ListenStatus,
    Listen(Option<String>, Option<u64>), // Deprecated: kept for backward compatibility
    PasteStart,
    RunSpec(PathBuf),
    SpeechToggle(Option<bool>),
    Init(Option<Vec<String>>),    // optional plugins list
    Refresh(Option<Vec<String>>), // rerun bootstrap with caching
    Provider(Option<String>),
    Model(Option<String>),
    Message(String),
    Empty,
}

/// A `/goal` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCommand {
    Start {
        objective: String,
        budget: Option<u64>,
    },
    Status,
    Pause,
    Resume {
        budget: Option<u64>,
    },
    Clear,
}

const GOAL_USAGE: &str = "Usage: /goal <objective> [--budget <tokens>] | /goal status | /goal pause | /goal resume [--budget <new-total>] | /goal clear";
const COORDINATE_USAGE: &str =
    "Usage: /coordinate <objective> [--budget <tokens>] [--concurrency <n>]";

/// Objective text plus the `--budget` and `--concurrency` flags.
#[derive(Debug, Default, PartialEq, Eq)]
struct GoalArgs {
    objective: String,
    budget: Option<u64>,
    concurrency: Option<usize>,
}

fn parse_goal_args(text: &str, allow_concurrency: bool) -> Option<GoalArgs> {
    let mut args = GoalArgs::default();
    let mut words = Vec::new();
    let mut tokens = text.split_whitespace();
    while let Some(token) = tokens.next() {
        match token {
            "--budget" => args.budget = Some(tokens.next()?.replace('_', "").parse().ok()?),
            "--concurrency" if allow_concurrency => {
                let value: usize = tokens.next()?.parse().ok()?;
                if value == 0 {
                    return None;
                }
                args.concurrency = Some(value);
            },
            flag if flag.starts_with("--") => return None,
            word => words.push(word),
        }
    }
    if args.budget == Some(0) {
        return None;
    }
    let objective = words.join(" ");
    let objective = objective.trim();
    let objective = objective
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(objective);
    args.objective = objective.trim().to_string();
    Some(args)
}

fn parse_goal_command(rest: &str) -> Command {
    let mut words = rest.split_whitespace();
    let first = words.next().map(str::to_lowercase);
    let tail: Vec<&str> = words.collect();
    let only = tail.is_empty();
    match first.as_deref() {
        None => Command::Goal(GoalCommand::Status),
        Some("status") if only => Command::Goal(GoalCommand::Status),
        Some("pause") if only => Command::Goal(GoalCommand::Pause),
        Some("clear") if only => Command::Goal(GoalCommand::Clear),
        Some("resume") => match parse_goal_args(&tail.join(" "), false) {
            Some(args) if args.objective.is_empty() => Command::Goal(GoalCommand::Resume {
                budget: args.budget,
            }),
            _ => Command::Error(GOAL_USAGE.into()),
        },
        Some(_) => match parse_goal_args(rest, false) {
            Some(args) if !args.objective.is_empty() => Command::Goal(GoalCommand::Start {
                objective: args.objective,
                budget: args.budget,
            }),
            _ => Command::Error(GOAL_USAGE.into()),
        },
    }
}

fn parse_coordinate_command(rest: &str) -> Command {
    match parse_goal_args(rest, true) {
        Some(args) if !args.objective.is_empty() => Command::Coordinate {
            objective: args.objective,
            budget: args.budget,
            concurrency: args.concurrency,
        },
        _ => Command::Error(COORDINATE_USAGE.into()),
    }
}
const MCP_USAGE: &str = "Usage: /mcp [tools|prompts|resources [server]] | /mcp prompt <server> <name> [key=value...] | /mcp read <server> <uri> | /mcp trust|untrust <name>";

pub fn parse_command(input: &str) -> Command {
    let line = input.trim();
    if line.is_empty() {
        return Command::Empty;
    }

    if let Some(rest) = line.strip_prefix('/') {
        let mut parts = rest.split_whitespace();
        let cmd = parts.next().unwrap_or("").to_lowercase();
        match cmd.as_str() {
            "help" | "h" | "?" => Command::Help,
            "usage" => {
                let scope = parts.next().unwrap_or("session");
                if !matches!(scope, "session" | "project" | "all") || parts.next().is_some() {
                    Command::Error("Usage: /usage [session|project|all]".into())
                } else {
                    Command::Usage(scope.into())
                }
            },
            "effort" => match (parts.next(), parts.next()) {
                (None, None) => Command::Effort(None),
                (Some(value), None) => crate::config::Effort::parse(value)
                    .map(|e| Command::Effort(Some(e)))
                    .unwrap_or_else(|| {
                        Command::Error(
                            "Usage: /effort low|medium|high|xhigh (bare shows current effort)"
                                .into(),
                        )
                    }),
                _ => Command::Error("Usage: /effort low|medium|high|xhigh".into()),
            },
            "compact" => {
                let text = parts.collect::<Vec<_>>().join(" ");
                Command::Compact((!text.is_empty()).then_some(text))
            },
            "fork" => {
                let name = parts.collect::<Vec<_>>().join(" ");
                Command::Fork((!name.is_empty()).then_some(name))
            },
            "copy" | "copy-last" => Command::CopyLast,
            "copy-convo" => Command::CopyConversation,
            "export" => {
                let args = parts.collect::<Vec<_>>();
                let mut path = Vec::new();
                let mut format = "markdown";
                let mut force = false;
                let mut valid = true;
                let mut i = 0;
                while i < args.len() {
                    match args[i] {
                        "--force" => force = true,
                        "--format" => {
                            i += 1;
                            format = args.get(i).copied().unwrap_or("");
                            valid &= matches!(format, "markdown" | "json");
                        },
                        arg if arg.starts_with("--") => valid = false,
                        arg => path.push(arg),
                    }
                    i += 1;
                }
                if !valid || path.is_empty() {
                    Command::Error(
                        "Usage: /export <path> [--format markdown|json] [--force]".into(),
                    )
                } else {
                    Command::Export {
                        path: PathBuf::from(path.join(" ")),
                        format: format.into(),
                        force,
                    }
                }
            },
            "plan" => {
                let objective = parts.collect::<Vec<_>>().join(" ");
                if objective == "off" {
                    Command::PlanOff
                } else {
                    Command::Plan((!objective.is_empty()).then_some(objective))
                }
            },
            "mcp" => {
                let args: Vec<&str> = parts.collect();
                match args.as_slice() {
                    [] => Command::Mcp,
                    ["trust", name] => Command::McpTrust((*name).into()),
                    ["untrust", name] => Command::McpUntrust((*name).into()),
                    [op @ ("tools" | "prompts" | "resources")] => Command::McpInspect {
                        operation: (*op).into(),
                        server: None,
                        name: None,
                        arguments: Vec::new(),
                    },
                    [op @ ("tools" | "prompts" | "resources"), server] => Command::McpInspect {
                        operation: (*op).into(),
                        server: Some((*server).into()),
                        name: None,
                        arguments: Vec::new(),
                    },
                    ["read", server, uri] => Command::McpInspect {
                        operation: "read".into(),
                        server: Some((*server).into()),
                        name: Some((*uri).into()),
                        arguments: Vec::new(),
                    },
                    ["prompt", server, name, rest @ ..] => {
                        let arguments: Option<Vec<(String, String)>> = rest
                            .iter()
                            .map(|arg| {
                                arg.split_once('=')
                                    .map(|(k, v)| (k.to_string(), v.to_string()))
                            })
                            .collect();
                        match arguments {
                            Some(arguments) => Command::McpInspect {
                                operation: "prompt".into(),
                                server: Some((*server).into()),
                                name: Some((*name).into()),
                                arguments,
                            },
                            None => Command::Error(MCP_USAGE.into()),
                        }
                    },
                    _ => Command::Error(MCP_USAGE.into()),
                }
            },
            "skills" => Command::Skills,
            "quit" | "q" | "exit" => Command::Quit,
            "config" => match parts.next() {
                Some("reload") => Command::ConfigReload,
                Some("show") => Command::ConfigShow,
                _ => Command::Help,
            },
            "policy" => match parts.next() {
                Some("reload") => Command::PolicyReload,
                _ => Command::Help,
            },
            "agents" | "list" => Command::ListAgents,
            "goal" => parse_goal_command(
                rest.split_once(char::is_whitespace)
                    .map_or("", |(_, rest)| rest),
            ),
            "coordinate" => parse_coordinate_command(
                rest.split_once(char::is_whitespace)
                    .map_or("", |(_, rest)| rest),
            ),
            "jobs" => Command::Jobs,
            "job" => parts
                .next()
                .map(|s| Command::Job(s.into()))
                .unwrap_or(Command::Help),
            "job-output" => parts
                .next()
                .map(|s| Command::JobOutput(s.into()))
                .unwrap_or(Command::Help),
            "cancel-job" => parts
                .next()
                .map(|s| Command::CancelJob(s.into()))
                .unwrap_or(Command::Help),
            "switch" => {
                let name = parts.next().unwrap_or("").to_string();
                if name.is_empty() {
                    Command::Help
                } else {
                    Command::SwitchAgent(name)
                }
            },
            "memory" => match parts.next() {
                Some("show") => {
                    let n = parts.next().and_then(|s| s.parse::<usize>().ok());
                    Command::MemoryShow(n)
                },
                _ => Command::Help,
            },
            "session" => match parts.next() {
                Some("new") => {
                    let id = parts.next().map(|s| s.to_string());
                    Command::SessionNew(id)
                },
                Some("list") => Command::SessionList,
                Some("switch") => {
                    let id = parts.next().unwrap_or("").to_string();
                    if id.is_empty() {
                        Command::Help
                    } else {
                        Command::SessionSwitch(id)
                    }
                },
                _ => Command::Help,
            },
            "resume" => Command::Resume(parts.next().map(str::to_string)),
            "undo" => match parts.next() {
                Some("list") => Command::Checkpoints,
                selector => Command::Undo(selector.map(str::to_string)),
            },
            "checkpoints" => Command::Checkpoints,
            "diff" => Command::Diff,
            "review" => {
                let target = parts.collect::<Vec<_>>().join(" ");
                Command::Review((!target.is_empty()).then_some(target))
            },
            "a2a" => Command::A2a(parts.collect::<Vec<_>>().join(" ")),
            "graph" => match parts.next() {
                Some("enable") => Command::GraphEnable,
                Some("disable") => Command::GraphDisable,
                Some("status") => Command::GraphStatus,
                Some("show") => {
                    let n = parts.next().and_then(|s| s.parse::<usize>().ok());
                    Command::GraphShow(n)
                },
                Some("clear") => Command::GraphClear,
                _ => Command::Help,
            },
            "sync" => match parts.next() {
                Some("list") | None => Command::SyncList,
                _ => Command::Help,
            },
            "listen" => {
                match parts.next() {
                    Some("stop") => Command::ListenStop,
                    Some("status") => Command::ListenStatus,
                    Some("start") => {
                        let duration = parts.next().and_then(|s| s.parse::<u64>().ok());
                        Command::ListenStart(duration)
                    },
                    Some(duration_str) => {
                        // If it's a number, treat it as duration for backward compatibility
                        let duration = duration_str.parse::<u64>().ok();
                        Command::ListenStart(duration)
                    },
                    None => Command::ListenStart(None),
                }
            },
            "paste" => Command::PasteStart,
            "init" => {
                let plugins = if let Some(arg) = parts.next() {
                    if arg.starts_with("--plugins=") {
                        Some(
                            arg.strip_prefix("--plugins=")
                                .unwrap_or("")
                                .split(',')
                                .map(|p| p.trim().to_string())
                                .collect(),
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
                Command::Init(plugins)
            },
            "refresh" => {
                let plugins = if let Some(arg) = parts.next() {
                    if arg.starts_with("--plugins=") {
                        Some(
                            arg.strip_prefix("--plugins=")
                                .unwrap_or("")
                                .split(',')
                                .map(|p| p.trim().to_string())
                                .collect(),
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
                Command::Refresh(plugins)
            },
            "provider" => Command::Provider(parts.next().map(str::to_string)),
            "model" => Command::Model(parts.next().map(str::to_string)),
            "spec" => {
                let args: Vec<&str> = parts.collect();
                if args.is_empty() {
                    Command::Help
                } else {
                    let (path_parts, _explicit_run) = if args[0].eq_ignore_ascii_case("run") {
                        (args[1..].to_vec(), true)
                    } else {
                        (args, false)
                    };
                    if path_parts.is_empty() {
                        Command::Help
                    } else {
                        let path = path_parts.join(" ");
                        Command::RunSpec(PathBuf::from(path))
                    }
                }
            },
            "speak" | "voice" => match parts.next() {
                Some("on") => Command::SpeechToggle(Some(true)),
                Some("off") => Command::SpeechToggle(Some(false)),
                Some("toggle") | None => Command::SpeechToggle(None),
                _ => Command::Help,
            },
            _ => Command::Help,
        }
    } else {
        Command::Message(line.to_string())
    }
}

/// Status line shown while a command runs.
pub fn command_status(command: &Command) -> String {
    match command {
        Command::Error(_) => "Status: invalid command".into(),
        Command::Usage(_) => "Status: reading model usage".into(),
        Command::Effort(_) => "Status: reasoning effort".into(),
        Command::Compact(_) => "Status: compacting context".into(),
        Command::Fork(_) => "Status: forking session".into(),
        Command::Export { .. } => "Status: exporting session".into(),
        Command::CopyLast | Command::CopyConversation => "Status: copying to clipboard".into(),
        Command::Plan(_) => "Status: entering read-only plan mode".into(),
        Command::PlanOff => "Status: leaving plan mode".into(),
        Command::Mcp
        | Command::McpInspect { .. }
        | Command::McpTrust(_)
        | Command::McpUntrust(_) => "Status: inspecting MCP servers".into(),
        Command::Skills => "Status: listing skills".into(),
        Command::Empty => "Status: awaiting input".to_string(),
        Command::Help => "Status: showing help".to_string(),
        Command::Quit => "Status: exiting".to_string(),
        Command::ConfigReload => "Status: reloading configuration".to_string(),
        Command::ConfigShow => "Status: displaying configuration".to_string(),
        Command::PolicyReload => "Status: reloading policies".to_string(),
        Command::SwitchAgent(name) => {
            format!("Status: switching to agent '{}'", name)
        },
        Command::ListAgents => "Status: listing agents".to_string(),
        Command::MemoryShow(Some(limit)) => {
            format!("Status: showing last {} messages", limit)
        },
        Command::MemoryShow(None) => "Status: showing recent messages".to_string(),
        Command::SessionNew(Some(id)) => {
            format!("Status: starting session '{}'", id)
        },
        Command::SessionNew(None) => "Status: starting new session".to_string(),
        Command::SessionList | Command::Resume(None) => "Status: listing sessions".to_string(),
        Command::SessionSwitch(id) | Command::Resume(Some(id)) => {
            format!("Status: switching to session '{}'", id)
        },
        Command::GraphEnable => "Status: showing graph enable instructions".to_string(),
        Command::GraphDisable => "Status: showing graph disable instructions".to_string(),
        Command::GraphStatus => "Status: showing graph status".to_string(),
        Command::GraphShow(Some(limit)) => {
            format!("Status: inspecting graph (limit {})", limit)
        },
        Command::GraphShow(None) => "Status: inspecting graph".to_string(),
        Command::GraphClear => "Status: clearing session graph".to_string(),
        Command::SyncList => "Status: listing sync-enabled graphs".to_string(),
        Command::Init(_) => "Status: bootstrapping repository graph".to_string(),
        Command::ListenStart(duration) => {
            let mut status = "Status: starting background transcription".to_string();
            if let Some(d) = duration {
                status.push_str(&format!(" for {} seconds", d));
            }
            status
        },
        Command::ListenStop => "Status: stopping transcription".to_string(),
        Command::ListenStatus => "Status: checking transcription status".to_string(),
        Command::Listen(scenario, duration) => {
            let mut status = "Status: starting audio transcription".to_string();
            if let Some(s) = scenario {
                status.push_str(&format!(" (scenario: {})", s));
            }
            if let Some(d) = duration {
                status.push_str(&format!(" for {} seconds", d));
            }
            status
        },
        Command::RunSpec(path) => {
            format!("Status: executing spec '{}'", path.display())
        },
        Command::PasteStart => {
            "Status: entering paste mode (end with /end on its own line)".to_string()
        },
        Command::Provider(Some(provider)) => {
            format!("Status: switching model provider to '{}'", provider)
        },
        Command::Provider(None) => "Status: current model provider".to_string(),
        Command::Model(Some(model)) => format!("Status: switching model to '{}'", model),
        Command::Model(None) => "Status: current model".to_string(),
        Command::SpeechToggle(Some(true)) => "Status: enabling speech playback".to_string(),
        Command::SpeechToggle(Some(false)) => "Status: disabling speech playback".to_string(),
        Command::SpeechToggle(None) => "Status: toggling speech playback".to_string(),
        Command::Message(_) => "Status: running agent step".to_string(),
        Command::Refresh(_) => "Status: refreshing internal knowledge graph".to_string(),
        Command::Undo(Some(selector)) => format!("Status: undoing checkpoint {selector}"),
        Command::Undo(None) => "Status: undoing the latest file checkpoint".to_string(),
        Command::Checkpoints => "Status: listing file checkpoints".to_string(),
        Command::Diff => "Status: collecting file changes".to_string(),
        Command::Review(Some(target)) => format!("Status: reviewing {target} (read-only)"),
        Command::Review(None) => "Status: reviewing current changes (read-only)".to_string(),
        Command::Jobs => "Status: listing jobs".to_string(),
        Command::Job(id) => format!("Status: inspecting job {id}"),
        Command::JobOutput(id) => format!("Status: reading output of job {id}"),
        Command::CancelJob(id) => format!("Status: cancelling job {id}"),
        Command::Goal(GoalCommand::Start { .. }) => "Status: starting a standing goal".into(),
        Command::Goal(GoalCommand::Status) => "Status: reading goal status".into(),
        Command::Goal(GoalCommand::Pause) => "Status: pausing the goal".into(),
        Command::Goal(GoalCommand::Resume { .. }) => "Status: resuming the goal".into(),
        Command::Goal(GoalCommand::Clear) => "Status: clearing the goal".into(),
        Command::Coordinate { .. } => "Status: planning coordinated work".into(),
        Command::A2a(_) => "Status: A2A interoperability".into(),
    }
}

/// Tools available to the agent run behind `/review`; none can modify files.
const REVIEW_TOOLS: &[&str] = &["file_read", "file_extract", "grep", "rg", "search"];

/// User-facing explanation of a startup failure, with storage conflicts
/// described in terms of projects and sessions.
pub fn describe_startup_error(err: &anyhow::Error) -> String {
    if let Some(storage) = err.chain().find_map(|e| e.downcast_ref::<StorageError>()) {
        return storage.to_string();
    }
    let chain = format!("{err:#}");
    if crate::persistence::storage::is_duckdb_lock_error(&chain) {
        return format!(
            "Another spec-ai process is using this project's database. Close it, or run spec-ai from a different project directory.\n\nDetails: {chain}"
        );
    }
    chain
}

/// Whether startup failed because another process holds the storage.
pub fn is_storage_conflict(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        matches!(
            e.downcast_ref::<StorageError>(),
            Some(StorageError::ProjectInUse { .. } | StorageError::CatalogBusy { .. })
        )
    }) || crate::persistence::storage::is_duckdb_lock_error(&format!("{err:#}"))
}

/// Title for a session derived from its first user message.
fn session_title(text: &str) -> Option<String> {
    const MAX_CHARS: usize = 60;
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut title: String = line.chars().take(MAX_CHARS).collect();
    if line.chars().count() > MAX_CHARS {
        title.push('…');
    }
    Some(title)
}

/// What the user needs to know after a session is restored.
fn resume_notice(
    persistence: &Persistence,
    jobs: &crate::jobs::JobRuntime,
    record: &SessionRecord,
) -> Result<String> {
    let record = persistence
        .get_session(&record.session_id)?
        .unwrap_or_else(|| record.clone());
    let mut notice = format!(
        "Resumed session {} ({} message(s){}).",
        record.session_id,
        record.message_count,
        record
            .title
            .as_deref()
            .map(|t| format!(", \"{t}\""))
            .unwrap_or_default()
    );
    let interrupted = jobs
        .backend
        .list(&record.session_id)
        .iter()
        .filter(|j| j.state == spec_ai_supervisor::JobState::Interrupted)
        .count();
    if interrupted > 0 {
        notice.push_str(&format!(
            "\n{interrupted} background job(s) were interrupted when the previous process ended. They were not restarted; use /jobs to inspect them."
        ));
    }
    if let Some(goal) = crate::goals::restore_after_restart(persistence, &record.session_id)? {
        notice.push('\n');
        notice.push_str(&goal);
    }
    Ok(notice)
}

/// Transcription task handle for background listening
struct TranscriptionTask {
    handle: std::thread::JoinHandle<()>,
    stop_tx: mpsc::UnboundedSender<()>,
    started_at: std::time::SystemTime,
    duration_secs: Option<u64>,
    chunks_rx: mpsc::UnboundedReceiver<String>,
}

pub struct CliState {
    pub jobs: Arc<crate::jobs::JobRuntime>,
    pub config: AppConfig,
    pub persistence: Persistence,
    pub registry: AgentRegistry,
    pub agent: Box<dyn AgentEngine>,
    pub transcription_provider: Arc<dyn TranscriptionProvider>,
    pub reasoning_messages: Vec<String>,
    pub last_token_usage: Option<crate::agent::model::TokenUsage>,
    pub status_message: String,
    pub plan_mode_active: bool,
    speech_enabled: Arc<AtomicBool>,
    /// Shared speech playback and owned local voice service.
    pub speech: Arc<crate::speech::SpeechController>,
    paste_mode: bool,
    paste_buffer: String,
    init_allowed: bool,
    transcription_task: Option<TranscriptionTask>,
    engine_override: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
    /// The project database this process owns, plus its catalog handle.
    pub storage: Arc<ProjectStore>,
    config_path: Option<PathBuf>,
    startup_notice: Option<String>,
    exit_recorded: bool,
    /// Controller of the session's standing goal, if one is running.
    pub goals: crate::goals::GoalManager,
    /// Where goal approvals go; frontends with their own approval UI set it.
    pub goal_approval_sender:
        Option<mpsc::UnboundedSender<crate::agent::output::ToolApprovalRequest>>,
}

/// How an interactive process picks its project and session.
#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    /// Session to resume. Its project is found through the session catalog.
    pub resume: Option<String>,
    /// Directory used to resolve the project; defaults to the current directory.
    pub project_dir: Option<PathBuf>,
    /// Config file used to start, repeated in the printed resume command.
    pub config_path: Option<PathBuf>,
}

impl CliState {
    /// Initialize from loaded config (AppConfig::load)
    pub fn initialize() -> Result<Self> {
        let config = AppConfig::load()?;
        Self::new_with_config(config)
    }

    /// Initialize from a specific config file path
    pub fn initialize_with_path(path: Option<PathBuf>) -> Result<Self> {
        Self::initialize_with_path_and_engine(path, None)
    }

    /// Initialize from a config file with an optional CLI engine override.
    pub fn initialize_with_path_and_engine(
        path: Option<PathBuf>,
        engine_override: Option<EngineType>,
    ) -> Result<Self> {
        Self::initialize_with_options(
            path.clone(),
            engine_override,
            StartOptions {
                config_path: path,
                ..StartOptions::default()
            },
        )
    }

    /// Initialize from a config file with explicit project and session choices.
    pub fn initialize_with_options(
        path: Option<PathBuf>,
        engine_override: Option<EngineType>,
        options: StartOptions,
    ) -> Result<Self> {
        // CORECLI02: REPL cold start (config load + agent build + DB open).
        let started = std::time::Instant::now();
        let result = Self::initialize_with_path_and_engine_inner(path, engine_override, options);
        spec_ai_otel::instrument::record_histogram(
            "core.cli.state.init",
            started.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if result.is_ok() { "success" } else { "error" },
            )],
        );
        result
    }

    fn initialize_with_path_and_engine_inner(
        path: Option<PathBuf>,
        engine_override: Option<EngineType>,
        options: StartOptions,
    ) -> Result<Self> {
        let config = if let Some(config_path) = path {
            AppConfig::load_from_file(&config_path)?
        } else {
            AppConfig::load()?
        };
        Self::open(config, engine_override, options)
    }

    /// Create a CLI state from a provided config
    pub fn new_with_config(config: AppConfig) -> Result<Self> {
        Self::new_with_config_and_engine(config, None)
    }

    /// Create a CLI state with an optional CLI engine override.
    pub fn new_with_config_and_engine(
        config: AppConfig,
        engine_override: Option<EngineType>,
    ) -> Result<Self> {
        Self::open(config, engine_override, StartOptions::default())
    }

    /// Open the project database for this process and start or resume a session.
    pub fn open(
        config: AppConfig,
        engine_override: Option<EngineType>,
        options: StartOptions,
    ) -> Result<Self> {
        let layout = StorageLayout::from_config(&config.database)?;
        let resumed = match &options.resume {
            Some(id) => Some(locate_session(&layout, id)?),
            None => None,
        };
        let root = match (&resumed, &options.project_dir) {
            (Some(found), _) => found.project.root.clone(),
            (None, Some(dir)) => resolve_project_root(dir)?,
            (None, None) => resolve_project_root(&std::env::current_dir()?)?,
        };
        let (store, persistence) = open_project(&layout, &root)?;
        let storage = Arc::new(store);
        let session_id = match &resumed {
            Some(found) => {
                anyhow::ensure!(
                    persistence.get_session(&found.session_id)?.is_some(),
                    StorageError::SessionNotFound(found.session_id.clone())
                );
                found.session_id.clone()
            },
            None => new_session_id(),
        };

        // Build registry and ensure an active agent exists
        let initial_agents = config.agents.clone();
        let registry = AgentRegistry::new(initial_agents.clone(), persistence.clone());
        registry.init()?;

        // Ensure we have an active agent
        if registry.active_name().is_none() {
            if let Some(default_name) = &config.default_agent {
                if registry.get(default_name).is_some() {
                    registry.set_active(default_name)?;
                }
            }
        }
        if registry.active_name().is_none() {
            // If still none, create or pick a default profile
            if initial_agents.is_empty() {
                let default_profile = AgentProfile::default();
                registry.upsert("default".to_string(), default_profile)?;
                registry.set_active("default")?;
            } else {
                // Pick first agent by name
                if let Some(first) = registry.list().first().cloned() {
                    registry.set_active(&first)?;
                }
            }
        }

        let record = persistence.ensure_session(&session_id, registry.active_name().as_deref())?;
        storage.publish_session(&record)?;
        let mut agent = AgentBuilder::new_with_registry_and_engine(
            &registry,
            &config,
            Some(session_id.clone()),
            engine_override,
        )?;
        let jobs = crate::jobs::JobRuntime::new(persistence.clone(), storage.jobs_root())?;
        agent.configure_jobs(config.clone(), jobs.clone())?;
        let startup_notice = if resumed.is_some() {
            agent.load_history(200)?;
            Some(resume_notice(&persistence, &jobs, &record)?)
        } else {
            None
        };

        // Create transcription provider from config
        let transcription_provider = {
            use crate::agent::transcription_factory::TranscriptionProviderConfig;
            let provider_config = TranscriptionProviderConfig {
                provider: config.audio.provider.clone(),
                api_key_source: config.audio.api_key_source.clone(),
                endpoint: config.audio.endpoint.clone(),
                on_device: config.audio.on_device,
                settings: serde_json::Value::Null,
            };
            create_transcription_provider(&provider_config)
                .or_else(|_| create_transcription_provider_simple("mock"))
                .context("Failed to create transcription provider")?
        };

        let speech_on = cfg!(target_os = "macos") && config.audio.speak_responses;

        let mut state = Self {
            jobs,
            config,
            persistence,
            registry,
            agent,
            transcription_provider,
            reasoning_messages: vec!["Reasoning: idle".to_string()],
            last_token_usage: None,
            status_message: "Status: initializing".to_string(),
            plan_mode_active: false,
            speech_enabled: Arc::new(AtomicBool::new(speech_on)),
            speech: Arc::new(crate::speech::SpeechController::default()),
            paste_mode: false,
            paste_buffer: String::new(),
            init_allowed: true,
            transcription_task: None,
            engine_override,
            approval_override: None,
            storage,
            config_path: options.config_path,
            startup_notice,
            exit_recorded: false,
            goals: crate::goals::GoalManager::default(),
            goal_approval_sender: None,
        };

        state.agent.set_speak_responses(speech_on);
        if speech_on {
            state.speech.prepare(&state.config.audio.tts);
        }
        state.refresh_init_gate()?;

        // Apply sync configuration from config file
        state.apply_sync_config()?;
        let mut notices: Vec<String> = state.startup_notice.take().into_iter().collect();
        if let Some(notice) = state.mcp_resolution().startup_notice() {
            notices.push(notice);
        }
        if state.config.skills.enabled {
            let scan = crate::agent::skills::SkillScanner::new(
                crate::agent::skills::effective_skills_dirs(
                    &state.config.skills,
                    state.persistence.project_root(),
                ),
            )
            .scan_with_warnings();
            notices.extend(
                scan.warnings
                    .into_iter()
                    .map(|warning| format!("Warning: {warning}")),
            );
        }
        state.startup_notice = (!notices.is_empty()).then(|| notices.join("\n"));

        Ok(state)
    }

    /// A one-time message describing a resumed session or startup warnings, shown at startup.
    pub fn take_startup_notice(&mut self) -> Option<String> {
        self.startup_notice.take()
    }

    fn append_startup_notice(&mut self, notice: String) {
        if notice.is_empty() {
            return;
        }
        match &mut self.startup_notice {
            Some(existing) if !existing.is_empty() => {
                existing.push('\n');
                existing.push_str(&notice);
            },
            slot => *slot = Some(notice),
        }
    }

    /// Record a clean exit for the current session and return the message
    /// telling the user how to resume it. Call after the terminal is restored.
    pub fn exit_summary(&mut self) -> String {
        let session_id = self.agent.session_id().to_string();
        if !self.exit_recorded {
            self.exit_recorded = true;
            if let Err(e) = self.persistence.mark_session_exit(&session_id) {
                tracing::warn!("recording session exit: {e:#}");
            }
            if let Ok(Some(record)) = self.persistence.get_session(&session_id)
                && let Err(e) = self.storage.publish_session(&record)
            {
                tracing::warn!("publishing session to catalog: {e:#}");
            }
            let _ = self.persistence.checkpoint();
        }
        format!(
            "Session {session_id} saved. Resume it with:\n  {}",
            resume_command(&session_id, self.config_path.as_deref())
        )
    }

    /// Rebuild the agent for another session of this project.
    async fn enter_session(&mut self, session_id: String) -> Result<()> {
        self.speech.stop();
        self.goals.detach("the session was switched").await;
        self.jobs
            .backend
            .cancel_session(self.agent.session_id(), ReasonCode::SessionEnded)
            .await;
        self.agent = self.build_agent(Some(session_id))?;
        let speak_enabled = self.speech_enabled.load(Ordering::Relaxed);
        self.agent.set_speak_responses(speak_enabled);
        Ok(())
    }

    /// Switch to a saved session. Sessions of other projects are reported
    /// with the command that resumes them, since this process owns only one
    /// project database.
    async fn switch_to_saved_session(&mut self, id: &str) -> Result<Option<String>> {
        if id == self.agent.session_id() {
            return Ok(Some(format!("Already in session '{id}'.")));
        }
        let Some(record) = self.persistence.get_session(id)? else {
            let layout = self.storage.layout().clone();
            return match locate_session(&layout, id) {
                Ok(found) => Ok(Some(format!(
                    "Session '{id}' belongs to project {}. Exit and run:\n  {}",
                    found.project.root.display(),
                    resume_command(id, self.config_path.as_deref())
                ))),
                Err(e) => Err(e),
            };
        };
        self.enter_session(id.to_string()).await?;
        self.agent.load_history(200)?;
        self.refresh_init_gate()?;
        Ok(Some(resume_notice(&self.persistence, &self.jobs, &record)?))
    }

    fn render_sessions(&self) -> Result<String> {
        let current = self.agent.session_id();
        let sessions = self.persistence.list_session_records()?;
        if sessions.is_empty() {
            return Ok("No sessions yet.".to_string());
        }
        let lines: Vec<String> = sessions
            .iter()
            .map(|s| {
                let marker = if s.session_id == current { "* " } else { "  " };
                let when = chrono::DateTime::from_timestamp_millis(s.updated_at_ms)
                    .map(|t| {
                        t.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_default();
                format!(
                    "{marker}{}  {when}  {} message(s)  {}",
                    s.session_id,
                    s.message_count,
                    s.title.as_deref().unwrap_or("(untitled)")
                )
            })
            .collect();
        Ok(formatting::render_list(
            &format!(
                "Sessions in {} (most recent first; /resume <id> to switch)",
                self.storage.entry.root.display()
            ),
            lines,
        ))
    }

    /// Give an untitled session a title from its first user message.
    pub fn title_session_from(&self, text: &str) {
        let session_id = self.agent.session_id();
        let Ok(Some(record)) = self.persistence.get_session(session_id) else {
            return;
        };
        if record.title.is_some() {
            return;
        }
        let Some(title) = session_title(text) else {
            return;
        };
        if self
            .persistence
            .set_session_title(session_id, Some(&title))
            .is_ok()
            && let Ok(Some(record)) = self.persistence.get_session(session_id)
        {
            let _ = self.storage.publish_session(&record);
        }
    }

    /// Apply an invocation-level approval override and preserve it across agent rebuilds.
    pub fn set_approval_override(&mut self, approval_override: Option<ApprovalMode>) {
        self.approval_override = approval_override;
        self.agent.set_approval_override(approval_override);
    }

    /// File access for this project, sharing read tracking with the agent's tools.
    pub fn file_service(&self) -> crate::files::FileService {
        crate::files::FileService::new(
            Some(self.storage.entry.root.clone()),
            Some(self.persistence.clone()),
        )
    }

    async fn render_diff(&self) -> Result<String> {
        let root = &self.storage.entry.root;
        let checkpoints = self.file_service().checkpoints(self.agent.session_id())?;
        Ok(format!(
            "== Tracked changes (built-in file tools, this session) ==
{}
== Repository changes ({}) ==
{}",
            crate::files::diff::render_tracked_diff(&checkpoints, root),
            root.display(),
            crate::files::diff::repository_changes(root, None).await
        ))
    }

    /// Review a target with a separate agent run that can only use read-only
    /// tools, so the review cannot modify the project.
    async fn run_review(&mut self, target: Option<&str>) -> Result<String> {
        let root = self.storage.entry.root.clone();
        let (described, context) = crate::files::diff::review_context(
            &self.file_service(),
            self.agent.session_id(),
            &root,
            target,
        )
        .await?;
        if context.trim().is_empty() {
            return Ok(format!(
                "Nothing to review: {described} contain no changes."
            ));
        }

        let mut profile = self.agent.profile().clone();
        profile.allowed_tools = Some(REVIEW_TOOLS.iter().map(|s| s.to_string()).collect());
        profile.denied_tools = None;
        let builtin = crate::tools::ToolRegistry::with_builtin_tools(
            Some(Arc::new(self.persistence.clone())),
            None,
            None,
            Vec::new(),
        );
        let mut builder = AgentBuilder::new()
            .with_profile(profile)
            .with_config(self.config.clone())
            .with_persistence(self.persistence.clone())
            // A separate session keeps the review prompt out of the conversation.
            .with_session_id(format!("review-{}", new_session_id()))
            .with_tool_registry(Arc::new(builtin.restricted_to(REVIEW_TOOLS)));
        if let Some(name) = self.registry.active_name() {
            builder = builder.with_agent_name(name);
        }
        if let Some(engine_type) = self.engine_override {
            builder = builder.with_engine_type(engine_type);
        }
        let mut reviewer = builder.build()?;
        reviewer.set_approval_override(Some(ApprovalMode::Allow));
        reviewer.set_effort(self.agent.effort());
        reviewer.set_usage_purpose(crate::persistence::usage::UsagePurpose::Review);
        let prompt = format!(
            "You are reviewing code in the project at {root}. Review {described}.
             You only have read-only tools ({tools}); do not attempt to modify files.
             Report concrete findings ordered by severity. For each give the file and line,              the problem, why it matters, and a suggested fix. If you find no problems, say so.

             {context}",
            root = root.display(),
            tools = REVIEW_TOOLS.join(", "),
        );
        let output = reviewer.run_step(&prompt).await?;
        Ok(format!(
            "{}
(Read-only review of {described}; no files were modified. The findings are not added to the conversation.)",
            formatting::render_agent_response("review", &output.response)
        ))
    }

    fn render_usage(&self, scope: &str) -> Result<String> {
        use crate::persistence::usage::{merge_totals, usage_totals_in_file};
        let mut totals = self
            .persistence
            .usage_totals((scope == "session").then(|| self.agent.session_id()))?;
        let mut skipped = Vec::new();
        let others = if scope == "all" {
            self.storage.catalog().list_projects()?
        } else {
            Vec::new()
        };
        // The current project is already counted through its open connection.
        for project in others
            .into_iter()
            .filter(|p| p.project_id != self.storage.entry.project_id)
        {
            match usage_totals_in_file(&project.db_path) {
                Ok(other) => merge_totals(&mut totals, other),
                Err(error) => skipped.push(format!(
                    "Skipped {} (locked, unavailable or older schema): {error}",
                    project.root.display()
                )),
            }
        }
        let mut text = format!(
            "Model usage ({scope}):\nProvider / model | Calls | Prompt | Completion | Total\n"
        );
        if totals.is_empty() {
            text.push_str("No model calls recorded.\n");
        }
        for t in totals {
            let estimated = if t.estimated_calls > 0 {
                format!(
                    " (estimated: {} call(s), {} tokens)",
                    t.estimated_calls, t.estimated_tokens
                )
            } else {
                String::new()
            };
            text.push_str(&format!(
                "{} / {} | {} | {} | {} | {}{estimated}\n",
                t.provider, t.model, t.calls, t.prompt_tokens, t.completion_tokens, t.total_tokens,
            ));
        }
        if !skipped.is_empty() {
            text.push_str(&skipped.join("\n"));
        }
        Ok(text)
    }

    fn apply_effort(&mut self, value: Option<crate::config::Effort>) -> Result<String> {
        if let Some(effort) = value {
            self.persistence
                .set_session_effort(self.agent.session_id(), Some(effort.as_str()))?;
            self.agent.set_effort(Some(effort));
            let route = self
                .agent
                .effort_control()
                .is_none()
                .then(|| self.config.model.effort_routes.get(&effort).cloned())
                .flatten();
            if let Some(route) = route {
                self.config.model.model_name = Some(route.clone());
                let session = self.agent.session_id().to_string();
                self.agent = self.build_agent(Some(session))?;
                self.agent.load_history(200)?;
                return Ok(format!("Effort {effort}: routed to {route}."));
            }
        }
        let effort = self
            .agent
            .effort()
            .map(|e| e.to_string())
            .unwrap_or_else(|| "default".into());
        let effect = self
            .agent
            .effort_control()
            .map(|field| format!("native {field}"))
            .unwrap_or_else(|| {
                "warning: no effect on this provider/model without an effort route".into()
            });
        Ok(format!("Effort: {effort} ({effect})."))
    }

    fn mcp_trust_store(&self) -> Result<crate::tools::project_mcp::McpTrustStore> {
        let dir = self
            .persistence
            .project_storage_dir()
            .ok_or_else(|| anyhow!("Project storage is unavailable"))?;
        Ok(crate::tools::project_mcp::McpTrustStore::in_dir(dir))
    }

    pub fn mcp_resolution(&self) -> crate::tools::project_mcp::McpResolution {
        let trusted = self
            .mcp_trust_store()
            .map(|store| store.load())
            .unwrap_or_default();
        crate::tools::project_mcp::resolve(
            &self.config.mcp,
            self.persistence.project_root(),
            &trusted,
        )
    }

    pub async fn load_mcp(&mut self) -> Result<()> {
        let resolution = self.mcp_resolution();
        if let Some(notice) = resolution.startup_notice() {
            tracing::warn!("{notice}");
        }
        self.agent.load_mcp(&resolution.launch).await?;
        if let Some(manager) = self.agent.mcp_manager() {
            let warnings = manager.startup_warnings();
            if !warnings.is_empty() {
                self.append_startup_notice(warnings.join("\n"));
            }
        }
        Ok(())
    }

    /// What a goal controller needs to build its own agent for this session.
    pub fn goal_setup(&self) -> crate::goals::GoalSetup {
        let agent_name = self.registry.active_name();
        let profile = agent_name
            .as_deref()
            .and_then(|name| self.registry.get(name))
            .unwrap_or_else(|| self.agent.profile().clone());
        crate::goals::GoalSetup {
            persistence: self.persistence.clone(),
            config: self.config.clone(),
            profile,
            agent_name,
            session_id: self.agent.session_id().to_string(),
            engine_type: self.engine_override,
            provider: None,
            jobs: Some(self.jobs.clone()),
            job_services: self.agent.job_services(),
            plan_mode: self.plan_mode_active,
            approval_override: self.approval_override,
            effort: self.agent.effort(),
            approval_sender: self.goal_approval_sender.clone(),
            project_root: self.persistence.project_root().map(Path::to_path_buf),
        }
    }

    /// Run a `/goal` or `/coordinate` command. Refusals are answers, not errors.
    pub async fn handle_goal_command(&mut self, command: &Command) -> String {
        let session = self.agent.session_id().to_string();
        let result = match command {
            Command::Goal(GoalCommand::Start { objective, budget }) => {
                let setup = self.goal_setup();
                self.goals
                    .start(
                        setup,
                        objective,
                        crate::persistence::goals::GoalMode::Goal,
                        *budget,
                        None,
                    )
                    .await
            },
            Command::Coordinate {
                objective,
                budget,
                concurrency,
            } => {
                let setup = self.goal_setup();
                self.goals
                    .start(
                        setup,
                        objective,
                        crate::persistence::goals::GoalMode::Coordinate,
                        *budget,
                        *concurrency,
                    )
                    .await
            },
            Command::Goal(GoalCommand::Status) => crate::goals::status(&self.persistence, &session),
            Command::Goal(GoalCommand::Pause) => {
                self.goals
                    .pause(&self.persistence, &session, "paused by the user")
                    .await
            },
            Command::Goal(GoalCommand::Resume { budget }) => {
                let setup = self.goal_setup();
                self.goals.resume(setup, *budget).await
            },
            Command::Goal(GoalCommand::Clear) => {
                self.goals.clear(&self.persistence, &session).await
            },
            _ => Ok(GOAL_USAGE.to_string()),
        };
        result.unwrap_or_else(|error| format!("Goal: {error:#}"))
    }

    fn build_agent(&self, session_id: Option<String>) -> Result<Box<dyn AgentEngine>> {
        let mut agent = AgentBuilder::new_with_registry_and_engine(
            &self.registry,
            &self.config,
            session_id,
            self.engine_override,
        )?;
        agent.configure_jobs(self.config.clone(), self.jobs.clone())?;
        agent.set_approval_override(self.approval_override);
        agent.set_plan_mode(self.plan_mode_active);
        Ok(agent)
    }

    /// Independent control path usable while the foreground agent is borrowed.
    pub async fn handle_job_command(
        jobs: &crate::jobs::JobRuntime,
        session: &str,
        command: &Command,
    ) -> Result<Option<String>> {
        let text = match command {
            Command::Jobs => {
                let jobs = jobs.backend.list(session);
                if jobs.is_empty() {
                    "No jobs in this session.".into()
                } else {
                    jobs.iter()
                        .map(|j| {
                            format!(
                                "{}  {}  {:?}  {}  dependencies:{}  artifacts:{}",
                                j.id,
                                j.kind.as_str(),
                                j.state,
                                j.label.as_deref().unwrap_or(""),
                                j.depends_on.len(),
                                j.result.as_ref().map_or(0, |r| r.artifacts.entries.len())
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            },
            Command::Job(id) => {
                serde_json::to_string_pretty(&jobs.backend.get(session, &JobId::new(id))?)?
            },
            Command::JobOutput(id) => serde_json::to_string_pretty(&jobs.backend.read_output(
                session,
                &JobId::new(id),
                None,
                65_536,
            )?)?,
            Command::CancelJob(id) => {
                let out = jobs
                    .backend
                    .cancel(session, &JobId::new(id), ReasonCode::CancelRequested)
                    .await?;
                format!(
                    "{}: {:?}, cleanup complete: {}",
                    out.record.id, out.record.state, out.record.cleanup_complete
                )
            },
            _ => return Ok(None),
        };
        Ok(Some(text))
    }

    /// Stop owned jobs before checkpointing or entering process::exit.
    pub async fn shutdown_jobs(&self) -> Result<()> {
        self.goals.shutdown().await;
        if let Some(manager) = self.agent.mcp_manager() {
            manager.shutdown().await;
        }
        self.speech.shutdown().await;
        let report = self.jobs.backend.shutdown(Duration::from_secs(10)).await;
        anyhow::ensure!(
            report.cleanup_incomplete.is_empty(),
            "job cleanup incomplete: {:?}",
            report.cleanup_incomplete
        );
        Ok(())
    }

    /// Waits for every job of the current session. Returns whether all
    /// required jobs succeeded.
    pub async fn wait_for_session_jobs(&self) -> Result<bool> {
        let session = self.agent.session_id().to_string();
        self.jobs
            .backend
            .wait(&session, &[], Duration::from_secs(24 * 3600))
            .await?;
        let records = self.jobs.backend.list(&session);
        Ok(records
            .iter()
            .filter(|r| r.required)
            .all(|r| r.state == spec_ai_supervisor::JobState::Succeeded))
    }

    /// Apply sync configuration from config file
    fn apply_sync_config(&self) -> Result<()> {
        if !self.config.sync.enabled {
            return Ok(());
        }

        // Enable sync for each configured namespace
        for ns in &self.config.sync.namespaces {
            if let Err(e) =
                self.persistence
                    .graph_set_sync_enabled(&ns.session_id, &ns.graph_name, true)
            {
                eprintln!(
                    "Warning: Failed to enable sync for {}/{}: {}",
                    ns.session_id, ns.graph_name, e
                );
            }
        }

        Ok(())
    }

    /// Save transcription chunks to database with embeddings
    async fn save_transcription_chunks(&self, chunks: &[String]) -> usize {
        let session_id = self.agent.session_id();
        let mut chunk_count = 0;
        for (idx, text) in chunks.iter().enumerate() {
            let timestamp = chrono::Utc::now();

            // Insert transcription
            let transcription_id = match self
                .persistence
                .insert_transcription(session_id, idx as i64, text, timestamp)
            {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("[Transcription] Failed to save chunk {}: {}", idx, e);
                    continue;
                },
            };
            chunk_count += 1;

            // Generate and link embedding
            let Some(embedding_id) = self.agent.generate_embedding(text).await else {
                continue;
            };
            if let Err(e) = self
                .persistence
                .update_transcription_embedding(transcription_id, embedding_id)
            {
                eprintln!(
                    "[Transcription] Failed to link embedding for chunk {}: {}",
                    idx, e
                );
            }
        }
        chunk_count
    }

    async fn listen_status(&mut self) -> Result<Option<String>> {
        // Check if task is finished and save chunks if so
        if let Some(task) = self.transcription_task.take() {
            if task.handle.is_finished() {
                // Collect chunks
                let mut chunks = Vec::new();
                let mut chunks_rx = task.chunks_rx;
                while let Ok(text) = chunks_rx.try_recv() {
                    chunks.push(text);
                }

                // Save to database
                let chunk_count = self.save_transcription_chunks(&chunks).await;

                let elapsed = task.started_at.elapsed().map(|d| d.as_secs()).unwrap_or(0);

                return Ok(Some(format!(
                    "Transcription completed (ran for {} seconds, saved {} chunks to database)",
                    elapsed, chunk_count
                )));
            } else {
                // Put it back since it's still running
                self.transcription_task = Some(task);
            }
        }

        if let Some(ref task) = self.transcription_task {
            let elapsed = task.started_at.elapsed().map(|d| d.as_secs()).unwrap_or(0);

            let duration_info = if let Some(dur) = task.duration_secs {
                format!("/{} seconds", dur)
            } else {
                String::from(" (continuous)")
            };

            Ok(Some(format!(
                "Transcription status: running\nElapsed: {}{}\nUse /listen stop to stop and save chunks.",
                elapsed, duration_info
            )))
        } else {
            Ok(Some(
                "No transcription is currently running.\nUse /listen start [duration] to start."
                    .to_string(),
            ))
        }
    }

    /// Handle a single line of input. Returns an optional output string.
    pub async fn handle_line(&mut self, line: &str) -> Result<Option<String>> {
        // CORECLI03: command dispatch counter (command variant only, no text).
        spec_ai_otel::instrument::record_counter(
            "core.cli.command.handle",
            1,
            &[spec_ai_otel::KeyValue::new(
                "kind",
                match parse_command(line) {
                    Command::Empty => "empty",
                    Command::Help => "help",
                    Command::Quit => "quit",
                    Command::Message(_) => "message",
                    _ => "command",
                },
            )],
        );
        let command = parse_command(line);
        if self.plan_mode_active
            && matches!(
                &command,
                Command::Undo(_)
                    | Command::GraphClear
                    | Command::Init(_)
                    | Command::Refresh(_)
                    | Command::McpTrust(_)
            )
        {
            return Ok(Some(
                "Denied: plan mode is read-only. Use /plan off before making changes.".into(),
            ));
        }
        match command {
            Command::Error(message) => Ok(Some(message)),
            Command::Usage(scope) => Ok(Some(self.render_usage(&scope)?)),
            Command::Effort(value) => Ok(Some(self.apply_effort(value)?)),
            Command::Compact(instructions) => Ok(Some(
                match self.agent.compact(instructions.as_deref()).await {
                    Ok(message) => message,
                    Err(error) => format!("Compaction failed; context unchanged: {error:#}"),
                },
            )),
            Command::Fork(name) => {
                let id = new_session_id();
                let mut fork = SessionRecord::new(&id, self.registry.active_name());
                fork.title = name;
                fork.effort = self.agent.effort().map(|e| e.to_string());
                let record = self
                    .persistence
                    .fork_session(self.agent.session_id(), &fork)?;
                self.storage.publish_session(&record)?;
                self.enter_session(id.clone()).await?;
                self.agent.load_history(200)?;
                self.refresh_init_gate()?;
                Ok(Some(format!(
                    "Forked session {id}; jobs, checkpoints and autonomy were not copied."
                )))
            },
            Command::Export {
                path,
                format,
                force,
            } => {
                let written = crate::export::write(
                    &self.persistence,
                    self.agent.session_id(),
                    &path,
                    &format,
                    force,
                );
                Ok(Some(match written {
                    Ok(()) => format!("Exported {format} to {}.", path.display()),
                    Err(error) => format!("Export failed: {error:#}"),
                }))
            },
            command @ (Command::CopyLast | Command::CopyConversation) => {
                let messages = self.persistence.list_messages(
                    self.agent.session_id(),
                    crate::persistence::compactions::ALL_MESSAGES,
                )?;
                let text = if command == Command::CopyLast {
                    messages
                        .iter()
                        .rev()
                        .find(|m| m.role == crate::types::MessageRole::Assistant)
                        .map(|m| m.content.clone())
                        .unwrap_or_default()
                } else {
                    messages
                        .iter()
                        .map(|m| format!("{}: {}", m.role.as_str(), m.content))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                if text.is_empty() {
                    return Ok(Some("Nothing to copy.".into()));
                }
                Ok(Some(
                    match crate::clipboard::copy(&text, self.config.ui.osc52) {
                        Ok(message) => message.into(),
                        Err(error) => format!("Copy failed: {error:#}"),
                    },
                ))
            },
            command @ (Command::Jobs
            | Command::Job(_)
            | Command::JobOutput(_)
            | Command::CancelJob(_)) => {
                Self::handle_job_command(&self.jobs, self.agent.session_id(), &command).await
            },
            command @ (Command::Goal(_) | Command::Coordinate { .. }) => {
                Ok(Some(self.handle_goal_command(&command).await))
            },
            Command::Plan(objective) => {
                self.plan_mode_active = true;
                self.agent.set_plan_mode(true);
                if let Some(objective) = objective {
                    let output = self
                        .agent
                        .run_step(&crate::agent::plan::plan_request(&objective))
                        .await?;
                    Ok(Some(output.response))
                } else {
                    Ok(Some(
                        "PLAN MODE ACTIVE — read-only tools only. Use /plan off to leave.".into(),
                    ))
                }
            },
            Command::PlanOff => {
                self.plan_mode_active = false;
                self.agent.set_plan_mode(false);
                Ok(Some("Plan mode off.".into()))
            },
            Command::Mcp => {
                let resolution = self.mcp_resolution();
                let rendered = match self.agent.mcp_manager() {
                    Some(manager) => resolution.render_with_failures(manager.failures()),
                    None => resolution.render(),
                };
                Ok(Some(rendered))
            },
            Command::McpInspect {
                operation,
                server,
                name,
                arguments,
            } => {
                // Remote servers implement even "read" operations, so plan mode
                // cannot treat them as read-only.
                if self.plan_mode_active {
                    return Ok(Some(
                        "Denied: MCP requests run remote code and are not allowed in plan mode. Use /plan off first.".into(),
                    ));
                }
                let Some(manager) = self.agent.mcp_manager() else {
                    return Ok(Some("No MCP servers connected.".into()));
                };
                let arguments = serde_json::Value::Object(
                    arguments
                        .into_iter()
                        .map(|(k, v)| (k, serde_json::Value::String(v)))
                        .collect(),
                );
                let mut result = match manager
                    .inspect(&operation, server.as_deref(), name.as_deref(), arguments)
                    .await
                {
                    Ok(result) => result,
                    Err(err) => return Ok(Some(format!("MCP: {err}"))),
                };
                if let Some(dir) = self.persistence.project_storage_dir() {
                    result.store_blobs(&dir.join("blobs"))?;
                }
                Ok(Some(match (&result.error, result.output.is_empty()) {
                    (Some(err), true) => format!("MCP: {err}"),
                    _ => result.output,
                }))
            },
            Command::McpTrust(name) => {
                let resolution = self.mcp_resolution();
                let entry = resolution
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.name == name
                            && entry.source == crate::tools::project_mcp::McpSource::Project
                    })
                    .ok_or_else(|| anyhow!("No project MCP server named '{name}'"))?;
                self.mcp_trust_store()?.trust(&name, &entry.fingerprint)?;
                // Do not launch arbitrary code from the trust command. Reopen to load it.
                Ok(Some(format!(
                    "Trusted project MCP server '{name}'. Restart spec-ai to launch it."
                )))
            },
            Command::McpUntrust(name) => {
                self.mcp_trust_store()?.revoke(&name)?;
                Ok(Some(format!(
                    "Revoked trust for '{name}'. Restart spec-ai to disconnect any running server."
                )))
            },
            Command::Skills => {
                let scan = crate::agent::skills::SkillScanner::new(
                    crate::agent::skills::effective_skills_dirs(
                        &self.config.skills,
                        self.persistence.project_root(),
                    ),
                )
                .scan_with_warnings();
                let mut lines = vec!["Skills:".to_string()];
                for skill in scan.skills {
                    lines.push(format!(
                        "  {} — {} ({})",
                        skill.name,
                        skill.description,
                        skill.path.display()
                    ));
                }
                for warning in scan.warnings {
                    lines.push(format!("Warning: {warning}"));
                }
                Ok(Some(lines.join("\n")))
            },
            Command::Empty => Ok(None),
            Command::Help => Ok(Some(formatting::render_help())),
            Command::Undo(selector) => {
                let outcome = self
                    .file_service()
                    .undo(self.agent.session_id(), selector.as_deref())
                    .await?;
                Ok(Some(outcome.to_string()))
            },
            Command::Checkpoints => {
                let checkpoints = self.file_service().checkpoints(self.agent.session_id())?;
                Ok(Some(crate::files::diff::render_checkpoint_list(
                    &checkpoints,
                    &self.storage.entry.root,
                )))
            },
            Command::Diff => Ok(Some(self.render_diff().await?)),
            Command::Review(target) => Ok(Some(self.run_review(target.as_deref()).await?)),
            Command::A2a(arguments) => Ok(Some(self.handle_a2a(&arguments).await?)),
            Command::Quit => {
                self.shutdown_jobs().await?;
                Ok(Some("__QUIT__".to_string()))
            },
            Command::ConfigShow => {
                let summary = self.config.summary();
                Ok(Some(formatting::render_config(&summary)))
            },
            Command::ListAgents => {
                let agents = self.registry.list();
                let active = self.registry.active_name();
                if agents.is_empty() {
                    Ok(Some("No agents configured.".to_string()))
                } else {
                    let agent_data: Vec<(String, bool, Option<String>)> = agents
                        .into_iter()
                        .map(|name| {
                            let is_active = Some(&name) == active.as_ref();
                            let description =
                                self.registry.get(&name).and_then(|p| p.style.clone());
                            (name, is_active, description)
                        })
                        .collect();
                    Ok(Some(formatting::render_agent_table(agent_data)))
                }
            },
            Command::ConfigReload => {
                self.speech.stop();
                self.jobs
                    .backend
                    .cancel_session(self.agent.session_id(), ReasonCode::SessionEnded)
                    .await;
                let current_session = self.agent.session_id().to_string();
                let new_config = match &self.config_path {
                    Some(path) => AppConfig::load_from_file(path)?,
                    None => AppConfig::load()?,
                };
                let storage_note = if StorageLayout::from_config(&new_config.database)?
                    != *self.storage.layout()
                {
                    "\nThe [database] path change takes effect the next time spec-ai starts."
                } else {
                    ""
                };
                self.config = new_config;
                // rebuild registry with new agents
                self.registry =
                    AgentRegistry::new(self.config.agents.clone(), self.persistence.clone());
                self.registry.init()?;
                if let Some(default_name) = &self.config.default_agent {
                    let _ = self.registry.set_active(default_name);
                }
                // Recreate agent preserving session
                self.agent = self.build_agent(Some(current_session))?;
                let speech_on = cfg!(target_os = "macos") && self.config.audio.speak_responses;
                self.speech_enabled.store(speech_on, Ordering::Relaxed);
                self.agent.set_speak_responses(speech_on);
                if speech_on {
                    self.speech.prepare(&self.config.audio.tts);
                }
                self.refresh_init_gate()?;
                Ok(Some(format!("Configuration reloaded.{storage_note}")))
            },
            Command::PolicyReload => {
                // Load policies from persistence
                let policy_engine = PolicyEngine::load_from_persistence(&self.persistence)
                    .context("Failed to load policies from persistence")?;
                let rule_count = policy_engine.rule_count();

                // Update the agent's policy engine
                self.agent
                    .set_policy_engine(std::sync::Arc::new(policy_engine));

                Ok(Some(format!(
                    "Policies reloaded. {} rule(s) active.",
                    rule_count
                )))
            },
            Command::SwitchAgent(name) => {
                self.registry.set_active(&name)?;
                let session = self.agent.session_id().to_string();
                self.agent = self.build_agent(Some(session))?;
                let speak_enabled = self.speech_enabled.load(Ordering::Relaxed);
                self.agent.set_speak_responses(speak_enabled);
                Ok(Some(format!("Switched active agent to '{}'.", name)))
            },
            Command::MemoryShow(n) => {
                let limit = n.unwrap_or(10) as i64;
                let sid = self.agent.session_id().to_string();
                let msgs = self.persistence.list_messages(&sid, limit)?;
                if msgs.is_empty() {
                    Ok(Some("No messages in this session.".to_string()))
                } else {
                    let messages: Vec<(String, String)> = msgs
                        .into_iter()
                        .map(|m| (m.role.as_str().to_string(), m.content))
                        .collect();
                    Ok(Some(formatting::render_memory(messages)))
                }
            },
            Command::SessionNew(id_opt) => {
                let new_id = match id_opt {
                    Some(id) => {
                        validate_session_id(&id)?;
                        anyhow::ensure!(
                            self.persistence.get_session(&id)?.is_none(),
                            "session '{id}' already exists; use /session switch {id}"
                        );
                        id
                    },
                    None => new_session_id(),
                };
                let record = SessionRecord::new(new_id.clone(), self.registry.active_name());
                let record = self.persistence.create_session(&record)?;
                self.storage.publish_session(&record)?;
                self.enter_session(new_id.clone()).await?;
                self.init_allowed = true;
                Ok(Some(format!("Started new session '{}'.", new_id)))
            },
            Command::SessionList => Ok(Some(self.render_sessions()?)),
            Command::SessionSwitch(id) => {
                validate_session_id(&id)?;
                self.switch_to_saved_session(&id).await
            },
            Command::Resume(None) => Ok(Some(self.render_sessions()?)),
            Command::Resume(Some(id)) => {
                validate_session_id(&id)?;
                self.switch_to_saved_session(&id).await
            },
            // Graph commands
            Command::GraphEnable => {
                // For now, just show instructions for enabling graph features
                // Since modifying the agent at runtime requires complex rebuilding
                Ok(Some(
                    "To enable knowledge graph features, update your spec-ai.config.toml:\n\n\
                    [agents.your_agent_name]\n\
                    enable_graph = true\n\
                    graph_memory = true\n\
                    auto_graph = true\n\
                    graph_steering = true\n\
                    graph_depth = 3\n\
                    graph_weight = 0.5\n\
                    graph_threshold = 0.7\n\n\
                    Then run: /config reload"
                        .to_string(),
                ))
            },
            Command::GraphDisable => {
                // For now, just show instructions for disabling graph features
                Ok(Some(
                    "To disable knowledge graph features, update your spec-ai.config.toml:\n\n\
                    [agents.your_agent_name]\n\
                    enable_graph = false\n\n\
                    Then run: /config reload"
                        .to_string(),
                ))
            },
            Command::GraphStatus => {
                let profile = self.agent.profile();
                let status = format!(
                    "Knowledge Graph Configuration:\n  \
                    Enabled: {}\n  \
                    Graph Memory: {}\n  \
                    Auto Build: {}\n  \
                    Graph Steering: {}\n  \
                    Traversal Depth: {}\n  \
                    Graph Weight: {:.2}\n  \
                    Tool Threshold: {:.2}",
                    profile.enable_graph,
                    profile.graph_memory,
                    profile.auto_graph,
                    profile.graph_steering,
                    profile.graph_depth,
                    profile.graph_weight,
                    profile.graph_threshold,
                );
                Ok(Some(status))
            },
            Command::GraphShow(limit) => {
                let limit_val = limit.unwrap_or(10) as i64;
                let session_id = self.agent.session_id();
                let nodes = self
                    .persistence
                    .list_graph_nodes(session_id, None, Some(limit_val))?;

                if nodes.is_empty() {
                    Ok(Some("No graph nodes in current session.".to_string()))
                } else {
                    let mut output = format!(
                        "Graph Nodes (showing {} of {}):\n",
                        nodes.len(),
                        nodes.len()
                    );
                    for node in &nodes {
                        output.push_str(&format!(
                            "  [{:?}] {} - {}\n",
                            node.node_type,
                            node.label,
                            node.properties["name"].as_str().unwrap_or("unnamed")
                        ));
                    }

                    // Also show edge count
                    let edges = self.persistence.list_graph_edges(session_id, None, None)?;
                    output.push_str(&format!("\nTotal edges: {}", edges.len()));

                    Ok(Some(output))
                }
            },
            Command::GraphClear => {
                let session_id = self.agent.session_id();

                // Get all nodes and delete them (edges will cascade)
                let nodes = self.persistence.list_graph_nodes(session_id, None, None)?;
                let count = nodes.len();

                for node in nodes {
                    self.persistence.delete_graph_node(node.id)?;
                }

                Ok(Some(format!(
                    "Cleared {} graph nodes for session '{}'",
                    count, session_id
                )))
            },
            // Sync commands
            Command::SyncList => {
                let sync_enabled = self.persistence.graph_list_sync_enabled()?;

                if sync_enabled.is_empty() {
                    Ok(Some("No graphs currently have sync enabled.".to_string()))
                } else {
                    let mut output = String::from("Sync-enabled graphs:\n");
                    for (session_id, graph_name) in &sync_enabled {
                        output.push_str(&format!("  - {}/{}\n", session_id, graph_name));
                    }
                    Ok(Some(output))
                }
            },
            Command::ListenStart(duration) => {
                use crate::agent::TranscriptionConfig;
                // Check if already running
                if self.transcription_task.is_some() {
                    return Ok(Some(
                        "Transcription is already running. Use /listen stop to stop it first."
                            .to_string(),
                    ));
                }

                // Build transcription config from app config
                let config = TranscriptionConfig {
                    duration_secs: duration.or(Some(self.config.audio.default_duration_secs)),
                    chunk_duration_secs: self.config.audio.chunk_duration_secs,
                    model: self
                        .config
                        .audio
                        .model
                        .clone()
                        .unwrap_or_else(|| "whisper-1".to_string()),
                    out_file: self.config.audio.out_file.clone(),
                    language: self.config.audio.language.clone(),
                    endpoint: self.config.audio.endpoint.clone(),
                };

                // Create stop channel and chunks channel
                let (stop_tx, stop_rx) = mpsc::unbounded_channel::<()>();
                let (chunks_tx, chunks_rx) = mpsc::unbounded_channel::<String>();

                // Clone provider for background task
                let provider = Arc::clone(&self.transcription_provider);
                let provider_name = provider.metadata().name.clone();
                let provider_name_display = provider_name.clone(); // Clone for response message
                let started_at = std::time::SystemTime::now();

                // Spawn background thread with LocalSet for spawn_local support
                let handle = std::thread::spawn(move || {
                    // Create a current_thread runtime with LocalSet support
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create runtime");

                    let local = tokio::task::LocalSet::new();

                    local.block_on(
                        &rt,
                        run_background_transcription(
                            provider,
                            config,
                            provider_name,
                            stop_rx,
                            chunks_tx,
                        ),
                    )
                });

                // Store task info
                self.transcription_task = Some(TranscriptionTask {
                    handle,
                    stop_tx,
                    started_at,
                    duration_secs: duration.or(Some(self.config.audio.default_duration_secs)),
                    chunks_rx,
                });

                Ok(Some(format!(
                    "Started background transcription using {} (duration: {} seconds)\nUse /listen stop to stop, /listen status to check status.",
                    provider_name_display,
                    duration
                        .or(Some(self.config.audio.default_duration_secs))
                        .unwrap_or(30)
                )))
            },
            Command::ListenStop => {
                if let Some(mut task) = self.transcription_task.take() {
                    // Send stop signal
                    let _ = task.stop_tx.send(());

                    // Collect any remaining chunks
                    let mut chunks = Vec::new();
                    while let Ok(text) = task.chunks_rx.try_recv() {
                        chunks.push(text);
                    }

                    // Save to database
                    let chunk_count = self.save_transcription_chunks(&chunks).await;

                    let elapsed = task.started_at.elapsed().map(|d| d.as_secs()).unwrap_or(0);

                    Ok(Some(format!(
                        "Stopped transcription (ran for {} seconds, saved {} chunks to database)",
                        elapsed, chunk_count
                    )))
                } else {
                    Ok(Some("No transcription is currently running.".to_string()))
                }
            },
            Command::ListenStatus => self.listen_status().await,
            Command::Listen(_scenario, duration) => {
                // Redirect to new command
                Ok(Some(format!(
                    "The /listen command has been updated. Use:\n  /listen start [duration] - Start background transcription\n  /listen stop - Stop transcription\n  /listen status - Check status\n\nStarting transcription with {} seconds...",
                    duration.unwrap_or(self.config.audio.default_duration_secs)
                )))
            },
            Command::PasteStart => {
                // Paste mode is handled at the REPL loop level; this arm is mainly for tests
                Ok(Some(
                    "Entering paste mode. Paste your block and finish with /end on its own line."
                        .to_string(),
                ))
            },
            Command::RunSpec(path) => {
                let output = self.run_spec_command(&path).await?;
                Ok(output)
            },
            Command::SpeechToggle(_mode) => {
                #[cfg(target_os = "macos")]
                {
                    let new_state = match _mode {
                        Some(explicit) => {
                            self.speech_enabled.store(explicit, Ordering::Relaxed);
                            explicit
                        },
                        None => !self.speech_enabled.fetch_xor(true, Ordering::Relaxed),
                    };
                    self.config.audio.speak_responses = new_state;
                    self.agent.set_speak_responses(new_state);
                    if new_state {
                        self.speech.prepare(&self.config.audio.tts);
                    } else {
                        self.speech.stop();
                    }
                    let status = if new_state { "enabled" } else { "disabled" };
                    Ok(Some(format!("Speech playback {}", status)))
                }

                #[cfg(not(target_os = "macos"))]
                {
                    Ok(Some(
                        "Speech playback requires macOS and is not available on this platform."
                            .to_string(),
                    ))
                }
            },
            Command::Init(plugins) => {
                if !self.init_allowed {
                    return Ok(Some(
                        "The /init command must be the first action in a session. Start a new session to run it again."
                            .to_string(),
                    ));
                }
                let bootstrapper =
                    BootstrapSelf::from_environment(&self.persistence, self.agent.session_id())?;
                let outcome = bootstrapper.run_with_plugins(plugins.clone())?;
                self.init_allowed = false;
                Ok(Some(format!(
                    "Knowledge graph bootstrap complete for '{}': {} nodes and {} edges captured ({} components, {} documents).",
                    outcome.repository_name,
                    outcome.nodes_created,
                    outcome.edges_created,
                    outcome.component_count,
                    outcome.document_count
                )))
            },
            Command::Refresh(plugins) => {
                let bootstrapper =
                    BootstrapSelf::from_environment(&self.persistence, self.agent.session_id())?;
                let outcome = bootstrapper.refresh_with_plugins(plugins.clone())?;
                self.init_allowed = false;
                Ok(Some(format!(
                    "Knowledge graph refresh complete for '{}': {} nodes and {} edges captured ({} components, {} documents).",
                    outcome.repository_name,
                    outcome.nodes_created,
                    outcome.edges_created,
                    outcome.component_count,
                    outcome.document_count
                )))
            },
            Command::Provider(provider) => {
                let Some(provider) = provider else {
                    return Ok(Some(format!(
                        "Current model provider: {}",
                        self.active_model_provider()
                    )));
                };
                let provider = provider.trim().to_lowercase();
                self.apply_model_override(Some(&provider), None)?;
                Ok(Some(format!(
                    "Model provider switched to '{}'",
                    self.config.model.provider
                )))
            },
            Command::Model(model) => {
                let Some(model) = model else {
                    return Ok(Some(format!("Current model: {}", self.active_model_name())));
                };
                let model = model.trim();
                if model.is_empty() {
                    return Err(anyhow!("Model name cannot be empty"));
                }
                self.apply_model_override(None, Some(model))?;
                Ok(Some(format!(
                    "Model switched to '{}'",
                    self.active_model_name()
                )))
            },
            Command::Message(text) => {
                self.init_allowed = false;
                let intervention = self.goals.intervene().await;
                self.title_session_from(&text);
                let speak_enabled = self.speech_enabled.load(Ordering::Relaxed);
                self.config.audio.speak_responses = speak_enabled;
                self.agent.set_speak_responses(speak_enabled);
                let output = self.agent.run_step(&text).await?;
                self.update_reasoning_from_output(&output);
                self.maybe_speak_response(&output.response);
                let mut formatted = intervention
                    .map(|notice| format!("{notice}\n"))
                    .unwrap_or_default();
                formatted.push_str(&formatting::render_agent_response(
                    "assistant",
                    &output.response,
                ));
                let show_reasoning = self.agent.profile().show_reasoning;
                if let Some(stats) = formatting::render_run_stats(&output, show_reasoning) {
                    formatted.push('\n');
                    formatted.push_str(&stats);
                }
                Ok(Some(formatted))
            },
        }
    }

    async fn handle_paste_line(&mut self, trimmed: &str, stdout: &mut io::Stdout) -> Result<bool> {
        if trimmed == "/end" {
            // Leave paste mode and send the buffered block
            self.paste_mode = false;
            let full_input = std::mem::take(&mut self.paste_buffer);
            let command_preview = Command::Message(full_input.clone());
            self.update_status_for_command(&command_preview);
            if !matches!(command_preview, Command::Empty) {
                self.render_status_line(stdout).await?;
            }
            let out = self.handle_line(&full_input).await?;
            if write_repl_output(stdout, out).await? {
                return Ok(true);
            }
            self.set_status_idle();
        } else if !trimmed.is_empty() {
            if !self.paste_buffer.is_empty() {
                self.paste_buffer.push('\n');
            }
            self.paste_buffer.push_str(trimmed);
        }
        Ok(false)
    }

    /// Run interactive REPL on stdin/stdout
    /// A failed command or turn is reported and the REPL keeps running.
    fn report_command_error<T>(&mut self, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                eprintln!("Error: {error:#}");
                self.set_status_idle();
                None
            },
        }
    }

    pub async fn run_repl(&mut self) -> Result<()> {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin);
        let mut line = String::new();
        let mut stdout = tokio::io::stdout();

        // Print welcome and summary
        stdout.write_all(self.config.summary().as_bytes()).await?;
        stdout.write_all(b"\nType /help for commands.\n").await?;
        if let Some(notice) = self.take_startup_notice() {
            stdout.write_all(format!("{notice}\n").as_bytes()).await?;
        }
        stdout.flush().await?;

        self.set_status_idle();
        let mut speech_errors = self.speech.subscribe();
        let mut goal_ticks = tokio::time::interval(Duration::from_millis(500));
        loop {
            for progress in self.goals.drain_progress() {
                stdout.write_all(format!("{progress}\n").as_bytes()).await?;
            }
            self.render_reasoning_prompt(&mut stdout).await?;
            line.clear();
            let n = {
                let read_line = reader.read_line(&mut line);
                tokio::pin!(read_line);
                loop {
                    tokio::select! {
                        n = &mut read_line => break n?,
                        _ = tokio::signal::ctrl_c() => break 0,
                        Ok(error) = speech_errors.recv() => eprintln!("\n[Speech] {error}"),
                        _ = goal_ticks.tick() => {
                            for progress in self.goals.drain_progress() {
                                eprintln!("{progress}");
                            }
                        },
                    }
                }
            };
            if n == 0 {
                break;
            } // EOF

            let trimmed = line.trim_end_matches(&['\n', '\r'][..]);

            // If we're currently in paste mode, accumulate lines until the user
            // types /end on its own line, then send the entire block as one
            // message.
            if self.paste_mode {
                if self.handle_paste_line(trimmed, &mut stdout).await? {
                    break;
                }
                continue;
            }

            // Normal mode: single-line commands and messages
            let command_preview = parse_command(&line);
            if matches!(command_preview, Command::PasteStart) {
                // Enter paste mode; UI hint
                self.paste_mode = true;
                self.paste_buffer.clear();
                self.status_message =
                    "Status: paste mode (end with /end on its own line)".to_string();
                self.render_status_line(&mut stdout).await?;
                continue;
            }

            self.update_status_for_command(&command_preview);
            if !matches!(command_preview, Command::Empty) {
                self.render_status_line(&mut stdout).await?;
            }

            // If this is a normal message to the agent, allow interruption with ESC
            if matches!(command_preview, Command::Message(_)) && std::io::stdin().is_terminal() {
                #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
                let speech_flag = self.speech_enabled.clone();
                let speech_controller = self.speech.clone();
                let speech_config = self.config.audio.tts.clone();
                #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
                let mut pending_speech_toggle: Option<bool> = None;
                let (approval_tx, mut approval_rx) = mpsc::unbounded_channel();
                self.agent.set_approval_sender(Some(approval_tx));
                let mut pending_approval: Option<crate::agent::output::ToolApprovalRequest> = None;
                // Prepare the future for handling the line
                let mut fut = Box::pin(self.handle_line(&line));

                // Enable raw mode to capture ESC without requiring Enter
                let _ = enable_raw_mode();
                let mut events = EventStream::new();
                let mut interrupted = false;
                let mut exit_requested = false;

                // Wait for either the agent response or an ESC key press
                let out = loop {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            exit_requested = true;
                            let _ = disable_raw_mode();
                            break None;
                        }
                        Some(request) = approval_rx.recv() => {
                            eprintln!("\nTool approval required\nTool: {}\n{}\nArguments: {}\nPress y to allow, n or Esc to deny.",
                                request.tool_name, request.description, request.arguments);
                            pending_approval = Some(request);
                        }
                        res = &mut fut => {
                            let _ = disable_raw_mode();
                            break Some(res);
                        }
                        maybe_event = events.next() => {
                            match maybe_event {
                                Some(Ok(Event::Key(key))) => {
                                    if key.code == KeyCode::Char('c')
                                        && key.modifiers.contains(KeyModifiers::CONTROL)
                                    {
                                        exit_requested = true;
                                        let _ = disable_raw_mode();
                                        break None;
                                    } else if pending_approval.is_some() {
                                        let approved = match key.code {
                                            KeyCode::Char('y') | KeyCode::Char('Y') => Some(true),
                                            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(false),
                                            _ => None,
                                        };
                                        if let Some(approved) = approved {
                                            if let Some(request) = pending_approval.take() {
                                                let _ = request.response.send(approved);
                                            }
                                        }
                                    } else if key.code == KeyCode::Esc {
                                        // User requested interruption; drop the future by breaking
                                        interrupted = true;
                                        let _ = disable_raw_mode();
                                        break None;
                                    } else if key.code == KeyCode::Char('s')
                                        && key.modifiers.contains(KeyModifiers::CONTROL)
                                    {
                                        #[cfg(target_os = "macos")]
                                        {
                                            let now =
                                                !speech_flag.fetch_xor(true, Ordering::Relaxed);
                                            pending_speech_toggle = Some(now);
                                            if now {
                                                speech_controller.prepare(&speech_config);
                                            } else {
                                                speech_controller.stop();
                                            }
                                            println!(
                                                "\n[Speech] Playback {}",
                                                if now { "enabled" } else { "disabled" }
                                            );
                                        }
                                        #[cfg(not(target_os = "macos"))]
                                        {
                                            println!("\n[Speech] Playback unavailable on this platform");
                                        }
                                    }
                                }
                                Some(Ok(_)) => { /* ignore other events */ }
                                Some(Err(_)) => { /* ignore event errors */ }
                                None => { /* stream ended */ }
                            }
                        }
                    }
                };

                // Ensure the in-flight future is dropped before mutating self to release the &mut borrow
                drop(fut);
                self.agent.set_approval_sender(None);
                if let Some(state) = pending_speech_toggle {
                    self.config.audio.speak_responses = state;
                    self.agent.set_speak_responses(state);
                }
                let _ = disable_raw_mode();

                if exit_requested {
                    break;
                }
                if interrupted {
                    // Set interrupted status and hand control back to the user
                    self.status_message = "Status: interrupted".to_string();
                    self.render_status_line(&mut stdout).await?;
                    self.set_status_idle();
                    continue;
                }
                let Some(out_opt) = out else {
                    continue;
                };
                let Some(out_opt) = self.report_command_error(out_opt) else {
                    continue;
                };
                if write_repl_output(&mut stdout, out_opt).await? {
                    break;
                }
                self.set_status_idle();
            } else {
                let out = self.handle_line(&line).await;
                let Some(out) = self.report_command_error(out) else {
                    continue;
                };
                if write_repl_output(&mut stdout, out).await? {
                    break;
                }
                self.set_status_idle();
            }
        }

        self.shutdown_jobs().await?;
        // Also checkpoints the database so all WAL data is written.
        let summary = self.exit_summary();
        eprintln!("\n{summary}");

        Ok(())
    }

    async fn run_spec_command(&mut self, path: &Path) -> Result<Option<String>> {
        let spec = AgentSpec::from_file(path)?;
        let mut intro = format!("Executing spec `{}`", spec.display_name());
        if let Some(source) = spec.source_path() {
            intro.push_str(&format!(" ({})", source.display()));
        }
        intro.push('\n');

        let preview = spec.preview();
        if !preview.is_empty() {
            intro.push('\n');
            intro.push_str(&preview);
            intro.push_str("\n\n");
        }

        let speak_enabled = self.speech_enabled.load(Ordering::Relaxed);
        self.config.audio.speak_responses = speak_enabled;
        self.agent.set_speak_responses(speak_enabled);
        if self.agent.supports_streaming() {
            let mut stdout = io::stdout();
            stdout.write_all(intro.as_bytes()).await?;
            let header = if formatting::is_terminal() {
                "assistant:\n\n"
            } else {
                "assistant: "
            };
            stdout.write_all(header.as_bytes()).await?;
            stdout.flush().await?;

            let response = self.stream_spec_response(&spec).await?;
            self.maybe_speak_response(&response);
            if !response.ends_with('\n') {
                stdout.write_all(b"\n").await?;
            }
            stdout.flush().await?;
            self.reasoning_messages.clear();
            Ok(None)
        } else {
            let output = self.agent.run_spec(&spec).await?;
            self.update_reasoning_from_output(&output);
            self.maybe_speak_response(&output.response);
            intro.push_str(&formatting::render_agent_response(
                "assistant",
                &output.response,
            ));
            let show_reasoning = self.agent.profile().show_reasoning;
            if let Some(stats) = formatting::render_run_stats(&output, show_reasoning) {
                intro.push('\n');
                intro.push_str(&stats);
            }

            Ok(Some(intro))
        }
    }

    async fn stream_spec_response(&mut self, spec: &AgentSpec) -> Result<String> {
        use crate::agent::output::RunEvent;
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.agent.set_event_sender(Some(tx));
        let mut rendered = String::new();
        let mut stdout = io::stdout();
        let result = {
            let execution = self.agent.run_spec(spec);
            tokio::pin!(execution);
            loop {
                tokio::select! {
                    result = &mut execution => break result,
                    Some(event) = rx.recv() => {
                        match event {
                            RunEvent::MessageStarted { .. } => {
                                if !rendered.is_empty() { stdout.write_all(b"\n").await?; }
                                rendered.clear();
                            }
                            RunEvent::MessageDelta { content, .. } => {
                                rendered.push_str(&content);
                                stdout.write_all(content.as_bytes()).await?;
                                stdout.flush().await?;
                            }
                            _ => {}
                        }
                    }
                }
            }
        };
        while let Ok(event) = rx.try_recv() {
            match event {
                RunEvent::MessageStarted { .. } => rendered.clear(),
                RunEvent::MessageDelta { content, .. } => {
                    rendered.push_str(&content);
                    stdout.write_all(content.as_bytes()).await?;
                },
                _ => {},
            }
        }
        self.agent.set_event_sender(None);
        let output = result?;
        if rendered != output.response {
            if !rendered.is_empty() {
                stdout.write_all(b"\n").await?;
            }
            stdout.write_all(output.response.as_bytes()).await?;
        }
        stdout.flush().await?;
        self.update_reasoning_from_output(&output);
        Ok(output.response)
    }

    pub fn update_reasoning_from_output(&mut self, output: &AgentOutput) {
        self.last_token_usage = output.token_usage.clone();
        self.update_reasoning_messages(output);
    }

    fn update_reasoning_messages(&mut self, output: &AgentOutput) {
        self.reasoning_messages = Self::format_reasoning_messages(output);
    }

    fn format_reasoning_messages(output: &AgentOutput) -> Vec<String> {
        use crate::config::agent::CortexMode;
        let mut lines = Vec::with_capacity(4);

        if let Some(stats) = &output.recall_stats {
            match &stats.strategy {
                MemoryRecallStrategy::Semantic {
                    requested,
                    returned,
                } => lines.push(format!(
                    "Recall: semantic (requested {}, returned {})",
                    requested, returned
                )),
                MemoryRecallStrategy::RecentContext { limit } => {
                    lines.push(format!("Recall: recent context (last {} messages)", limit))
                },
            }
        } else {
            lines.push("Recall: not used".to_string());
        }

        if let Some(invocation) = output.tool_invocations.last() {
            let status = if invocation.success { "ok" } else { "err" };
            lines.push(format!("Tool: {} ({})", invocation.name, status));
        } else {
            lines.push("Tool: idle".to_string());
        }

        let mut third_line = String::new();
        if let Some(usage) = &output.token_usage {
            third_line.push_str(&format!(
                "Tokens: P {} C {} T {}",
                usage.prompt_tokens, usage.completion_tokens, usage.total_tokens
            ));
        }

        if let Some(reason) = &output.finish_reason {
            if !third_line.is_empty() {
                third_line.push_str(" | ");
            }
            third_line.push_str(&format!("Finish: {}", reason));
        }

        if third_line.is_empty() {
            third_line.push_str("Finish: pending");
        }
        lines.push(third_line);

        if let Some(cortex) = &output.cortex {
            let mode = match cortex.mode {
                CortexMode::Off => "off",
                CortexMode::Observe => "observe",
                CortexMode::Advise => "advise",
                CortexMode::Standalone => "standalone",
            };
            lines.push(if cortex.signals.healthy {
                format!(
                    "Cortex: {mode} | novelty {:.2} | route {} | reward {:+.2}",
                    cortex.signals.novelty, cortex.chosen_route, cortex.reward
                )
            } else {
                format!("Cortex: {mode} | unhealthy | route {}", cortex.chosen_route)
            });
        }

        lines
    }

    fn set_status_idle(&mut self) {
        self.status_message = "Status: awaiting input".to_string();
    }

    fn update_status_for_command(&mut self, command: &Command) {
        self.status_message = self.status_message_for_command(command);
    }

    fn status_message_for_command(&self, command: &Command) -> String {
        match command {
            Command::Provider(None) => format!(
                "Status: current model provider '{}'",
                self.config.model.provider
            ),
            Command::Model(None) => {
                format!("Status: current model '{}'", self.active_model_name())
            },
            _ => command_status(command),
        }
    }

    fn active_model_provider(&self) -> &str {
        self.config.model.provider.as_str()
    }

    fn active_model_name(&self) -> String {
        if let Some(model_name) = self.config.model.model_name.as_deref() {
            format!("{}/{}", self.config.model.provider, model_name)
        } else {
            self.config.model.provider.clone()
        }
    }

    fn apply_model_override(
        &mut self,
        provider: Option<&str>,
        model_name: Option<&str>,
    ) -> Result<()> {
        let active_name = self
            .registry
            .active_name()
            .context("No active agent is configured")?;
        let mut profile = self
            .registry
            .get(&active_name)
            .context("Active agent profile not found")?;

        let mut next_config = self.config.clone();
        if let Some(next_provider) = provider {
            let normalized_provider = next_provider.to_lowercase();
            if ProviderKind::from_str(&normalized_provider).is_none() {
                return Err(anyhow!("Unknown model provider: {}", next_provider));
            }
            profile.model_provider = Some(normalized_provider.clone());
            next_config.model.provider = normalized_provider;
        }

        if let Some(next_model) = model_name {
            let next_model = next_model.trim();
            if next_model.is_empty() {
                return Err(anyhow!("Model name cannot be empty"));
            }
            profile.model_name = Some(next_model.to_string());
            next_config.model.model_name = Some(next_model.to_string());
        }

        profile.validate()?;

        let session_id = self.agent.session_id().to_string();
        let speak_enabled = self.speech_enabled.load(Ordering::Relaxed);

        let mut builder = AgentBuilder::new()
            .with_profile(profile.clone())
            .with_config(next_config.clone())
            .with_persistence(self.persistence.clone())
            .with_agent_name(active_name.clone())
            .with_session_id(session_id)
            .with_speak_responses(speak_enabled);
        if let Some(engine_type) = self.engine_override {
            builder = builder.with_engine_type(engine_type);
        }
        let mut next_agent = builder.build()?;
        next_agent.configure_jobs(next_config.clone(), self.jobs.clone())?;
        next_agent.set_approval_override(self.approval_override);
        next_agent.set_plan_mode(self.plan_mode_active);

        self.config = next_config;
        self.registry.upsert(active_name, profile)?;
        self.agent = next_agent;
        self.agent.set_speak_responses(speak_enabled);
        self.refresh_init_gate()?;
        Ok(())
    }

    fn pad_line_to_width(line: &str, width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        let truncated: String = line.chars().take(width).collect();
        let truncated_len = truncated.chars().count();
        if truncated_len >= width {
            return truncated;
        }
        let mut padded = truncated;
        padded.push_str(&" ".repeat(width - truncated_len));
        padded
    }

    fn reasoning_display_lines(&self, width: usize) -> Vec<String> {
        (0..3)
            .map(|idx| {
                let content = self
                    .reasoning_messages
                    .get(idx)
                    .map(String::as_str)
                    .unwrap_or("");
                Self::pad_line_to_width(content, width)
            })
            .collect()
    }

    fn status_display_line(&self, width: usize) -> String {
        let status = if self.plan_mode_active {
            format!("PLAN MODE ACTIVE | {}", self.status_message)
        } else {
            self.status_message.clone()
        };
        let status = format!(
            "Effort: {} | {status}",
            self.agent
                .effort()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "default".into())
        );
        Self::pad_line_to_width(&status, width)
    }

    fn input_display_width(&self) -> usize {
        let terminal_width = terminal_size().map(|(w, _)| w.0 as usize).unwrap_or(80);
        let prompt_len = self.config.ui.prompt.chars().count();
        if terminal_width <= prompt_len {
            1
        } else {
            terminal_width - prompt_len
        }
    }

    async fn render_reasoning_prompt(&self, stdout: &mut io::Stdout) -> Result<()> {
        let width = self.input_display_width();
        for line in self.reasoning_display_lines(width) {
            stdout.write_all(line.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
        }
        stdout.write_all(b"\n").await?;
        let status_line = self.status_display_line(width);
        stdout.write_all(status_line.as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        if self.plan_mode_active {
            stdout.write_all(b"[PLAN] ").await?;
        }
        stdout.write_all(self.config.ui.prompt.as_bytes()).await?;
        stdout.flush().await?;
        Ok(())
    }

    async fn render_status_line(&self, stdout: &mut io::Stdout) -> Result<()> {
        let width = self.input_display_width();
        let status_line = self.status_display_line(width);
        stdout.write_all(status_line.as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
        Ok(())
    }

    fn refresh_init_gate(&mut self) -> Result<()> {
        let messages = self.persistence.list_messages(self.agent.session_id(), 1)?;
        self.init_allowed = messages.is_empty();
        Ok(())
    }

    /// Optionally stream the assistant response to the selected speech backend.
    pub fn maybe_speak_response(&self, text: &str) {
        if !self.speech_enabled.load(Ordering::Relaxed) {
            return;
        }

        self.speech.speak(&self.config.audio.tts, text);
    }

    /// Shared toggle state for controls received while an agent turn is running.
    pub fn speech_flag(&self) -> Arc<AtomicBool> {
        self.speech_enabled.clone()
    }

    /// Await speech for one-shot commands that otherwise exit immediately.
    pub async fn speak_response_and_wait(&self, text: &str) -> Result<()> {
        if self.speech_enabled.load(Ordering::Relaxed) {
            self.speech
                .speak_and_wait(&self.config.audio.tts, text)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }
}

async fn run_background_transcription(
    provider: Arc<dyn TranscriptionProvider>,
    config: crate::agent::TranscriptionConfig,
    provider_name: String,
    mut stop_rx: mpsc::UnboundedReceiver<()>,
    chunks_tx: mpsc::UnboundedSender<String>,
) {
    use crate::agent::TranscriptionEvent;
    // Start transcription
    let stream_result = provider.start_transcription(&config).await;

    match stream_result {
        Ok(mut stream) => {
            println!("\n[Transcription] Started using {}", provider_name);

            loop {
                tokio::select! {
                    // Check for stop signal
                    _ = stop_rx.recv() => {
                        println!("\n[Transcription] Stopped by user");
                        break;
                    }
                    // Process transcription events
                    event = stream.next() => {
                        match event {
                            Some(Ok(TranscriptionEvent::Started { .. })) => {
                                // Already logged above
                            }
                            Some(Ok(TranscriptionEvent::Transcription { chunk_id, text, .. })) => {
                                println!("[Transcription] Chunk {}: {}", chunk_id, text);
                                let _ = chunks_tx.send(text);
                            }
                            Some(Ok(TranscriptionEvent::Error { chunk_id, message })) => {
                                eprintln!("[Transcription] Error in chunk {}: {}", chunk_id, message);
                            }
                            Some(Ok(TranscriptionEvent::Completed { total_chunks, .. })) => {
                                println!("[Transcription] Completed. Processed {} chunks.", total_chunks);
                                break;
                            }
                            Some(Err(e)) => {
                                eprintln!("[Transcription] Error: {}", e);
                                break;
                            }
                            None => {
                                break;
                            }
                        }
                    }
                }
            }
        },
        Err(e) => {
            eprintln!("[Transcription] Failed to start: {}", e);
        },
    }
}

async fn write_repl_output(stdout: &mut io::Stdout, out: Option<String>) -> Result<bool> {
    let Some(out) = out else {
        return Ok(false);
    };
    if out == "__QUIT__" {
        return Ok(true);
    }
    stdout.write_all(out.as_bytes()).await?;
    if !out.ends_with('\n') {
        stdout.write_all(b"\n").await?;
    }
    stdout.flush().await?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentOutput;
    use crate::agent::core::{MemoryRecallStats, MemoryRecallStrategy, ToolInvocation};
    use crate::agent::model::TokenUsage;
    use crate::agent::safety::SafetyStats;
    use crate::config::{
        AudioConfig, AuthConfig, DatabaseConfig, LoggingConfig, ModelConfig, PluginConfig,
        SafetyConfig, SyncConfig, UiConfig,
    };
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn pad_line_to_width_padding_and_truncation() {
        // Padding shorter string
        let padded = CliState::pad_line_to_width("abc", 5);
        assert_eq!(padded, "abc  ");

        // Exact width should be unchanged
        let exact = CliState::pad_line_to_width("hello", 5);
        assert_eq!(exact, "hello");

        // Truncation should occur cleanly by character boundaries
        let truncated = CliState::pad_line_to_width("helloworld", 4);
        assert_eq!(truncated, "hell");

        // Zero width should return empty string
        let zero = CliState::pad_line_to_width("anything", 0);
        assert_eq!(zero, "");

        // Unicode characters: ensure we truncate/pad by chars, not bytes
        let unicode_trunc = CliState::pad_line_to_width("🔥fire", 2);
        assert_eq!(unicode_trunc, "🔥f");

        let unicode_pad = CliState::pad_line_to_width("🔥", 3);
        assert_eq!(unicode_pad, "🔥  ");
    }

    #[test]
    fn test_parse_commands() {
        assert_eq!(parse_command("/help"), Command::Help);
        assert_eq!(parse_command("/quit"), Command::Quit);
        assert_eq!(parse_command("/config reload"), Command::ConfigReload);
        assert_eq!(parse_command("/config show"), Command::ConfigShow);
        assert_eq!(parse_command("/agents"), Command::ListAgents);
        assert_eq!(parse_command("/list"), Command::ListAgents);
        assert_eq!(parse_command("/init"), Command::Init(None));
        assert_eq!(
            parse_command("/init --plugins=rust-cargo"),
            Command::Init(Some(vec!["rust-cargo".to_string()]))
        );
        assert_eq!(
            parse_command("/init --plugins=rust-cargo,python"),
            Command::Init(Some(vec!["rust-cargo".to_string(), "python".to_string()]))
        );
        assert_eq!(
            parse_command("/switch coder"),
            Command::SwitchAgent("coder".into())
        );
        assert_eq!(
            parse_command("/memory show 5"),
            Command::MemoryShow(Some(5))
        );
        assert_eq!(parse_command("/session list"), Command::SessionList);
        assert_eq!(parse_command("/session new"), Command::SessionNew(None));
        assert_eq!(
            parse_command("/session new s2"),
            Command::SessionNew(Some("s2".into()))
        );
        assert_eq!(
            parse_command("/session switch abc"),
            Command::SessionSwitch("abc".into())
        );
        assert_eq!(
            parse_command("/spec run plan.spec"),
            Command::RunSpec(PathBuf::from("plan.spec"))
        );
        assert_eq!(
            parse_command("/spec nested/path/my.spec"),
            Command::RunSpec(PathBuf::from("nested/path/my.spec"))
        );
        assert_eq!(parse_command("/speak"), Command::SpeechToggle(None));
        assert_eq!(
            parse_command("/speak on"),
            Command::SpeechToggle(Some(true))
        );
        assert_eq!(
            parse_command("/provider mock"),
            Command::Provider(Some("mock".to_string()))
        );
        assert_eq!(parse_command("/provider"), Command::Provider(None));
        assert_eq!(
            parse_command("/model gpt-5"),
            Command::Model(Some("gpt-5".to_string()))
        );
        assert_eq!(parse_command("/model"), Command::Model(None));
        assert_eq!(parse_command("hello"), Command::Message("hello".into()));
        assert_eq!(parse_command("   "), Command::Empty);
    }

    #[test]
    fn parse_file_safety_commands() {
        assert_eq!(parse_command("/undo"), Command::Undo(None));
        assert_eq!(parse_command("/undo 3"), Command::Undo(Some("3".into())));
        assert_eq!(parse_command("/undo list"), Command::Checkpoints);
        assert_eq!(parse_command("/checkpoints"), Command::Checkpoints);
        assert_eq!(parse_command("/diff"), Command::Diff);
        assert_eq!(parse_command("/review"), Command::Review(None));
        assert_eq!(
            parse_command("/a2a send peer hi there"),
            Command::A2a("send peer hi there".into())
        );
        assert_eq!(parse_command("/a2a"), Command::A2a(String::new()));
        assert!(command_status(&Command::A2a(String::new())).contains("A2A"));
        assert_eq!(
            parse_command("/review src/lib.rs"),
            Command::Review(Some("src/lib.rs".into()))
        );
        assert_eq!(
            parse_command("/review HEAD~2..HEAD"),
            Command::Review(Some("HEAD~2..HEAD".into()))
        );
        assert!(command_status(&Command::Review(None)).contains("read-only"));
    }

    #[test]
    fn goal_and_coordinate_commands_parse() {
        assert_eq!(
            parse_command("/goal \"ship the parser\" --budget 2000"),
            Command::Goal(GoalCommand::Start {
                objective: "ship the parser".into(),
                budget: Some(2000),
            })
        );
        assert_eq!(
            parse_command("/goal fix   the flaky test"),
            Command::Goal(GoalCommand::Start {
                objective: "fix the flaky test".into(),
                budget: None,
            })
        );
        assert_eq!(parse_command("/goal"), Command::Goal(GoalCommand::Status));
        assert_eq!(
            parse_command("/goal status"),
            Command::Goal(GoalCommand::Status)
        );
        assert_eq!(
            parse_command("/goal pause"),
            Command::Goal(GoalCommand::Pause)
        );
        assert_eq!(
            parse_command("/goal clear"),
            Command::Goal(GoalCommand::Clear)
        );
        assert_eq!(
            parse_command("/goal resume"),
            Command::Goal(GoalCommand::Resume { budget: None })
        );
        assert_eq!(
            parse_command("/goal resume --budget 50_000"),
            Command::Goal(GoalCommand::Resume {
                budget: Some(50_000)
            })
        );
        // A keyword followed by more words is an objective, not a control.
        assert_eq!(
            parse_command("/goal status page for the api"),
            Command::Goal(GoalCommand::Start {
                objective: "status page for the api".into(),
                budget: None,
            })
        );
        for bad in [
            "/goal --budget 10",
            "/goal x --budget",
            "/goal x --budget lots",
            "/goal x --budget 0",
            "/goal x --concurrency 2",
            "/goal resume now",
        ] {
            assert!(matches!(parse_command(bad), Command::Error(_)), "{bad}");
        }
        assert_eq!(
            parse_command("/coordinate split the work --budget 9000 --concurrency 3"),
            Command::Coordinate {
                objective: "split the work".into(),
                budget: Some(9000),
                concurrency: Some(3),
            }
        );
        for bad in [
            "/coordinate",
            "/coordinate x --concurrency 0",
            "/coordinate x --wat",
        ] {
            assert!(matches!(parse_command(bad), Command::Error(_)), "{bad}");
        }
        assert!(command_status(&Command::Goal(GoalCommand::Pause)).contains("pausing"));
        assert!(formatting::render_help().contains("/goal resume [--budget <new-total>]"));
        assert!(formatting::render_help().contains("/coordinate <objective>"));
    }

    #[tokio::test]
    async fn test_provider_and_model_commands() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("cli_provider_model.duckdb");

        let mut agents = HashMap::new();
        agents.insert("test".to_string(), AgentProfile::default());

        let config = AppConfig {
            database: DatabaseConfig { path: db_path },
            model: ModelConfig {
                provider: "mock".into(),
                model_name: Some("mock-default".into()),
                code_model: None,
                embeddings_model: None,
                api_key_source: None,
                temperature: 0.7,
                default_effort: None,
                effort_routes: Default::default(),
                ..ModelConfig::default()
            },
            embeddings: None,
            ui: UiConfig {
                prompt: "> ".into(),
                theme: "default".into(),
                osc52: Default::default(),
            },
            logging: LoggingConfig {
                level: "info".into(),
            },
            audio: AudioConfig::default(),
            mesh: crate::config::MeshConfig::default(),
            plugins: PluginConfig::default(),
            sync: SyncConfig::default(),
            auth: AuthConfig::default(),
            safety: SafetyConfig::default(),
            approval: Default::default(),
            goals: Default::default(),
            a2a: Default::default(),
            skills: Default::default(),
            mcp: Default::default(),
            agents,
            default_agent: Some("test".into()),
        };

        let mut cli = CliState::new_with_config(config).unwrap();

        let status = cli.handle_line("/provider").await.unwrap().unwrap();
        assert!(status.contains("Current model provider: mock"));

        let switched = cli.handle_line("/provider mock").await.unwrap().unwrap();
        assert!(switched.contains("Model provider switched to 'mock'"));
        assert_eq!(cli.config.model.provider, "mock");

        let switched_model = cli.handle_line("/model mock-test").await.unwrap().unwrap();
        assert!(switched_model.contains("Model switched to 'mock/mock-test'"));
        assert_eq!(cli.config.model.model_name.as_deref(), Some("mock-test"));

        let status_model = cli.handle_line("/model").await.unwrap().unwrap();
        assert!(status_model.contains("Current model: mock/mock-test"));

        let invalid = cli.handle_line("/provider not-a-provider").await;
        assert!(invalid.is_err());
        assert_eq!(cli.config.model.provider, "mock");
    }

    #[test]
    fn reasoning_messages_default() {
        let output = AgentOutput {
            response: String::new(),
            response_message_id: None,
            token_usage: None,
            tool_invocations: Vec::new(),
            finish_reason: None,
            recall_stats: None,
            run_id: "run-default".to_string(),
            next_action: None,
            reasoning: None,
            reasoning_summary: None,
            graph_debug: None,
            safety: SafetyStats::default(),
            cortex: None,
        };
        let lines = CliState::format_reasoning_messages(&output);
        assert_eq!(
            lines,
            vec![
                "Recall: not used".to_string(),
                "Tool: idle".to_string(),
                "Finish: pending".to_string()
            ]
        );
    }

    #[test]
    fn reasoning_messages_with_details() {
        let stats = MemoryRecallStats {
            strategy: MemoryRecallStrategy::Semantic {
                requested: 5,
                returned: 2,
            },
            matches: Vec::new(),
        };
        let invocation = ToolInvocation {
            name: "search".to_string(),
            arguments: json!({}),
            success: true,
            output: Some("ok".to_string()),
            error: None,
        };
        let output = AgentOutput {
            response: String::new(),
            response_message_id: None,
            token_usage: None,
            tool_invocations: vec![invocation],
            finish_reason: Some("stop".to_string()),
            recall_stats: Some(stats),
            run_id: "run-details".to_string(),
            next_action: None,
            reasoning: None,
            reasoning_summary: None,
            graph_debug: None,
            safety: SafetyStats::default(),
            cortex: None,
        };
        let lines = CliState::format_reasoning_messages(&output);
        assert!(lines[0].starts_with("Recall: semantic"));
        assert!(lines[1].contains("search"));
        assert_eq!(lines[2], "Finish: stop");
    }

    #[test]
    fn reasoning_messages_tokens() {
        let usage = TokenUsage {
            prompt_tokens: 4,
            completion_tokens: 6,
            total_tokens: 10,
            cached_tokens: 0,
        };
        let output = AgentOutput {
            response: String::new(),
            response_message_id: None,
            token_usage: Some(usage),
            tool_invocations: Vec::new(),
            finish_reason: None,
            recall_stats: None,
            run_id: "run-tokens".to_string(),
            next_action: None,
            reasoning: None,
            reasoning_summary: None,
            graph_debug: None,
            safety: SafetyStats::default(),
            cortex: None,
        };
        let lines = CliState::format_reasoning_messages(&output);
        assert_eq!(lines[2], "Tokens: P 4 C 6 T 10");
    }

    #[test]
    fn reasoning_messages_combined() {
        let usage = TokenUsage {
            prompt_tokens: 10,
            completion_tokens: 20,
            total_tokens: 30,
            cached_tokens: 0,
        };
        let output = AgentOutput {
            response: String::new(),
            response_message_id: None,
            token_usage: Some(usage),
            tool_invocations: Vec::new(),
            finish_reason: Some("stop".to_string()),
            recall_stats: None,
            run_id: "run-combined".to_string(),
            next_action: None,
            reasoning: None,
            reasoning_summary: None,
            graph_debug: None,
            safety: SafetyStats::default(),
            cortex: None,
        };
        let lines = CliState::format_reasoning_messages(&output);
        assert_eq!(lines[2], "Tokens: P 10 C 20 T 30 | Finish: stop");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn reasoning_messages_show_cortex_signals() {
        use crate::agent::core::cortex::{CortexTurnRecord, TurnOutcome};
        use crate::config::agent::CortexMode;
        let mut signals = crate::neocortex::CortexSignals::unhealthy(2);
        signals.healthy = true;
        signals.novelty = 0.42;
        let mut output = AgentOutput {
            response: String::new(),
            response_message_id: None,
            token_usage: None,
            tool_invocations: Vec::new(),
            finish_reason: None,
            recall_stats: None,
            run_id: "run-cortex".to_string(),
            next_action: None,
            reasoning: None,
            reasoning_summary: None,
            graph_debug: None,
            safety: SafetyStats::default(),
            cortex: Some(CortexTurnRecord {
                mode: CortexMode::Observe,
                signals,
                outcome: TurnOutcome::default(),
                reward: 0.2,
                route_label: None,
                chosen_route: "main".to_string(),
            }),
        };
        let lines = CliState::format_reasoning_messages(&output);
        assert_eq!(
            lines[3],
            "Cortex: observe | novelty 0.42 | route main | reward +0.20"
        );
        output.cortex.as_mut().unwrap().signals.healthy = false;
        let lines = CliState::format_reasoning_messages(&output);
        assert_eq!(lines[3], "Cortex: observe | unhealthy | route main");
    }

    // #[tokio::test]
    #[allow(dead_code)]
    async fn test_cli_smoke() {
        // Force plain text mode for consistent test output
        formatting::set_plain_text_mode(true);

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("cli.duckdb");

        // Minimal config with one agent
        let mut agents = HashMap::new();
        agents.insert("test".to_string(), AgentProfile::default());

        let config = AppConfig {
            database: DatabaseConfig { path: db_path },
            model: ModelConfig {
                provider: "mock".into(),
                model_name: None,
                code_model: None,
                embeddings_model: None,
                api_key_source: None,
                temperature: 0.7,
                default_effort: None,
                effort_routes: Default::default(),
                ..ModelConfig::default()
            },
            embeddings: None,
            ui: UiConfig {
                prompt: "> ".into(),
                theme: "default".into(),
                osc52: Default::default(),
            },
            logging: LoggingConfig {
                level: "info".into(),
            },
            audio: AudioConfig::default(),
            mesh: crate::config::MeshConfig::default(),
            plugins: PluginConfig::default(),
            sync: SyncConfig::default(),
            auth: AuthConfig::default(),
            safety: SafetyConfig::default(),
            approval: Default::default(),
            goals: Default::default(),
            a2a: Default::default(),
            skills: Default::default(),
            mcp: Default::default(),
            agents,
            default_agent: Some("test".into()),
        };

        let mut cli = CliState::new_with_config(config).unwrap();

        // Send a user message
        let out1 = cli.handle_line("hello").await.unwrap().unwrap();
        assert!(!out1.is_empty()); // mock response

        // Memory show should show the last two messages
        let out2 = cli.handle_line("/memory show 10").await.unwrap().unwrap();
        assert!(out2.contains("user:"));
        assert!(out2.contains("assistant:"));

        // Start a new session and ensure it switches
        let out3 = cli.handle_line("/session new s2").await.unwrap().unwrap();
        assert!(out3.contains("s2"));

        // Send another message in new session
        let _ = cli.handle_line("hi").await.unwrap().unwrap();

        // List sessions should include s2
        let out4 = cli.handle_line("/session list").await.unwrap().unwrap();
        assert!(out4.contains("s2"));
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "SystemConfiguration unavailable in sandboxed macOS runners"
    )]
    #[tokio::test]
    async fn test_list_agents_command() {
        // Force plain text mode for consistent test output
        formatting::set_plain_text_mode(true);

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("cli_agents.duckdb");

        // Config with multiple agents
        let mut agents = HashMap::new();
        agents.insert("coder".to_string(), AgentProfile::default());
        agents.insert("researcher".to_string(), AgentProfile::default());

        let config = AppConfig {
            database: DatabaseConfig { path: db_path },
            model: ModelConfig {
                provider: "mock".into(),
                model_name: None,
                code_model: None,
                embeddings_model: None,
                api_key_source: None,
                temperature: 0.7,
                default_effort: None,
                effort_routes: Default::default(),
                ..ModelConfig::default()
            },
            embeddings: None,
            ui: UiConfig {
                prompt: "> ".into(),
                theme: "default".into(),
                osc52: Default::default(),
            },
            logging: LoggingConfig {
                level: "info".into(),
            },
            audio: AudioConfig::default(),
            mesh: crate::config::MeshConfig::default(),
            plugins: PluginConfig::default(),
            sync: SyncConfig::default(),
            auth: AuthConfig::default(),
            safety: SafetyConfig::default(),
            approval: Default::default(),
            goals: Default::default(),
            a2a: Default::default(),
            skills: Default::default(),
            mcp: Default::default(),
            agents,
            default_agent: Some("coder".into()),
        };

        let mut cli = CliState::new_with_config(config).unwrap();

        // Test /agents command
        let out = cli.handle_line("/agents").await.unwrap().unwrap();
        assert!(out.contains("Available agents:"));
        assert!(out.contains("coder"));
        assert!(out.contains("researcher"));
        assert!(out.contains("(active)")); // coder should be marked active

        // Test /list alias
        let out2 = cli.handle_line("/list").await.unwrap().unwrap();
        assert!(out2.contains("Available agents:"));
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "SystemConfiguration unavailable in sandboxed macOS runners"
    )]
    #[tokio::test]
    async fn test_config_show_command() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("cli_config.duckdb");

        let mut agents = HashMap::new();
        agents.insert("test".to_string(), AgentProfile::default());

        let config = AppConfig {
            database: DatabaseConfig {
                path: db_path.clone(),
            },
            model: ModelConfig {
                provider: "mock".into(),
                model_name: Some("test-model".into()),
                code_model: None,
                embeddings_model: None,
                api_key_source: None,
                temperature: 0.8,
                default_effort: None,
                effort_routes: Default::default(),
                ..ModelConfig::default()
            },
            embeddings: None,
            ui: UiConfig {
                prompt: "> ".into(),
                theme: "dark".into(),
                osc52: Default::default(),
            },
            logging: LoggingConfig {
                level: "debug".into(),
            },
            audio: AudioConfig::default(),
            mesh: crate::config::MeshConfig::default(),
            plugins: PluginConfig::default(),
            sync: SyncConfig::default(),
            auth: AuthConfig::default(),
            safety: SafetyConfig::default(),
            approval: Default::default(),
            goals: Default::default(),
            a2a: Default::default(),
            skills: Default::default(),
            mcp: Default::default(),
            agents,
            default_agent: Some("test".into()),
        };

        let mut cli = CliState::new_with_config(config).unwrap();

        // Test /config show command
        let out = cli.handle_line("/config show").await.unwrap().unwrap();
        assert!(out.contains("Configuration loaded:"));
        assert!(out.contains("Model Provider: mock"));
        assert!(out.contains("Model Name: test-model"));
        assert!(out.contains("Temperature: 0.8"));
        assert!(out.contains("Logging Level: debug"));
        assert!(out.contains("UI Theme: dark"));
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "SystemConfiguration unavailable in sandboxed macOS runners"
    )]
    #[tokio::test]
    async fn test_help_command() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("cli_help.duckdb");

        let mut agents = HashMap::new();
        agents.insert("test".to_string(), AgentProfile::default());

        let config = AppConfig {
            database: DatabaseConfig { path: db_path },
            model: ModelConfig {
                provider: "mock".into(),
                model_name: None,
                code_model: None,
                embeddings_model: None,
                api_key_source: None,
                temperature: 0.7,
                default_effort: None,
                effort_routes: Default::default(),
                ..ModelConfig::default()
            },
            embeddings: None,
            ui: UiConfig {
                prompt: "> ".into(),
                theme: "default".into(),
                osc52: Default::default(),
            },
            logging: LoggingConfig {
                level: "info".into(),
            },
            audio: AudioConfig::default(),
            mesh: crate::config::MeshConfig::default(),
            plugins: PluginConfig::default(),
            sync: SyncConfig::default(),
            auth: AuthConfig::default(),
            safety: SafetyConfig::default(),
            approval: Default::default(),
            goals: Default::default(),
            a2a: Default::default(),
            skills: Default::default(),
            mcp: Default::default(),
            agents,
            default_agent: Some("test".into()),
        };

        let mut cli = CliState::new_with_config(config).unwrap();

        // Test /help command - output now includes markdown formatting
        let out = cli.handle_line("/help").await.unwrap().unwrap();
        assert!(out.contains("Commands") || out.contains("SpecAI"));
        assert!(out.contains("/config show") || out.contains("config"));
        assert!(out.contains("/agents") || out.contains("agents"));
        assert!(out.contains("/list") || out.contains("list"));
    }
}
