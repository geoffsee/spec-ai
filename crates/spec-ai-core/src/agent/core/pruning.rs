//! Deterministic tool-output pruning and bounded context compaction helpers.
//!
//! Keeps system prompt and tool definitions byte-stable for provider-side
//! prompt caching while replacing stale or superseded tool outputs with
//! compact deterministic stubs and bounding resumed session histories.

use crate::config::SafetyConfig;
use crate::persistence::compactions::CompactionRecord;
use crate::types::{Message, MessageRole};
use serde_json::Value;
use std::collections::HashMap;

/// Configuration controlling batched checkpoint pruning in `ToolLoopTranscript`.
#[derive(Debug, Clone, Copy)]
pub(super) struct PruneConfig {
    pub recent_tool_results_to_keep: usize,
    pub stale_tool_result_max_chars: usize,
    pub checkpoint_interval: usize,
    pub checkpoint_max_unpruned_chars: usize,
}

impl From<&SafetyConfig> for PruneConfig {
    fn from(config: &SafetyConfig) -> Self {
        Self {
            recent_tool_results_to_keep: config.recent_tool_results_to_keep,
            stale_tool_result_max_chars: config.stale_tool_result_max_chars,
            checkpoint_interval: config.prune_checkpoint_interval,
            checkpoint_max_unpruned_chars: config.prune_checkpoint_max_unpruned_chars,
        }
    }
}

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
    pub prune_watermark: usize,
    pub checkpoint_advanced: bool,
    pub checkpoint_epoch: usize,
}

/// Structured transcript for `run_model_loop`.
///
/// `base_prompt` is immutable once the loop starts so the system prompt,
/// tool definitions, recalled conversation prefix, and user input remain
/// byte-stable across all iterations.
///
/// Pruning advances in batched checkpoints rather than sliding on every step:
/// `prune_watermark` and `superseded_file_reads` stay frozen between
/// checkpoints so consecutive rendered prompts share a 100% byte-identical
/// prefix up to the previous step's end for provider-side KV prompt caching.
#[derive(Debug, Clone)]
pub(super) struct ToolLoopTranscript {
    base_prompt: String,
    segments: Vec<ToolLoopSegment>,
    prune_watermark: usize,
    superseded_file_reads: HashMap<usize, String>,
    checkpoint_epoch: usize,
}

impl ToolLoopTranscript {
    pub(super) fn new(base_prompt: String) -> Self {
        Self {
            base_prompt,
            segments: Vec::new(),
            prune_watermark: 0,
            superseded_file_reads: HashMap::new(),
            checkpoint_epoch: 0,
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

    /// Render the prompt for the next LLM call, advancing the pruning
    /// checkpoint in batches so the prompt prefix stays 100% byte-identical
    /// between checkpoints and stubbing stale/superseded outputs strictly
    /// before `prune_watermark`.
    pub(super) fn render(&mut self, config: PruneConfig) -> RenderedToolLoopPrompt {
        let mut success_indices = Vec::new();
        let mut latest_file_op: HashMap<&str, (usize, &str)> = HashMap::new();

        for (idx, segment) in self.segments.iter().enumerate() {
            if let ToolLoopSegment::ToolExchange(ex) = segment
                && matches!(ex.outcome, ToolExchangeOutcome::Success { .. })
            {
                success_indices.push(idx);
                if is_file_touching_tool(&ex.tool_name)
                    && let Some(norm_path) = ex.normalized_path.as_deref()
                {
                    latest_file_op.insert(norm_path, (idx, ex.tool_name.as_str()));
                }
            }
        }

        let candidate_watermark = if config.recent_tool_results_to_keep == 0 {
            self.segments.len()
        } else if success_indices.len() <= config.recent_tool_results_to_keep {
            0
        } else {
            success_indices[success_indices.len() - config.recent_tool_results_to_keep]
        };

        let mut checkpoint_advanced = false;
        if candidate_watermark > self.prune_watermark {
            let pending_exchanges = success_indices
                .iter()
                .filter(|&&idx| idx >= self.prune_watermark && idx < candidate_watermark)
                .count();

            let interval = config.checkpoint_interval.max(1);
            let interval_reached = pending_exchanges >= interval;
            let char_threshold_reached = if config.checkpoint_max_unpruned_chars > 0 {
                let pending_prunable_chars = self.estimate_pending_prunable_chars(
                    candidate_watermark,
                    config.stale_tool_result_max_chars,
                    &latest_file_op,
                );
                pending_prunable_chars >= config.checkpoint_max_unpruned_chars
            } else {
                false
            };

            if interval_reached || char_threshold_reached {
                self.prune_watermark = candidate_watermark;
                self.checkpoint_epoch += 1;
                checkpoint_advanced = true;
                record_superseded_file_reads(
                    &self.segments,
                    self.prune_watermark,
                    &latest_file_op,
                    &mut self.superseded_file_reads,
                );
            }
        }

        let mut prompt = self.base_prompt.clone();
        let mut pruned_count = 0usize;
        let mut superseded_count = 0usize;
        let mut chars_saved = 0usize;

        for (idx, segment) in self.segments.iter().enumerate() {
            match segment {
                ToolLoopSegment::Notice(text) => prompt.push_str(text),
                ToolLoopSegment::ToolExchange(ex) => {
                    prompt.push_str(&format!(
                        "\n\nTOOL_CALL {}: {} arguments {}",
                        ex.call_id, ex.tool_name, ex.arguments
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
                                self.prune_watermark,
                                config.stale_tool_result_max_chars,
                                &self.superseded_file_reads,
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
            prune_watermark: self.prune_watermark,
            checkpoint_advanced,
            checkpoint_epoch: self.checkpoint_epoch,
        }
    }

    fn estimate_pending_prunable_chars(
        &self,
        candidate_watermark: usize,
        stale_tool_result_max_chars: usize,
        latest_file_op: &HashMap<&str, (usize, &str)>,
    ) -> usize {
        let mut total = 0usize;
        for (idx, segment) in self.segments.iter().enumerate().take(candidate_watermark) {
            let ToolLoopSegment::ToolExchange(ex) = segment else {
                continue;
            };
            let ToolExchangeOutcome::Success { output, .. } = &ex.outcome else {
                continue;
            };

            let original_chars = output.chars().count();
            if idx < self.prune_watermark {
                // Only count newly superseded small `file_read` outputs that
                // were previously kept verbatim before the watermark.
                if original_chars <= stale_tool_result_max_chars
                    && !self.superseded_file_reads.contains_key(&idx)
                    && ex.tool_name == "file_read"
                    && let Some(norm_path) = ex.normalized_path.as_deref()
                    && let Some(&(later_idx, _)) = latest_file_op.get(norm_path)
                    && later_idx > idx
                {
                    total = total.saturating_add(original_chars);
                }
                continue;
            }

            let is_superseded = ex.tool_name == "file_read"
                && ex.normalized_path.as_deref().is_some_and(|norm_path| {
                    latest_file_op
                        .get(norm_path)
                        .is_some_and(|&(later_idx, _)| later_idx > idx)
                });
            if is_superseded || original_chars > stale_tool_result_max_chars {
                total = total.saturating_add(original_chars);
            }
        }
        total
    }
}

/// Freeze superseded `file_read` decisions for segments strictly before
/// `prune_watermark`. Existing entries are preserved so already-stubbed
/// prefixes stay byte-stable across later checkpoints.
fn record_superseded_file_reads(
    segments: &[ToolLoopSegment],
    prune_watermark: usize,
    latest_file_op: &HashMap<&str, (usize, &str)>,
    superseded_file_reads: &mut HashMap<usize, String>,
) {
    for (idx, segment) in segments.iter().enumerate().take(prune_watermark) {
        if superseded_file_reads.contains_key(&idx) {
            continue;
        }
        let ToolLoopSegment::ToolExchange(ex) = segment else {
            continue;
        };
        if !matches!(ex.outcome, ToolExchangeOutcome::Success { .. }) || ex.tool_name != "file_read"
        {
            continue;
        }
        let Some(norm_path) = ex.normalized_path.as_deref() else {
            continue;
        };
        if let Some(&(later_idx, later_tool)) = latest_file_op.get(norm_path)
            && later_idx > idx
        {
            superseded_file_reads.insert(idx, later_tool.to_string());
        }
    }
}

fn is_file_touching_tool(tool_name: &str) -> bool {
    matches!(tool_name, "file_read" | "file_write" | "file_edit")
}

#[allow(clippy::too_many_arguments)]
fn render_tool_output<'a>(
    idx: usize,
    ex: &ToolExchange,
    output: &'a str,
    prune_watermark: usize,
    stale_tool_result_max_chars: usize,
    superseded_file_reads: &HashMap<usize, String>,
    pruned_count: &mut usize,
    superseded_count: &mut usize,
    chars_saved: &mut usize,
) -> std::borrow::Cow<'a, str> {
    if idx >= prune_watermark {
        return std::borrow::Cow::Borrowed(output);
    }

    let original_chars = output.chars().count();
    if ex.tool_name == "file_read"
        && let Some(later_tool) = superseded_file_reads.get(&idx)
    {
        let display = ex
            .display_path
            .as_deref()
            .or(ex.normalized_path.as_deref())
            .unwrap_or("unknown");
        let stub = format!(
            "[pruned superseded tool result: file_read {} ({} chars); superseded by later {}]",
            display, original_chars, later_tool
        );
        *superseded_count += 1;
        *pruned_count += 1;
        *chars_saved += original_chars.saturating_sub(stub.chars().count());
        return std::borrow::Cow::Owned(stub);
    }

    if original_chars > stale_tool_result_max_chars {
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

        let rendered = transcript.render(PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 600,
            checkpoint_interval: 1,
            checkpoint_max_unpruned_chars: 0,
        });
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

        let rendered = transcript.render(PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 600,
            checkpoint_interval: 1,
            checkpoint_max_unpruned_chars: 0,
        });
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
    fn consecutive_renders_between_checkpoints_share_byte_identical_prefix() {
        let base = "System: You are helpful.\n\nuser: inspect\nassistant:".to_string();
        let mut transcript = ToolLoopTranscript::new(base);
        let config = PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 100,
            checkpoint_interval: 3,
            checkpoint_max_unpruned_chars: 0,
        };

        let mut prompts = Vec::new();
        for step in 1..=8usize {
            let payload = format!("PAYLOAD_{step}_").repeat(30);
            transcript.push_tool_success(
                format!("call-{step}"),
                "bash",
                &json!({"command": format!("cmd {step}")}),
                payload,
                "\n\nBased on this result, please continue.".into(),
            );
            let rendered = transcript.render(config);
            prompts.push(rendered);
        }

        // Steps 1..4 (indices 0..4): no checkpoint yet; every consecutive prompt
        // must start with the previous prompt's exact bytes.
        for i in 0..4 {
            assert!(
                !prompts[i].checkpoint_advanced,
                "step {} should not advance",
                i + 1
            );
            assert_eq!(prompts[i].prune_watermark, 0);
            assert_eq!(prompts[i].pruned_count, 0);
            if i > 0 {
                assert!(
                    prompts[i].prompt.starts_with(&prompts[i - 1].prompt),
                    "step {} broke prefix stability relative to step {}",
                    i + 1,
                    i
                );
            }
        }

        // Step 5 (index 4): 3 pending exchanges past the recent window of 2 -> checkpoint 1!
        assert!(prompts[4].checkpoint_advanced);
        assert_eq!(prompts[4].checkpoint_epoch, 1);
        assert_eq!(prompts[4].prune_watermark, 3);
        assert_eq!(prompts[4].pruned_count, 3);
        assert!(!prompts[4].prompt.contains("PAYLOAD_1_"));
        assert!(!prompts[4].prompt.contains("PAYLOAD_2_"));
        assert!(!prompts[4].prompt.contains("PAYLOAD_3_"));
        assert!(prompts[4].prompt.contains("PAYLOAD_4_"));
        assert!(prompts[4].prompt.contains("PAYLOAD_5_"));

        // Steps 6..7 (indices 5..7): frozen at watermark 3; 100% byte-identical prefix!
        for i in 5..7 {
            assert!(
                !prompts[i].checkpoint_advanced,
                "step {} should not advance",
                i + 1
            );
            assert_eq!(prompts[i].prune_watermark, 3);
            assert_eq!(prompts[i].checkpoint_epoch, 1);
            assert_eq!(prompts[i].pruned_count, 3);
            assert!(
                prompts[i].prompt.starts_with(&prompts[i - 1].prompt),
                "step {} broke prefix stability relative to step {}",
                i + 1,
                i
            );
        }

        // Step 8 (index 7): 3 new pending exchanges -> checkpoint 2 advances watermark to 6!
        assert!(prompts[7].checkpoint_advanced);
        assert_eq!(prompts[7].checkpoint_epoch, 2);
        assert_eq!(prompts[7].prune_watermark, 6);
        assert_eq!(prompts[7].pruned_count, 6);
        for old_step in 1..=6 {
            assert!(!prompts[7].prompt.contains(&format!("PAYLOAD_{old_step}_")));
        }
        assert!(prompts[7].prompt.contains("PAYLOAD_7_"));
        assert!(prompts[7].prompt.contains("PAYLOAD_8_"));
    }

    #[test]
    fn superseded_file_read_only_stubs_at_checkpoint_boundaries() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let config = PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 600,
            checkpoint_interval: 3,
            checkpoint_max_unpruned_chars: 0,
        };

        let v1 = "fn main() { println!(\"v1\"); }".to_string();
        let v2 = "fn main() { println!(\"v2\"); }".to_string();

        // Step 1: initial read of src/lib.rs
        transcript.push_tool_success(
            "call-1",
            "file_read",
            &json!({"path": "src/lib.rs"}),
            v1.clone(),
            "\n\ncontinue".into(),
        );
        let r1 = transcript.render(config);
        assert!(r1.prompt.contains(&v1));

        // Step 2: unrelated tool call
        transcript.push_tool_success(
            "call-2",
            "bash",
            &json!({"command": "echo ok"}),
            "ok".into(),
            "\n\ncontinue".into(),
        );
        let r2 = transcript.render(config);
        assert!(r2.prompt.starts_with(&r1.prompt));

        // Step 3: file_edit supersedes call-1, but checkpoint has not fired yet (pending = 1 < 3).
        // Mid-prompt bytes must NOT churn.
        transcript.push_tool_success(
            "call-3",
            "file_edit",
            &json!({"path": "./src/lib.rs"}),
            "edited".into(),
            "\n\ncontinue".into(),
        );
        let r3 = transcript.render(config);
        assert!(!r3.checkpoint_advanced);
        assert_eq!(r3.superseded_count, 0);
        assert!(r3.prompt.starts_with(&r2.prompt));
        assert!(r3.prompt.contains(&v1));

        // Step 4: second read (pending = 2 < 3) — still byte-identical prefix.
        transcript.push_tool_success(
            "call-4",
            "file_read",
            &json!({"path": "src/lib.rs"}),
            v2.clone(),
            "\n\ncontinue".into(),
        );
        let r4 = transcript.render(config);
        assert!(!r4.checkpoint_advanced);
        assert_eq!(r4.superseded_count, 0);
        assert!(r4.prompt.starts_with(&r3.prompt));

        // Step 5: pending = 3 == interval -> checkpoint advances watermark to 3.
        // call-1 (idx 0 < 3) is now stubbed as superseded; call-4 (idx 3 >= 3) stays verbatim.
        transcript.push_tool_success(
            "call-5",
            "bash",
            &json!({"command": "cargo check"}),
            "ok".into(),
            "\n\ncontinue".into(),
        );
        let r5 = transcript.render(config);
        assert!(r5.checkpoint_advanced);
        assert_eq!(r5.prune_watermark, 3);
        assert_eq!(r5.superseded_count, 1);
        assert!(!r5.prompt.contains(&v1));
        assert!(r5.prompt.contains(
            "[pruned superseded tool result: file_read src/lib.rs (29 chars); superseded by later file_read]"
        ));
        assert!(r5.prompt.contains(&v2));

        // Step 6: later file_write on src/lib.rs between checkpoints must NOT mutate
        // call-1's already-frozen stub OR prematurely stub call-4.
        transcript.push_tool_success(
            "call-6",
            "file_write",
            &json!({"path": "src/lib.rs"}),
            "written".into(),
            "\n\ncontinue".into(),
        );
        let r6 = transcript.render(config);
        assert!(!r6.checkpoint_advanced);
        assert!(r6.prompt.starts_with(&r5.prompt));
        assert!(r6.prompt.contains(&v2));
    }

    #[test]
    fn unpruned_char_delta_threshold_triggers_early_checkpoint() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let config = PruneConfig {
            recent_tool_results_to_keep: 1,
            stale_tool_result_max_chars: 100,
            checkpoint_interval: 10,
            checkpoint_max_unpruned_chars: 2_000,
        };

        let huge = "X".repeat(2_500);
        transcript.push_tool_success(
            "call-1",
            "bash",
            &json!({"command": "cat big.log"}),
            huge.clone(),
            "\n\ncontinue".into(),
        );
        let r1 = transcript.render(config);
        assert!(!r1.checkpoint_advanced);
        assert!(r1.prompt.contains(&huge));

        // Second call moves call-1 into the pending zone with 2_500 unpruned chars >= 2_000,
        // triggering an early checkpoint despite checkpoint_interval == 10.
        transcript.push_tool_success(
            "call-2",
            "echo",
            &json!({"message": "small"}),
            "small".into(),
            "\n\ncontinue".into(),
        );
        let r2 = transcript.render(config);
        assert!(r2.checkpoint_advanced);
        assert_eq!(r2.prune_watermark, 1);
        assert_eq!(r2.pruned_count, 1);
        assert!(!r2.prompt.contains(&huge));
        assert!(r2.prompt.contains("small"));

        // Third small call has 0 pending prunable chars -> stays between checkpoints with
        // a 100% byte-identical prefix.
        transcript.push_tool_success(
            "call-3",
            "echo",
            &json!({"message": "small-2"}),
            "small-2".into(),
            "\n\ncontinue".into(),
        );
        let r3 = transcript.render(config);
        assert!(!r3.checkpoint_advanced);
        assert!(r3.prompt.starts_with(&r2.prompt));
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
