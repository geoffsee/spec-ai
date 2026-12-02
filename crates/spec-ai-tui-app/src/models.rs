use chrono::{DateTime, Local, Utc};
use serde_json::Value;
use spec_ai_core::tools::ToolOutputStream;
use spec_ai_core::types::{Message, MessageRole};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
    System,
    Agent(String),
}

impl ChatRole {
    pub fn label(&self) -> String {
        match self {
            ChatRole::User => "User".to_string(),
            ChatRole::Assistant => "Assistant".to_string(),
            ChatRole::System => "System".to_string(),
            ChatRole::Agent(id) => format!("Agent {id}"),
        }
    }
}

/// Lifecycle of one tool call shown inline in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Running,
    AwaitingApproval,
    Denied,
    Succeeded,
    Failed,
}

impl ActivityState {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Denied | Self::Succeeded | Self::Failed)
    }
}

/// One captured output line, tagged with its stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    pub stream: ToolOutputStream,
    pub text: String,
}

/// TUI-only record of a tool call; never persisted.
#[derive(Debug, Clone)]
pub struct ToolActivity {
    pub tool_name: String,
    pub arguments: Value,
    pub state: ActivityState,
    pub started: Instant,
    pub duration: Option<Duration>,
    pub exit_code: Option<i32>,
    pub output: VecDeque<OutputLine>,
    pub result: Option<String>,
    pub error: Option<String>,
}

impl ToolActivity {
    pub const MAX_OUTPUT_LINES: usize = 500;

    pub fn new(tool_name: impl Into<String>, arguments: Value) -> Self {
        Self {
            tool_name: tool_name.into(),
            arguments,
            state: ActivityState::Running,
            started: Instant::now(),
            duration: None,
            exit_code: None,
            output: VecDeque::new(),
            result: None,
            error: None,
        }
    }

    pub fn elapsed(&self) -> Duration {
        self.duration.unwrap_or_else(|| self.started.elapsed())
    }

    /// Appends a line, keeping only the text after the last carriage return so
    /// progress bars show their latest state.
    pub fn push_output(&mut self, stream: ToolOutputStream, chunk: &str) {
        for line in chunk.split_terminator('\n') {
            let line = line.trim_end_matches('\r');
            let last = line.rsplit('\r').next().unwrap_or(line);
            let text = strip_ansi(last).replace('\t', "    ");
            self.output.push_back(OutputLine { stream, text });
            if self.output.len() > Self::MAX_OUTPUT_LINES {
                self.output.pop_front();
            }
        }
    }

    pub fn finish(&mut self, success: bool, output: Option<String>, error: Option<String>) {
        let process = matches!(self.tool_name.as_str(), "shell" | "bash")
            .then(|| {
                output
                    .as_deref()
                    .and_then(ProcessResult::parse)
                    .or_else(|| error.as_deref().and_then(ProcessResult::parse))
            })
            .flatten();
        let mut duration = self.started.elapsed();
        if let Some(process) = &process {
            self.exit_code = Some(process.exit_code);
            if let Some(ms) = process.duration_ms {
                duration = Duration::from_millis(ms);
            }
            if self.output.is_empty() {
                self.push_process_output(process);
            }
        }
        self.duration = Some(duration);
        self.state = match self.state {
            ActivityState::Denied => ActivityState::Denied,
            _ if success => ActivityState::Succeeded,
            _ => ActivityState::Failed,
        };
        self.result = output;
        self.error = error;
    }

    fn push_process_output(&mut self, process: &ProcessResult) {
        for (stream, text) in [
            (ToolOutputStream::Stdout, &process.stdout),
            (ToolOutputStream::Stderr, &process.stderr),
        ] {
            let text = text.strip_suffix('\n').unwrap_or(text);
            if !text.is_empty() {
                self.push_output(stream, text);
            }
        }
    }

    /// First line explaining a failure: process stderr, or the tool error text.
    pub fn first_error_line(&self) -> Option<String> {
        let first = |text: &str| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(strip_ansi)
        };
        if self.exit_code.is_some() {
            if let Some(process) = self
                .result
                .as_deref()
                .and_then(ProcessResult::parse)
                .or_else(|| self.error.as_deref().and_then(ProcessResult::parse))
            {
                if let Some(line) = first(&process.stderr) {
                    return Some(line);
                }
            }
            return self
                .output
                .iter()
                .filter(|line| line.stream == ToolOutputStream::Stderr)
                .find_map(|line| first(&line.text));
        }
        self.error.as_deref().and_then(first)
    }
}

/// Shell/bash result payload fields the TUI cares about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessResult {
    pub exit_code: i32,
    pub duration_ms: Option<u64>,
    pub stdout: String,
    pub stderr: String,
}

impl ProcessResult {
    pub fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text.trim()).ok()?;
        let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
        Some(Self {
            exit_code: i32::try_from(value.get("exit_code")?.as_i64()?).ok()?,
            duration_ms: value.get("duration_ms").and_then(Value::as_u64),
            stdout: field("stdout").to_string(),
            stderr: field("stderr").to_string(),
        })
    }
}

impl ToolActivity {
    const SUMMARY_CHARS: usize = 120;

    /// One line naming the exact action. File contents are never included.
    pub fn summary(&self) -> String {
        let args = &self.arguments;
        let text = |key: &str| args.get(key).and_then(Value::as_str);
        let summary = match self.tool_name.as_str() {
            "shell" | "bash" => {
                let command = text("command").unwrap_or_default();
                let mut line = format!("$ {}", first_line(command));
                if let Some(dir) = text("working_dir") {
                    line.push_str(&format!("   (in {dir})"));
                }
                let ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(30_000);
                line.push_str(&format!(
                    " · timeout {}",
                    format_duration(Duration::from_millis(ms))
                ));
                line
            },
            "file_read" => text("path").unwrap_or_default().to_string(),
            "file_write" => {
                let bytes = text("content").map(str::len).unwrap_or_default();
                format!("{} · {bytes} bytes", text("path").unwrap_or_default())
            },
            "search" | "grep" | "rg" => {
                let pattern = text("pattern").or(text("query")).unwrap_or_default();
                match text("path").or(text("root")) {
                    Some(path) => format!("{pattern:?} in {path}"),
                    None => format!("{pattern:?}"),
                }
            },
            name if spec_ai_core::jobs::JOB_TOOLS.contains(&name) => text("label")
                .or(text("job_id"))
                .map(str::to_string)
                .or_else(|| {
                    args.get("job_ids").and_then(Value::as_array).map(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                })
                .unwrap_or_else(|| compact_json(args)),
            _ => compact_json(args),
        };
        truncate_chars(&summary, Self::SUMMARY_CHARS)
    }

    /// Short form of the action for the status bar.
    pub fn brief(&self) -> String {
        let brief = match self.tool_name.as_str() {
            "shell" | "bash" => first_line(
                self.arguments
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            _ => self.summary(),
        };
        truncate_chars(&brief, 48)
    }
}

/// First line of `text`, with an ellipsis when more lines follow.
fn first_line(text: &str) -> String {
    let mut lines = text.trim().lines();
    let first = lines.next().unwrap_or_default().to_string();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

/// Truncates to `max` characters, ending with an ellipsis when cut.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// `42s` / `2m05s` for running timers.
pub fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

/// `42.1s` / `2m05s` for final durations.
pub fn format_duration(duration: Duration) -> String {
    if duration.as_secs() < 60 {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        format_elapsed(duration)
    }
}
fn strip_ansi(text: &str) -> String {
    strip_ansi_escapes::strip(text)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_else(|_| text.to_string())
}
#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    pub timestamp: String,
    /// Set for inline tool activity entries.
    pub activity: Option<ToolActivity>,
}

impl ChatMessage {
    pub fn activity(tool_name: &str, arguments: Value) -> Self {
        Self {
            role: ChatRole::System,
            content: format!("{tool_name} {arguments}"),
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            activity: Some(ToolActivity::new(tool_name, arguments)),
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            activity: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            activity: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            activity: None,
        }
    }

    pub fn from_backend(message: &Message) -> Self {
        let role = match &message.role {
            MessageRole::System => ChatRole::System,
            MessageRole::Assistant => ChatRole::Assistant,
            MessageRole::User => ChatRole::User,
            MessageRole::Agent(id) => ChatRole::Agent(id.clone()),
        };

        Self {
            role,
            content: message.content.clone(),
            timestamp: format_timestamp(message.created_at),
            activity: None,
        }
    }
}

fn format_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp
        .with_timezone(&Local)
        .format("%H:%M:%S")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_tail_caps_lines_and_collapses_progress() {
        let mut activity = ToolActivity::new("shell", serde_json::json!({}));
        for i in 0..600 {
            activity.push_output(ToolOutputStream::Stdout, &format!("old\r{i}\n"));
        }
        assert_eq!(activity.output.len(), 500);
        assert_eq!(activity.output.front().unwrap().text, "100");
        assert_eq!(activity.output.back().unwrap().text, "599");
    }

    #[test]
    fn chat_role_label_user() {
        assert_eq!(ChatRole::User.label(), "User");
    }

    #[test]
    fn chat_role_label_assistant() {
        assert_eq!(ChatRole::Assistant.label(), "Assistant");
    }

    #[test]
    fn chat_role_label_system() {
        assert_eq!(ChatRole::System.label(), "System");
    }

    #[test]
    fn chat_role_label_agent() {
        let agent = ChatRole::Agent("test-agent".to_string());
        assert_eq!(agent.label(), "Agent test-agent");
    }

    #[test]
    fn chat_role_label_agent_with_spaces() {
        let agent = ChatRole::Agent("my agent 1".to_string());
        assert_eq!(agent.label(), "Agent my agent 1");
    }

    #[test]
    fn chat_message_system_sets_correct_role() {
        let msg = ChatMessage::system("Hello");
        assert_eq!(msg.role, ChatRole::System);
        assert_eq!(msg.content, "Hello");
    }

    #[test]
    fn chat_message_system_accepts_string() {
        let msg = ChatMessage::system(String::from("Test message"));
        assert_eq!(msg.content, "Test message");
    }

    #[test]
    fn chat_message_user_sets_correct_role() {
        let msg = ChatMessage::user("User input");
        assert_eq!(msg.role, ChatRole::User);
        assert_eq!(msg.content, "User input");
    }

    #[test]
    fn chat_message_user_accepts_string() {
        let msg = ChatMessage::user(String::from("Another message"));
        assert_eq!(msg.content, "Another message");
    }

    #[test]
    fn chat_message_timestamp_is_valid_format() {
        let msg = ChatMessage::system("test");
        // Timestamp should be in HH:MM:SS format
        assert_eq!(msg.timestamp.len(), 8);
        assert!(msg.timestamp.chars().nth(2) == Some(':'));
        assert!(msg.timestamp.chars().nth(5) == Some(':'));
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
    fn chat_message_from_backend_user_role() {
        let backend_msg = make_test_message(MessageRole::User, "User content");
        let chat_msg = ChatMessage::from_backend(&backend_msg);
        assert_eq!(chat_msg.role, ChatRole::User);
        assert_eq!(chat_msg.content, "User content");
    }

    #[test]
    fn chat_message_from_backend_assistant_role() {
        let backend_msg = make_test_message(MessageRole::Assistant, "Assistant response");
        let chat_msg = ChatMessage::from_backend(&backend_msg);
        assert_eq!(chat_msg.role, ChatRole::Assistant);
        assert_eq!(chat_msg.content, "Assistant response");
    }

    #[test]
    fn chat_message_from_backend_system_role() {
        let backend_msg = make_test_message(MessageRole::System, "System notification");
        let chat_msg = ChatMessage::from_backend(&backend_msg);
        assert_eq!(chat_msg.role, ChatRole::System);
        assert_eq!(chat_msg.content, "System notification");
    }

    #[test]
    fn chat_message_from_backend_agent_role() {
        let backend_msg =
            make_test_message(MessageRole::Agent("agent-42".to_string()), "Agent output");
        let chat_msg = ChatMessage::from_backend(&backend_msg);
        assert_eq!(chat_msg.role, ChatRole::Agent("agent-42".to_string()));
        assert_eq!(chat_msg.content, "Agent output");
    }

    #[test]
    fn format_timestamp_produces_valid_format() {
        let timestamp = Utc::now();
        let formatted = format_timestamp(timestamp);
        // Should be HH:MM:SS format
        assert_eq!(formatted.len(), 8);
        assert!(formatted.chars().nth(2) == Some(':'));
        assert!(formatted.chars().nth(5) == Some(':'));
    }

    #[test]
    fn chat_role_equality() {
        assert_eq!(ChatRole::User, ChatRole::User);
        assert_eq!(ChatRole::Assistant, ChatRole::Assistant);
        assert_eq!(ChatRole::System, ChatRole::System);
        assert_eq!(
            ChatRole::Agent("foo".to_string()),
            ChatRole::Agent("foo".to_string())
        );
        assert_ne!(
            ChatRole::Agent("foo".to_string()),
            ChatRole::Agent("bar".to_string())
        );
        assert_ne!(ChatRole::User, ChatRole::Assistant);
    }
}
