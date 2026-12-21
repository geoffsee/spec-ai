use anyhow::Result;
use spec_ai_core::agent::model::TokenUsage;
use spec_ai_core::agent::{EngineType, ImageAttachment};
use spec_ai_core::cli::{CliState, Command, StartOptions, formatting, parse_command};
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
    Preferences {
        effort: Option<spec_ai_core::config::Effort>,
        osc52: spec_ai_core::config::Osc52Mode,
    },
    /// Asynchronously discovered/configured model IDs for `/model` autocomplete.
    AvailableModels {
        models: Vec<String>,
    },
    Initialized {
        agent: Option<String>,
        active_model: Option<String>,
        yolo_mode_active: bool,
        plan_mode_active: bool,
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
    /// Lines for the goal panel; none once the session has no goal to show.
    GoalUpdate {
        lines: Option<Vec<String>>,
    },
    Quit,
}

/// Handle containing the channels used by the TUI to talk to the backend worker.
pub struct BackendHandle {
    pub request_tx: UnboundedSender<BackendRequest>,
    pub event_rx: UnboundedReceiver<BackendEvent>,
    /// Set when the backend stops: how to resume the session it owned.
    pub exit_summary: ExitSummary,
}

pub type ExitSummary = std::sync::Arc<std::sync::Mutex<Option<String>>>;

/// Spawn the backend worker that owns CliState and performs all agent operations.
pub fn spawn_backend(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
    resume: Option<String>,
) -> Result<BackendHandle> {
    let (request_tx, mut request_rx) = unbounded_channel();
    let (event_tx, event_rx) = unbounded_channel();
    let exit_summary = ExitSummary::default();

    let config_path = config_path.clone();
    let summary_slot = exit_summary.clone();
    tokio::spawn(async move {
        if let Err(err) = run_backend_loop(
            &mut request_rx,
            &event_tx,
            config_path,
            engine,
            approval_override,
            resume,
            summary_slot,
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
        exit_summary,
    })
}

async fn run_backend_loop(
    request_rx: &mut UnboundedReceiver<BackendRequest>,
    event_tx: &UnboundedSender<BackendEvent>,
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
    resume: Option<String>,
    exit_summary: ExitSummary,
) -> Result<()> {
    // Force plain text output so we can render cleanly in our own UI.
    formatting::set_plain_text_mode(true);

    // UI04: backend startup (CLI state init, MCP load, history load).
    let init_started = std::time::Instant::now();
    let mut cli_state = initialize_cli_state(config_path, engine, resume)?;
    let record_exit = |cli_state: &mut CliState| {
        *exit_summary.lock().unwrap() = Some(cli_state.exit_summary());
    };
    let mut speech_errors = cli_state.speech.subscribe();
    cli_state.set_approval_override(approval_override);
    cli_state.load_mcp().await?;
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
        plan_mode_active: cli_state.plan_mode_active,
        messages: initial_messages,
        reasoning: cli_state.reasoning_messages.clone(),
        token_usage: cli_state.last_token_usage.clone(),
        status: cli_state.status_message.clone(),
    });
    let _ = event_tx.send(BackendEvent::Preferences {
        effort: cli_state.agent.effort(),
        osc52: cli_state.config.ui.osc52,
    });
    let model_discovery_gen = std::sync::Arc::new(std::sync::Mutex::new(0u64));
    spawn_model_discovery(&cli_state, event_tx, &model_discovery_gen);
    if let Some(text) = cli_state.take_startup_notice() {
        let _ = event_tx.send(BackendEvent::JobControlResult { text });
    }

    let jobs = cli_state.jobs.clone();
    let mut notices = jobs.backend.subscribe();
    // One long-lived approval route, so job approvals reach the UI while idle too.
    let (approval_tx, mut approval_rx) = unbounded_channel();
    cli_state
        .agent
        .set_approval_sender(Some(approval_tx.clone()));

    let mut follow_ups = JobFollowUps::default();
    let mut follow_up: Option<String> = None;
    // Goal approvals use the same route, so they reach the UI while the
    // backend is idle and the controller works in the background.
    cli_state.goal_approval_sender = Some(approval_tx.clone());
    let mut goal_ticks = tokio::time::interval(std::time::Duration::from_millis(250));
    let mut goal_panel = GoalPanel::default();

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
                _ = goal_ticks.tick() => {
                    let session = cli_state.agent.session_id().to_string();
                    goal_panel.refresh(&cli_state.goals.control(&cli_state.persistence, &session), event_tx);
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
                let command = parse_command(&input);
                if matches!(command, Command::Goal(_)) {
                    let text = cli_state.handle_goal_command(&command).await;
                    let _ = event_tx.send(BackendEvent::JobControlResult { text });
                    goal_panel.refresh(
                        &cli_state.goals.control(&cli_state.persistence, &session),
                        event_tx,
                    );
                } else {
                    send_job_control(&jobs, &session, &input, event_tx).await;
                }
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
                record_exit(&mut cli_state);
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
            let mut pending_shutdown = None;
            // An ordinary message pauses autonomous goal work before the turn.
            if matches!(command, Command::Message(_))
                && let Some(text) = cli_state.goals.intervene().await
            {
                let _ = event_tx.send(BackendEvent::JobControlResult { text });
            }
            let goal_control = cli_state.goals.control(&cli_state.persistence, &session);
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
                        _ = goal_ticks.tick() => goal_panel.refresh(&goal_control, event_tx),
                        Some(request) = request_rx.recv() => match request {
                            BackendRequest::JobControl { input } => {
                                match parse_command(&input) {
                                    Command::Goal(control) => {
                                        let text = goal_control_while_busy(&goal_control, &control).await;
                                        let _ = event_tx.send(BackendEvent::JobControlResult { text });
                                        goal_panel.refresh(&goal_control, event_tx);
                                    }
                                    _ => send_job_control(&jobs, &session, &input, event_tx).await,
                                }
                            }
                            BackendRequest::Submit { .. } => {
                                let _ = event_tx.send(BackendEvent::JobControlResult {
                                    text: "A request is already running; only job and goal control commands are accepted until it finishes.".into(),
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
                                pending_shutdown = Some(done);
                                break Err(anyhow::anyhow!("shutting down"));
                            }
                        },
                        _ = event_tx.closed() => return Ok(()),
                    }
                }
            };
            if let Some(done) = pending_shutdown {
                record_exit(&mut cli_state);
                let _ = done.send(());
                return Ok(());
            }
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
            let session = cli_state.agent.session_id().to_string();
            goal_panel.refresh(
                &cli_state.goals.control(&cli_state.persistence, &session),
                event_tx,
            );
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
                    if rebuilds_session(&command) {
                        let _ = event_tx.send(BackendEvent::Initialized {
                            agent: agent.clone(),
                            active_model: active_model.clone(),
                            yolo_mode_active: approval_override == Some(ApprovalMode::AllowAll),
                            plan_mode_active: cli_state.plan_mode_active,
                            messages: cli_state.agent.conversation_history().to_vec(),
                            reasoning: cli_state.reasoning_messages.clone(),
                            token_usage: cli_state.last_token_usage.clone(),
                            status: cli_state.status_message.clone(),
                        });
                    }
                    let _ = event_tx.send(BackendEvent::Preferences {
                        effort: cli_state.agent.effort(),
                        osc52: cli_state.config.ui.osc52,
                    });
                    if matches!(
                        command,
                        Command::Provider(Some(_))
                            | Command::SwitchAgent(_)
                            | Command::Model(Some(_))
                    ) || rebuilds_session(&command)
                    {
                        spawn_model_discovery(&cli_state, event_tx, &model_discovery_gen);
                    }
                    let _ = event_tx.send(BackendEvent::CommandResult {
                        agent,
                        active_model,
                        response: output,
                        new_messages: if rebuilds_session(&command) {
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
    record_exit(&mut cli_state);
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

/// Whether a line is a job or goal control command that may run alongside a
/// turn. Starting or resuming a goal is not: it waits like any other request.
pub fn is_job_command(input: &str) -> bool {
    use spec_ai_core::cli::GoalCommand;
    matches!(
        parse_command(input),
        Command::Jobs
            | Command::Job(_)
            | Command::JobOutput(_)
            | Command::CancelJob(_)
            | Command::Goal(GoalCommand::Status | GoalCommand::Pause | GoalCommand::Clear)
    )
}

/// Goal controls served while a user turn holds the session.
async fn goal_control_while_busy(
    control: &spec_ai_core::goals::GoalControl,
    command: &spec_ai_core::cli::GoalCommand,
) -> String {
    use spec_ai_core::cli::GoalCommand;
    let result = match command {
        GoalCommand::Status => control.status(),
        GoalCommand::Pause => control.pause("paused by the user").await,
        GoalCommand::Clear => control.clear().await,
        _ => Ok("A request is running; that goal command is accepted once it finishes. /goal pause and /goal status work now.".to_string()),
    };
    result.unwrap_or_else(|error| format!("Goal: {error:#}"))
}

/// Sends goal panel lines to the UI when they change.
#[derive(Default)]
struct GoalPanel {
    last: Option<Vec<String>>,
}

impl GoalPanel {
    fn refresh(
        &mut self,
        control: &spec_ai_core::goals::GoalControl,
        event_tx: &UnboundedSender<BackendEvent>,
    ) {
        let lines = control.panel();
        if lines != self.last {
            self.last = lines.clone();
            let _ = event_tx.send(BackendEvent::GoalUpdate { lines });
        }
    }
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
            cli_state.title_session_from(text);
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

/// Commands after which the UI reloads the whole conversation.
fn rebuilds_session(command: &Command) -> bool {
    matches!(
        command,
        Command::Fork(_)
            | Command::Compact(_)
            | Command::SessionNew(_)
            | Command::SessionSwitch(_)
            | Command::Resume(Some(_))
            | Command::ConfigReload
            | Command::Plan(_)
            | Command::PlanOff
    )
}

fn resolve_tui_config_path(
    config_path: Option<PathBuf>,
    env_override: Option<&str>,
) -> Option<PathBuf> {
    config_path.or_else(|| {
        env_override
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
}

fn initialize_cli_state(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    resume: Option<String>,
) -> Result<CliState> {
    let env_override = std::env::var("SPEC_AI_TUI_CONFIG").ok();
    initialize_cli_state_with_env(config_path, env_override.as_deref(), engine, resume, None)
}

fn initialize_cli_state_with_env(
    config_path: Option<PathBuf>,
    env_override: Option<&str>,
    engine: Option<EngineType>,
    resume: Option<String>,
    project_dir: Option<PathBuf>,
) -> Result<CliState> {
    // Prefer explicit --config path, then SPEC_AI_TUI_CONFIG override, then
    // delegate None to AppConfig::load() standard config discovery.
    let chosen = resolve_tui_config_path(config_path, env_override);

    let options = StartOptions {
        resume,
        project_dir,
        config_path: chosen.clone(),
    };
    CliState::initialize_with_options(chosen, engine, options)
        .map_err(|e| anyhow::anyhow!("{}", spec_ai_core::cli::describe_startup_error(&e)))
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

fn effective_model_config(cli_state: &CliState) -> spec_ai_core::config::ModelConfig {
    let mut model_config = cli_state.config.model.clone();
    if let Some(profile) = cli_state
        .registry
        .active_name()
        .and_then(|name| cli_state.registry.get(&name))
    {
        if let Some(provider) = profile.model_provider {
            model_config.provider = provider;
        }
        if let Some(model_name) = profile.model_name {
            model_config.model_name = Some(model_name);
        }
    }
    model_config
}

fn merge_discovered_and_configured_models(
    discovered: Vec<String>,
    config: &spec_ai_core::config::ModelConfig,
) -> Vec<String> {
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_unique = |candidate: &str| {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            models.push(trimmed.to_string());
        }
    };

    for model in discovered {
        push_unique(&model);
    }
    if let Some(active) = config.model_name.as_deref() {
        push_unique(active);
    }
    if let Some(code_model) = config.code_model.as_deref() {
        push_unique(code_model);
    }
    for route_model in config.effort_routes.values() {
        push_unique(route_model);
    }
    models
}

fn spawn_model_discovery(
    cli_state: &CliState,
    event_tx: &UnboundedSender<BackendEvent>,
    generation: &std::sync::Arc<std::sync::Mutex<u64>>,
) {
    let model_config = effective_model_config(cli_state);
    // Immediately replace any previous provider's cached model IDs with a
    // configured-only list while live discovery runs in the background.
    // Holding the short-lived generation mutex across the non-blocking channel
    // send guarantees older discovery tasks cannot interleave a stale send.
    let immediate_models = merge_discovered_and_configured_models(Vec::new(), &model_config);
    let ticket = {
        let mut guard = generation.lock().unwrap();
        *guard += 1;
        let _ = event_tx.send(BackendEvent::AvailableModels {
            models: immediate_models,
        });
        *guard
    };
    let event_tx = event_tx.clone();
    let generation = generation.clone();
    tokio::spawn(async move {
        let discovered = spec_ai_core::agent::discover_provider_models(&model_config).await;
        let models = merge_discovered_and_configured_models(discovered, &model_config);
        let guard = generation.lock().unwrap();
        if *guard == ticket {
            let _ = event_tx.send(BackendEvent::AvailableModels { models });
        }
    });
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
        _ => spec_ai_core::cli::command_status(command),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spec_ai_core::cli::command_status as status_message_for_command;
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
                BackendEvent::Preferences { .. } | BackendEvent::AvailableModels { .. } => {},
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
enable_graph = true
cortex_mode = "off"
allowed_tools = ["shell", "list_jobs"]
denied_tools = {denied_tools}
[agents.other]
enable_graph = true
cortex_mode = "off"
allowed_tools = ["shell", "list_jobs"]
denied_tools = {denied_tools}
"#,
                database = dir.path().join("state.duckdb").to_str().unwrap(),
            ),
        )
        .unwrap();
        let mut handle = spawn_backend(Some(config_path), None, approval_override, None).unwrap();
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
            plan_mode_active: false,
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
                plan_mode_active: _,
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

    #[test]
    fn resolve_tui_config_path_never_falls_back_to_manifest_dir() {
        assert_eq!(resolve_tui_config_path(None, None), None);
        assert_eq!(resolve_tui_config_path(None, Some("")), None);
        assert_eq!(resolve_tui_config_path(None, Some("   ")), None);

        let from_env = resolve_tui_config_path(None, Some(" /tmp/env-tui.toml "));
        assert_eq!(from_env, Some(PathBuf::from("/tmp/env-tui.toml")));

        let explicit = PathBuf::from("/tmp/explicit-tui.toml");
        let resolved = resolve_tui_config_path(Some(explicit.clone()), Some("/tmp/env-tui.toml"));
        assert_eq!(resolved, Some(explicit));
    }

    #[test]
    fn initialize_cli_state_respects_explicit_and_env_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(project_dir.join(".git")).unwrap();

        let env_cfg = dir.path().join("env-config.toml");
        let explicit_cfg = dir.path().join("explicit-config.toml");
        for (path, agent_name, db_name) in [
            (&env_cfg, "env_agent", "env.duckdb"),
            (&explicit_cfg, "explicit_agent", "explicit.duckdb"),
        ] {
            std::fs::write(
                path,
                format!(
                    r#"default_agent = "{agent_name}"
[database]
path = {:?}
[model]
provider = "mock"
[audio]
provider = "mock"
[agents.{agent_name}]
enable_graph = false
cortex_mode = "off"
"#,
                    dir.path().join(db_name).to_str().unwrap(),
                ),
            )
            .unwrap();
        }

        let mut from_env = initialize_cli_state_with_env(
            None,
            Some(env_cfg.to_str().unwrap()),
            None,
            None,
            Some(project_dir.clone()),
        )
        .unwrap();
        assert_eq!(
            from_env.registry.active_name().as_deref(),
            Some("env_agent")
        );
        let canonical_env = env_cfg.canonicalize().unwrap();
        let env_summary = from_env.exit_summary();
        assert!(
            env_summary.contains(&canonical_env.display().to_string()),
            "expected canonical env config in summary: {env_summary}"
        );
        drop(from_env);

        let mut from_explicit = initialize_cli_state_with_env(
            Some(explicit_cfg.clone()),
            Some(env_cfg.to_str().unwrap()),
            None,
            None,
            Some(project_dir),
        )
        .unwrap();
        assert_eq!(
            from_explicit.registry.active_name().as_deref(),
            Some("explicit_agent")
        );
        let canonical_explicit = explicit_cfg.canonicalize().unwrap();
        let explicit_summary = from_explicit.exit_summary();
        assert!(
            explicit_summary.contains(&canonical_explicit.display().to_string()),
            "expected canonical explicit config in summary: {explicit_summary}"
        );
    }

    #[tokio::test]
    async fn default_tui_startup_discovers_home_and_cwd_configs() {
        const CHILD_MODE_ENV: &str = "SPEC_AI_TUI_DISCOVERY_SUBPROCESS";

        if let Ok(expected_agent) = std::env::var(CHILD_MODE_ENV) {
            let mut handle = spawn_backend(None, None, None, None).unwrap();
            match next_backend_event(&mut handle).await {
                BackendEvent::Initialized { agent, .. } => {
                    assert_eq!(agent.as_deref(), Some(expected_agent.as_str()));
                },
                BackendEvent::Error { context, message } => {
                    panic!("startup failed in '{context}': {message}");
                },
                other => panic!("unexpected startup event: {other:?}"),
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
            let summary = handle
                .exit_summary
                .lock()
                .unwrap()
                .clone()
                .expect("exit summary recorded");
            assert!(
                !summary.contains("--config"),
                "default startup should not pin an explicit --config in resume hint: {summary}"
            );
            assert!(
                !summary.contains(env!("CARGO_MANIFEST_DIR")),
                "resume hint leaked CARGO_MANIFEST_DIR: {summary}"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("workspace");
        std::fs::create_dir_all(home.join(".spec-ai")).unwrap();
        std::fs::create_dir_all(cwd.join(".git")).unwrap();

        let write_cfg = |path: &std::path::Path, agent_name: &str, db_name: &str| {
            std::fs::write(
                path,
                format!(
                    r#"default_agent = "{agent_name}"
[database]
path = {:?}
[model]
provider = "mock"
[audio]
provider = "mock"
[agents.{agent_name}]
enable_graph = false
cortex_mode = "off"
"#,
                    dir.path().join(db_name).to_str().unwrap(),
                ),
            )
            .unwrap();
        };

        // 1. With no ./spec-ai.config.toml in CWD, discovers ~/.spec-ai/spec-ai.config.toml.
        let home_cfg = home.join(".spec-ai").join("spec-ai.config.toml");
        write_cfg(&home_cfg, "home_agent", "home_sessions.duckdb");

        let exe = std::env::current_exe().unwrap();
        let run_child = |expected_agent: &str| {
            let output = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "backend::tests::default_tui_startup_discovers_home_and_cwd_configs",
                    "--nocapture",
                ])
                .current_dir(&cwd)
                .env("HOME", &home)
                .env("USERPROFILE", &home)
                .env("OTEL_SDK_DISABLED", "true")
                .env(CHILD_MODE_ENV, expected_agent)
                .env_remove("SPEC_AI_TUI_CONFIG")
                .env_remove("CONFIG_PATH")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child failed for {expected_agent}:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        };

        run_child("home_agent");

        // 2. Project-local ./spec-ai.config.toml in CWD takes precedence over HOME.
        write_cfg(
            &cwd.join("spec-ai.config.toml"),
            "cwd_agent",
            "cwd_sessions.duckdb",
        );
        run_child("cwd_agent");
    }

    async fn run_mcp_failure_child_test() {
        let dir = tempfile::tempdir().unwrap();
        let crash_script = dir.path().join("crash_mcp.py");
        std::fs::write(
            &crash_script,
            "import sys\nsys.stderr.write('\\x1b[31mTUI_MCP_STDERR_LEAK\\x1b[0m\\nTraceback\\n')\nsys.stderr.flush()\nsys.exit(1)\n",
        )
        .unwrap();

        let config_path = dir.path().join("config.toml");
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
[mcp]
enabled = true
[mcp.servers.broken_mcp]
command = "python3"
args = ["-u", {script:?}]
timeout_secs = 2
[agents.test]
enable_graph = false
cortex_mode = "off"
"#,
                database = dir.path().join("state.duckdb").to_str().unwrap(),
                script = crash_script.to_str().unwrap(),
            ),
        )
        .unwrap();

        let mut handle = spawn_backend(Some(config_path), None, None, None).unwrap();
        let (ui_tx, ui_rx) = unbounded_channel();
        let mut app_state = crate::state::AppState::new(ui_rx);

        let mut saw_initialized = false;
        let mut saw_warning = false;
        for _ in 0..8 {
            let event = next_backend_event(&mut handle).await;
            saw_initialized |= matches!(event, BackendEvent::Initialized { .. });
            saw_warning |= matches!(
                event,
                BackendEvent::JobControlResult { ref text }
                    if text.contains("Warning: Failed to connect to MCP server 'broken_mcp'")
            );
            ui_tx.send(event).unwrap();
            app_state.drain_backend_events();
            if saw_initialized && saw_warning {
                break;
            }
        }
        assert!(saw_initialized, "expected BackendEvent::Initialized");
        assert!(
            saw_warning,
            "expected MCP startup warning via BackendEvent::JobControlResult"
        );
        assert!(
            app_state.messages.iter().any(|msg| {
                msg.role == crate::models::ChatRole::System
                    && msg
                        .content
                        .contains("Warning: Failed to connect to MCP server 'broken_mcp'")
            }),
            "expected System warning message in AppState: {:?}",
            app_state
                .messages
                .iter()
                .map(|m| (&m.role, &m.content))
                .collect::<Vec<_>>()
        );

        handle
            .request_tx
            .send(BackendRequest::Submit {
                input: "/mcp".into(),
                images: Vec::new(),
            })
            .unwrap();
        let mcp_output = loop {
            match next_backend_event(&mut handle).await {
                BackendEvent::CommandResult { response, .. } => {
                    break response.unwrap_or_default();
                },
                BackendEvent::Preferences { .. }
                | BackendEvent::GoalUpdate { .. }
                | BackendEvent::AvailableModels { .. } => {},
                other => panic!("unexpected event for /mcp: {other:?}"),
            }
        };
        assert!(
            mcp_output.contains("broken_mcp") && mcp_output.contains("failed ("),
            "expected failed status in /mcp output: {mcp_output}"
        );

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
    async fn mcp_connect_failure_surfaces_system_warning_and_isolates_child_stderr() {
        const CHILD_ENV: &str = "SPEC_AI_TUI_MCP_FAILURE_CHILD";

        if std::env::var(CHILD_ENV).is_ok() {
            run_mcp_failure_child_test().await;
            return;
        }

        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(&exe)
            .args([
                "--exact",
                "backend::tests::mcp_connect_failure_surfaces_system_warning_and_isolates_child_stderr",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env("OTEL_SDK_DISABLED", "true")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            stderr
        );
        assert!(
            !stderr.contains("TUI_MCP_STDERR_LEAK") && !stderr.contains("Traceback"),
            "MCP child stderr leaked during TUI backend startup: {stderr:?}"
        );
        assert!(
            stderr.is_empty(),
            "expected zero bytes on parent stderr during TUI backend startup, got: {stderr:?}"
        );
    }

    #[test]
    fn merge_discovered_and_configured_models_deduplicates_and_includes_routes() {
        let mut config = spec_ai_core::config::ModelConfig {
            provider: "openai".to_string(),
            model_name: Some("openai/gpt-oss-120b".to_string()),
            code_model: Some("qwen/qwen3-32b".to_string()),
            ..Default::default()
        };
        config.effort_routes.insert(
            spec_ai_core::config::Effort::High,
            "llama-3.3-70b-versatile".to_string(),
        );

        let merged = merge_discovered_and_configured_models(
            vec![
                "llama-3.3-70b-versatile".to_string(),
                "openai/gpt-oss-120b".to_string(),
            ],
            &config,
        );
        assert_eq!(
            merged,
            vec![
                "llama-3.3-70b-versatile".to_string(),
                "openai/gpt-oss-120b".to_string(),
                "qwen/qwen3-32b".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn backend_discovers_models_from_custom_base_url_and_refreshes_on_provider_switch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            let body =
                r#"{"data":[{"id":"llama-3.3-70b-versatile"},{"id":"openai/gpt-oss-120b"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.duckdb");
        let config_path = dir.path().join("spec-ai.config.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"[database]
path = "{}"

[model]
provider = "openai"
model_name = "openai/gpt-oss-120b"
base_url = "http://{}/openai/v1"
api_key_source = "test-groq-key"

[mcp]
enabled = false

[embeddings]
provider = "off"
"#,
                db_path.display(),
                addr
            ),
        )
        .unwrap();

        let mut handle = spawn_backend(Some(config_path), None, None, None).unwrap();

        let mut discovered = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(BackendEvent::AvailableModels { models })) =
                tokio::time::timeout(std::time::Duration::from_secs(5), handle.event_rx.recv())
                    .await
                && models.iter().any(|id| id == "llama-3.3-70b-versatile")
            {
                discovered = Some(models);
                break;
            }
        }
        server.await.unwrap();

        assert_eq!(
            discovered,
            Some(vec![
                "llama-3.3-70b-versatile".to_string(),
                "openai/gpt-oss-120b".to_string(),
            ])
        );

        handle
            .request_tx
            .send(BackendRequest::Submit {
                input: "/provider mock".to_string(),
                images: Vec::new(),
            })
            .unwrap();

        let mut switched_models = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let Ok(Some(BackendEvent::AvailableModels { models })) =
                tokio::time::timeout(std::time::Duration::from_secs(5), handle.event_rx.recv())
                    .await
            else {
                continue;
            };
            assert!(
                !models.iter().any(|id| id == "llama-3.3-70b-versatile"),
                "stale previous-provider model leaked after /provider switch: {models:?}"
            );
            if models.iter().any(|id| id == "mock-model") {
                switched_models = Some(models);
                break;
            }
        }
        assert!(
            switched_models
                .as_deref()
                .is_some_and(|m| m.iter().any(|id| id == "mock-model")),
            "expected /provider mock to refresh available models, got: {switched_models:?}"
        );

        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let _ = handle
            .request_tx
            .send(BackendRequest::Shutdown { done: done_tx });
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), done_rx).await;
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
        Command::Undo(_) => "undo".to_string(),
        Command::Checkpoints => "checkpoints".to_string(),
        Command::Diff => "diff".to_string(),
        Command::Review(_) => "review".to_string(),
        Command::Plan(_) | Command::PlanOff => "plan".into(),
        Command::Mcp
        | Command::McpInspect { .. }
        | Command::McpTrust(_)
        | Command::McpUntrust(_) => "mcp".into(),
        Command::Skills => "skills".into(),
        Command::Usage(_) => "usage".into(),
        Command::Effort(_) => "effort".into(),
        Command::Compact(_) => "compact".into(),
        Command::Fork(_) => "fork".into(),
        Command::Export { .. } => "export".into(),
        Command::CopyLast | Command::CopyConversation => "copy".into(),
        Command::Error(_) => "invalid".into(),
        Command::Goal(_) => "goal".into(),
        Command::Coordinate { .. } => "coordinate".into(),
        Command::A2a(_) => "a2a".into(),
        _ => "other".to_string(),
    }
}
