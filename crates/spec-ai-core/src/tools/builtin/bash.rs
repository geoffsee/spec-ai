use crate::tools::builtin::process::capture_output;
use crate::tools::{Tool, ToolExecutionContext, ToolOutputSink, ToolResult};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::time;
use tracing::info;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_COMMAND_LENGTH: usize = 4096;
const MAX_OUTPUT_CHARS: usize = 16_384;
const DENYLIST: &[&str] = &[
    "sudo", "rm -rf", "reboot", "shutdown", ":(){", "mkfs", "dd if=", ">|",
];

#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    timeout_ms: Option<u64>,
    env: Option<HashMap<String, String>>,
    working_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct CommandOutput {
    command: String,
    stdout: String,
    stderr: String,
    exit_code: i32,
    duration_ms: u128,
}

fn truncate_output(input: &[u8]) -> String {
    let text = String::from_utf8_lossy(input);
    if text.len() <= MAX_OUTPUT_CHARS {
        text.to_string()
    } else {
        let mut truncated = text.chars().take(MAX_OUTPUT_CHARS).collect::<String>();
        truncated.push_str("...<truncated>");
        truncated
    }
}

fn validate_command(command: &str) -> Result<()> {
    if command.trim().is_empty() {
        return Err(anyhow!("Command cannot be empty"));
    }

    if command.len() > MAX_COMMAND_LENGTH {
        return Err(anyhow!(
            "Command exceeds maximum allowed length ({})",
            MAX_COMMAND_LENGTH
        ));
    }

    for forbidden in DENYLIST {
        if command.contains(forbidden) {
            return Err(anyhow!(format!(
                "Command contains forbidden pattern '{}'",
                forbidden
            )));
        }
    }

    Ok(())
}

async fn run_bash_command(
    args: &BashArgs,
    shell_path: &Path,
    sink: Option<ToolOutputSink>,
) -> Result<CommandOutput> {
    if !shell_path.exists() {
        return Err(anyhow!(format!(
            "Shell path {} does not exist",
            shell_path.display()
        )));
    }

    validate_command(&args.command)?;

    info!(
        target: "spec_ai::tools::bash",
        command = %args.command,
        shell = %shell_path.display(),
        "Executing bash command"
    );

    let timeout = args
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TIMEOUT);

    let mut command = Command::new(shell_path);
    command.arg("-c").arg(&args.command);
    command.kill_on_drop(true);
    // tokio's output() inherits stdin, unlike std. An inherited TUI terminal lets
    // children (e.g. create-vite) prompt invisibly and steal keystrokes.
    command.stdin(std::process::Stdio::null());

    if let Some(dir) = &args.working_dir {
        command.current_dir(dir);
    }

    if let Some(env) = &args.env {
        for (key, value) in env {
            command.env(key, value);
        }
    }

    let start = Instant::now();
    let output = match time::timeout(timeout, capture_output(&mut command, sink)).await {
        Ok(result) => result.context("Failed to execute bash command")?,
        Err(_) => {
            return Err(anyhow!(format!(
                "Command timed out after {} ms",
                timeout.as_millis()
            )));
        },
    };

    let duration = start.elapsed().as_millis();
    let stdout = truncate_output(&output.stdout);
    let stderr = truncate_output(&output.stderr);
    let exit_code = output.status.code().unwrap_or_default();

    info!(
        target: "spec_ai::tools::bash",
        command = %args.command,
        exit_code,
        duration_ms = duration,
        "Bash command finished"
    );

    Ok(CommandOutput {
        command: args.command.clone(),
        stdout,
        stderr,
        exit_code,
        duration_ms: duration,
    })
}

/// Tool that executes bash commands with safety checks
pub struct BashTool {
    shell_path: String,
}

impl BashTool {
    pub fn new() -> Self {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
        Self { shell_path: shell }
    }

    pub fn with_shell(mut self, path: impl Into<String>) -> Self {
        self.shell_path = path.into();
        self
    }
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Executes bash commands with timeout, output capture, and denylisted operations"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Bash command to run"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Maximum execution time in milliseconds",
                    "minimum": 1000
                },
                "env": {
                    "type": "object",
                    "additionalProperties": {"type": "string"},
                    "description": "Environment variables for the process"
                },
                "working_dir": {
                    "type": "string",
                    "description": "Working directory for the command"
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, ToolExecutionContext::default())
            .await
    }

    async fn execute_with_context(
        &self,
        args: Value,
        context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        // T06: high-risk side effects; outcome only (no command text).
        spec_ai_otel::instrument::record_counter(
            "tool.bash.execute",
            1,
            &[spec_ai_otel::KeyValue::new("outcome", "attempted")],
        );
        let args: BashArgs =
            serde_json::from_value(args).context("Failed to parse bash arguments")?;
        let shell_path = Path::new(&self.shell_path);

        let output = run_bash_command(&args, shell_path, context.output_sink).await?;

        // A non-zero exit code is a valid command outcome (e.g. failing tests or
        // lint checks during TDD), not a tool-harness execution failure. Tool
        // errors (invalid args, denylist blocks, missing shell, spawn errors,
        // timeouts) return `Err(...)` above.
        Ok(ToolResult::success(
            serde_json::to_string(&output).context("Failed to serialize bash output")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_bash_success() {
        let tool = BashTool::new();
        let args = serde_json::json!({ "command": "echo test" });
        let result = tool.execute(args).await.unwrap();
        assert!(result.success);
        let payload: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert!(payload["stdout"].as_str().unwrap().contains("test"));
    }

    #[tokio::test]
    async fn test_bash_nonzero_exit_is_successful_tool_execution() {
        let tool = BashTool::new();
        let args = serde_json::json!({ "command": "exit 5" });
        let result = tool.execute(args).await.unwrap();
        assert!(result.success);
        assert!(result.error.is_none());
        let payload: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(payload["exit_code"], 5);
    }

    // Runs this test binary again with stdin held open as a pipe: an inherited
    // stdin makes `read` wait for the timeout instead of seeing EOF.
    #[tokio::test]
    async fn bash_children_do_not_inherit_stdin() {
        if std::env::var_os("SPEC_AI_STDIN_PROBE").is_some() {
            let result = BashTool::new()
                .execute(serde_json::json!({
                    "command": "head -c 1 >/dev/null; echo stdin-closed",
                    "timeout_ms": 2000
                }))
                .await;
            println!("PROBE_RESULT {:?}", result.map(|result| result.output));
            return;
        }
        let output = crate::tools::builtin::stdin_probe(
            "tools::builtin::bash::tests::bash_children_do_not_inherit_stdin",
        );
        assert!(output.contains("stdin-closed"), "{output}");
    }

    #[tokio::test]
    async fn bash_sink_streams_lines_in_order_and_result_matches_unsinked_run() {
        use crate::tools::ToolOutputStream;
        use crate::tools::builtin::process::test_support::{lines_of, recording_sink};

        let args = serde_json::json!({
            "command": "for i in 1 2 3; do echo out$i; echo err$i >&2; done; exit 3"
        });
        let (sink, lines) = recording_sink();
        let streamed = BashTool::new()
            .execute_with_context(
                args.clone(),
                ToolExecutionContext {
                    output_sink: Some(sink),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let plain = BashTool::new().execute(args).await.unwrap();

        assert_eq!(
            lines_of(&lines, ToolOutputStream::Stdout),
            ["out1", "out2", "out3"]
        );
        assert_eq!(
            lines_of(&lines, ToolOutputStream::Stderr),
            ["err1", "err2", "err3"]
        );
        let strip = |output: &str| {
            let mut value: serde_json::Value = serde_json::from_str(output).unwrap();
            value.as_object_mut().unwrap().remove("duration_ms");
            value
        };
        assert!(streamed.success);
        assert_eq!(streamed.success, plain.success);
        assert!(streamed.error.is_none());
        let streamed_payload = strip(&streamed.output);
        assert_eq!(streamed_payload, strip(&plain.output));
        assert_eq!(streamed_payload["exit_code"], 3);
    }

    #[tokio::test]
    async fn bash_denylist_still_applies_with_sink() {
        let (sink, lines) = crate::tools::builtin::process::test_support::recording_sink();
        let result = BashTool::new()
            .execute_with_context(
                serde_json::json!({ "command": "sudo echo hi" }),
                ToolExecutionContext {
                    output_sink: Some(sink),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.unwrap_err().to_string().contains("forbidden"));
        assert!(lines.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_bash_timeout_with_sink() {
        let (sink, _lines) = crate::tools::builtin::process::test_support::recording_sink();
        let started = Instant::now();
        let result = BashTool::new()
            .execute_with_context(
                serde_json::json!({ "command": "sleep 5", "timeout_ms": 1000 }),
                ToolExecutionContext {
                    output_sink: Some(sink),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn test_bash_timeout() {
        let tool = BashTool::new();
        let args = serde_json::json!({
            "command": "sleep 5",
            "timeout_ms": 1000
        });
        let result = tool.execute(args).await;
        assert!(result.is_err());
    }
}
