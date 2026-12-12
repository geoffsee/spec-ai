//! Deterministic tool-output pruning and bounded context compaction helpers.
//!
//! Keeps system prompt and tool definitions byte-stable for provider-side
//! prompt caching while replacing stale or superseded tool outputs with
//! compact deterministic stubs and bounding resumed session histories.

use crate::persistence::compactions::CompactionRecord;
use crate::types::{Message, MessageRole};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::SystemTime;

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
    pub deduplicated: bool,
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
    ) -> usize {
        self.push_tool_success_inner(call_id, tool_name, tool_args, output, suffix, false)
    }

    /// Record a short-circuited/deduplicated tool result that points back to an
    /// earlier unpruned exchange and must not supersede it during pruning.
    pub(super) fn push_deduplicated_tool_success(
        &mut self,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        tool_args: &Value,
        output: String,
        suffix: String,
    ) -> usize {
        self.push_tool_success_inner(call_id, tool_name, tool_args, output, suffix, true)
    }

    fn push_tool_success_inner(
        &mut self,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        tool_args: &Value,
        output: String,
        suffix: String,
        deduplicated: bool,
    ) -> usize {
        let tool_name = tool_name.into();
        let (display_path, normalized_path) = match extract_file_path(&tool_name, tool_args) {
            Some((display, normalized)) => (Some(display), Some(normalized)),
            None => (None, None),
        };
        let idx = self.segments.len();
        self.segments
            .push(ToolLoopSegment::ToolExchange(ToolExchange {
                call_id: call_id.into(),
                tool_name,
                arguments: tool_args.to_string(),
                display_path,
                normalized_path,
                deduplicated,
                outcome: ToolExchangeOutcome::Success { output, suffix },
            }));
        idx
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
                deduplicated: false,
                outcome: ToolExchangeOutcome::Error {
                    formatted: formatted_error,
                },
            }));
    }

    fn compute_pruning_state(
        &self,
        recent_tool_results_to_keep: usize,
    ) -> (usize, HashMap<&str, (usize, &str)>) {
        let mut success_indices = Vec::new();
        let mut latest_file_op: HashMap<&str, (usize, &str)> = HashMap::new();

        for (idx, segment) in self.segments.iter().enumerate() {
            if let ToolLoopSegment::ToolExchange(ex) = segment
                && matches!(ex.outcome, ToolExchangeOutcome::Success { .. })
            {
                success_indices.push(idx);
                if !ex.deduplicated
                    && is_file_touching_tool(&ex.tool_name)
                    && let Some(norm_path) = ex.normalized_path.as_deref()
                {
                    latest_file_op.insert(norm_path, (idx, ex.tool_name.as_str()));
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

        (recent_start_idx, latest_file_op)
    }

    /// Returns `true` when `exchange_idx` is a successful tool exchange whose
    /// full output will still be rendered verbatim (not superseded or pruned).
    pub(super) fn is_exchange_unpruned(
        &self,
        exchange_idx: usize,
        recent_tool_results_to_keep: usize,
        stale_tool_result_max_chars: usize,
    ) -> bool {
        let Some(ToolLoopSegment::ToolExchange(ex)) = self.segments.get(exchange_idx) else {
            return false;
        };
        let ToolExchangeOutcome::Success { output, .. } = &ex.outcome else {
            return false;
        };

        let (recent_start_idx, latest_file_op) =
            self.compute_pruning_state(recent_tool_results_to_keep);

        if ex.tool_name == "file_read"
            && let Some(norm_path) = ex.normalized_path.as_deref()
            && let Some(&(later_idx, _)) = latest_file_op.get(norm_path)
            && later_idx > exchange_idx
        {
            return false;
        }

        if exchange_idx < recent_start_idx && output.chars().count() > stale_tool_result_max_chars {
            return false;
        }

        true
    }

    /// Render the prompt for the next LLM call, stubbing superseded `file_read`
    /// outputs and stale large tool results outside the recent window.
    pub(super) fn render(
        &self,
        recent_tool_results_to_keep: usize,
        stale_tool_result_max_chars: usize,
    ) -> RenderedToolLoopPrompt {
        let (recent_start_idx, latest_file_op) =
            self.compute_pruning_state(recent_tool_results_to_keep);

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

fn is_file_touching_tool(tool_name: &str) -> bool {
    matches!(tool_name, "file_read" | "file_write" | "file_edit")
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
    while path.contains("/./") {
        path = path.replace("/./", "/");
    }
    while path.contains("//") {
        path = path.replace("//", "/");
    }
    if path.len() > 1 {
        path = path.trim_end_matches('/').to_string();
    }
    path
}

const MAX_FINGERPRINT_HASH_BYTES: u64 = 1_048_576;

/// Range and output-shaping options for a `file_read` invocation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct FileReadRangeKey {
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub format: String,
    pub include_metadata: bool,
    pub max_bytes: Option<usize>,
}

impl FileReadRangeKey {
    pub(super) fn from_args(args: &Value) -> Self {
        Self {
            head: args.get("head").and_then(Value::as_u64).map(|v| v as usize),
            tail: args.get("tail").and_then(Value::as_u64).map(|v| v as usize),
            offset: args
                .get("offset")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
            format: args
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("text")
                .to_string(),
            include_metadata: args
                .get("include_metadata")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            max_bytes: args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .map(|v| v as usize),
        }
    }
}

/// Lightweight on-disk freshness check combining metadata (`len`, `mtime`) and
/// a fast content hash for files within the default `file_read` size cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    content_hash: Option<u64>,
}

impl FileFingerprint {
    pub(super) fn capture(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let len = meta.len();
        let modified = meta.modified().ok();
        let content_hash = if len <= MAX_FINGERPRINT_HASH_BYTES {
            std::fs::read(path).ok().map(|bytes| fnv1a_64(&bytes))
        } else {
            None
        };
        Some(Self {
            len,
            modified,
            content_hash,
        })
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct FileReadLedgerKey {
    pub normalized_path: String,
    pub range: FileReadRangeKey,
}

#[derive(Debug, Clone)]
pub(super) struct FileReadLedgerEntry {
    pub call_id: String,
    pub transcript_exchange_index: usize,
    pub fingerprint: FileFingerprint,
}

/// Per-turn ledger tracking recent unpruned `file_read` results so redundant
/// consecutive reads of unchanged files can short-circuit to a compact hint.
#[derive(Debug, Default)]
pub(super) struct FileReadLedger {
    entries: HashMap<FileReadLedgerKey, FileReadLedgerEntry>,
}

impl FileReadLedger {
    pub(super) fn lookup_unchanged(
        &mut self,
        resolved_args: &Value,
        transcript: &ToolLoopTranscript,
        recent_tool_results_to_keep: usize,
        stale_tool_result_max_chars: usize,
    ) -> Option<String> {
        let (raw_path, normalized_path) = extract_file_path("file_read", resolved_args)?;
        let key = FileReadLedgerKey {
            normalized_path,
            range: FileReadRangeKey::from_args(resolved_args),
        };
        let entry = self.entries.get(&key)?;

        if !transcript.is_exchange_unpruned(
            entry.transcript_exchange_index,
            recent_tool_results_to_keep,
            stale_tool_result_max_chars,
        ) {
            self.entries.remove(&key);
            return None;
        }

        let current = FileFingerprint::capture(Path::new(&raw_path));
        if current.as_ref() != Some(&entry.fingerprint) {
            self.entries.remove(&key);
            return None;
        }

        Some(entry.call_id.clone())
    }

    pub(super) fn record_read(
        &mut self,
        resolved_args: &Value,
        call_id: impl Into<String>,
        transcript_exchange_index: usize,
    ) {
        let Some((raw_path, normalized_path)) = extract_file_path("file_read", resolved_args)
        else {
            return;
        };
        let Some(fingerprint) = FileFingerprint::capture(Path::new(&raw_path)) else {
            return;
        };
        let key = FileReadLedgerKey {
            normalized_path,
            range: FileReadRangeKey::from_args(resolved_args),
        };
        self.entries.insert(
            key,
            FileReadLedgerEntry {
                call_id: call_id.into(),
                transcript_exchange_index,
                fingerprint,
            },
        );
    }

    pub(super) fn invalidate_path(&mut self, normalized_path: &str) {
        self.entries
            .retain(|key, _| key.normalized_path != normalized_path);
    }

    pub(super) fn invalidate_all(&mut self) {
        self.entries.clear();
    }

    pub(super) fn invalidate_for_tool(&mut self, tool_name: &str, resolved_args: &Value) {
        if matches!(tool_name, "file_write" | "file_edit") {
            if let Some((_, normalized_path)) = extract_file_path(tool_name, resolved_args) {
                self.invalidate_path(&normalized_path);
            }
        } else if matches!(tool_name, "bash" | "shell" | "start_process") {
            self.invalidate_all();
        }
    }

    pub(super) fn format_unchanged_hint(prior_call_id: &str) -> String {
        format!(
            "File unchanged since tool call {prior_call_id}; reuse the contents already in context or specify a different line range."
        )
    }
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

    #[test]
    fn bound_context_messages_truncates_utf8_safely() {
        let huge = "🦀你好world".repeat(500);
        let msgs = vec![make_message(1, MessageRole::User, huge)];
        let bounded = bound_context_messages(&msgs, 200);
        assert_eq!(bounded.len(), 1);
        assert!(bounded[0].content.chars().count() <= 200);
        assert!(bounded[0].content.contains("truncated"));
    }

    #[test]
    fn file_read_ledger_hits_on_unchanged_identical_read_and_misses_on_different_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.rs");
        std::fs::write(&path, "line1\nline2\nline3\n").unwrap();
        let path_str = path.to_string_lossy().to_string();
        let dotted_path = format!("{}/./sample.rs", dir.path().to_string_lossy());

        let mut transcript = ToolLoopTranscript::new("base".into());
        let mut ledger = FileReadLedger::default();

        let args = json!({"path": path_str});
        let idx = transcript.push_tool_success(
            "call-read-1",
            "file_read",
            &args,
            "line1\nline2\nline3\n".into(),
            "\n\nBased on this result, please continue.".into(),
        );
        ledger.record_read(&args, "call-read-1", idx);

        // Identical read (even with `/./` in path) hits ledger.
        let hit = ledger.lookup_unchanged(&json!({"path": dotted_path}), &transcript, 6, 600);
        assert_eq!(hit.as_deref(), Some("call-read-1"));
        assert_eq!(
            FileReadLedger::format_unchanged_hint("call-read-1"),
            "File unchanged since tool call call-read-1; reuse the contents already in context or specify a different line range."
        );

        // Recording the deduplicated hint must NOT supersede `call-read-1`.
        transcript.push_deduplicated_tool_success(
            "call-read-2",
            "file_read",
            &args,
            FileReadLedger::format_unchanged_hint("call-read-1"),
            "\n\nBased on this result, please continue.".into(),
        );
        let rendered = transcript.render(6, 600);
        assert_eq!(rendered.superseded_count, 0);
        assert!(rendered.prompt.contains("line1\nline2\nline3\n"));
        assert!(transcript.is_exchange_unpruned(idx, 6, 600));

        // Different line range misses ledger.
        let range_args = json!({"path": path_str, "offset": 1, "limit": 2});
        assert_eq!(
            ledger.lookup_unchanged(&range_args, &transcript, 6, 600),
            None
        );
    }

    #[test]
    fn file_read_ledger_invalidates_on_file_write_file_edit_and_bash() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.rs");
        let path_b = dir.path().join("b.rs");
        std::fs::write(&path_a, "alpha").unwrap();
        std::fs::write(&path_b, "beta").unwrap();
        let a_str = path_a.to_string_lossy().to_string();
        let b_str = path_b.to_string_lossy().to_string();

        let mut transcript = ToolLoopTranscript::new("base".into());
        let mut ledger = FileReadLedger::default();

        let args_a = json!({"path": a_str});
        let args_b = json!({"path": b_str});
        let idx_a = transcript.push_tool_success(
            "call-a",
            "file_read",
            &args_a,
            "alpha".into(),
            String::new(),
        );
        let idx_b = transcript.push_tool_success(
            "call-b",
            "file_read",
            &args_b,
            "beta".into(),
            String::new(),
        );
        ledger.record_read(&args_a, "call-a", idx_a);
        ledger.record_read(&args_b, "call-b", idx_b);

        // `file_edit` on a.rs invalidates only a.rs.
        ledger.invalidate_for_tool("file_edit", &json!({"path": a_str}));
        assert_eq!(ledger.lookup_unchanged(&args_a, &transcript, 6, 600), None);
        assert_eq!(
            ledger
                .lookup_unchanged(&args_b, &transcript, 6, 600)
                .as_deref(),
            Some("call-b")
        );

        // Re-record a.rs and invalidate via `file_write`.
        ledger.record_read(&args_a, "call-a", idx_a);
        ledger.invalidate_for_tool("file_write", &json!({"path": a_str}));
        assert_eq!(ledger.lookup_unchanged(&args_a, &transcript, 6, 600), None);
        assert_eq!(
            ledger
                .lookup_unchanged(&args_b, &transcript, 6, 600)
                .as_deref(),
            Some("call-b")
        );

        // `bash` invalidates all entries.
        ledger.record_read(&args_a, "call-a", idx_a);
        ledger.invalidate_for_tool("bash", &json!({"command": "touch x"}));
        assert_eq!(ledger.lookup_unchanged(&args_a, &transcript, 6, 600), None);
        assert_eq!(ledger.lookup_unchanged(&args_b, &transcript, 6, 600), None);
    }

    #[test]
    fn file_read_ledger_invalidates_when_file_changes_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.txt");
        std::fs::write(&path, "aaaa").unwrap();
        let args = json!({"path": path.to_string_lossy()});

        let mut transcript = ToolLoopTranscript::new("base".into());
        let mut ledger = FileReadLedger::default();
        let idx = transcript.push_tool_success(
            "call-disk-1",
            "file_read",
            &args,
            "aaaa".into(),
            String::new(),
        );
        ledger.record_read(&args, "call-disk-1", idx);
        assert_eq!(
            ledger
                .lookup_unchanged(&args, &transcript, 6, 600)
                .as_deref(),
            Some("call-disk-1")
        );

        // Modify file on disk with identical byte length to verify content hash detection.
        std::fs::write(&path, "bbbb").unwrap();
        assert_eq!(ledger.lookup_unchanged(&args, &transcript, 6, 600), None);
    }

    #[test]
    fn file_read_ledger_invalidates_once_prior_read_is_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        let large_body = "L".repeat(900);
        std::fs::write(&path, &large_body).unwrap();
        let args = json!({"path": path.to_string_lossy()});

        let mut transcript = ToolLoopTranscript::new("base".into());
        let mut ledger = FileReadLedger::default();
        let idx = transcript.push_tool_success(
            "call-large-1",
            "file_read",
            &args,
            large_body,
            String::new(),
        );
        ledger.record_read(&args, "call-large-1", idx);

        // Still inside the recent window (keep = 2, max_chars = 600): cache hit.
        assert_eq!(
            ledger
                .lookup_unchanged(&args, &transcript, 2, 600)
                .as_deref(),
            Some("call-large-1")
        );

        // Push two newer tool results so `call-large-1` falls outside recent window and is pruned.
        transcript.push_tool_success(
            "call-echo-1",
            "echo",
            &json!({"message": "one"}),
            "one".into(),
            String::new(),
        );
        transcript.push_tool_success(
            "call-echo-2",
            "echo",
            &json!({"message": "two"}),
            "two".into(),
            String::new(),
        );

        assert!(!transcript.is_exchange_unpruned(idx, 2, 600));
        assert_eq!(ledger.lookup_unchanged(&args, &transcript, 2, 600), None);
    }
}
