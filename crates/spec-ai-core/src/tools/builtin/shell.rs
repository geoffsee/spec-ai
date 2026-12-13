use crate::tools::builtin::process::capture_output;
use crate::tools::{Tool, ToolExecutionContext, ToolOutputSink, ToolResult};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::time;
use tracing::info;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_CHARS: usize = 16_384;

#[derive(Debug, Deserialize)]
struct ShellArgs {
    command: String,
    shell: Option<String>,
    shell_args: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
    working_dir: Option<String>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct ShellOutput {
    command: String,
    shell: String,
    stdout: String,
    stderr: String,
    exit_code: i32,
    duration_ms: u128,
}

fn default_shell() -> (String, Vec<String>) {
    #[cfg(target_os = "windows")]
    {
        ("cmd.exe".to_string(), vec!["/C".to_string()])
    }
    #[cfg(not(target_os = "windows"))]
    {
        (
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string()),
            vec!["-c".to_string()],
        )
    }
}

fn truncate_output(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    if text.len() <= MAX_OUTPUT_CHARS {
        text.to_string()
    } else {
        let mut truncated = text.chars().take(MAX_OUTPUT_CHARS).collect::<String>();
        truncated.push_str("...<truncated>");
        truncated
    }
}

async fn execute_shell_command(
    args: &ShellArgs,
    sink: Option<ToolOutputSink>,
) -> Result<ShellOutput> {
    if args.command.trim().is_empty() {
        return Err(anyhow!("shell command cannot be empty"));
    }

    let (default_shell, default_args) = default_shell();
    let shell_binary = args.shell.clone().unwrap_or(default_shell);
    let mut shell_args = args.shell_args.clone().unwrap_or(default_args);
    if shell_args.is_empty() {
        shell_args = if cfg!(windows) {
            vec!["/C".into()]
        } else {
            vec!["-c".into()]
        };
    }

    let shell_path = PathBuf::from(&shell_binary);
    if (shell_path.is_absolute() || shell_binary.contains(std::path::MAIN_SEPARATOR))
        && !shell_path.exists()
    {
        return Err(anyhow!(
            "Shell binary {} does not exist",
            shell_path.display()
        ));
    }

    let timeout = args
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TIMEOUT);

    let mut command = Command::new(&shell_binary);
    for arg in &shell_args {
        command.arg(arg);
    }
    command.arg(&args.command);
    command.kill_on_drop(true);
    // tokio's output() inherits stdin, unlike std. An inherited TUI terminal lets
    // children (e.g. create-vite) prompt invisibly and steal keystrokes.
    command.stdin(std::process::Stdio::null());

    if let Some(dir) = &args.working_dir {
        command.current_dir(dir);
    }

    if let Some(ref env) = args.env {
        for (key, value) in env {
            command.env(key, value);
        }
    }

    info!(
        target: "spec_ai::tools::shell",
        command = %args.command,
        shell = %shell_binary,
        "Executing shell command"
    );

    let start = Instant::now();
    let output = match time::timeout(timeout, capture_output(&mut command, sink)).await {
        Ok(result) => result.context("Failed to execute shell command")?,
        Err(_) => {
            return Err(anyhow!(format!(
                "Shell command timed out after {} ms",
                timeout.as_millis()
            )));
        },
    };

    let duration = start.elapsed().as_millis();
    let stdout = truncate_output(&output.stdout);
    let stderr = truncate_output(&output.stderr);
    let exit_code = output.status.code().unwrap_or_default();

    info!(
        target: "spec_ai::tools::shell",
        command = %args.command,
        shell = %shell_binary,
        exit_code,
        duration_ms = duration,
        "Shell command finished"
    );

    Ok(ShellOutput {
        command: args.command.clone(),
        shell: shell_binary,
        stdout,
        stderr,
        exit_code,
        duration_ms: duration,
    })
}

/// Cross-platform shell execution tool
pub struct ShellTool;

impl ShellTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Executes commands using the system shell with cross-platform support"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Command to execute"
                },
                "shell": {
                    "type": "string",
                    "description": "Shell binary to use (defaults to system shell)"
                },
                "shell_args": {
                    "type": "array",
                    "description": "Custom shell arguments (default -c or /C)",
                    "items": {"type": "string"}
                },
                "env": {
                    "type": "object",
                    "additionalProperties": {"type": "string"},
                    "description": "Environment variables for the shell"
                },
                "working_dir": {
                    "type": "string",
                    "description": "Working directory for the command"
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Maximum execution time in milliseconds"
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
        let args: ShellArgs =
            serde_json::from_value(args).context("Failed to parse shell arguments")?;

        let output = execute_shell_command(&args, context.output_sink).await?;

        // A non-zero exit code is a valid command outcome (e.g. failing tests or
        // lint checks during TDD), not a tool-harness execution failure. Tool
        // errors (invalid args, empty command, missing shell, spawn errors,
        // timeouts) return `Err(...)` above.
        Ok(ToolResult::success(
            serde_json::to_string(&output).context("Failed to serialize shell output")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_shell_default() {
        let tool = ShellTool::new();
        let args = serde_json::json!({
            "command": "echo shell-tool"
        });

        let result = tool.execute(args).await.unwrap();
        assert!(result.success);
        let payload: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert!(payload["stdout"].as_str().unwrap().contains("shell-tool"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_children_do_not_inherit_stdin() {
        if std::env::var_os("SPEC_AI_STDIN_PROBE").is_some() {
            let result = ShellTool::new()
                .execute(serde_json::json!({
                    "command": "head -c 1 >/dev/null; echo stdin-closed",
                    "shell": "/bin/bash",
                    "timeout_ms": 2000
                }))
                .await;
            println!("PROBE_RESULT {:?}", result.map(|result| result.output));
            return;
        }
        let output = crate::tools::builtin::stdin_probe(
            "tools::builtin::shell::tests::shell_children_do_not_inherit_stdin",
        );
        assert!(output.contains("stdin-closed"), "{output}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_sink_streams_lines_in_order_and_result_matches_unsinked_run() {
        use crate::tools::ToolOutputStream;
        use crate::tools::builtin::process::test_support::{lines_of, recording_sink};

        let args = serde_json::json!({
            "command": "for i in 1 2 3; do echo out$i; echo err$i >&2; done",
            "shell": "/bin/sh"
        });
        let (sink, lines) = recording_sink();
        let streamed = ShellTool::new()
            .execute_with_context(
                args.clone(),
                ToolExecutionContext {
                    output_sink: Some(sink),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let plain = ShellTool::new().execute(args).await.unwrap();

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
        assert_eq!(streamed.success, plain.success);
        assert_eq!(strip(&streamed.output), strip(&plain.output));
        assert_eq!(strip(&streamed.output)["stdout"], "out1\nout2\nout3\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_timeout_kills_streaming_command() {
        let (sink, lines) = crate::tools::builtin::process::test_support::recording_sink();
        let started = Instant::now();
        let result = ShellTool::new()
            .execute_with_context(
                serde_json::json!({
                    "command": "echo started; sleep 5; echo finished",
                    "shell": "/bin/sh",
                    "timeout_ms": 500
                }),
                ToolExecutionContext {
                    output_sink: Some(sink),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(3));
        let lines = lines.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].1, "started");
    }

    #[tokio::test]
    async fn test_shell_nonzero_exit() {
        let tool = ShellTool::new();
        let args = serde_json::json!({ "command": "exit 42" });
        let result = tool.execute(args).await.unwrap();
        assert!(result.success);
        assert!(result.error.is_none());
        let payload: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(payload["exit_code"], 42);
    }
}
