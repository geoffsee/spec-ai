use anyhow::Result;
use spec_ai_core::agent::model::TokenUsage;
use spec_ai_core::agent::{EngineType, ImageAttachment};
use spec_ai_core::cli::{CliState, Command, formatting, parse_command};
use spec_ai_core::config::ApprovalMode;
use spec_ai_core::spec::AgentSpec;
use spec_ai_core::types::Message;
use spec_ai_supervisor::JobBackend;
use std::path::PathBuf;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Requests sent from the UI to the backend worker.
#[derive(Debug)]
pub enum BackendRequest {
    Submit {
        input: String,
        images: Vec<ImageAttachment>,
    },
    /// Job inspection and cancellation; served even while a turn is running.
    JobControl { input: String },
    /// Toggle speech even while an agent turn is running.
    SpeechToggle { mode: Option<bool> },
    /// Cancel and clean up owned jobs, then stop the backend.
    Shutdown {
        done: tokio::sync::oneshot::Sender<()>,
    },
}

/// Events emitted by the backend worker to drive the UI.
#[derive(Debug)]
pub enum BackendEvent {
    JobUpdate {
        notice: spec_ai_supervisor::JobNotice,
    },
    JobControlResult {
        text: String,
    },
    ApprovalRequested {
        request: spec_ai_core::agent::output::ToolApprovalRequest,
    },
    RunStatus {
        status: String,
    },
    /// The backend started an agent turn on its own because background jobs failed.
    JobFollowUp {
        text: String,
    },
    /// A tool call started; it becomes the latest running activity entry.
    ActivityStarted {
        tool_name: String,
        arguments: serde_json::Value,
    },
    ActivityApproval {
        tool_name: String,
        approved: bool,
    },
    ActivityOutput {
        stream: spec_ai_core::tools::ToolOutputStream,
        chunk: String,
    },
    ActivityFinished {
        success: bool,
        output: Option<String>,
        error: Option<String>,
    },
    Initialized {
        agent: Option<String>,
        active_model: Option<String>,
        yolo_mode_active: bool,
        messages: Vec<Message>,
        reasoning: Vec<String>,
        token_usage: Option<TokenUsage>,
        status: String,
    },
    CommandResult {
        agent: Option<String>,
        active_model: Option<String>,
        response: Option<String>,
        new_messages: Vec<Message>,
        reasoning: Vec<String>,
        token_usage: Option<TokenUsage>,
        status: String,
    },
    /// Signals the start of a streaming response
    StreamStart,
    /// Incremental text chunk from the streaming response
    StreamDelta {
        content: String,
    },
    /// Signals the end of a streaming response
    StreamEnd {
        #[allow(dead_code)]
        new_messages: Vec<Message>,
        agent: Option<String>,
        active_model: Option<String>,
        reasoning: Vec<String>,
        token_usage: Option<TokenUsage>,
        status: String,
    },
    Error {
        context: String,
        message: String,
    },
    Quit,
}

/// Handle containing the channels used by the TUI to talk to the backend worker.
pub struct BackendHandle {
    pub request_tx: UnboundedSender<BackendRequest>,
    pub event_rx: UnboundedReceiver<BackendEvent>,
}

/// Spawn the backend worker that owns CliState and performs all agent operations.
pub fn spawn_backend(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
) -> Result<BackendHandle> {
    let (request_tx, mut request_rx) = unbounded_channel();
    let (event_tx, event_rx) = unbounded_channel();

    let config_path = config_path.clone();
    tokio::spawn(async move {
        if let Err(err) = run_backend_loop(
            &mut request_rx,
            &event_tx,
            config_path,
            engine,
            approval_override,
        )
        .await
        {
            let _ = event_tx.send(BackendEvent::Error {
                context: "startup".to_string(),
                message: err.to_string(),
            });
        }
    });

    Ok(BackendHandle {
        request_tx,
        event_rx,
    })
}

async fn run_backend_loop(
    request_rx: &mut UnboundedReceiver<BackendRequest>,
    event_tx: &UnboundedSender<BackendEvent>,
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
) -> Result<()> {
    // Force plain text output so we can render cleanly in our own UI.
    formatting::set_plain_text_mode(true);

    // UI04: backend startup (CLI state init, MCP load, history load).
    let init_started = std::time::Instant::now();
    let mut cli_state = initialize_cli_state(config_path, engine)?;
    let mut speech_errors = cli_state.speech.subscribe();
    cli_state.set_approval_override(approval_override);
    cli_state.agent.load_mcp(&cli_state.config.mcp).await?;
    let _ = cli_state.agent.load_history(200);
    spec_ai_otel::instrument::record_histogram(
        "tui.backend.init",
        init_started.elapsed().as_secs_f64() * 1000.0,
        &[spec_ai_otel::KeyValue::new("outcome", "success")],
    );

    let (agent_name, active_model) = active_agent_and_model(&cli_state);
    let initial_messages = cli_state.agent.conversation_history().to_vec();
    cli_state.status_message = "Status: awaiting input".to_string();

    let _ = event_tx.send(BackendEvent::Initialized {
        agent: agent_name,
        active_model,
        yolo_mode_active: approval_override == Some(ApprovalMode::AllowAll),
        messages: initial_messages,
        reasoning: cli_state.reasoning_messages.clone(),
        token_usage: cli_state.last_token_usage.clone(),
        status: cli_state.status_message.clone(),
    });

    let jobs = cli_state.jobs.clone();
    let mut notices = jobs.backend.subscribe();
    // One long-lived approval route, so job approvals reach the UI while idle too.
    let (approval_tx, mut approval_rx) = unbounded_channel();
    cli_state
        .agent
        .set_approval_sender(Some(approval_tx.clone()));

    let mut follow_ups = JobFollowUps::default();
    let mut follow_up: Option<String> = None;

    loop {
        let request = if let Some(input) = follow_up.take() {
            BackendRequest::Submit {
                input,
                images: Vec::new(),
            }
        } else {
            let request = tokio::select! {
                request = request_rx.recv() => match request {
                    Some(request) => request,
                    None => break,
                },
                Ok(notice) = notices.recv() => {
                    let failed = notice.session_id == cli_state.agent.session_id()
                        && spec_ai_core::jobs::is_reportable_failure(notice.state);
                    let _ = event_tx.send(BackendEvent::JobUpdate { notice });
                    if failed {
                        follow_up = follow_ups.next(&jobs, cli_state.agent.session_id(), event_tx);
                    }
                    continue;
                }
                Some(request) = approval_rx.recv() => {
                    let _ = event_tx.send(BackendEvent::ApprovalRequested { request });
                    continue;
                }
                Ok(message) = speech_errors.recv() => {
                    let _ = event_tx.send(BackendEvent::JobControlResult { text: format!("[Speech] {message}") });
                    continue;
                }
                _ = event_tx.closed() => break,
            };
            if matches!(request, BackendRequest::Submit { .. }) {
                follow_ups.reset();
            }
            request
        };
        let (input, images) = match request {
            BackendRequest::Submit { input, images } => (input, images),
            BackendRequest::JobControl { input } => {
                let session = cli_state.agent.session_id().to_string();
                send_job_control(&jobs, &session, &input, event_tx).await;
                continue;
            },
            BackendRequest::SpeechToggle { mode } => (
                format!(
                    "/speak {}",
                    match mode {
                        Some(true) => "on",
                        Some(false) => "off",
                        None => "toggle",
                    }
                ),
                Vec::new(),
            ),
            BackendRequest::Shutdown { done } => {
                let _ = cli_state.shutdown_jobs().await;
                let _ = done.send(());
                return Ok(());
            },
        };
        let command = parse_command(&input);
        let request_kind = command_kind_label(&command);
        let request_started = std::time::Instant::now();
        cli_state.status_message = status_message_for_cli_state(&cli_state, &command);
        let start_len = cli_state.agent.conversation_history().len();

        if matches!(command, Command::Message(_) | Command::RunSpec(_)) {
            let speech = cli_state.speech.clone();
            let speech_flag = cli_state.speech_flag();
            let speech_config = cli_state.config.audio.tts.clone();
            let (run_tx, mut run_rx) = unbounded_channel();
            let session = cli_state.agent.session_id().to_string();
            cli_state.agent.set_event_sender(Some(run_tx));
            let mut first_delta_ms = None;
            let mut chunk_count = 0;
            let result = {
                let execution = execute_interactive_command(&mut cli_state, &command, &images);
                tokio::pin!(execution);
                loop {
                    tokio::select! {
                        result = &mut execution => {
                            while let Ok(event) = run_rx.try_recv() {
                                forward_run_event(event, event_tx, request_started, &mut first_delta_ms, &mut chunk_count);
                            }
                            break result;
                        }
                        Some(event) = run_rx.recv() => {
                            forward_run_event(event, event_tx, request_started, &mut first_delta_ms, &mut chunk_count);
                        }
                        Some(request) = approval_rx.recv() => {
                            let _ = event_tx.send(BackendEvent::ApprovalRequested { request });
                        }
                        Ok(message) = speech_errors.recv() => {
                            let _ = event_tx.send(BackendEvent::JobControlResult { text: format!("[Speech] {message}") });
                        }
                        Ok(notice) = notices.recv() => {
                            let _ = event_tx.send(BackendEvent::JobUpdate { notice });
                        }
                        Some(request) = request_rx.recv() => match request {
                            BackendRequest::JobControl { input } => {
                                send_job_control(&jobs, &session, &input, event_tx).await;
                            }
                            BackendRequest::Submit { .. } => {
                                let _ = event_tx.send(BackendEvent::JobControlResult {
                                    text: "A request is already running; only job commands are accepted until it finishes.".into(),
                                });
                            }
                            BackendRequest::SpeechToggle { mode } => {
                                if cfg!(target_os = "macos") {
                                    let now = match mode {
                                        Some(now) => {
                                            speech_flag.store(now, std::sync::atomic::Ordering::Relaxed);
                                            now
                                        }
                                        None => !speech_flag.fetch_xor(true, std::sync::atomic::Ordering::Relaxed),
                                    };
                                    if now {
                                        speech.prepare(&speech_config);
                                    } else {
                                        speech.stop();
                                    }
                                    let _ = event_tx.send(BackendEvent::JobControlResult {
                                        text: format!("Speech playback {}", if now { "enabled" } else { "disabled" }),
                                    });
                                }
                            }
                            BackendRequest::Shutdown { done } => {
                                speech.shutdown().await;
                                let _ = jobs.backend.shutdown(std::time::Duration::from_secs(10)).await;
                                let _ = done.send(());
                                return Ok(());
                            }
                        },
                        _ = event_tx.closed() => return Ok(()),
                    }
                }
            };
            cli_state.config.audio.speak_responses =
                speech_flag.load(std::sync::atomic::Ordering::Relaxed);
            cli_state
                .agent
                .set_speak_responses(cli_state.config.audio.speak_responses);
            cli_state.agent.set_event_sender(None);
            if let Some(ttft) = first_delta_ms {
                spec_ai_otel::instrument::record_histogram("tui.stream.ttft", ttft, &[]);
            }
            spec_ai_otel::instrument::record_counter("tui.stream.chunks", chunk_count, &[]);
            spec_ai_otel::instrument::record_histogram(
                "tui.stream.duration",
                request_started.elapsed().as_secs_f64() * 1000.0,
                &[],
            );
            match result {
                Ok(output) => {
                    cli_state.maybe_speak_response(&output.response);
                    cli_state.update_reasoning_from_output(&output);
                    let new_messages = cli_state
                        .agent
                        .conversation_history()
                        .iter()
                        .skip(start_len)
                        .cloned()
                        .collect();
                    cli_state.status_message = "Status: awaiting input".into();
                    let (agent, active_model) = active_agent_and_model(&cli_state);
                    let _ = event_tx.send(BackendEvent::StreamEnd {
                        new_messages,
                        agent,
                        active_model,
                        reasoning: cli_state.reasoning_messages.clone(),
                        token_usage: cli_state.last_token_usage.clone(),
                        status: cli_state.status_message.clone(),
                    });
                },
                Err(err) => {
                    cli_state.status_message = "Status: error".into();
                    let _ = event_tx.send(BackendEvent::Error {
                        context: input,
                        message: format!("{err:#}"),
                    });
                },
            }
        } else {
            let result = cli_state.handle_line(&input).await;
            // Session and agent switches rebuild the agent; keep approvals routed.
            cli_state
                .agent
                .set_approval_sender(Some(approval_tx.clone()));
            match result {
                Ok(output) => {
                    if output.as_deref() == Some("__QUIT__") {
                        let _ = event_tx.send(BackendEvent::Quit);
                        break;
                    }
                    let new_messages = cli_state
                        .agent
                        .conversation_history()
                        .iter()
                        .skip(start_len)
                        .cloned()
                        .collect();
                    cli_state.status_message = "Status: awaiting input".into();
                    let (agent, active_model) = active_agent_and_model(&cli_state);
                    if matches!(
                        command,
                        Command::SessionNew(_) | Command::SessionSwitch(_) | Command::ConfigReload
                    ) {
                        let _ = event_tx.send(BackendEvent::Initialized {
                            agent: agent.clone(),
                            active_model: active_model.clone(),
                            yolo_mode_active: approval_override == Some(ApprovalMode::AllowAll),
                            messages: cli_state.agent.conversation_history().to_vec(),
                            reasoning: cli_state.reasoning_messages.clone(),
                            token_usage: cli_state.last_token_usage.clone(),
                            status: cli_state.status_message.clone(),
                        });
                    }
                    let _ = event_tx.send(BackendEvent::CommandResult {
                        agent,
                        active_model,
                        response: output,
                        new_messages: if matches!(
                            command,
                            Command::SessionNew(_)
                                | Command::SessionSwitch(_)
                                | Command::ConfigReload
                        ) {
                            Vec::new()
                        } else {
                            new_messages
                        },
                        reasoning: cli_state.reasoning_messages.clone(),
                        token_usage: cli_state.last_token_usage.clone(),
                        status: cli_state.status_message.clone(),
                    });
                },
                Err(err) => {
                    cli_state.status_message = "Status: error".into();
                    let _ = event_tx.send(BackendEvent::Error {
                        context: input,
                        message: format!("{err:#}"),
                    });
                },
            }
        }
        spec_ai_otel::instrument::record_counter(
            "tui.backend.request",
            1,
            &[spec_ai_otel::KeyValue::new("kind", request_kind)],
        );
        // Failures that landed after the run's last model call.
        if matches!(command, Command::Message(_) | Command::RunSpec(_)) {
            follow_up = follow_ups.next(&jobs, cli_state.agent.session_id(), event_tx);
        }
    }

    cli_state.speech.shutdown().await;
    Ok(())
}

/// Automatic follow-up turns allowed in a row before a human message is required.
const MAX_JOB_FOLLOW_UPS: u32 = 3;

/// Consecutive automatic turns started because background jobs failed.
#[derive(Default)]
struct JobFollowUps {
    started: u32,
    limit_reported: bool,
}

impl JobFollowUps {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Prompt for a new agent turn about unreported job failures, if any. At the
    /// limit the failures stay unreported, so the next user message still carries them.
    fn next(
        &mut self,
        jobs: &spec_ai_core::jobs::JobRuntime,
        session: &str,
        event_tx: &UnboundedSender<BackendEvent>,
    ) -> Option<String> {
        if self.started >= MAX_JOB_FOLLOW_UPS {
            if !self.limit_reported && jobs.has_unreported_failures(session) {
                self.limit_reported = true;
                let _ = event_tx.send(BackendEvent::JobControlResult {
                    text: format!(
                        "A background job failed. The agent was not prompted again after {MAX_JOB_FOLLOW_UPS} automatic follow-ups; send a message to continue."
                    ),
                });
            }
            return None;
        }
        let failures = jobs.take_unreported_failures(session);
        if failures.is_empty() {
            return None;
        }
        self.started += 1;
        let input = format!(
            "Automatic notice: background jobs failed.\n{}\nDiagnose the cause, fix it, and continue the task.",
            jobs.describe_failures(session, &failures)
        );
        let _ = event_tx.send(BackendEvent::JobFollowUp {
            text: input.clone(),
        });
        Some(input)
    }
}
async fn send_job_control(
    jobs: &spec_ai_core::jobs::JobRuntime,
    session: &str,
    input: &str,
    event_tx: &UnboundedSender<BackendEvent>,
) {
    let text = match CliState::handle_job_command(jobs, session, &parse_command(input)).await {
        Ok(Some(text)) => text,
        Ok(None) => "Not a job command.".to_string(),
        Err(err) => format!("Error: {err:#}"),
    };
    let _ = event_tx.send(BackendEvent::JobControlResult { text });
}

/// Whether a line is a job control command that may run alongside a turn.
pub fn is_job_command(input: &str) -> bool {
    matches!(
        parse_command(input),
        Command::Jobs | Command::Job(_) | Command::JobOutput(_) | Command::CancelJob(_)
    )
}

async fn execute_interactive_command(
    cli_state: &mut CliState,
    command: &Command,
    images: &[ImageAttachment],
) -> Result<spec_ai_core::agent::AgentOutput> {
    cli_state
        .agent
        .set_speak_responses(cli_state.config.audio.speak_responses);
    match command {
        Command::Message(text) => {
            cli_state
                .agent
                .run_step_with_attachments(text, images)
                .await
        },
        Command::RunSpec(path) => {
            let spec = AgentSpec::from_file(path)?;
            cli_state.agent.run_spec(&spec).await
        },
        _ => anyhow::bail!("Not an agent command"),
    }
}

fn forward_run_event(
    event: spec_ai_core::agent::output::RunEvent,
    event_tx: &UnboundedSender<BackendEvent>,
    started: std::time::Instant,
    first_delta_ms: &mut Option<f64>,
    chunk_count: &mut u64,
) {
    use spec_ai_core::agent::output::RunEvent;
    let events = match event {
        RunEvent::MessageStarted { .. } => vec![BackendEvent::StreamStart],
        RunEvent::MessageDelta { content, .. } => {
            first_delta_ms.get_or_insert_with(|| started.elapsed().as_secs_f64() * 1000.0);
            *chunk_count += 1;
            vec![BackendEvent::StreamDelta { content }]
        },
        RunEvent::ToolCall {
            tool_name,
            arguments,
            ..
        } => vec![
            BackendEvent::RunStatus {
                status: format!("Status: running {tool_name}"),
            },
            BackendEvent::ActivityStarted {
                tool_name,
                arguments,
            },
        ],
        RunEvent::ApprovalDecision {
            tool_name,
            approved,
            ..
        } => vec![BackendEvent::ActivityApproval {
            tool_name,
            approved,
        }],
        RunEvent::ToolOutput { stream, chunk, .. } => {
            vec![BackendEvent::ActivityOutput { stream, chunk }]
        },
        RunEvent::ToolResult {
            tool_name,
            success,
            output,
            error,
            ..
        } => vec![
            BackendEvent::RunStatus {
                status: format!(
                    "Status: {tool_name} {}",
                    if success { "completed" } else { "failed" }
                ),
            },
            BackendEvent::ActivityFinished {
                success,
                output,
                error,
            },
        ],
        _ => return,
    };
    for event in events {
        let _ = event_tx.send(event);
    }
}

fn initialize_cli_state(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
) -> Result<CliState> {
    // Prefer explicit path, then env override, then crate-local config.
    let chosen = config_path
        .or_else(|| std::env::var("SPEC_AI_TUI_CONFIG").ok().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("spec-ai.config.toml"));

    match CliState::initialize_with_path_and_engine(Some(chosen), engine) {
        Ok(state) => Ok(state),
        Err(e) => {
            let error_chain = format!("{:#}", e);
            if error_chain.contains("Could not set lock")
                || error_chain.contains("Conflicting lock")
            {
                anyhow::bail!(
                    "Another instance of spec-ai is already running.\n\n\
                     Only one instance can access the database at a time.\n\
                     Please close the other instance or wait for it to finish.\n\n\
                     To run multiple instances, configure a different database path\n\
                     in your config file: [database] path = \"~/.spec-ai/other.db\""
                );
            }
            // Return full error chain for other errors
            anyhow::bail!("{:#}", e)
        },
    }
}

fn active_agent_and_model(cli_state: &CliState) -> (Option<String>, Option<String>) {
    (
        cli_state.registry.active_name(),
        active_model_label(cli_state),
    )
}

fn active_model_label(cli_state: &CliState) -> Option<String> {
    let active_profile = cli_state
        .registry
        .active_name()
        .and_then(|name| cli_state.registry.get(&name));

    let provider = active_profile
        .as_ref()
        .and_then(|profile| profile.model_provider.as_deref())
        .unwrap_or(cli_state.config.model.provider.as_str());

    let model = active_profile
        .as_ref()
        .and_then(|profile| profile.model_name.as_deref())
        .or(cli_state.config.model.model_name.as_deref())
        .map(str::to_string)
        .or_else(|| default_model_for_provider(provider).map(str::to_string));

    Some(match model {
        Some(model) => format!("{provider}/{model}"),
        None => provider.to_string(),
    })
}

fn default_model_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "mock" => Some("mock-model"),
        "openai" => Some("gpt-5-mini"),
        "anthropic" => Some("claude-sonnet-4-6"),
        "ollama" => Some("llama2"),
        _ => None,
    }
}

fn status_message_for_command(command: &Command) -> String {
    match command {
        Command::Empty => "Status: awaiting input".to_string(),
        Command::Help => "Status: showing help".to_string(),
        Command::Quit => "Status: exiting".to_string(),
        Command::ConfigReload => "Status: reloading configuration".to_string(),
        Command::ConfigShow => "Status: displaying configuration".to_string(),
        Command::PolicyReload => "Status: reloading policies".to_string(),
        Command::SwitchAgent(name) => format!("Status: switching to agent '{}'", name),
        Command::ListAgents => "Status: listing agents".to_string(),
        Command::MemoryShow(Some(limit)) => {
            format!("Status: showing last {} messages", limit)
        },
        Command::MemoryShow(None) => "Status: showing recent messages".to_string(),
        Command::SessionNew(Some(id)) => format!("Status: starting session '{}'", id),
        Command::SessionNew(None) => "Status: starting new session".to_string(),
        Command::SessionList => "Status: listing sessions".to_string(),
        Command::SessionSwitch(id) => format!("Status: switching to session '{}'", id),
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
        Command::RunSpec(path) => format!("Status: executing spec '{}'", path.display()),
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
        Command::Jobs | Command::Job(_) | Command::JobOutput(_) | Command::CancelJob(_) => {
            "Status: inspecting jobs".to_string()
        },
    }
}

fn status_message_for_cli_state(cli_state: &CliState, command: &Command) -> String {
    match command {
        Command::Provider(None) => {
            format!(
                "Status: current model provider '{}'",
                cli_state.config.model.provider
            )
        },
        Command::Model(None) => {
            let model = active_model_label(cli_state)
                .unwrap_or_else(|| cli_state.config.model.provider.clone());
            format!("Status: current model '{}'", model)
        },
        _ => status_message_for_command(command),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[tokio::test]
    async fn job_follow_ups_are_once_per_failure_and_bounded() {
        use spec_ai_supervisor::{JobBackend, JobJournal, JobRecord};
        let dir = tempfile::tempdir().unwrap();
        let persistence =
            spec_ai_core::persistence::Persistence::new(dir.path().join("state.duckdb")).unwrap();
        let jobs =
            spec_ai_core::jobs::JobRuntime::new(persistence.clone(), dir.path().join("jobs"))
                .unwrap();
        let (tx, mut rx) = unbounded_channel();
        let mut follow_ups = JobFollowUps::default();
        for i in 0..=MAX_JOB_FOLLOW_UPS {
            let record: JobRecord = serde_json::from_value(serde_json::json!({
                "id": format!("job_failure_{i}"),
                "owner": {"session_id": "test"},
                "kind": "process",
                "state": "failed",
                "revision": 1,
                "reason": "launch_failed",
                "message": "program not found",
                "created_at_ms": i,
                "updated_at_ms": i,
                "required": true,
                "limits": {},
                "payload_digest": "test"
            }))
            .unwrap();
            persistence.snapshot(&record).unwrap();
            jobs.backend.load_session("test").unwrap();
            assert!(follow_ups.next(&jobs, "other-session", &tx).is_none());
            let input = follow_ups.next(&jobs, "test", &tx);
            if i < MAX_JOB_FOLLOW_UPS {
                assert!(input.unwrap().contains("program not found"));
                assert!(matches!(
                    rx.try_recv().unwrap(),
                    BackendEvent::JobFollowUp { .. }
                ));
                assert!(!jobs.has_unreported_failures("test"));
            } else {
                assert!(input.is_none());
                assert!(matches!(
                    rx.try_recv().unwrap(),
                    BackendEvent::JobControlResult { .. }
                ));
                assert!(jobs.has_unreported_failures("test"));
            }
            assert!(follow_ups.next(&jobs, "test", &tx).is_none());
            assert!(rx.try_recv().is_err());
        }
        follow_ups.reset();
        assert!(follow_ups.next(&jobs, "test", &tx).is_some());
        assert!(matches!(
            rx.try_recv().unwrap(),
            BackendEvent::JobFollowUp { .. }
        ));
        assert!(!jobs.has_unreported_failures("test"));
    }

    async fn next_backend_event(handle: &mut BackendHandle) -> BackendEvent {
        tokio::time::timeout(std::time::Duration::from_secs(10), handle.event_rx.recv())
            .await
            .expect("backend event timed out")
            .expect("backend exited unexpectedly")
    }

    async fn await_approval_command_result(
        handle: &mut BackendHandle,
        approval_override: Option<ApprovalMode>,
    ) {
        loop {
            match next_backend_event(handle).await {
                BackendEvent::Initialized {
                    yolo_mode_active, ..
                } => {
                    assert_eq!(
                        yolo_mode_active,
                        approval_override == Some(ApprovalMode::AllowAll)
                    );
                },
                BackendEvent::CommandResult { .. } => break,
                event => panic!("unexpected command event: {event:?}"),
            }
        }
    }

    async fn assert_approval_behavior(
        approval_override: Option<ApprovalMode>,
        denied: bool,
        rebuild: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let denied_tools = if denied { "[\"shell\"]" } else { "[]" };
        std::fs::write(
            &config_path,
            format!(
                r#"default_agent = "test"
[database]
path = {database:?}
[model]
provider = "mock"
[audio]
provider = "mock"
[approval]
mode = "ask"
[approval.tools]
shell = "ask"
[agents.test]
enable_graph = false
cortex_mode = "off"
allowed_tools = ["shell", "list_jobs"]
denied_tools = {denied_tools}
[agents.other]
enable_graph = false
cortex_mode = "off"
allowed_tools = ["shell", "list_jobs"]
denied_tools = {denied_tools}
"#,
                database = dir.path().join("state.duckdb").to_str().unwrap(),
            ),
        )
        .unwrap();
        let mut handle = spawn_backend(Some(config_path), None, approval_override).unwrap();
        match next_backend_event(&mut handle).await {
            BackendEvent::Initialized {
                yolo_mode_active, ..
            } => {
                assert_eq!(
                    yolo_mode_active,
                    approval_override == Some(ApprovalMode::AllowAll)
                );
            },
            event => panic!("unexpected initialization event: {event:?}"),
        }

        let commands = if rebuild {
            vec![
                None,
                Some("/switch other"),
                Some("/session new approval-session"),
                Some("/session new another-session"),
                Some("/session switch approval-session"),
                Some("/provider mock"),
                Some("/model mock-test"),
            ]
        } else {
            vec![None]
        };
        for command in commands {
            if let Some(command) = command {
                handle
                    .request_tx
                    .send(BackendRequest::Submit {
                        input: command.into(),
                        images: vec![],
                    })
                    .unwrap();
                await_approval_command_result(&mut handle, approval_override).await;
            }
            handle
                .request_tx
                .send(BackendRequest::Submit {
                    input: "list files in the current directory".into(),
                    images: vec![],
                })
                .unwrap();
            let mut prompts = 0;
            let mut tool_completed = false;
            loop {
                match next_backend_event(&mut handle).await {
                    BackendEvent::ApprovalRequested { request } => {
                        prompts += 1;
                        request.response.send(true).unwrap();
                    },
                    BackendEvent::RunStatus { status } => {
                        tool_completed |= status == "Status: shell completed";
                    },
                    BackendEvent::StreamEnd { .. } => break,
                    BackendEvent::Error { message, .. } => panic!("{message}"),
                    _ => {},
                }
            }
            assert_eq!(
                prompts,
                usize::from(approval_override.is_none() && !denied),
                "approval behavior changed after {command:?}"
            );
            assert_eq!(
                tool_completed,
                !denied && approval_override != Some(ApprovalMode::Auto),
                "tool execution changed after {command:?}"
            );
        }
        let (done, wait) = tokio::sync::oneshot::channel();
        handle
            .request_tx
            .send(BackendRequest::Shutdown { done })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), wait)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn approval_allow_all_reaches_tui_and_survives_agent_rebuilds() {
        assert_approval_behavior(Some(ApprovalMode::AllowAll), false, true).await;
    }

    #[tokio::test]
    async fn approval_default_tui_still_prompts() {
        assert_approval_behavior(None, false, false).await;
    }

    #[tokio::test]
    async fn approval_auto_reaches_tui_without_human_prompts() {
        assert_approval_behavior(Some(ApprovalMode::Auto), false, false).await;
    }

    #[tokio::test]
    async fn approval_allow_all_does_not_override_denied_tools() {
        assert_approval_behavior(Some(ApprovalMode::AllowAll), true, false).await;
    }

    #[test]
    fn status_message_empty_command() {
        let status = status_message_for_command(&Command::Empty);
        assert!(status.contains("awaiting input"));
    }

    #[test]
    fn status_message_help_command() {
        let status = status_message_for_command(&Command::Help);
        assert!(status.contains("help"));
    }

    #[test]
    fn status_message_quit_command() {
        let status = status_message_for_command(&Command::Quit);
        assert!(status.contains("exiting"));
    }

    #[test]
    fn status_message_config_reload() {
        let status = status_message_for_command(&Command::ConfigReload);
        assert!(status.contains("reloading configuration"));
    }

    #[test]
    fn status_message_config_show() {
        let status = status_message_for_command(&Command::ConfigShow);
        assert!(status.contains("displaying configuration"));
    }

    #[test]
    fn status_message_policy_reload() {
        let status = status_message_for_command(&Command::PolicyReload);
        assert!(status.contains("reloading policies"));
    }

    #[test]
    fn status_message_switch_agent() {
        let status = status_message_for_command(&Command::SwitchAgent("test-agent".to_string()));
        assert!(status.contains("switching"));
        assert!(status.contains("test-agent"));
    }

    #[test]
    fn status_message_list_agents() {
        let status = status_message_for_command(&Command::ListAgents);
        assert!(status.contains("listing agents"));
    }

    #[test]
    fn status_message_memory_show_with_limit() {
        let status = status_message_for_command(&Command::MemoryShow(Some(10)));
        assert!(status.contains("10"));
        assert!(status.contains("messages"));
    }

    #[test]
    fn status_message_memory_show_no_limit() {
        let status = status_message_for_command(&Command::MemoryShow(None));
        assert!(status.contains("recent messages"));
    }

    #[test]
    fn status_message_session_new_with_id() {
        let status =
            status_message_for_command(&Command::SessionNew(Some("my-session".to_string())));
        assert!(status.contains("my-session"));
    }

    #[test]
    fn status_message_session_new_no_id() {
        let status = status_message_for_command(&Command::SessionNew(None));
        assert!(status.contains("new session"));
    }

    #[test]
    fn status_message_session_list() {
        let status = status_message_for_command(&Command::SessionList);
        assert!(status.contains("listing sessions"));
    }

    #[test]
    fn status_message_session_switch() {
        let status = status_message_for_command(&Command::SessionSwitch("sess-1".to_string()));
        assert!(status.contains("switching"));
        assert!(status.contains("sess-1"));
    }

    #[test]
    fn status_message_graph_enable() {
        let status = status_message_for_command(&Command::GraphEnable);
        assert!(status.contains("graph enable"));
    }

    #[test]
    fn status_message_graph_disable() {
        let status = status_message_for_command(&Command::GraphDisable);
        assert!(status.contains("graph disable"));
    }

    #[test]
    fn status_message_graph_status() {
        let status = status_message_for_command(&Command::GraphStatus);
        assert!(status.contains("graph status"));
    }

    #[test]
    fn status_message_graph_show_with_limit() {
        let status = status_message_for_command(&Command::GraphShow(Some(50)));
        assert!(status.contains("inspecting graph"));
        assert!(status.contains("50"));
    }

    #[test]
    fn status_message_graph_show_no_limit() {
        let status = status_message_for_command(&Command::GraphShow(None));
        assert!(status.contains("inspecting graph"));
    }

    #[test]
    fn status_message_graph_clear() {
        let status = status_message_for_command(&Command::GraphClear);
        assert!(status.contains("clearing"));
    }

    #[test]
    fn status_message_sync_list() {
        let status = status_message_for_command(&Command::SyncList);
        assert!(status.contains("sync"));
    }

    #[test]
    fn status_message_init() {
        let status = status_message_for_command(&Command::Init(None));
        assert!(status.contains("bootstrapping"));
    }

    #[test]
    fn status_message_listen_start_no_duration() {
        let status = status_message_for_command(&Command::ListenStart(None));
        assert!(status.contains("transcription"));
    }

    #[test]
    fn status_message_listen_start_with_duration() {
        let status = status_message_for_command(&Command::ListenStart(Some(30)));
        assert!(status.contains("transcription"));
        assert!(status.contains("30"));
    }

    #[test]
    fn status_message_listen_stop() {
        let status = status_message_for_command(&Command::ListenStop);
        assert!(status.contains("stopping"));
    }

    #[test]
    fn status_message_listen_status() {
        let status = status_message_for_command(&Command::ListenStatus);
        assert!(status.contains("checking"));
    }

    #[test]
    fn status_message_listen_with_scenario() {
        let status =
            status_message_for_command(&Command::Listen(Some("meeting".to_string()), None));
        assert!(status.contains("meeting"));
    }

    #[test]
    fn status_message_listen_with_duration() {
        let status = status_message_for_command(&Command::Listen(None, Some(60)));
        assert!(status.contains("60"));
    }

    #[test]
    fn status_message_run_spec() {
        let status =
            status_message_for_command(&Command::RunSpec(PathBuf::from("specs/test.spec")));
        assert!(status.contains("executing"));
        assert!(status.contains("test.spec"));
    }

    #[test]
    fn status_message_paste_start() {
        let status = status_message_for_command(&Command::PasteStart);
        assert!(status.contains("paste mode"));
    }

    #[test]
    fn status_message_speech_toggle_enable() {
        let status = status_message_for_command(&Command::SpeechToggle(Some(true)));
        assert!(status.contains("enabling"));
    }

    #[test]
    fn status_message_speech_toggle_disable() {
        let status = status_message_for_command(&Command::SpeechToggle(Some(false)));
        assert!(status.contains("disabling"));
    }

    #[test]
    fn status_message_speech_toggle_none() {
        let status = status_message_for_command(&Command::SpeechToggle(None));
        assert!(status.contains("toggling"));
    }

    #[test]
    fn status_message_provider_with_value() {
        let status = status_message_for_command(&Command::Provider(Some("openai".to_string())));
        assert!(status.contains("model provider"));
        assert!(status.contains("openai"));
    }

    #[test]
    fn status_message_provider_current() {
        let status = status_message_for_command(&Command::Provider(None));
        assert!(status.contains("current model provider"));
    }

    #[test]
    fn status_message_model_with_value() {
        let status = status_message_for_command(&Command::Model(Some("gpt-5".to_string())));
        assert!(status.contains("switching model"));
        assert!(status.contains("gpt-5"));
    }

    #[test]
    fn status_message_model_current() {
        let status = status_message_for_command(&Command::Model(None));
        assert!(status.contains("current model"));
    }

    #[test]
    fn status_message_message_command() {
        let status = status_message_for_command(&Command::Message("hello".to_string()));
        assert!(status.contains("agent step"));
    }

    #[test]
    fn status_message_refresh() {
        let status = status_message_for_command(&Command::Refresh(None));
        assert!(status.contains("refreshing"));
    }

    #[test]
    fn backend_event_initialized_fields() {
        let event = BackendEvent::Initialized {
            agent: Some("test".to_string()),
            active_model: Some("mock/mock-model".to_string()),
            yolo_mode_active: false,
            messages: vec![],
            reasoning: vec!["reasoning".to_string()],
            token_usage: None,
            status: "ready".to_string(),
        };
        match event {
            BackendEvent::Initialized {
                agent,
                active_model,
                yolo_mode_active,
                messages,
                reasoning,
                token_usage: _,
                status,
            } => {
                assert_eq!(agent, Some("test".to_string()));
                assert_eq!(active_model, Some("mock/mock-model".to_string()));
                assert!(!yolo_mode_active);
                assert!(messages.is_empty());
                assert_eq!(reasoning.len(), 1);
                assert_eq!(status, "ready");
            },
            _ => panic!("Wrong event type"),
        }
    }

    #[test]
    fn backend_event_error_fields() {
        let event = BackendEvent::Error {
            context: "ctx".to_string(),
            message: "msg".to_string(),
        };
        match event {
            BackendEvent::Error { context, message } => {
                assert_eq!(context, "ctx");
                assert_eq!(message, "msg");
            },
            _ => panic!("Wrong event type"),
        }
    }

    #[test]
    fn backend_request_submit_contains_text() {
        let request = BackendRequest::Submit {
            input: "test input".to_string(),
            images: Vec::new(),
        };
        match request {
            BackendRequest::Submit { input, images } => {
                assert_eq!(input, "test input");
                assert!(images.is_empty());
            },
            _ => panic!("expected submit"),
        }
    }
}

/// UI05: bounded command-kind label for request metrics.
fn command_kind_label(command: &Command) -> String {
    match command {
        Command::Message(_) => "message".to_string(),
        Command::RunSpec(_) => "run_spec".to_string(),
        Command::Help => "help".to_string(),
        Command::Quit => "quit".to_string(),
        Command::Empty => "empty".to_string(),
        Command::SwitchAgent(_) => "switch_agent".to_string(),
        Command::Model(_) => "model".to_string(),
        Command::Provider(_) => "provider".to_string(),
        _ => "other".to_string(),
    }
}
