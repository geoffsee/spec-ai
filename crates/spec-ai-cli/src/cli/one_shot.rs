use anyhow::Result;
use std::io::Write;
use std::path::PathBuf;
use tokio::sync::mpsc;

use spec_ai_config::config::ApprovalMode;
use spec_ai_core::agent::{EngineType, RunEvent};
use spec_ai_core::cli::CliState;
use tracing::Instrument;

use super::args::OneShotOutputFormat;

pub(crate) fn harmony_message(
    role: &str,
    channel: &str,
    recipient: Option<&str>,
    content: &str,
    terminal: &str,
) -> String {
    let mut header = format!("<|start|>{}", role);
    if let Some(recipient) = recipient {
        header.push_str(" to=");
        header.push_str(recipient);
    }
    header.push_str("<|channel|>");
    header.push_str(channel);
    header.push_str("<|message|>");
    header.push_str(content);
    header.push_str(terminal);
    header
}

pub(crate) fn format_harmony_event(event: &RunEvent) -> Option<String> {
    match event {
        RunEvent::ToolCall {
            tool_name,
            arguments,
            ..
        } => {
            let args = serde_json::to_string(arguments).unwrap_or_else(|_| arguments.to_string());
            Some(format!(
                "<|start|>assistant to=functions.{}<|channel|>commentary <|constrain|>json<|message|>{}<|call|>",
                tool_name, args
            ))
        },
        RunEvent::ApprovalDecision {
            approved,
            reason,
            tool_name,
            ..
        } if !approved => {
            let payload = serde_json::json!({
                "type": "approval.decision",
                "tool_name": tool_name,
                "approved": approved,
                "reason": reason,
            });
            Some(harmony_message(
                "assistant",
                "commentary",
                None,
                &payload.to_string(),
                "<|end|>",
            ))
        },
        RunEvent::ToolResult {
            tool_name,
            success,
            output,
            error,
            ..
        } => {
            let payload = serde_json::json!({
                "success": success,
                "output": output,
                "error": error,
            });
            Some(harmony_message(
                &format!("functions.{}", tool_name),
                "commentary",
                Some("assistant"),
                &payload.to_string(),
                "<|end|>",
            ))
        },
        RunEvent::MessageFinal { content, .. } => Some(harmony_message(
            "assistant",
            "final",
            None,
            content,
            "<|return|>",
        )),
        RunEvent::Error { message, .. } => {
            let payload = serde_json::json!({
                "type": "error",
                "message": message,
            });
            Some(harmony_message(
                "assistant",
                "commentary",
                None,
                &payload.to_string(),
                "<|end|>",
            ))
        },
        RunEvent::RunStarted { .. }
        | RunEvent::MessageStarted { .. }
        | RunEvent::MessageDelta { .. }
        | RunEvent::ToolOutput { .. }
        | RunEvent::ApprovalRequested { .. }
        | RunEvent::ApprovalDecision { .. }
        | RunEvent::RunCompleted { .. } => None,
    }
}

pub(crate) fn write_run_event<W: Write>(
    writer: &mut W,
    format: OneShotOutputFormat,
    event: &RunEvent,
) -> Result<()> {
    match format {
        OneShotOutputFormat::Json => {
            serde_json::to_writer(&mut *writer, event)?;
            writeln!(writer)?;
        },
        OneShotOutputFormat::Harmony => {
            if let Some(message) = format_harmony_event(event) {
                writeln!(writer, "{}", message)?;
            }
        },
    }
    writer.flush()?;
    Ok(())
}

async fn print_run_events(
    mut receiver: mpsc::UnboundedReceiver<RunEvent>,
    format: OneShotOutputFormat,
    mut atif: Option<spec_ai_core::atif::AtifRecorder>,
) -> Result<Option<spec_ai_core::atif::AtifRecorder>> {
    while let Some(event) = receiver.recv().await {
        if let Some(recorder) = atif.as_mut() {
            if let Err(err) = recorder.record_event(&event) {
                tracing::warn!("Failed to update ATIF trajectory: {err:#}");
            }
        }
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        write_run_event(&mut handle, format, &event)?;
    }
    Ok(atif)
}

pub async fn run_one_shot(
    config_path: Option<PathBuf>,
    instruction: String,
    output_format: OneShotOutputFormat,
    approval_override: Option<ApprovalMode>,
    engine: Option<EngineType>,
    atif_path: Option<PathBuf>,
) -> Result<i32> {
    // CLI02: one-shot run span + duration histogram (exit-code outcome).
    let started = std::time::Instant::now();
    let span = tracing::info_span!("cli.one_shot", mode = "one_shot");
    let result = run_one_shot_inner(
        config_path,
        instruction,
        output_format,
        approval_override,
        engine,
        atif_path,
    )
    .instrument(span)
    .await;
    let outcome = match &result {
        Ok(0) => spec_ai_otel::Outcome::Success,
        Ok(_) => spec_ai_otel::Outcome::Error,
        Err(_) => spec_ai_otel::Outcome::Error,
    };
    spec_ai_otel::instrument::record_histogram(
        "cli.one_shot",
        started.elapsed().as_secs_f64() * 1000.0,
        &[spec_ai_otel::KeyValue::new("outcome", outcome.as_str())],
    );
    result
}

async fn run_one_shot_inner(
    config_path: Option<PathBuf>,
    instruction: String,
    output_format: OneShotOutputFormat,
    approval_override: Option<ApprovalMode>,
    engine: Option<EngineType>,
    atif_path: Option<PathBuf>,
) -> Result<i32> {
    let mut cli_state = match CliState::initialize_with_path_and_engine(config_path, engine) {
        Ok(cli) => cli,
        Err(e) => {
            if spec_ai_core::cli::is_storage_conflict(&e) {
                // CLI07: contended storage lock across instances.
                spec_ai_otel::instrument::record_counter(
                    "cli.db_lock_conflict",
                    1,
                    &[spec_ai_otel::KeyValue::new("outcome", "error")],
                );
                eprintln!("Error: {}", spec_ai_core::cli::describe_startup_error(&e));
                return Ok(1);
            }
            return Err(e);
        },
    };

    cli_state.set_approval_override(approval_override);
    // Headless one-shot execution must never short-circuit to heuristic auto-tools without calling the LLM.
    cli_state.agent.set_auto_tool_enabled(false);

    let resolved_atif_path = atif_path.or_else(|| {
        std::env::var_os("SPEC_AI_ATIF_PATH")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    let atif_recorder = resolved_atif_path.map(|path| {
        spec_ai_core::atif::AtifRecorder::new(
            path,
            cli_state.agent.session_id().to_string(),
            env!("CARGO_PKG_VERSION"),
            cli_state.config.model.model_name.clone(),
        )
    });

    let (event_sender, receiver) = mpsc::unbounded_channel();
    let error_sender = event_sender.clone();
    cli_state.agent.set_event_sender(Some(event_sender));

    let printer = tokio::spawn(print_run_events(receiver, output_format, atif_recorder));

    // Load MCP tools if configured
    // CLI14: one-shot MCP load can abort the run on failure.
    let mcp_started = std::time::Instant::now();
    let mcp_result = cli_state.load_mcp().await;
    spec_ai_otel::instrument::record_counter(
        "cli.mcp.load",
        1,
        &[spec_ai_otel::KeyValue::new(
            "outcome",
            if mcp_result.is_ok() {
                "success"
            } else {
                "error"
            },
        )],
    );
    spec_ai_otel::instrument::record_histogram(
        "cli.mcp.load",
        mcp_started.elapsed().as_secs_f64() * 1000.0,
        &[spec_ai_otel::KeyValue::new(
            "outcome",
            if mcp_result.is_ok() {
                "success"
            } else {
                "error"
            },
        )],
    );
    mcp_result?;

    let output = cli_state.agent.run_step(&instruction).await;

    if let Err(err) = &output {
        let _ = error_sender.send(RunEvent::Error {
            run_id: None,
            message: format!("{:#}", err),
        });
    }

    let speech_ok = if let Ok(output) = &output {
        match cli_state.speak_response_and_wait(&output.response).await {
            Ok(()) => true,
            Err(error) => {
                let _ = error_sender.send(RunEvent::Error {
                    run_id: None,
                    message: format!("speech: {error:#}"),
                });
                false
            },
        }
    } else {
        true
    };

    // Jobs belong to this session, so one-shot waits for them before exiting.
    let jobs_ok = match cli_state.wait_for_session_jobs().await {
        Ok(ok) => ok,
        Err(err) => {
            let _ = error_sender.send(RunEvent::Error {
                run_id: None,
                message: format!("waiting for jobs: {err:#}"),
            });
            false
        },
    };
    let shutdown = cli_state.shutdown_jobs().await;
    if let Err(err) = &shutdown {
        let _ = error_sender.send(RunEvent::Error {
            run_id: None,
            message: format!("{err:#}"),
        });
    }

    eprintln!("{}", cli_state.exit_summary());
    cli_state.agent.set_event_sender(None);
    drop(error_sender);
    let mut atif_recorder = printer.await??;
    if let Some(recorder) = atif_recorder.as_mut() {
        let totals = cli_state
            .persistence
            .usage_totals(Some(cli_state.agent.session_id()))
            .unwrap_or_default();
        let prompt_tokens = totals
            .iter()
            .map(|t| u64::try_from(t.prompt_tokens.max(0)).unwrap_or(0))
            .sum();
        let completion_tokens = totals
            .iter()
            .map(|t| u64::try_from(t.completion_tokens.max(0)).unwrap_or(0))
            .sum();
        let cached_tokens = totals
            .iter()
            .map(|t| u64::try_from(t.cached_tokens.max(0)).unwrap_or(0))
            .sum();
        if let Err(err) =
            recorder.finalize_with_usage(prompt_tokens, completion_tokens, cached_tokens)
        {
            tracing::warn!("Failed to finalize ATIF trajectory: {err:#}");
        }
    }

    output?;
    Ok(if jobs_ok && speech_ok && shutdown.is_ok() {
        0
    } else {
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spec_ai_core::agent::RunEvent;

    #[test]
    fn harmony_formats_final_message() {
        let event = RunEvent::MessageFinal {
            run_id: "run-1".to_string(),
            content: "hello".to_string(),
            finish_reason: Some("stop".to_string()),
        };

        let formatted = format_harmony_event(&event).unwrap();
        assert_eq!(
            formatted,
            "<|start|>assistant<|channel|>final<|message|>hello<|return|>"
        );
    }

    #[test]
    fn harmony_formats_tool_call_and_result() {
        let call = RunEvent::ToolCall {
            run_id: "run-1".to_string(),
            tool_name: "echo".to_string(),
            arguments: serde_json::json!({"message": "hi"}),
        };
        let result = RunEvent::ToolResult {
            run_id: "run-1".to_string(),
            tool_name: "echo".to_string(),
            success: true,
            output: Some("hi".to_string()),
            error: None,
        };

        let call_text = format_harmony_event(&call).unwrap();
        let result_text = format_harmony_event(&result).unwrap();

        assert!(call_text.starts_with("<|start|>assistant to=functions.echo<|channel|>commentary"));
        assert!(call_text.ends_with(r#"{"message":"hi"}<|call|>"#));
        assert!(
            result_text.starts_with("<|start|>functions.echo to=assistant<|channel|>commentary")
        );
        assert!(result_text.contains(r#""success":true"#));
    }

    #[test]
    fn tool_output_is_jsonl_only() {
        let event = RunEvent::ToolOutput {
            run_id: "run-1".to_string(),
            tool_name: "shell".to_string(),
            stream: spec_ai_core::tools::ToolOutputStream::Stderr,
            chunk: "warning".to_string(),
        };
        assert!(format_harmony_event(&event).is_none());
        let mut output = Vec::new();
        write_run_event(&mut output, OneShotOutputFormat::Json, &event).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains(r#""type":"tool.output""#), "{text}");
        assert!(text.contains(r#""stream":"stderr""#), "{text}");
    }

    #[test]
    fn json_writes_jsonl_event() {
        let event = RunEvent::RunCompleted {
            run_id: "run-1".to_string(),
            success: true,
            finish_reason: Some("stop".to_string()),
        };
        let mut output = Vec::new();

        write_run_event(&mut output, OneShotOutputFormat::Json, &event).unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(text.ends_with('\n'));
        assert!(text.contains(r#""type":"run.completed""#));
        assert!(text.contains(r#""run_id":"run-1""#));
    }
}
