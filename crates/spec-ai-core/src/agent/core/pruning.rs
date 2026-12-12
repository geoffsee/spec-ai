//! Deterministic tool-output/argument pruning and bounded context compaction helpers.
//!
//! Keeps system prompt and tool definitions byte-stable for provider-side
//! prompt caching while replacing stale or superseded tool outputs and large
//! write/edit arguments with compact deterministic stubs and bounding resumed
//! session histories.

use crate::persistence::compactions::CompactionRecord;
use crate::types::{Message, MessageRole};
use serde_json::Value;
use std::collections::HashMap;

/// Outcome of a single tool invocation recorded in the model loop transcript.
#[derive(Debug, Clone)]
pub(super) enum ToolExchangeOutcome {
    Success { output: String, suffix: String },
    Error { formatted: String },
}

/// One tool call and its result/error in the active model loop.
#[derive(Debug, Clone)]
pub(super) struct ToolExchange {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: String,
    pub display_path: Option<String>,
    pub normalized_path: Option<String>,
    pub outcome: ToolExchangeOutcome,
}

/// Ordered segments appended after the byte-stable base prompt in a model loop.
#[derive(Debug, Clone)]
pub(super) enum ToolLoopSegment {
    ToolExchange(ToolExchange),
    Notice(String),
}

/// Rendered prompt and pruning statistics for a single model-loop iteration.
#[derive(Debug, Clone)]
pub(super) struct RenderedToolLoopPrompt {
    pub prompt: String,
    pub pruned_count: usize,
    pub superseded_count: usize,
    pub chars_saved: usize,
}

/// Structured transcript for `run_model_loop`.
///
/// `base_prompt` is immutable once the loop starts so the system prompt,
/// tool definitions, recalled conversation prefix, and user input remain
/// byte-stable across all iterations.
#[derive(Debug, Clone)]
pub(super) struct ToolLoopTranscript {
    base_prompt: String,
    segments: Vec<ToolLoopSegment>,
}

impl ToolLoopTranscript {
    pub(super) fn new(base_prompt: String) -> Self {
        Self {
            base_prompt,
            segments: Vec::new(),
        }
    }

    pub(super) fn push_notice(&mut self, notice: impl Into<String>) {
        self.segments.push(ToolLoopSegment::Notice(notice.into()));
    }

    pub(super) fn push_tool_success(
        &mut self,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        tool_args: &Value,
        output: String,
        suffix: String,
    ) {
        let tool_name = tool_name.into();
        let (display_path, normalized_path) = match extract_file_path(&tool_name, tool_args) {
            Some((display, normalized)) => (Some(display), Some(normalized)),
            None => (None, None),
        };
        self.segments
            .push(ToolLoopSegment::ToolExchange(ToolExchange {
                call_id: call_id.into(),
                tool_name,
                arguments: tool_args.to_string(),
                display_path,
                normalized_path,
                outcome: ToolExchangeOutcome::Success { output, suffix },
            }));
    }

    pub(super) fn push_tool_error(
        &mut self,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        tool_args: &Value,
        formatted_error: String,
    ) {
        let tool_name = tool_name.into();
        let (display_path, normalized_path) = match extract_file_path(&tool_name, tool_args) {
            Some((display, normalized)) => (Some(display), Some(normalized)),
            None => (None, None),
        };
        self.segments
            .push(ToolLoopSegment::ToolExchange(ToolExchange {
                call_id: call_id.into(),
                tool_name,
                arguments: tool_args.to_string(),
                display_path,
                normalized_path,
                outcome: ToolExchangeOutcome::Error {
                    formatted: formatted_error,
                },
            }));
    }

    /// Render the prompt for the next LLM call, stubbing superseded `file_read`
    /// outputs, superseded `file_write`/`file_edit` arguments, and stale large
    /// tool results/arguments outside the recent window.
    pub(super) fn render(
        &self,
        recent_tool_results_to_keep: usize,
        stale_tool_result_max_chars: usize,
    ) -> RenderedToolLoopPrompt {
        let mut success_indices = Vec::new();
        let mut latest_file_op: HashMap<&str, (usize, &str)> = HashMap::new();
        let mut latest_file_write: HashMap<&str, usize> = HashMap::new();

        for (idx, segment) in self.segments.iter().enumerate() {
            let ToolLoopSegment::ToolExchange(ex) = segment else {
                continue;
            };
            if !matches!(ex.outcome, ToolExchangeOutcome::Success { .. }) {
                continue;
            }
            success_indices.push(idx);
            if is_file_touching_tool(&ex.tool_name)
                && let Some(norm_path) = ex.normalized_path.as_deref()
            {
                latest_file_op.insert(norm_path, (idx, ex.tool_name.as_str()));
                if ex.tool_name == "file_write" {
                    latest_file_write.insert(norm_path, idx);
                }
            }
        }

        let recent_start_idx = if recent_tool_results_to_keep == 0 {
            usize::MAX
        } else if success_indices.len() <= recent_tool_results_to_keep {
            0
        } else {
            success_indices[success_indices.len() - recent_tool_results_to_keep]
        };

        let mut prompt = self.base_prompt.clone();
        let mut pruned_count = 0usize;
        let mut superseded_count = 0usize;
        let mut chars_saved = 0usize;

        for (idx, segment) in self.segments.iter().enumerate() {
            match segment {
                ToolLoopSegment::Notice(text) => prompt.push_str(text),
                ToolLoopSegment::ToolExchange(ex) => {
                    let rendered_args = render_tool_arguments(
                        idx,
                        ex,
                        recent_start_idx,
                        stale_tool_result_max_chars,
                        &latest_file_write,
                        &mut pruned_count,
                        &mut superseded_count,
                        &mut chars_saved,
                    );
                    prompt.push_str(&format!(
                        "\n\nTOOL_CALL {}: {} arguments {}",
                        ex.call_id, ex.tool_name, rendered_args
                    ));
                    match &ex.outcome {
                        ToolExchangeOutcome::Error { formatted } => {
                            prompt.push_str(formatted);
                        },
                        ToolExchangeOutcome::Success { output, suffix } => {
                            let rendered_output = render_tool_output(
                                idx,
                                ex,
                                output,
                                recent_start_idx,
                                stale_tool_result_max_chars,
                                &latest_file_op,
                                &mut pruned_count,
                                &mut superseded_count,
                                &mut chars_saved,
                            );

                            prompt.push_str(&format!(
                                "\n\nTOOL_RESULT from {}:\n{}{}",
                                ex.tool_name, rendered_output, suffix
                            ));
                        },
                    }
                },
            }
        }

        RenderedToolLoopPrompt {
            prompt,
            pruned_count,
            superseded_count,
            chars_saved,
        }
    }
}

const PRUNABLE_ARGUMENT_FIELDS: [&str; 3] = ["content", "new_string", "old_string"];

fn is_file_touching_tool(tool_name: &str) -> bool {
    matches!(tool_name, "file_read" | "file_write" | "file_edit")
}

#[allow(clippy::too_many_arguments)]
fn render_tool_arguments<'a>(
    idx: usize,
    ex: &'a ToolExchange,
    recent_start_idx: usize,
    stale_tool_result_max_chars: usize,
    latest_file_write: &HashMap<&str, usize>,
    pruned_count: &mut usize,
    superseded_count: &mut usize,
    chars_saved: &mut usize,
) -> std::borrow::Cow<'a, str> {
    let is_superseded = matches!(ex.tool_name.as_str(), "file_write" | "file_edit")
        && ex.normalized_path.as_deref().is_some_and(|norm_path| {
            latest_file_write
                .get(norm_path)
                .is_some_and(|&later_idx| later_idx > idx)
        });
    let is_stale = idx < recent_start_idx;

    if !is_superseded && !is_stale {
        return std::borrow::Cow::Borrowed(ex.arguments.as_str());
    }

    let Ok(mut parsed) = serde_json::from_str::<Value>(&ex.arguments) else {
        return std::borrow::Cow::Borrowed(ex.arguments.as_str());
    };
    let Some(obj) = parsed.as_object_mut() else {
        return std::borrow::Cow::Borrowed(ex.arguments.as_str());
    };

    let mut modified = false;
    for field in PRUNABLE_ARGUMENT_FIELDS {
        let Some(Value::String(text)) = obj.get_mut(field) else {
            continue;
        };
        let original_chars = text.chars().count();
        let stub = format!("[pruned {original_chars} chars]");
        let stub_chars = stub.chars().count();
        if stub_chars >= original_chars {
            continue;
        }
        if is_superseded || original_chars > stale_tool_result_max_chars {
            *text = stub;
            modified = true;
        }
    }

    if !modified {
        return std::borrow::Cow::Borrowed(ex.arguments.as_str());
    }

    let rendered = parsed.to_string();
    let original_args_chars = ex.arguments.chars().count();
    let rendered_args_chars = rendered.chars().count();
    if rendered_args_chars >= original_args_chars {
        return std::borrow::Cow::Borrowed(ex.arguments.as_str());
    }

    *pruned_count += 1;
    if is_superseded {
        *superseded_count += 1;
    }
    *chars_saved += original_args_chars.saturating_sub(rendered_args_chars);
    std::borrow::Cow::Owned(rendered)
}

#[allow(clippy::too_many_arguments)]
fn render_tool_output<'a>(
    idx: usize,
    ex: &ToolExchange,
    output: &'a str,
    recent_start_idx: usize,
    stale_tool_result_max_chars: usize,
    latest_file_op: &HashMap<&str, (usize, &str)>,
    pruned_count: &mut usize,
    superseded_count: &mut usize,
    chars_saved: &mut usize,
) -> std::borrow::Cow<'a, str> {
    let original_chars = output.chars().count();
    if ex.tool_name == "file_read"
        && let Some(norm_path) = ex.normalized_path.as_deref()
        && let Some(&(later_idx, later_tool)) = latest_file_op.get(norm_path)
        && later_idx > idx
    {
        let display = ex.display_path.as_deref().unwrap_or(norm_path);
        let stub = format!(
            "[pruned superseded tool result: file_read {} ({} chars); superseded by later {}]",
            display, original_chars, later_tool
        );
        *superseded_count += 1;
        *pruned_count += 1;
        *chars_saved += original_chars.saturating_sub(stub.chars().count());
        return std::borrow::Cow::Owned(stub);
    }

    if idx < recent_start_idx && original_chars > stale_tool_result_max_chars {
        let stub = format!(
            "[pruned tool result: {} ({} chars); re-read if needed]",
            ex.tool_name, original_chars
        );
        *pruned_count += 1;
        *chars_saved += original_chars.saturating_sub(stub.chars().count());
        return std::borrow::Cow::Owned(stub);
    }

    std::borrow::Cow::Borrowed(output)
}

/// Extract `(display_path, normalized_path)` for file-touching tools.
pub(super) fn extract_file_path(tool_name: &str, args: &Value) -> Option<(String, String)> {
    if !is_file_touching_tool(tool_name) {
        return None;
    }
    let raw = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = normalize_file_path(raw);
    if normalized.is_empty() {
        return None;
    }
    Some((raw.to_string(), normalized))
}

fn normalize_file_path(raw: &str) -> String {
    let mut path = raw.trim().replace('\\', "/");
    while let Some(stripped) = path.strip_prefix("./") {
        path = stripped.to_string();
    }
    while path.contains("//") {
        path = path.replace("//", "/");
    }
    if path.len() > 1 {
        path = path.trim_end_matches('/').to_string();
    }
    path
}

/// Deterministic compaction plan for a resumed session whose active context
/// exceeds `max_context_chars`.
#[derive(Debug, Clone)]
pub(super) struct DeterministicCompaction {
    pub summary: String,
    pub last_summarized_message_id: i64,
    pub first_kept_message_id: Option<i64>,
    pub summarized_count: usize,
    pub kept_count: usize,
}

/// Plan a deterministic compaction boundary for a long persisted session history.
///
/// Returns `None` when compaction is disabled (`max_context_chars == 0`), when
/// the active context already fits within `max_context_chars`, or when there
/// are no older messages before the recent kept window.
pub(super) fn plan_resume_compaction(
    previous: Option<&CompactionRecord>,
    messages: &[Message],
    max_context_chars: usize,
    recent_messages_to_keep: usize,
) -> Option<DeterministicCompaction> {
    if max_context_chars == 0 || messages.is_empty() {
        return None;
    }

    let previous_chars = previous.map_or(0, |c| {
        c.summary.chars().count() + c.provenance.as_deref().map_or(0, |p| p.chars().count())
    });
    let messages_chars: usize = messages.iter().map(|m| m.content.chars().count()).sum();
    if previous_chars + messages_chars <= max_context_chars {
        return None;
    }

    let summary_budget = (max_context_chars / 4)
        .clamp(1_024, 12_000)
        .min((max_context_chars / 2).max(256));
    let recent_budget = max_context_chars.saturating_sub(summary_budget);
    let max_recent = recent_messages_to_keep.max(1).min(messages.len());
    let min_recent = recent_messages_to_keep.min(2).min(messages.len()).max(1);

    let mut kept_count = 0usize;
    let mut kept_chars = 0usize;
    for msg in messages.iter().rev().take(max_recent) {
        let len = msg.content.chars().count();
        if kept_count >= min_recent && kept_chars + len > recent_budget {
            break;
        }
        kept_chars += len;
        kept_count += 1;
    }

    let split_idx = messages.len().saturating_sub(kept_count);
    if split_idx == 0 {
        return None;
    }

    let older = &messages[..split_idx];
    let kept = &messages[split_idx..];
    let summary = build_deterministic_summary(previous, older, summary_budget);

    Some(DeterministicCompaction {
        summary,
        last_summarized_message_id: older.last().map_or(0, |m| m.id),
        first_kept_message_id: kept.first().map(|m| m.id),
        summarized_count: older.len(),
        kept_count: kept.len(),
    })
}

fn build_deterministic_summary(
    previous: Option<&CompactionRecord>,
    older: &[Message],
    summary_budget: usize,
) -> String {
    let mut out = format!(
        "Earlier session turns automatically compacted on resume ({} messages summarized):",
        older.len()
    );

    if let Some(prev) = previous {
        let prev_trimmed = prev.summary.trim();
        if !prev_trimmed.is_empty() {
            let prev_budget = (summary_budget / 3).max(256);
            let excerpt = truncate_chars(prev_trimmed, prev_budget);
            out.push_str("\nPrevious summary: ");
            out.push_str(&excerpt);
        }
    }

    let mut omitted = 0usize;
    for (idx, msg) in older.iter().enumerate() {
        let condensed = condense_historical_message(&msg.content, 240);
        let line = format!("\n- {}: {}", msg.role.as_str(), condensed);
        // Reserve room for the omission notice if more messages remain.
        let reserve = 64;
        if out.chars().count() + line.chars().count() + reserve > summary_budget {
            omitted = older.len() - idx;
            break;
        }
        out.push_str(&line);
    }

    if omitted > 0 {
        out.push_str(&format!(
            "\n- [... {} additional earlier messages omitted]",
            omitted
        ));
    }

    out
}

fn condense_historical_message(content: &str, max_chars: usize) -> String {
    let cleaned = if content.contains("TOOL_RESULT from ") {
        "[contains historical tool outputs; pruned on compaction]".to_string()
    } else {
        content.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    truncate_chars(&cleaned, max_chars)
}

/// Bound a slice of recalled context messages to `max_context_chars` while
/// preserving any leading compaction summary and the most recent turns.
pub(super) fn bound_context_messages(
    messages: &[Message],
    max_context_chars: usize,
) -> Vec<Message> {
    if max_context_chars == 0 || messages.is_empty() {
        return messages.to_vec();
    }

    let total_chars: usize = messages.iter().map(|m| m.content.chars().count()).sum();
    if total_chars <= max_context_chars {
        return messages.to_vec();
    }

    let has_leading_summary = messages.first().is_some_and(|m| {
        m.id == 0
            && m.role == MessageRole::System
            && m.content.starts_with("Context compaction summary:")
    });

    let mut result = Vec::new();
    let mut remaining = max_context_chars;
    let body_slice = if has_leading_summary {
        let mut summary_msg = messages[0].clone();
        let summary_cap = (max_context_chars / 2).max(512).min(max_context_chars);
        if summary_msg.content.chars().count() > summary_cap {
            summary_msg.content = truncate_chars_with_notice(&summary_msg.content, summary_cap);
        }
        remaining = remaining.saturating_sub(summary_msg.content.chars().count());
        result.push(summary_msg);
        &messages[1..]
    } else {
        messages
    };

    let mut kept_rev = Vec::new();
    for msg in body_slice.iter().rev() {
        let len = msg.content.chars().count();
        if len <= remaining {
            remaining = remaining.saturating_sub(len);
            kept_rev.push(msg.clone());
        } else if kept_rev.is_empty() && remaining > 0 {
            let mut truncated = msg.clone();
            truncated.content = truncate_chars_with_notice(&msg.content, remaining);
            kept_rev.push(truncated);
            break;
        } else {
            break;
        }
    }

    kept_rev.reverse();
    result.extend(kept_rev);
    result
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let prefix: String = text.chars().take(max_chars - 3).collect();
    format!("{prefix}...")
}

fn truncate_chars_with_notice(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let notice = format!("\n[... truncated {} chars for context budget]", count);
    let notice_len = notice.chars().count();
    if max_chars <= notice_len {
        return truncate_chars(text, max_chars);
    }
    let keep = max_chars - notice_len;
    let prefix: String = text.chars().take(keep).collect();
    format!("{prefix}{notice}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    fn make_message(id: i64, role: MessageRole, content: impl Into<String>) -> Message {
        Message {
            id,
            session_id: "sess-test".to_string(),
            role,
            content: content.into(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn prunes_older_large_tool_results_while_preserving_recent_and_ids() {
        let base = "System: You are helpful.\n\nuser: inspect\nassistant:".to_string();
        let mut transcript = ToolLoopTranscript::new(base.clone());

        let large_old = "A".repeat(900);
        let small_old = "short ok".to_string();
        let large_recent_1 = "B".repeat(950);
        let large_recent_2 = "C".repeat(1000);

        transcript.push_tool_success(
            "call-1",
            "bash",
            &json!({"command": "ls -la"}),
            large_old.clone(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-2",
            "echo",
            &json!({"message": "hi"}),
            small_old.clone(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-3",
            "rg",
            &json!({"pattern": "foo"}),
            large_recent_1.clone(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-4",
            "bash",
            &json!({"command": "cargo test"}),
            large_recent_2.clone(),
            "\n\nBased on this result, please continue.".into(),
        );

        let rendered = transcript.render(2, 600);
        assert!(rendered.prompt.starts_with(&base));
        assert_eq!(rendered.pruned_count, 1);
        assert_eq!(rendered.superseded_count, 0);
        assert!(rendered.chars_saved > 800);

        // All tool call IDs remain intact.
        for id in ["call-1", "call-2", "call-3", "call-4"] {
            assert!(
                rendered.prompt.contains(&format!("TOOL_CALL {id}:")),
                "missing {id} in rendered prompt"
            );
        }

        // Older large output is stubbed; older small output and recent large outputs are verbatim.
        assert!(!rendered.prompt.contains(&large_old));
        assert!(
            rendered
                .prompt
                .contains("[pruned tool result: bash (900 chars); re-read if needed]")
        );
        assert!(rendered.prompt.contains(&small_old));
        assert!(rendered.prompt.contains(&large_recent_1));
        assert!(rendered.prompt.contains(&large_recent_2));
    }

    #[test]
    fn stubs_superseded_file_read_after_newer_read_write_or_edit() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let v1 = "fn main() { println!(\"v1\"); }".to_string();
        let v2 = "fn main() { println!(\"v2\"); }".to_string();
        let other = "pub const OTHER: usize = 42;".to_string();

        transcript.push_tool_success(
            "call-read-1",
            "file_read",
            &json!({"path": "src/main.rs"}),
            v1.clone(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-read-other",
            "file_read",
            &json!({"path": "src/other.rs"}),
            other.clone(),
            "\n\nBased on this result, please continue.".into(),
        );
        // Failed edit must NOT supersede the earlier read.
        transcript.push_tool_error(
            "call-edit-fail",
            "file_edit",
            &json!({"path": "./src/other.rs", "old_string": "x", "new_string": "y"}),
            "\n\nTOOL_ERROR: old_string not found\n\nPlease continue without this tool.".into(),
        );
        // Normalized path `./src/main.rs` matches `src/main.rs` and supersedes `call-read-1`.
        transcript.push_tool_success(
            "call-edit-ok",
            "file_edit",
            &json!({"path": "./src/main.rs", "old_string": "v1", "new_string": "v2"}),
            "Edited src/main.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-read-2",
            "file_read",
            &json!({"path": "src/main.rs"}),
            v2.clone(),
            "\n\nBased on this result, please continue.".into(),
        );

        let rendered = transcript.render(6, 600);
        assert_eq!(rendered.superseded_count, 1);
        assert!(!rendered.prompt.contains(&v1));
        assert!(rendered.prompt.contains(
            "[pruned superseded tool result: file_read src/main.rs (29 chars); superseded by later file_read]"
        ));
        // Latest read of src/main.rs and untouched src/other.rs stay verbatim.
        assert!(rendered.prompt.contains(&v2));
        assert!(rendered.prompt.contains(&other));
        assert!(rendered.prompt.contains("TOOL_CALL call-read-1:"));
        assert!(rendered.prompt.contains("TOOL_CALL call-edit-ok:"));
    }

    #[test]
    fn plan_resume_compaction_bounds_large_history_and_keeps_recent_turns() {
        let mut messages = Vec::new();
        for i in 1..=20 {
            let role = if i % 2 == 1 {
                MessageRole::User
            } else {
                MessageRole::Assistant
            };
            let body = if i == 4 {
                format!("TOOL_RESULT from file_read:\n{}", "X".repeat(3000))
            } else {
                format!("Turn {i}: {}", "data ".repeat(600))
            };
            messages.push(make_message(i, role, body));
        }

        let plan = plan_resume_compaction(None, &messages, 12_000, 4)
            .expect("large history should trigger compaction");
        assert!(plan.summarized_count >= 16);
        assert!(plan.kept_count >= 2 && plan.kept_count <= 4);
        assert_eq!(
            plan.first_kept_message_id,
            Some(messages[messages.len() - plan.kept_count].id)
        );
        assert!(plan.summary.len() <= 4_000);
        assert!(
            plan.summary
                .contains("[contains historical tool outputs; pruned on compaction]")
        );
    }

    fn extract_tool_call_args(prompt: &str, call_id: &str, tool_name: &str) -> Value {
        let marker = format!("TOOL_CALL {call_id}: {tool_name} arguments ");
        let start = prompt
            .find(&marker)
            .unwrap_or_else(|| panic!("missing marker `{marker}` in prompt"))
            + marker.len();
        let rest = &prompt[start..];
        let json_line = rest.lines().next().unwrap_or(rest);
        serde_json::from_str(json_line)
            .unwrap_or_else(|err| panic!("invalid JSON for {call_id}: {err}; raw: {json_line}"))
    }

    #[test]
    fn prunes_stale_file_write_and_file_edit_arguments_preserving_valid_json() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let stale_write_content = "fn stale_write() {}\n".repeat(60); // 1200 chars
        let stale_edit_old = "short_old".to_string();
        let stale_edit_new = "let updated = 1;\n".repeat(50); // 850 chars
        let stale_custom_content = "payload_line\n".repeat(70); // 910 chars
        let recent_write_content = "fn recent_write() {}\n".repeat(60); // 1260 chars

        transcript.push_tool_success(
            "call-write-stale",
            "file_write",
            &json!({
                "path": "src/analyzer.rs",
                "content": stale_write_content,
                "create_dirs": true
            }),
            "Wrote src/analyzer.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-edit-stale",
            "file_edit",
            &json!({
                "path": "src/lib.rs",
                "old_string": stale_edit_old,
                "new_string": stale_edit_new
            }),
            "Edited src/lib.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-custom-stale",
            "custom_writer",
            &json!({
                "target": "notes.md",
                "content": stale_custom_content
            }),
            "OK".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-write-recent",
            "file_write",
            &json!({
                "path": "src/recent.rs",
                "content": recent_write_content
            }),
            "Wrote src/recent.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );

        let rendered = transcript.render(1, 500);
        assert_eq!(rendered.pruned_count, 3);
        assert_eq!(rendered.superseded_count, 0);
        assert!(rendered.chars_saved > 2_500);

        // Stale file_write: content is stubbed, path and small fields stay intact, JSON is valid.
        assert!(!rendered.prompt.contains(&stale_write_content));
        let write_stale_args =
            extract_tool_call_args(&rendered.prompt, "call-write-stale", "file_write");
        assert_eq!(write_stale_args["path"], "src/analyzer.rs");
        assert_eq!(write_stale_args["create_dirs"], true);
        assert_eq!(
            write_stale_args["content"],
            format!("[pruned {} chars]", stale_write_content.chars().count())
        );

        // Stale file_edit: large new_string is stubbed, small old_string and path stay intact.
        assert!(!rendered.prompt.contains(&stale_edit_new));
        let edit_stale_args =
            extract_tool_call_args(&rendered.prompt, "call-edit-stale", "file_edit");
        assert_eq!(edit_stale_args["path"], "src/lib.rs");
        assert_eq!(edit_stale_args["old_string"], stale_edit_old);
        assert_eq!(
            edit_stale_args["new_string"],
            format!("[pruned {} chars]", stale_edit_new.chars().count())
        );

        // Stale non-file tool with large content field is also stubbed cleanly.
        assert!(!rendered.prompt.contains(&stale_custom_content));
        let custom_stale_args =
            extract_tool_call_args(&rendered.prompt, "call-custom-stale", "custom_writer");
        assert_eq!(custom_stale_args["target"], "notes.md");
        assert_eq!(
            custom_stale_args["content"],
            format!("[pruned {} chars]", stale_custom_content.chars().count())
        );

        // Recent file_write inside the recent window stays verbatim.
        let write_recent_args =
            extract_tool_call_args(&rendered.prompt, "call-write-recent", "file_write");
        assert_eq!(write_recent_args["path"], "src/recent.rs");
        assert_eq!(write_recent_args["content"], recent_write_content);
    }

    #[test]
    fn stubs_superseded_file_write_and_file_edit_arguments_on_same_path() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let first_write = "pub fn v1() -> usize { 1 }\n".repeat(40); // 1080 chars
        let edit_old = "pub fn v1() -> usize { 1 }\n".repeat(10); // 270 chars
        let edit_new = "pub fn v2() -> usize { 2 }\n".repeat(12); // 324 chars
        let final_write = "pub fn v3() -> usize { 3 }\n".repeat(40); // 1080 chars
        let other_write = "pub const OTHER: &str = \"keep me\";\n".repeat(20); // 700 chars

        transcript.push_tool_success(
            "call-write-v1",
            "file_write",
            &json!({"path": "src/analyzer.rs", "content": first_write}),
            "Wrote src/analyzer.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-edit-v2",
            "file_edit",
            &json!({
                "path": "./src/analyzer.rs",
                "old_string": edit_old,
                "new_string": edit_new
            }),
            "Edited src/analyzer.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        transcript.push_tool_success(
            "call-write-other",
            "file_write",
            &json!({"path": "src/other.rs", "content": other_write}),
            "Wrote src/other.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        // Failed file_write on src/other.rs must NOT supersede call-write-other.
        transcript.push_tool_error(
            "call-write-other-fail",
            "file_write",
            &json!({"path": "./src/other.rs", "content": "broken"}),
            "\n\nTOOL_ERROR: permission denied\n\nPlease continue without this tool.".into(),
        );
        // Normalized path `./src/analyzer.rs` matches `src/analyzer.rs` and supersedes both
        // call-write-v1 and call-edit-v2 even inside the recent window.
        transcript.push_tool_success(
            "call-write-v3",
            "file_write",
            &json!({"path": "./src/analyzer.rs", "content": final_write}),
            "Wrote src/analyzer.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );

        // Keep all exchanges in the recent window so only supersession triggers pruning.
        let rendered = transcript.render(10, 2_000);
        assert_eq!(rendered.pruned_count, 2);
        assert_eq!(rendered.superseded_count, 2);
        assert!(rendered.chars_saved > 1_500);

        assert!(!rendered.prompt.contains(&first_write));
        let write_v1_args = extract_tool_call_args(&rendered.prompt, "call-write-v1", "file_write");
        assert_eq!(write_v1_args["path"], "src/analyzer.rs");
        assert_eq!(
            write_v1_args["content"],
            format!("[pruned {} chars]", first_write.chars().count())
        );

        assert!(!rendered.prompt.contains(&edit_old));
        assert!(!rendered.prompt.contains(&edit_new));
        let edit_v2_args = extract_tool_call_args(&rendered.prompt, "call-edit-v2", "file_edit");
        assert_eq!(edit_v2_args["path"], "./src/analyzer.rs");
        assert_eq!(
            edit_v2_args["old_string"],
            format!("[pruned {} chars]", edit_old.chars().count())
        );
        assert_eq!(
            edit_v2_args["new_string"],
            format!("[pruned {} chars]", edit_new.chars().count())
        );

        // Latest write to src/analyzer.rs and untouched src/other.rs remain verbatim.
        let write_v3_args = extract_tool_call_args(&rendered.prompt, "call-write-v3", "file_write");
        assert_eq!(write_v3_args["path"], "./src/analyzer.rs");
        assert_eq!(write_v3_args["content"], final_write);

        let write_other_args =
            extract_tool_call_args(&rendered.prompt, "call-write-other", "file_write");
        assert_eq!(write_other_args["path"], "src/other.rs");
        assert_eq!(write_other_args["content"], other_write);
    }

    #[test]
    fn bound_context_messages_truncates_utf8_safely() {
        let huge = "🦀你好world".repeat(500);
        let msgs = vec![make_message(1, MessageRole::User, huge)];
        let bounded = bound_context_messages(&msgs, 200);
        assert_eq!(bounded.len(), 1);
        assert!(bounded[0].content.chars().count() <= 200);
        assert!(bounded[0].content.contains("truncated"));
    }
}
