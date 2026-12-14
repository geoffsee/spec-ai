use crate::tools::builtin::process::capture_output;
use crate::tools::{Tool, ToolExecutionContext, ToolOutputSink, ToolResult};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::time;
use tracing::info;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-stream byte budget for compacted `stdout` / `stderr`.
/// Kept well below the 256 KB cumulative `max_tool_output_bytes` safety cap so
/// 10+ verbose `cargo test` / `cargo clippy` runs in a single turn stay safe.
const MAX_STREAM_BYTES: usize = 12_288;
const HEAD_BUDGET_BYTES: usize = 3_072;
const DIAGNOSTICS_BUDGET_BYTES: usize = 3_072;
const TAIL_BUDGET_BYTES: usize = 5_120;
const MAX_DIAGNOSTIC_LINE_BYTES: usize = 512;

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

struct CompactedStream {
    text: String,
    original_bytes: usize,
    compacted_bytes: usize,
    was_compacted: bool,
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, min_bytes: usize) -> usize {
    let mut idx = min_bytes.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn strip_ansi_for_matching(line: &str) -> Cow<'_, str> {
    if !line.contains('\x1b') {
        return Cow::Borrowed(line);
    }

    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let ch = line[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

fn is_diagnostic_line(line: &str) -> bool {
    let clean = strip_ansi_for_matching(line);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return false;
    }

    trimmed.starts_with("error[")
        || trimmed.starts_with("error:")
        || trimmed.starts_with("warning[")
        || trimmed.starts_with("warning:")
        || trimmed.starts_with("test result:")
        || trimmed.starts_with("failures:")
        || trimmed.starts_with("FAILED")
        || trimmed.contains("error[E")
        || trimmed.contains("aborting due to")
        || trimmed.contains("could not compile")
        || trimmed.contains("test result:")
        || trimmed.contains("panicked at")
        || trimmed.ends_with("... FAILED")
}

fn compact_text(text: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.len() <= 1 {
        let head_end = floor_char_boundary(text, HEAD_BUDGET_BYTES);
        let tail_start = ceil_char_boundary(text, text.len().saturating_sub(TAIL_BUDGET_BYTES));
        let head = &text[..head_end];
        let tail = &text[tail_start.max(head_end)..];
        let omitted_bytes = text.len().saturating_sub(head.len() + tail.len());
        return format!("{head}\n[... truncated {omitted_bytes} bytes / 1 lines ...]\n{tail}");
    }

    let mut head_end = 0usize;
    let mut head_bytes = 0usize;
    while head_end < lines.len() && head_bytes + lines[head_end].len() <= HEAD_BUDGET_BYTES {
        head_bytes += lines[head_end].len();
        head_end += 1;
    }

    let mut tail_start = lines.len();
    let mut tail_bytes = 0usize;
    while tail_start > head_end && tail_bytes + lines[tail_start - 1].len() <= TAIL_BUDGET_BYTES {
        tail_start -= 1;
        tail_bytes += lines[tail_start].len();
    }

    let mut head_extra_omitted_bytes = 0usize;
    let head_text: String = if head_end > 0 {
        lines[..head_end].concat()
    } else if head_end < tail_start {
        let first = lines[0];
        let cut = floor_char_boundary(first, HEAD_BUDGET_BYTES);
        head_extra_omitted_bytes = first.len().saturating_sub(cut);
        head_end = 1;
        first[..cut].to_string()
    } else {
        String::new()
    };

    let mut tail_extra_omitted_bytes = 0usize;
    let tail_text: String = if tail_start < lines.len() {
        lines[tail_start..].concat()
    } else if tail_start > head_end {
        let last = lines[lines.len() - 1];
        let cut = ceil_char_boundary(last, last.len().saturating_sub(TAIL_BUDGET_BYTES));
        tail_extra_omitted_bytes = cut;
        tail_start = lines.len() - 1;
        last[cut..].to_string()
    } else {
        String::new()
    };

    let middle = &lines[head_end..tail_start];
    let mut diag_buf = String::new();
    let mut kept_diag_lines = 0usize;
    let mut kept_diag_orig_bytes = 0usize;
    for line in middle {
        if !is_diagnostic_line(line) {
            continue;
        }
        let trimmed_line = line.trim_end_matches(['\r', '\n']);
        let formatted = if trimmed_line.len() > MAX_DIAGNOSTIC_LINE_BYTES {
            let cut =
                floor_char_boundary(trimmed_line, MAX_DIAGNOSTIC_LINE_BYTES.saturating_sub(3));
            format!("{}...\n", &trimmed_line[..cut])
        } else {
            format!("{trimmed_line}\n")
        };
        if diag_buf.len() + formatted.len() <= DIAGNOSTICS_BUDGET_BYTES {
            diag_buf.push_str(&formatted);
            kept_diag_lines += 1;
            kept_diag_orig_bytes += line.len();
        }
    }

    let middle_total_bytes = middle.iter().map(|line| line.len()).sum::<usize>()
        + head_extra_omitted_bytes
        + tail_extra_omitted_bytes;
    let omitted_bytes = middle_total_bytes.saturating_sub(kept_diag_orig_bytes);
    let omitted_lines = middle.len().saturating_sub(kept_diag_lines);

    let mut out = String::with_capacity(head_text.len() + diag_buf.len() + tail_text.len() + 192);
    out.push_str(&head_text);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "[... truncated {omitted_bytes} bytes / {omitted_lines} lines ...]\n"
    ));
    if kept_diag_lines > 0 {
        out.push_str(&format!(
            "[... preserved {kept_diag_lines} diagnostic lines from middle ...]\n"
        ));
        out.push_str(&diag_buf);
        out.push_str("[... tail ...]\n");
    }
    out.push_str(&tail_text);
    out
}

fn compact_output(output: &[u8]) -> CompactedStream {
    let text = String::from_utf8_lossy(output);
    let original_bytes = text.len();
    if original_bytes <= MAX_STREAM_BYTES {
        CompactedStream {
            text: text.into_owned(),
            original_bytes,
            compacted_bytes: original_bytes,
            was_compacted: false,
        }
    } else {
        let compacted = compact_text(&text);
        let compacted_bytes = compacted.len();
        CompactedStream {
            text: compacted,
            original_bytes,
            compacted_bytes,
            was_compacted: true,
        }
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
    let stdout_compaction = compact_output(&output.stdout);
    let stderr_compaction = compact_output(&output.stderr);
    let exit_code = output.status.code().unwrap_or_default();

    if stdout_compaction.was_compacted || stderr_compaction.was_compacted {
        let original_bytes = stdout_compaction.original_bytes + stderr_compaction.original_bytes;
        let compacted_bytes = stdout_compaction.compacted_bytes + stderr_compaction.compacted_bytes;
        info!(
            target: "spec_ai::tools::shell",
            event = "shell_output_compacted",
            command = %args.command,
            exit_code,
            original_bytes,
            compacted_bytes,
            stdout_original_bytes = stdout_compaction.original_bytes,
            stdout_compacted_bytes = stdout_compaction.compacted_bytes,
            stderr_original_bytes = stderr_compaction.original_bytes,
            stderr_compacted_bytes = stderr_compaction.compacted_bytes,
            "Compacted verbose shell output"
        );
    }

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
        stdout: stdout_compaction.text,
        stderr: stderr_compaction.text,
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

    #[test]
    fn compact_output_passes_short_output_unmodified() {
        let sample = "Compiling spec-ai-core v0.1.0\nFinished `dev` profile in 1.2s\n";
        let compacted = compact_output(sample.as_bytes());
        assert!(!compacted.was_compacted);
        assert_eq!(compacted.text, sample);
        assert_eq!(compacted.original_bytes, sample.len());
        assert_eq!(compacted.compacted_bytes, sample.len());
    }

    #[test]
    fn compact_output_preserves_head_tail_and_diagnostics_for_verbose_cargo_output() {
        let mut verbose = String::new();
        verbose.push_str("   Compiling spec-ai-core v0.1.0 (/workspace/crates/spec-ai-core)\n");
        verbose.push_str("    Checking spec-ai-cli v0.1.0 (/workspace/crates/spec-ai-cli)\n");
        for i in 0..900 {
            verbose.push_str(&format!(
                "   note: verbose compiler progress line {i:04} with extra context padding 0123456789abcdef\n"
            ));
        }
        verbose.push_str(
            "error[E0308]: mismatched types in crates/spec-ai-core/src/tools/builtin/shell.rs:42\n",
        );
        verbose.push_str(
            "\x1b[1m\x1b[31merror[E0425]\x1b[0m: cannot find value `missing_ident` in this scope\n",
        );
        for i in 900..1_800 {
            verbose.push_str(&format!(
                "   help: verbose clippy suggestion detail {i:04} with extra context padding 0123456789abcdef\n"
            ));
        }
        verbose.push_str("failures:\n");
        verbose.push_str("    tools::builtin::shell::tests::failing_case\n");
        verbose.push_str(
            "test result: FAILED. 42 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );
        verbose.push_str("error: aborting due to 2 previous errors\n");
        verbose.push_str("error: could not compile `spec-ai-core` (lib test)\n");

        assert!(
            verbose.len() > 100_000,
            "fixture should exceed 100 KB, got {}",
            verbose.len()
        );

        let compacted = compact_output(verbose.as_bytes());
        assert!(compacted.was_compacted);
        assert_eq!(compacted.original_bytes, verbose.len());
        assert_eq!(compacted.compacted_bytes, compacted.text.len());
        assert!(
            compacted.text.len() <= MAX_STREAM_BYTES,
            "compacted output {} exceeded MAX_STREAM_BYTES {}",
            compacted.text.len(),
            MAX_STREAM_BYTES
        );

        assert!(compacted.text.contains("Compiling spec-ai-core v0.1.0"));
        assert!(compacted.text.contains("[... truncated "));
        assert!(compacted.text.contains(" bytes / "));
        assert!(compacted.text.contains(" lines ...]"));
        assert!(compacted.text.contains("error[E0308]: mismatched types"));
        assert!(compacted.text.contains("cannot find value `missing_ident`"));
        assert!(
            compacted
                .text
                .contains("test result: FAILED. 42 passed; 1 failed")
        );
        assert!(
            compacted
                .text
                .contains("error: aborting due to 2 previous errors")
        );
        assert!(
            compacted
                .text
                .contains("error: could not compile `spec-ai-core`")
        );
    }

    #[test]
    fn compact_output_handles_single_giant_utf8_line_safely() {
        let huge_line = "🦀─abc".repeat(15_000);
        assert!(huge_line.len() > 100_000);

        let compacted = compact_output(huge_line.as_bytes());
        assert!(compacted.was_compacted);
        assert!(compacted.text.len() <= MAX_STREAM_BYTES);
        assert!(compacted.text.contains("[... truncated "));
        assert!(compacted.text.contains(" bytes / 1 lines ...]"));
    }

    #[test]
    fn repeated_compacted_shell_calls_stay_under_max_tool_output_bytes() {
        use crate::agent::safety::RunSafetyBudget;
        use crate::config::SafetyConfig;

        let budget = RunSafetyBudget::new(SafetyConfig {
            max_tool_output_bytes: 256 * 1024,
            ..SafetyConfig::default()
        });

        let mut noisy_clippy = String::new();
        noisy_clippy.push_str("    Checking spec-ai-core v0.1.0\n");
        for i in 0..1_600 {
            noisy_clippy.push_str(&format!(
                "   --> crates/spec-ai-core/src/lib.rs:{i}:1 noisy clippy diagnostic line padding\n"
            ));
        }
        noisy_clippy.push_str("error: aborting due to 3 previous errors\n");
        assert!(noisy_clippy.len() > 100_000);

        for _ in 0..12 {
            let stderr = compact_output(noisy_clippy.as_bytes());
            assert!(stderr.was_compacted);
            let output = ShellOutput {
                command: "cargo clippy --all-targets -- -D warnings".to_string(),
                shell: "/bin/sh".to_string(),
                stdout: String::new(),
                stderr: stderr.text,
                exit_code: 101,
                duration_ms: 420,
            };
            let serialized = serde_json::to_string(&output).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&serialized).unwrap();
            assert_eq!(parsed["exit_code"], 101);
            assert!(
                parsed["stderr"]
                    .as_str()
                    .unwrap()
                    .contains("error: aborting due to 3 previous errors")
            );
            budget
                .record_tool_output(&serialized)
                .expect("12 compacted verbose cargo clippy calls should stay under 256 KB");
        }

        let stats = budget.stats();
        assert!(
            stats.tool_output_bytes < 200 * 1024,
            "expected cumulative bytes well below 256 KB, got {}",
            stats.tool_output_bytes
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_tool_compacts_verbose_output_and_keeps_valid_json_envelope() {
        let tool = ShellTool::new();
        let result = tool
            .execute(serde_json::json!({
                "command": "awk 'BEGIN { print \"HEAD_START\"; for (i = 1; i <= 3000; i++) { if (i == 1500) print \"error[E0308]: middle diagnostic\"; else print \"noise line \" i \" padding 0123456789abcdef0123456789abcdef\"; } print \"test result: FAILED. 1 failed\"; print \"error: aborting due to 1 previous error\" }'",
                "shell": "/bin/sh"
            }))
            .await
            .unwrap();

        assert!(result.success);
        let payload: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(payload["exit_code"], 0);
        let stdout = payload["stdout"].as_str().unwrap();
        assert!(stdout.len() <= MAX_STREAM_BYTES);
        assert!(stdout.contains("HEAD_START"));
        assert!(stdout.contains("[... truncated "));
        assert!(stdout.contains("error[E0308]: middle diagnostic"));
        assert!(stdout.contains("test result: FAILED. 1 failed"));
        assert!(stdout.contains("error: aborting due to 1 previous error"));
    }
}
