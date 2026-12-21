use crate::backend::BackendEvent;
use crate::models::{ActivityState, ChatMessage, ToolActivity, format_elapsed};
use spec_ai_core::agent::{ImageAttachment, model::TokenUsage};
use spec_ai_core::types::{Message, MessageRole};
use spec_ai_tui::widget::builtin::{EditorState, SlashCommand, SlashMenuState};
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelFocus {
    Input,
    Chat,
}

pub struct AppState {
    pub editor: EditorState,
    pub slash_menu: SlashMenuState,
    pub slash_commands: Vec<SlashCommand>,
    pub messages: Vec<ChatMessage>,
    pub reasoning: Vec<String>,
    pub status: String,
    pub focus: PanelFocus,
    pub scroll_offset: u16,
    pub quit: bool,
    pub busy: bool,
    pub tick: u64,
    pub yolo_mode_active: bool,
    pub plan_mode_active: bool,
    pub active_agent: Option<String>,
    pub active_model: Option<String>,
    pub available_models: Option<Vec<String>>,
    pub effort: Option<spec_ai_core::config::Effort>,
    pub osc52: spec_ai_core::config::Osc52Mode,
    pub token_usage: Option<TokenUsage>,
    pub error: Option<String>,
    pub backend_rx: UnboundedReceiver<BackendEvent>,
    pub last_submitted_text: Option<String>,
    pub pending_images: Vec<ImageAttachment>,
    pub pending_approval: Option<spec_ai_core::agent::output::ToolApprovalRequest>,
    /// Latest lifecycle notice per job, oldest first.
    pub jobs: Vec<spec_ai_supervisor::JobNotice>,
    pub goal_panel: Option<Vec<String>>,
    /// Whether tool activity entries show full arguments and longer output.
    pub activities_expanded: bool,
    /// Index of the currently streaming assistant message, if any
    streaming_message_idx: Option<usize>,
}

impl AppState {
    pub fn new(backend_rx: UnboundedReceiver<BackendEvent>) -> Self {
        Self {
            editor: EditorState::new(),
            slash_menu: SlashMenuState::new(),
            slash_commands: default_slash_commands(),
            messages: Vec::new(),
            reasoning: default_reasoning(),
            status: "Connecting to spec-ai backend...".to_string(),
            focus: PanelFocus::Input,
            scroll_offset: 0,
            quit: false,
            busy: true,
            tick: 0,
            yolo_mode_active: false,
            plan_mode_active: false,
            active_agent: None,
            active_model: None,
            available_models: None,
            effort: None,
            osc52: Default::default(),
            token_usage: None,
            error: None,
            backend_rx,
            last_submitted_text: None,
            pending_images: Vec::new(),
            pending_approval: None,
            jobs: Vec::new(),
            goal_panel: None,
            activities_expanded: false,
            streaming_message_idx: None,
        }
    }

    pub fn drain_backend_events(&mut self) {
        while let Ok(event) = self.backend_rx.try_recv() {
            self.apply_backend_event(event);
        }
    }

    fn apply_backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::GoalUpdate { lines } => self.goal_panel = lines,
            BackendEvent::Preferences { effort, osc52 } => {
                self.effort = effort;
                self.osc52 = osc52;
            },
            BackendEvent::AvailableModels { models } => {
                self.available_models = Some(models);
            },
            BackendEvent::ApprovalRequested { request } => {
                self.status = format!(
                    "Approve {}? Press y to allow, n or Esc to deny.",
                    request.tool_name
                );
                self.messages.push(ChatMessage::system(format!(
                    "Tool approval required\nTool: {}\n{}\nArguments:\n```json\n{}\n```\nPress y to allow, n or Esc to deny.",
                    request.tool_name, request.description,
                    serde_json::to_string_pretty(&request.arguments).unwrap_or_default(),
                )));
                self.scroll_offset = 0;
                if let Some(activity) = self.running_activity_mut(&request.tool_name) {
                    activity.state = ActivityState::AwaitingApproval;
                }
                self.pending_approval = Some(request);
            },
            BackendEvent::JobFollowUp { text } => {
                self.messages.push(ChatMessage::system(text.clone()));
                self.last_submitted_text = Some(text);
                self.busy = true;
                self.error = None;
                self.status = "Status: a background job failed; asking the agent to fix it".into();
                self.scroll_offset = 0;
            },
            BackendEvent::ActivityStarted {
                tool_name,
                arguments,
            } => {
                // An empty "Working" placeholder would sit above the entry; a
                // preamble with text stays and the next StreamStart opens a new one.
                if let Some(idx) = self.streaming_message_idx.take() {
                    if self
                        .messages
                        .get(idx)
                        .is_some_and(|m| m.content.trim().is_empty())
                    {
                        self.messages.remove(idx);
                    }
                }
                self.messages
                    .push(ChatMessage::activity(&tool_name, arguments));
                if self
                    .pending_approval
                    .as_ref()
                    .is_some_and(|request| request.tool_name == tool_name)
                {
                    self.messages
                        .last_mut()
                        .unwrap()
                        .activity
                        .as_mut()
                        .unwrap()
                        .state = ActivityState::AwaitingApproval;
                }
                self.scroll_offset = 0;
            },
            BackendEvent::ActivityApproval {
                tool_name,
                approved,
            } => {
                if let Some(activity) = self.running_activity_mut(&tool_name) {
                    activity.state = if approved {
                        ActivityState::Running
                    } else {
                        ActivityState::Denied
                    };
                }
            },
            BackendEvent::ActivityOutput { stream, chunk } => {
                if let Some(activity) = self.latest_running_activity_mut() {
                    activity.push_output(stream, &chunk);
                }
            },
            BackendEvent::ActivityFinished {
                success,
                output,
                error,
            } => {
                if let Some(activity) = self.latest_running_activity_mut() {
                    activity.finish(success, output, error);
                }
            },
            BackendEvent::JobUpdate { notice } => {
                if let Some(existing) = self.jobs.iter_mut().find(|j| j.job_id == notice.job_id) {
                    *existing = notice;
                } else {
                    self.jobs.push(notice);
                }
            },
            BackendEvent::JobControlResult { text } => {
                self.messages.push(ChatMessage::system(text));
                self.scroll_offset = 0;
            },
            BackendEvent::RunStatus { status } => {
                if self.pending_approval.is_none() {
                    self.status = status;
                }
            },
            BackendEvent::Initialized {
                agent,
                active_model,
                yolo_mode_active,
                plan_mode_active,
                messages,
                reasoning,
                token_usage,
                status,
            } => {
                self.active_agent = agent;
                self.active_model = active_model;
                self.yolo_mode_active = yolo_mode_active;
                self.plan_mode_active = plan_mode_active;
                self.streaming_message_idx = None;
                self.pending_approval = None;
                self.token_usage = token_usage;
                self.messages = messages
                    .iter()
                    .map(ChatMessage::from_backend)
                    .collect::<Vec<_>>();
                self.reasoning = if reasoning.is_empty() {
                    default_reasoning()
                } else {
                    reasoning
                };
                self.status = status;
                self.busy = false;
                self.error = None;
                self.scroll_offset = 0;
            },
            BackendEvent::CommandResult {
                agent,
                active_model,
                response,
                new_messages,
                reasoning,
                token_usage,
                status,
            } => {
                self.active_agent = agent;
                self.active_model = active_model;
                self.token_usage = token_usage;
                self.busy = false;
                self.error = None;
                self.end_unfinished_activities();
                if !reasoning.is_empty() {
                    self.reasoning = reasoning;
                }
                self.status = status;
                if !new_messages.is_empty() {
                    self.append_messages(&new_messages);
                }
                if let Some(text) = response
                    && new_messages.is_empty()
                    && !text.trim().is_empty()
                {
                    self.append_command_response(&text);
                }
                self.last_submitted_text = None;
                self.pending_images.clear();
            },
            BackendEvent::StreamStart => {
                if let Some(idx) = self.streaming_message_idx.take() {
                    self.messages.remove(idx);
                }
                self.streaming_message_idx = Some(self.messages.len());
                self.messages.push(ChatMessage::assistant(""));
                self.scroll_offset = 0;
                self.status = "Status: streaming response...".to_string();
            },
            BackendEvent::StreamDelta { content } => {
                // Append content to the streaming message
                if let Some(idx) = self.streaming_message_idx {
                    if let Some(msg) = self.messages.get_mut(idx) {
                        msg.content.push_str(&content);
                    }
                }
                // Keep scroll at bottom while streaming
                self.scroll_offset = 0;
            },
            BackendEvent::StreamEnd {
                new_messages,
                agent,
                active_model,
                reasoning,
                token_usage,
                status,
            } => {
                self.active_agent = agent;
                self.active_model = active_model;
                self.token_usage = token_usage;
                if let Some(final_message) = new_messages
                    .iter()
                    .rev()
                    .find(|m| m.role == MessageRole::Assistant)
                {
                    let message = ChatMessage::from_backend(final_message);
                    if let Some(idx) = self.streaming_message_idx.take() {
                        self.messages[idx] = message;
                    } else {
                        self.messages.push(message);
                    }
                }
                self.streaming_message_idx = None;
                self.end_unfinished_activities();
                for message in new_messages
                    .iter()
                    .filter(|m| m.role == MessageRole::System)
                {
                    self.messages.push(ChatMessage::from_backend(message));
                }
                self.busy = false;
                self.error = None;
                if !reasoning.is_empty() {
                    self.reasoning = reasoning;
                }
                self.status = status;
                // The streaming message already contains the final content,
                // but we may want to skip adding duplicate messages from new_messages
                // For now, we don't re-add since the streaming message should match
                self.last_submitted_text = None;
                self.scroll_offset = 0;
                self.pending_images.clear();
            },
            BackendEvent::Error { context, message } => {
                self.pending_approval = None;
                self.streaming_message_idx = None;
                self.end_unfinished_activities();
                self.busy = false;
                self.error = Some(message.clone());
                self.status = format!("Error while handling '{}'", context);
                self.messages
                    .push(ChatMessage::system(format!("Error: {}", message)));
                self.scroll_offset = 0;
                self.last_submitted_text = None;
                self.pending_images.clear();
            },
            BackendEvent::Quit => {
                self.quit = true;
            },
        }
    }

    fn append_command_response(&mut self, text: &str) {
        let text = clean_text(text);
        let message = if let Some(content) = text
            .strip_prefix("assistant:")
            .filter(|content| content.starts_with(char::is_whitespace))
        {
            ChatMessage::assistant(content.trim_start())
        } else {
            ChatMessage::system(text)
        };
        self.messages.push(message);
        self.scroll_offset = 0;
    }

    fn append_messages(&mut self, incoming: &[Message]) {
        let mut skipped_user = false;

        for message in incoming {
            if message.role == MessageRole::User
                && let Some(pending) = &self.last_submitted_text
                && !skipped_user
                && message.content.trim() == pending.trim()
            {
                skipped_user = true;
                continue;
            }
            self.messages.push(ChatMessage::from_backend(message));
        }

        if skipped_user {
            self.last_submitted_text = None;
        }

        if !incoming.is_empty() {
            self.scroll_offset = 0;
        }
    }

    /// Tool calls run one at a time, so events apply to the newest unfinished entry.
    fn latest_running_activity_mut(&mut self) -> Option<&mut ToolActivity> {
        self.messages
            .iter_mut()
            .rev()
            .filter_map(|m| m.activity.as_mut())
            .find(|a| a.duration.is_none())
    }

    fn running_activity_mut(&mut self, tool_name: &str) -> Option<&mut ToolActivity> {
        self.latest_running_activity_mut()
            .filter(|a| a.tool_name == tool_name)
    }

    pub fn latest_running_activity(&self) -> Option<&ToolActivity> {
        self.messages
            .iter()
            .rev()
            .filter_map(|m| m.activity.as_ref())
            .find(|a| !a.state.is_finished())
    }

    pub fn clear_chat(&mut self) {
        self.messages.clear();
        self.streaming_message_idx = None;
        self.scroll_offset = 0;
    }

    /// A run that ends without a tool result (e.g. a safety stop) must not leave a ticking timer.
    fn end_unfinished_activities(&mut self) {
        for activity in self.messages.iter_mut().filter_map(|m| m.activity.as_mut()) {
            if !activity.state.is_finished() {
                activity.finish(
                    false,
                    None,
                    Some("run ended before the tool finished".into()),
                );
            }
        }
    }

    /// Status text, with live tool detail while a tool runs.
    pub fn status_text(&self) -> String {
        if self.pending_approval.is_none() {
            if let Some(activity) = self
                .latest_running_activity()
                .filter(|a| a.state == ActivityState::Running)
            {
                return format!(
                    "Status: running {}: {} ({})",
                    activity.tool_name,
                    activity.brief(),
                    format_elapsed(activity.elapsed())
                );
            }
        }
        self.status.clone()
    }

    /// Returns true if the message at the given index is currently being streamed
    pub fn is_streaming_message(&self, index: usize) -> bool {
        self.streaming_message_idx == Some(index)
    }
}

fn default_reasoning() -> Vec<String> {
    vec![
        "Recall: idle".to_string(),
        "Tool: idle".to_string(),
        "Tokens: waiting".to_string(),
    ]
}

fn default_slash_commands() -> Vec<SlashCommand> {
    vec![
        SlashCommand::new("help", "Show available commands"),
        SlashCommand::new("a2a", "Remote agents: agents|card|send|tasks|cancel"),
        SlashCommand::new("plan", "Read-only planning (/plan [objective]|off)"),
        SlashCommand::new(
            "goal",
            "Standing goal (/goal objective|status|pause|resume|clear)",
        ),
        SlashCommand::new(
            "coordinate",
            "Coordinate agents (/coordinate objective --concurrency N)",
        ),
        SlashCommand::new(
            "mcp",
            "MCP servers: tools|prompts|prompt|resources|read|trust|untrust",
        ),
        SlashCommand::new("skills", "List skills and skipped-file warnings"),
        SlashCommand::new("config", "Reload or show config (/config reload|show)"),
        SlashCommand::new("policy", "Reload policies"),
        SlashCommand::new("agents", "List configured agents"),
        SlashCommand::new("switch", "Switch active agent (/switch <name>)"),
        SlashCommand::new("provider", "Show or switch active model provider"),
        SlashCommand::new("model", "Show or switch model name"),
        SlashCommand::new("memory", "Show recent memory (/memory show [n])"),
        SlashCommand::new("session", "Session actions (/session new|list|switch)"),
        SlashCommand::new("resume", "List or restore saved sessions (/resume [id])"),
        SlashCommand::new("diff", "Show tracked file changes and repository changes"),
        SlashCommand::new("undo", "Revert the latest file checkpoint (/undo [n|list])"),
        SlashCommand::new("checkpoints", "List this session's file checkpoints"),
        SlashCommand::new("review", "Read-only review (/review [path|rev-range])"),
        SlashCommand::new("graph", "Graph tools (/graph status|show|clear)"),
        SlashCommand::new("sync", "List sync-enabled graphs"),
        SlashCommand::new("init", "Bootstrap knowledge graph (first command only)"),
        SlashCommand::new("refresh", "Refresh knowledge graph cache"),
        SlashCommand::new("jobs", "List this session's background jobs"),
        SlashCommand::new("job", "Show one job (/job <id>)"),
        SlashCommand::new("job-output", "Show job output (/job-output <id>)"),
        SlashCommand::new("cancel-job", "Cancel a job (/cancel-job <id>)"),
        SlashCommand::new("listen", "Start or stop background transcription"),
        SlashCommand::new(
            "spec",
            "Run a spec file (/spec run examples/specs/smoke.spec)",
        ),
        SlashCommand::new("speak", "Toggle spoken responses"),
        SlashCommand::new("usage", "Model usage (/usage session|project|all)"),
        SlashCommand::new("effort", "Reasoning effort (/effort low|medium|high|xhigh)"),
        SlashCommand::new("compact", "Compact context without deleting history"),
        SlashCommand::new("fork", "Copy context to a new session (/fork [name])"),
        SlashCommand::new(
            "export",
            "Export all history (/export path --format markdown|json)",
        ),
        SlashCommand::new("copy", "Copy the last assistant response"),
        SlashCommand::new("copy-convo", "Copy the full conversation"),
        SlashCommand::new("copy-last", "Copy the last assistant response"),
    ]
}

fn clean_text(text: &str) -> String {
    strip_ansi_escapes::strip(text)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_else(|_| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ChatRole;
    use chrono::Utc;

    #[test]
    fn approval_status_and_literal_arguments_survive_run_events() {
        let mut state = create_test_state();
        let (response, _rx) = tokio::sync::oneshot::channel();
        state.apply_backend_event(BackendEvent::ApprovalRequested {
            request: spec_ai_core::agent::output::ToolApprovalRequest {
                tool_name: "shell".into(),
                description: "Run a command".into(),
                arguments: serde_json::json!({"command":"printf PROJECT_CHECK_OK"}),
                cacheable: true,
                response,
            },
        });
        state.apply_backend_event(BackendEvent::RunStatus {
            status: "running shell".into(),
        });
        assert!(state.status.contains("Press y"));
        assert!(state.messages.last().unwrap().content.contains("```json"));
        assert!(
            state
                .messages
                .last()
                .unwrap()
                .content
                .contains("PROJECT_CHECK_OK")
        );
    }

    #[test]
    fn tool_loop_replaces_preview_with_authoritative_final_message() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::StreamStart);
        state.apply_backend_event(BackendEvent::StreamDelta {
            content: "Creating files.".into(),
        });
        state.apply_backend_event(BackendEvent::StreamStart);
        state.apply_backend_event(BackendEvent::StreamDelta {
            content: "partial".into(),
        });
        state.apply_backend_event(BackendEvent::StreamEnd {
            new_messages: vec![Message {
                id: 1,
                session_id: "test".into(),
                role: MessageRole::Assistant,
                content: "App built and checked.".into(),
                created_at: Utc::now(),
            }],
            agent: None,
            active_model: None,
            reasoning: vec![],
            token_usage: None,
            status: "idle".into(),
        });
        assert_eq!(
            state.messages.len(),
            1,
            "model iterations must not duplicate chat messages"
        );
        assert_eq!(state.messages[0].content, "App built and checked.");
        assert!(!state.busy);
    }

    fn create_test_state() -> AppState {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        AppState::new(rx)
    }

    #[test]
    fn goal_updates_and_completions_are_available() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::GoalUpdate {
            lines: Some(vec!["Objective".into(), "Goal Paused".into()]),
        });
        assert_eq!(state.goal_panel.as_ref().unwrap()[1], "Goal Paused");
        for name in ["goal", "coordinate"] {
            assert!(state.slash_commands.iter().any(|c| c.name == name));
        }
        state.apply_backend_event(BackendEvent::GoalUpdate { lines: None });
        assert!(state.goal_panel.is_none());
    }

    #[test]
    fn job_follow_up_shows_notice_and_marks_busy() {
        let mut state = create_test_state();
        state.busy = false;
        state.error = Some("previous error".into());
        state.scroll_offset = 10;
        let text = "Automatic notice: background jobs failed.".to_string();
        state.apply_backend_event(BackendEvent::JobFollowUp { text: text.clone() });
        assert!(state.busy);
        assert!(state.error.is_none());
        assert_eq!(state.scroll_offset, 0);
        assert_eq!(state.last_submitted_text.as_deref(), Some(text.as_str()));
        assert_eq!(state.messages.last().unwrap().content, text);
        assert!(state.status.contains("asking the agent to fix it"));
    }

    #[test]
    fn preferences_and_phase4_completions_are_available() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::Preferences {
            effort: Some(spec_ai_core::config::Effort::High),
            osc52: spec_ai_core::config::Osc52Mode::Never,
        });
        assert_eq!(state.effort, Some(spec_ai_core::config::Effort::High));
        assert_eq!(state.osc52, spec_ai_core::config::Osc52Mode::Never);
        for name in [
            "usage",
            "effort",
            "compact",
            "fork",
            "export",
            "copy",
            "copy-last",
            "copy-convo",
        ] {
            assert!(
                state.slash_commands.iter().any(|c| c.name == name),
                "{name}"
            );
        }
    }

    #[test]
    fn initialized_discards_activities_and_streaming_placeholder() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::ActivityStarted {
            tool_name: "shell".into(),
            arguments: serde_json::json!({}),
        });
        state.apply_backend_event(BackendEvent::StreamStart);
        state.apply_backend_event(BackendEvent::Initialized {
            agent: None,
            active_model: None,
            yolo_mode_active: false,
            plan_mode_active: false,
            messages: vec![make_test_message(MessageRole::Assistant, "Persisted")],
            reasoning: vec![],
            token_usage: None,
            status: "idle".into(),
        });
        assert_eq!(state.messages.len(), 1);
        assert!(state.messages[0].activity.is_none());
        assert!(!state.is_streaming_message(0));
    }

    #[test]
    fn activities_keep_preamble_order_stream_tail_and_final_payload() {
        for preamble in ["", "Checking now."] {
            let mut state = create_test_state();
            state.apply_backend_event(BackendEvent::StreamStart);
            state.apply_backend_event(BackendEvent::StreamDelta {
                content: preamble.into(),
            });
            state.apply_backend_event(BackendEvent::ActivityStarted {
                tool_name: "shell".into(),
                arguments: serde_json::json!({"command":"echo hi"}),
            });
            let index = usize::from(!preamble.is_empty());
            assert_eq!(state.messages.len(), index + 1);
            if index == 1 {
                assert_eq!(state.messages[0].content, preamble);
            }
            state.apply_backend_event(BackendEvent::ActivityOutput {
                stream: spec_ai_core::tools::ToolOutputStream::Stdout,
                chunk: "old\rhi".into(),
            });
            assert!(state.status_text().contains("running shell: echo hi"));
            state.apply_backend_event(BackendEvent::ActivityFinished {
                success: false, output: Some(String::new()),
                error: Some(serde_json::json!({"exit_code":1,"duration_ms":3200,"stdout":"hi\n","stderr":"bad\n"}).to_string()),
            });
            let activity = state.messages[index].activity.as_ref().unwrap();
            assert_eq!(activity.state, ActivityState::Failed);
            assert_eq!(activity.exit_code, Some(1));
            assert_eq!(activity.elapsed(), std::time::Duration::from_millis(3200));
            assert_eq!(activity.output[0].text, "hi");
            assert_eq!(activity.first_error_line().as_deref(), Some("bad"));
            state.apply_backend_event(BackendEvent::StreamStart);
            state.apply_backend_event(BackendEvent::StreamDelta {
                content: "Done".into(),
            });
            assert_eq!(state.messages[index + 1].content, "Done");
            assert!(state.messages[index].activity.is_some());
        }
    }

    #[test]
    fn denied_activity_records_final_result_and_clear_removes_stream_index() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::ActivityStarted {
            tool_name: "shell".into(),
            arguments: serde_json::json!({}),
        });
        state.apply_backend_event(BackendEvent::ActivityApproval {
            tool_name: "shell".into(),
            approved: false,
        });
        state.apply_backend_event(BackendEvent::ActivityFinished {
            success: false,
            output: None,
            error: Some("denied".into()),
        });
        let activity = state.messages[0].activity.as_ref().unwrap();
        assert_eq!(activity.state, ActivityState::Denied);
        assert!(activity.duration.is_some());
        assert_eq!(activity.error.as_deref(), Some("denied"));
        state.apply_backend_event(BackendEvent::StreamStart);
        state.clear_chat();
        state.apply_backend_event(BackendEvent::StreamStart);
        assert_eq!(state.messages.len(), 1);
        assert!(state.is_streaming_message(0));
    }

    #[test]
    fn panel_focus_equality() {
        assert_eq!(PanelFocus::Input, PanelFocus::Input);
        assert_eq!(PanelFocus::Chat, PanelFocus::Chat);
        assert_ne!(PanelFocus::Input, PanelFocus::Chat);
    }

    #[test]
    fn default_reasoning_returns_three_lines() {
        let reasoning = default_reasoning();
        assert_eq!(reasoning.len(), 3);
    }

    #[test]
    fn default_reasoning_contains_expected_content() {
        let reasoning = default_reasoning();
        assert!(reasoning[0].contains("Recall"));
        assert!(reasoning[1].contains("Tool"));
        assert!(reasoning[2].contains("Tokens"));
    }

    #[test]
    fn default_slash_commands_not_empty() {
        let commands = default_slash_commands();
        assert!(!commands.is_empty());
    }

    #[test]
    fn default_slash_commands_contains_help() {
        let commands = default_slash_commands();
        assert!(commands.iter().any(|cmd| cmd.name == "help"));
    }

    #[test]
    fn default_slash_commands_contains_config() {
        let commands = default_slash_commands();
        assert!(commands.iter().any(|cmd| cmd.name == "config"));
    }

    #[test]
    fn default_slash_commands_contains_provider() {
        let commands = default_slash_commands();
        assert!(commands.iter().any(|cmd| cmd.name == "provider"));
    }

    #[test]
    fn default_slash_commands_contains_model() {
        let commands = default_slash_commands();
        assert!(commands.iter().any(|cmd| cmd.name == "model"));
    }

    #[test]
    fn default_slash_commands_contains_switch() {
        let commands = default_slash_commands();
        assert!(commands.iter().any(|cmd| cmd.name == "switch"));
    }

    #[test]
    fn default_slash_commands_contain_copy_commands() {
        let commands = default_slash_commands();
        assert!(commands.iter().any(|cmd| cmd.name == "copy-convo"));
        assert!(commands.iter().any(|cmd| cmd.name == "copy-last"));
    }

    #[test]
    fn default_slash_commands_all_have_descriptions() {
        let commands = default_slash_commands();
        for cmd in commands {
            assert!(
                !cmd.description.is_empty(),
                "Command '{}' has no description",
                cmd.name
            );
        }
    }

    #[test]
    fn clean_text_preserves_plain_text() {
        let text = "Hello, world!";
        assert_eq!(clean_text(text), "Hello, world!");
    }

    #[test]
    fn clean_text_strips_ansi_color_codes() {
        let text = "\x1b[31mRed text\x1b[0m";
        assert_eq!(clean_text(text), "Red text");
    }

    #[test]
    fn clean_text_strips_bold_codes() {
        let text = "\x1b[1mBold\x1b[0m";
        assert_eq!(clean_text(text), "Bold");
    }

    #[test]
    fn clean_text_strips_multiple_codes() {
        let text = "\x1b[1;32mGreen Bold\x1b[0m and \x1b[34mBlue\x1b[0m";
        assert_eq!(clean_text(text), "Green Bold and Blue");
    }

    #[test]
    fn clean_text_handles_empty_string() {
        assert_eq!(clean_text(""), "");
    }

    #[test]
    fn app_state_new_initializes_correctly() {
        let state = create_test_state();
        assert_eq!(state.focus, PanelFocus::Input);
        assert_eq!(state.scroll_offset, 0);
        assert!(!state.quit);
        assert!(state.busy);
        assert_eq!(state.tick, 0);
        assert!(state.messages.is_empty());
        assert!(state.active_agent.is_none());
        assert!(state.active_model.is_none());
        assert!(state.error.is_none());
        assert!(state.last_submitted_text.is_none());
    }

    #[test]
    fn app_state_new_has_default_status() {
        let state = create_test_state();
        assert!(state.status.contains("Connecting"));
    }

    #[test]
    fn app_state_new_has_slash_commands() {
        let state = create_test_state();
        assert!(!state.slash_commands.is_empty());
    }

    #[test]
    fn app_state_new_has_default_reasoning() {
        let state = create_test_state();
        assert_eq!(state.reasoning.len(), 3);
    }

    #[test]
    fn apply_backend_event_quit_sets_flag() {
        let mut state = create_test_state();
        assert!(!state.quit);
        state.apply_backend_event(BackendEvent::Quit);
        assert!(state.quit);
    }

    #[test]
    fn apply_backend_event_error_sets_error() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::Error {
            context: "test context".to_string(),
            message: "test error".to_string(),
        });
        assert!(!state.busy);
        assert_eq!(state.error, Some("test error".to_string()));
        assert!(state.status.contains("test context"));
    }

    #[test]
    fn apply_backend_event_error_adds_system_message() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::Error {
            context: "ctx".to_string(),
            message: "error msg".to_string(),
        });
        assert_eq!(state.messages.len(), 1);
        assert!(state.messages[0].content.contains("error msg"));
    }

    #[test]
    fn apply_backend_event_initialized_sets_agent() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::Initialized {
            agent: Some("test-agent".to_string()),
            active_model: Some("openai/gpt-5".to_string()),
            yolo_mode_active: true,
            plan_mode_active: false,
            messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Ready".to_string(),
        });
        assert_eq!(state.active_agent, Some("test-agent".to_string()));
        assert_eq!(state.active_model, Some("openai/gpt-5".to_string()));
        assert!(state.yolo_mode_active);
        assert!(!state.busy);
    }

    #[test]
    fn apply_backend_event_initialized_with_empty_reasoning_uses_default() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::Initialized {
            agent: None,
            active_model: None,
            yolo_mode_active: false,
            plan_mode_active: false,
            messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Ready".to_string(),
        });
        // Should use default reasoning when empty
        assert_eq!(state.reasoning.len(), 3);
    }

    #[test]
    fn apply_backend_event_initialized_with_reasoning_preserves_it() {
        let mut state = create_test_state();
        let custom_reasoning = vec!["Custom line".to_string()];
        state.apply_backend_event(BackendEvent::Initialized {
            agent: None,
            active_model: None,
            yolo_mode_active: false,
            plan_mode_active: false,
            messages: vec![],
            reasoning: custom_reasoning.clone(),
            token_usage: None,
            status: "Ready".to_string(),
        });
        assert_eq!(state.reasoning, custom_reasoning);
    }

    #[test]
    fn apply_backend_event_command_result_clears_busy() {
        let mut state = create_test_state();
        state.busy = true;
        state.apply_backend_event(BackendEvent::CommandResult {
            agent: None,
            active_model: None,
            response: None,
            new_messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Done".to_string(),
        });
        assert!(!state.busy);
    }

    #[test]
    fn apply_backend_event_command_result_updates_status() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::CommandResult {
            agent: None,
            active_model: None,
            response: None,
            new_messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "New status".to_string(),
        });
        assert_eq!(state.status, "New status");
    }

    #[test]
    fn apply_backend_event_command_result_with_response_adds_message() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::CommandResult {
            agent: None,
            active_model: None,
            response: Some("Response text".to_string()),
            new_messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Done".to_string(),
        });
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].content, "Response text");
    }

    #[test]
    fn apply_backend_event_command_result_labels_agent_output_as_assistant() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::CommandResult {
            agent: None,
            active_model: None,
            response: Some(
                "assistant: Neocortex uncertain: top class 1 (confidence: 0.50)".to_string(),
            ),
            new_messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Done".to_string(),
        });

        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].role, ChatRole::Assistant);
        assert_eq!(
            state.messages[0].content,
            "Neocortex uncertain: top class 1 (confidence: 0.50)"
        );
    }

    #[test]
    fn apply_backend_event_command_result_labels_terminal_agent_output_as_assistant() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::CommandResult {
            agent: None,
            active_model: None,
            response: Some("assistant:\n\nNeocortex uncertain: top class 1".to_string()),
            new_messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Done".to_string(),
        });

        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].role, ChatRole::Assistant);
        assert_eq!(
            state.messages[0].content,
            "Neocortex uncertain: top class 1"
        );
    }

    #[test]
    fn apply_backend_event_command_result_keeps_assistant_prefixed_words_as_system() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::CommandResult {
            agent: None,
            active_model: None,
            response: Some("assistants: listed".to_string()),
            new_messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Done".to_string(),
        });

        assert_eq!(state.messages[0].role, ChatRole::System);
    }

    #[test]
    fn apply_backend_event_command_result_empty_response_not_added() {
        let mut state = create_test_state();
        state.apply_backend_event(BackendEvent::CommandResult {
            agent: None,
            active_model: None,
            response: Some("   ".to_string()),
            new_messages: vec![],
            reasoning: vec![],
            token_usage: None,
            status: "Done".to_string(),
        });
        // Empty/whitespace-only response should not add a message
        assert!(state.messages.is_empty());
    }

    fn make_test_message(role: MessageRole, content: &str) -> Message {
        Message {
            id: 0,
            session_id: "test-session".to_string(),
            role,
            content: content.to_string(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn append_messages_adds_new_messages() {
        let mut state = create_test_state();
        let messages = vec![make_test_message(MessageRole::Assistant, "Hello")];
        state.append_messages(&messages);
        assert_eq!(state.messages.len(), 1);
    }

    #[test]
    fn append_messages_skips_duplicate_user_message() {
        let mut state = create_test_state();
        state.last_submitted_text = Some("Hello".to_string());
        let messages = vec![make_test_message(MessageRole::User, "Hello")];
        state.append_messages(&messages);
        // Should skip the duplicate
        assert!(state.messages.is_empty());
    }

    #[test]
    fn append_messages_keeps_non_duplicate_user_message() {
        let mut state = create_test_state();
        state.last_submitted_text = Some("Hello".to_string());
        let messages = vec![make_test_message(MessageRole::User, "Different message")];
        state.append_messages(&messages);
        assert_eq!(state.messages.len(), 1);
    }

    #[test]
    fn append_messages_clears_last_submitted_after_skip() {
        let mut state = create_test_state();
        state.last_submitted_text = Some("Hello".to_string());
        let messages = vec![make_test_message(MessageRole::User, "Hello")];
        state.append_messages(&messages);
        assert!(state.last_submitted_text.is_none());
    }

    #[test]
    fn append_messages_resets_scroll_offset() {
        let mut state = create_test_state();
        state.scroll_offset = 10;
        let messages = vec![make_test_message(MessageRole::Assistant, "New message")];
        state.append_messages(&messages);
        assert_eq!(state.scroll_offset, 0);
    }

    #[test]
    fn append_messages_only_skips_first_matching_user() {
        let mut state = create_test_state();
        state.last_submitted_text = Some("Hello".to_string());
        let messages = vec![
            make_test_message(MessageRole::User, "Hello"),
            make_test_message(MessageRole::User, "Hello"),
        ];
        state.append_messages(&messages);
        // First "Hello" is skipped, second one should be added
        assert_eq!(state.messages.len(), 1);
    }
}
