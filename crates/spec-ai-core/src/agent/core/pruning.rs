//! Deterministic tool-output/argument pruning and bounded context compaction helpers.
//!
//! Keeps system prompt and tool definitions byte-stable for provider-side
//! prompt caching while replacing stale or superseded tool outputs and large
//! write/edit arguments with compact deterministic stubs and bounding resumed
//! session histories.

use crate::config::SafetyConfig;
use crate::persistence::compactions::CompactionRecord;
use crate::types::{Message, MessageRole};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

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
/// `prune_watermark`, `superseded_file_reads`, `superseded_file_writes`, and
/// `pinned_failing_shell` stay frozen between checkpoints so consecutive
/// rendered prompts share a 100% byte-identical prefix up to the previous
/// step's end for provider-side KV prompt caching.
#[derive(Debug, Clone)]
pub(super) struct ToolLoopTranscript {
    base_prompt: String,
    segments: Vec<ToolLoopSegment>,
    prune_watermark: usize,
    superseded_file_reads: HashMap<usize, String>,
    superseded_file_writes: HashSet<usize>,
    pinned_failing_shell: Option<usize>,
    checkpoint_epoch: usize,
}

impl ToolLoopTranscript {
    pub(super) fn new(base_prompt: String) -> Self {
        Self {
            base_prompt,
            segments: Vec::new(),
            prune_watermark: 0,
            superseded_file_reads: HashMap::new(),
            superseded_file_writes: HashSet::new(),
            pinned_failing_shell: None,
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

    /// Returns `true` when `exchange_idx` is a successful tool exchange whose
    /// full output is still rendered verbatim (not superseded or pruned, and
    /// not eligible to be pruned at the next checkpoint).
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

        if self.superseded_file_reads.contains_key(&exchange_idx) {
            return false;
        }
        if exchange_idx < self.prune_watermark
            && output.chars().count() > stale_tool_result_max_chars
        {
            return false;
        }

        let mut success_indices = Vec::new();
        let mut latest_file_op: HashMap<&str, (usize, &str)> = HashMap::new();
        for (idx, segment) in self.segments.iter().enumerate() {
            let ToolLoopSegment::ToolExchange(seg_ex) = segment else {
                continue;
            };
            if !matches!(seg_ex.outcome, ToolExchangeOutcome::Success { .. }) {
                continue;
            }
            success_indices.push(idx);
            if !seg_ex.deduplicated
                && is_file_touching_tool(&seg_ex.tool_name)
                && let Some(norm_path) = seg_ex.normalized_path.as_deref()
            {
                latest_file_op.insert(norm_path, (idx, seg_ex.tool_name.as_str()));
            }
        }

        let recent_start_idx = if recent_tool_results_to_keep == 0 {
            self.segments.len()
        } else if success_indices.len() <= recent_tool_results_to_keep {
            0
        } else {
            success_indices[success_indices.len() - recent_tool_results_to_keep]
        };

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

    /// Render the prompt for the next LLM call, advancing the pruning
    /// checkpoint in batches so the prompt prefix stays 100% byte-identical
    /// between checkpoints and stubbing stale/superseded outputs and write/edit
    /// arguments strictly before `prune_watermark`.
    pub(super) fn render(&mut self, config: PruneConfig) -> RenderedToolLoopPrompt {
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
            if !ex.deduplicated
                && is_file_touching_tool(&ex.tool_name)
                && let Some(norm_path) = ex.normalized_path.as_deref()
            {
                latest_file_op.insert(norm_path, (idx, ex.tool_name.as_str()));
                if ex.tool_name == "file_write" {
                    latest_file_write.insert(norm_path, idx);
                }
            }
        }

        let latest_failing_shell = latest_failing_shell_index(&self.segments);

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
                    &latest_file_write,
                    latest_failing_shell,
                );
                pending_prunable_chars >= config.checkpoint_max_unpruned_chars
            } else {
                false
            };

            if interval_reached || char_threshold_reached {
                self.prune_watermark = candidate_watermark;
                self.checkpoint_epoch += 1;
                checkpoint_advanced = true;
                self.pinned_failing_shell = latest_failing_shell;
                record_superseded_file_reads(
                    &self.segments,
                    self.prune_watermark,
                    &latest_file_op,
                    &mut self.superseded_file_reads,
                );
                record_superseded_file_writes(
                    &self.segments,
                    self.prune_watermark,
                    &latest_file_write,
                    &mut self.superseded_file_writes,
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
                    let rendered_args = render_tool_arguments(
                        idx,
                        ex,
                        self.prune_watermark,
                        config.stale_tool_result_max_chars,
                        &self.superseded_file_writes,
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
                                self.prune_watermark,
                                config.stale_tool_result_max_chars,
                                &self.superseded_file_reads,
                                self.pinned_failing_shell,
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
        latest_file_write: &HashMap<&str, usize>,
        latest_failing_shell: Option<usize>,
    ) -> usize {
        let mut total = 0usize;
        for (idx, segment) in self.segments.iter().enumerate().take(candidate_watermark) {
            let ToolLoopSegment::ToolExchange(ex) = segment else {
                continue;
            };

            let output_chars = match &ex.outcome {
                ToolExchangeOutcome::Success { output, .. } => Some(output.chars().count()),
                ToolExchangeOutcome::Error { .. } => None,
            };
            let is_superseded_read = ex.tool_name == "file_read"
                && ex.normalized_path.as_deref().is_some_and(|norm_path| {
                    latest_file_op
                        .get(norm_path)
                        .is_some_and(|&(later_idx, _)| later_idx > idx)
                });
            let args_chars = ex.arguments.chars().count();
            let is_superseded_write = matches!(ex.tool_name.as_str(), "file_write" | "file_edit")
                && ex.normalized_path.as_deref().is_some_and(|norm_path| {
                    latest_file_write
                        .get(norm_path)
                        .is_some_and(|&later_idx| later_idx > idx)
                });

            if idx < self.prune_watermark {
                // Only count newly superseded small `file_read` outputs,
                // `file_write`/`file_edit` arguments, or a previously pinned
                // failing shell output that has now been superseded by a newer
                // shell check.
                if let Some(original_chars) = output_chars
                    && original_chars <= stale_tool_result_max_chars
                    && !self.superseded_file_reads.contains_key(&idx)
                    && is_superseded_read
                {
                    total = total.saturating_add(original_chars);
                }
                if let Some(original_chars) = output_chars
                    && original_chars > stale_tool_result_max_chars
                    && self.pinned_failing_shell == Some(idx)
                    && latest_failing_shell != Some(idx)
                {
                    total = total.saturating_add(original_chars);
                }
                if args_chars <= stale_tool_result_max_chars
                    && !self.superseded_file_writes.contains(&idx)
                    && is_superseded_write
                {
                    total = total.saturating_add(args_chars);
                }
                continue;
            }

            if let Some(original_chars) = output_chars
                && latest_failing_shell != Some(idx)
                && (is_superseded_read || original_chars > stale_tool_result_max_chars)
            {
                total = total.saturating_add(original_chars);
            }

            if is_superseded_write || args_chars > stale_tool_result_max_chars {
                total = total.saturating_add(args_chars);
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

/// Freeze superseded `file_write` / `file_edit` decisions for segments strictly
/// before `prune_watermark` so prompt prefixes stay byte-stable between checkpoints.
fn record_superseded_file_writes(
    segments: &[ToolLoopSegment],
    prune_watermark: usize,
    latest_file_write: &HashMap<&str, usize>,
    superseded_file_writes: &mut HashSet<usize>,
) {
    for (idx, segment) in segments.iter().enumerate().take(prune_watermark) {
        if superseded_file_writes.contains(&idx) {
            continue;
        }
        let ToolLoopSegment::ToolExchange(ex) = segment else {
            continue;
        };
        if !matches!(ex.tool_name.as_str(), "file_write" | "file_edit") {
            continue;
        }
        let Some(norm_path) = ex.normalized_path.as_deref() else {
            continue;
        };
        if latest_file_write
            .get(norm_path)
            .is_some_and(|&later_idx| later_idx > idx)
        {
            superseded_file_writes.insert(idx);
        }
    }
}

const PRUNABLE_ARGUMENT_FIELDS: [&str; 3] = ["content", "new_string", "old_string"];

fn is_file_touching_tool(tool_name: &str) -> bool {
    matches!(tool_name, "file_read" | "file_write" | "file_edit")
}

fn is_shell_tool(tool_name: &str) -> bool {
    matches!(tool_name, "shell" | "bash")
}

/// Extract the process exit code from a `shell` / `bash` tool output string.
///
/// Live `ShellTool` and `BashTool` outputs serialize a JSON object containing
/// an integer `exit_code` field. Falls back to plain-text `exit_code: <n>` or
/// `exit_code=<n>` lines when the output is not JSON.
fn extract_shell_exit_code(output: &str) -> Option<i64> {
    if let Ok(parsed) = serde_json::from_str::<Value>(output) {
        return parsed.get("exit_code").and_then(Value::as_i64);
    }
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("exit_code") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest
            .strip_prefix(':')
            .or_else(|| rest.strip_prefix('='))
            .map(str::trim_start)
        else {
            continue;
        };
        let Some(token) = rest.split_whitespace().next() else {
            continue;
        };
        let token = token.trim_end_matches([',', ';', ')', ']', '}']);
        if let Ok(code) = token.parse::<i64>() {
            return Some(code);
        }
    }
    None
}

/// Maximum number of subsequent tool exchanges a failing shell output may stay
/// pinned before normal pruning resumes, preventing unbounded context bloat
/// when a turn gets stuck in a long edit/search loop (Experiment 06).
const PINNED_FAILING_SHELL_MAX_AGE_EXCHANGES: usize = 12;

/// Return the segment index of the most recent shell exchange if and only if
/// that exchange completed with a non-zero exit code and occurred within
/// `PINNED_FAILING_SHELL_MAX_AGE_EXCHANGES` subsequent tool exchanges.
fn latest_failing_shell_index(segments: &[ToolLoopSegment]) -> Option<usize> {
    let mut subsequent_exchanges = 0usize;
    for (idx, segment) in segments.iter().enumerate().rev() {
        let ToolLoopSegment::ToolExchange(ex) = segment else {
            continue;
        };
        if ex.deduplicated || !is_shell_tool(&ex.tool_name) {
            subsequent_exchanges += 1;
            if subsequent_exchanges > PINNED_FAILING_SHELL_MAX_AGE_EXCHANGES {
                return None;
            }
            continue;
        }
        return match &ex.outcome {
            ToolExchangeOutcome::Success { output, .. }
                if extract_shell_exit_code(output).is_some_and(|code| code != 0) =>
            {
                Some(idx)
            },
            _ => None,
        };
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn render_tool_arguments<'a>(
    idx: usize,
    ex: &'a ToolExchange,
    prune_watermark: usize,
    stale_tool_result_max_chars: usize,
    superseded_file_writes: &HashSet<usize>,
    pruned_count: &mut usize,
    superseded_count: &mut usize,
    chars_saved: &mut usize,
) -> std::borrow::Cow<'a, str> {
    if idx >= prune_watermark {
        return std::borrow::Cow::Borrowed(ex.arguments.as_str());
    }
    let is_superseded = superseded_file_writes.contains(&idx);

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
    prune_watermark: usize,
    stale_tool_result_max_chars: usize,
    superseded_file_reads: &HashMap<usize, String>,
    pinned_failing_shell: Option<usize>,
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
        if pinned_failing_shell == Some(idx) {
            tracing::info!(
                event = "pruning_pinned_failing_shell",
                exchange_index = idx,
                prune_watermark = prune_watermark,
                tool_name = %ex.tool_name,
                call_id = %ex.call_id,
                output_chars = original_chars,
                "Pinned latest failing shell output across pruning checkpoint"
            );
            return std::borrow::Cow::Borrowed(output);
        }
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
    #[cfg(windows)]
    let mut path = raw.trim().replace('\\', "/");
    #[cfg(not(windows))]
    let mut path = raw.trim().to_string();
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
            "File unchanged since tool call {prior_call_id}; reuse the contents already in context or specify a different range (head/tail/offset/limit)."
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

        let rendered = transcript.render(PruneConfig {
            recent_tool_results_to_keep: 1,
            stale_tool_result_max_chars: 500,
            checkpoint_interval: 1,
            checkpoint_max_unpruned_chars: 0,
        });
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
        // call-write-v1 and call-edit-v2 once they cross the checkpoint watermark.
        transcript.push_tool_success(
            "call-write-v3",
            "file_write",
            &json!({"path": "./src/analyzer.rs", "content": final_write}),
            "Wrote src/analyzer.rs".into(),
            "\n\nBased on this result, please continue.".into(),
        );

        // Keep only the latest write in the recent window so the earlier superseded
        // write/edit on src/analyzer.rs cross the checkpoint watermark, while untouched
        // src/other.rs stays verbatim because its payload is under stale_tool_result_max_chars.
        let rendered = transcript.render(PruneConfig {
            recent_tool_results_to_keep: 1,
            stale_tool_result_max_chars: 2_000,
            checkpoint_interval: 1,
            checkpoint_max_unpruned_chars: 0,
        });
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
    fn superseded_file_write_and_edit_arguments_only_prune_at_checkpoint_boundaries() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let config = PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 2_000,
            checkpoint_interval: 3,
            checkpoint_max_unpruned_chars: 0,
        };

        let write_v1 = "pub fn v1() -> usize { 1 }\n".repeat(20); // 540 chars
        let edit_old = "pub fn v1() -> usize { 1 }\n".repeat(10); // 270 chars
        let edit_new = "pub fn v2() -> usize { 2 }\n".repeat(10); // 270 chars
        let write_v3 = "pub fn v3() -> usize { 3 }\n".repeat(20); // 540 chars
        let write_v4 = "pub fn v4() -> usize { 4 }\n".repeat(20); // 540 chars

        // Step 1: initial file_write on src/analyzer.rs
        transcript.push_tool_success(
            "call-1",
            "file_write",
            &json!({"path": "src/analyzer.rs", "content": write_v1}),
            "Wrote src/analyzer.rs".into(),
            "\n\ncontinue".into(),
        );
        let r1 = transcript.render(config);
        assert!(!r1.checkpoint_advanced);
        assert_eq!(
            extract_tool_call_args(&r1.prompt, "call-1", "file_write")["content"],
            write_v1
        );

        // Step 2: file_edit on ./src/analyzer.rs
        transcript.push_tool_success(
            "call-2",
            "file_edit",
            &json!({
                "path": "./src/analyzer.rs",
                "old_string": edit_old,
                "new_string": edit_new
            }),
            "Edited src/analyzer.rs".into(),
            "\n\ncontinue".into(),
        );
        let r2 = transcript.render(config);
        assert!(!r2.checkpoint_advanced);
        assert!(r2.prompt.starts_with(&r1.prompt));

        // Step 3: newer file_write supersedes call-1 and call-2, but pending = 1 < 3.
        // Mid-prompt bytes must NOT churn between checkpoints.
        transcript.push_tool_success(
            "call-3",
            "file_write",
            &json!({"path": "src/analyzer.rs", "content": write_v3}),
            "Wrote src/analyzer.rs".into(),
            "\n\ncontinue".into(),
        );
        let r3 = transcript.render(config);
        assert!(!r3.checkpoint_advanced);
        assert_eq!(r3.superseded_count, 0);
        assert!(r3.prompt.starts_with(&r2.prompt));
        assert_eq!(
            extract_tool_call_args(&r3.prompt, "call-1", "file_write")["content"],
            write_v1
        );
        assert_eq!(
            extract_tool_call_args(&r3.prompt, "call-2", "file_edit")["new_string"],
            edit_new
        );

        // Step 4: unrelated tool call (pending = 2 < 3) — still 100% byte-identical prefix.
        transcript.push_tool_success(
            "call-4",
            "bash",
            &json!({"command": "cargo check"}),
            "ok".into(),
            "\n\ncontinue".into(),
        );
        let r4 = transcript.render(config);
        assert!(!r4.checkpoint_advanced);
        assert_eq!(r4.superseded_count, 0);
        assert!(r4.prompt.starts_with(&r3.prompt));

        // Step 5: pending = 3 == interval -> checkpoint advances watermark to 3.
        // call-1 (idx 0 < 3) and call-2 (idx 1 < 3) are now pruned; call-3 (idx 2 < 3) is
        // the latest write so it stays verbatim.
        transcript.push_tool_success(
            "call-5",
            "bash",
            &json!({"command": "cargo test"}),
            "ok".into(),
            "\n\ncontinue".into(),
        );
        let r5 = transcript.render(config);
        assert!(r5.checkpoint_advanced);
        assert_eq!(r5.prune_watermark, 3);
        assert_eq!(r5.superseded_count, 2);
        assert_eq!(
            extract_tool_call_args(&r5.prompt, "call-1", "file_write")["content"],
            format!("[pruned {} chars]", write_v1.chars().count())
        );
        let call2_r5 = extract_tool_call_args(&r5.prompt, "call-2", "file_edit");
        assert_eq!(
            call2_r5["old_string"],
            format!("[pruned {} chars]", edit_old.chars().count())
        );
        assert_eq!(
            call2_r5["new_string"],
            format!("[pruned {} chars]", edit_new.chars().count())
        );
        assert_eq!(
            extract_tool_call_args(&r5.prompt, "call-3", "file_write")["content"],
            write_v3
        );

        // Step 6: later file_write on src/analyzer.rs between checkpoints must NOT
        // mutate call-3 yet; prefix stays 100% byte-identical relative to r5.
        transcript.push_tool_success(
            "call-6",
            "file_write",
            &json!({"path": "src/analyzer.rs", "content": write_v4}),
            "Wrote src/analyzer.rs".into(),
            "\n\ncontinue".into(),
        );
        let r6 = transcript.render(config);
        assert!(!r6.checkpoint_advanced);
        assert!(r6.prompt.starts_with(&r5.prompt));
        assert_eq!(
            extract_tool_call_args(&r6.prompt, "call-3", "file_write")["content"],
            write_v3
        );
    }

    #[test]
    fn large_file_write_arguments_trigger_early_checkpoint_via_unpruned_char_delta() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let config = PruneConfig {
            recent_tool_results_to_keep: 1,
            stale_tool_result_max_chars: 200,
            checkpoint_interval: 10,
            checkpoint_max_unpruned_chars: 2_000,
        };

        let huge_payload = "pub const LINE: &str = \"payload\";\n".repeat(80); // 2720 chars
        transcript.push_tool_success(
            "call-write-huge",
            "file_write",
            &json!({"path": "src/big.rs", "content": huge_payload}),
            "Wrote src/big.rs".into(),
            "\n\ncontinue".into(),
        );
        let r1 = transcript.render(config);
        assert!(!r1.checkpoint_advanced);
        assert_eq!(
            extract_tool_call_args(&r1.prompt, "call-write-huge", "file_write")["content"],
            huge_payload
        );

        // Second call moves call-write-huge into the pending zone with > 2_000 unpruned
        // argument chars, triggering an early checkpoint despite checkpoint_interval == 10.
        transcript.push_tool_success(
            "call-small",
            "echo",
            &json!({"message": "ok"}),
            "ok".into(),
            "\n\ncontinue".into(),
        );
        let r2 = transcript.render(config);
        assert!(r2.checkpoint_advanced);
        assert_eq!(r2.prune_watermark, 1);
        assert_eq!(r2.pruned_count, 1);
        assert_eq!(
            extract_tool_call_args(&r2.prompt, "call-write-huge", "file_write")["content"],
            format!("[pruned {} chars]", huge_payload.chars().count())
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
            "File unchanged since tool call call-read-1; reuse the contents already in context or specify a different range (head/tail/offset/limit)."
        );

        // Recording the deduplicated hint must NOT supersede `call-read-1`.
        transcript.push_deduplicated_tool_success(
            "call-read-2",
            "file_read",
            &args,
            FileReadLedger::format_unchanged_hint("call-read-1"),
            "\n\nBased on this result, please continue.".into(),
        );
        let rendered = transcript.render(PruneConfig {
            recent_tool_results_to_keep: 6,
            stale_tool_result_max_chars: 600,
            checkpoint_interval: 1,
            checkpoint_max_unpruned_chars: 0,
        });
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

    fn make_shell_json_output(command: &str, exit_code: i32, stderr_body: &str) -> String {
        json!({
            "command": command,
            "shell": "/bin/sh",
            "stdout": "",
            "stderr": stderr_body,
            "exit_code": exit_code,
            "duration_ms": 250
        })
        .to_string()
    }

    #[test]
    fn failing_shell_output_is_pinned_across_pruning_checkpoints() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let config = PruneConfig {
            recent_tool_results_to_keep: 6,
            stale_tool_result_max_chars: 1_200,
            checkpoint_interval: 1,
            checkpoint_max_unpruned_chars: 0,
        };

        let failing_diag = format!("error[E0308]: mismatched types\n{}", "D".repeat(1_500));
        let failing_shell_output = make_shell_json_output("cargo test", 101, &failing_diag);
        assert!(failing_shell_output.chars().count() > 1_200);

        // Exchange 0: failing shell check.
        transcript.push_tool_success(
            "call-shell-fail",
            "shell",
            &json!({"command": "cargo test"}),
            failing_shell_output.clone(),
            "\n\nBased on this result, please continue.".into(),
        );

        // Follow with 8 file_read / file_edit calls so exchange 0 and exchange 1
        // both fall behind `prune_watermark` (recent_tool_results_to_keep = 6).
        let large_read = "L".repeat(1_500);
        transcript.push_tool_success(
            "call-read-1",
            "file_read",
            &json!({"path": "src/a.rs"}),
            large_read.clone(),
            "\n\nBased on this result, please continue.".into(),
        );
        for step in 2..=8usize {
            let (tool, args, output) = if step % 2 == 0 {
                (
                    "file_edit",
                    json!({"path": format!("src/f{step}.rs"), "old_string": "a", "new_string": "b"}),
                    format!("Edited src/f{step}.rs"),
                )
            } else {
                (
                    "file_read",
                    json!({"path": format!("src/f{step}.rs")}),
                    format!("content-{step}"),
                )
            };
            transcript.push_tool_success(
                format!("call-step-{step}"),
                tool,
                &args,
                output,
                "\n\nBased on this result, please continue.".into(),
            );
        }

        let rendered = transcript.render(config);
        assert!(rendered.checkpoint_advanced);
        assert!(
            rendered.prune_watermark >= 3,
            "expected watermark >= 3, got {}",
            rendered.prune_watermark
        );
        // Exchange 0 (failing shell) survives untouched despite being behind prune_watermark.
        assert!(rendered.prompt.contains(&failing_shell_output));
        assert!(rendered.prompt.contains("error[E0308]: mismatched types"));
        // Exchange 1 (large file_read behind prune_watermark) is still pruned normally.
        assert!(!rendered.prompt.contains(&large_read));
        assert!(
            rendered
                .prompt
                .contains("[pruned tool result: file_read (1500 chars); re-read if needed]")
        );
        assert_eq!(rendered.pruned_count, 1);
    }

    #[test]
    fn newer_passing_or_failing_shell_unpins_previous_failing_shell() {
        let config = PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 1_200,
            checkpoint_interval: 1,
            checkpoint_max_unpruned_chars: 0,
        };

        // Case A: newer passing shell (exit_code = 0) unpins the earlier failing shell.
        let mut transcript_pass = ToolLoopTranscript::new("base".into());
        let fail_1 = make_shell_json_output(
            "cargo clippy",
            101,
            &format!("warning: unused_var\n{}", "W".repeat(1_500)),
        );
        transcript_pass.push_tool_success(
            "call-shell-1",
            "shell",
            &json!({"command": "cargo clippy"}),
            fail_1.clone(),
            "\n\ncontinue".into(),
        );
        for step in 1..=3usize {
            transcript_pass.push_tool_success(
                format!("call-edit-{step}"),
                "file_edit",
                &json!({"path": format!("src/m{step}.rs")}),
                "edited".into(),
                "\n\ncontinue".into(),
            );
        }
        let r_pinned = transcript_pass.render(config);
        assert!(r_pinned.prune_watermark >= 1);
        assert!(r_pinned.prompt.contains(&fail_1));

        // Now a passing shell runs -> next checkpoint prunes the old failing shell.
        let pass_output = make_shell_json_output("cargo clippy", 0, "");
        transcript_pass.push_tool_success(
            "call-shell-pass",
            "shell",
            &json!({"command": "cargo clippy"}),
            pass_output.clone(),
            "\n\ncontinue".into(),
        );
        let r_after_pass = transcript_pass.render(config);
        assert!(!r_after_pass.prompt.contains(&fail_1));
        assert!(r_after_pass.prompt.contains(&format!(
            "[pruned tool result: shell ({} chars); re-read if needed]",
            fail_1.chars().count()
        )));
        assert!(r_after_pass.prompt.contains(&pass_output));

        // Case B: newer failing shell supersedes older failing shell so ONLY the newest is pinned.
        let mut transcript_fail2 = ToolLoopTranscript::new("base".into());
        let fail_old = make_shell_json_output(
            "cargo test",
            101,
            &format!("OLD_FAIL_MARKER\n{}", "O".repeat(1_500)),
        );
        let fail_new = make_shell_json_output(
            "cargo test",
            101,
            &format!("NEW_FAIL_MARKER\n{}", "N".repeat(1_500)),
        );
        transcript_fail2.push_tool_success(
            "call-shell-old",
            "shell",
            &json!({"command": "cargo test"}),
            fail_old.clone(),
            "\n\ncontinue".into(),
        );
        transcript_fail2.push_tool_success(
            "call-shell-new",
            "shell",
            &json!({"command": "cargo test"}),
            fail_new.clone(),
            "\n\ncontinue".into(),
        );
        for step in 1..=3usize {
            transcript_fail2.push_tool_success(
                format!("call-read-{step}"),
                "file_read",
                &json!({"path": format!("src/r{step}.rs")}),
                "small".into(),
                "\n\ncontinue".into(),
            );
        }
        let r_both_old = transcript_fail2.render(config);
        assert!(r_both_old.prune_watermark >= 2);
        assert!(!r_both_old.prompt.contains("OLD_FAIL_MARKER"));
        assert!(r_both_old.prompt.contains(&fail_new));
    }

    #[test]
    fn pinned_failing_shell_preserves_prefix_byte_stability_between_checkpoints() {
        let mut transcript = ToolLoopTranscript::new("base".into());
        let config = PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 1_200,
            checkpoint_interval: 3,
            checkpoint_max_unpruned_chars: 0,
        };

        let failing_shell = make_shell_json_output(
            "cargo test",
            101,
            &format!("FAIL_DIAG_STABLE\n{}", "E".repeat(1_400)),
        );

        // Step 1 (idx 0): failing shell check.
        transcript.push_tool_success(
            "call-1",
            "shell",
            &json!({"command": "cargo test"}),
            failing_shell.clone(),
            "\n\ncontinue".into(),
        );
        let r1 = transcript.render(config);
        assert!(!r1.checkpoint_advanced);

        // Steps 2..4 (idx 1..3): non-shell calls; no checkpoint yet -> byte-identical prefixes.
        let mut prev = r1;
        for step in 2..=4usize {
            transcript.push_tool_success(
                format!("call-{step}"),
                "file_read",
                &json!({"path": format!("src/f{step}.rs")}),
                "R".repeat(1_400),
                "\n\ncontinue".into(),
            );
            let cur = transcript.render(config);
            assert!(!cur.checkpoint_advanced);
            assert!(
                cur.prompt.starts_with(&prev.prompt),
                "step {step} broke prefix stability"
            );
            prev = cur;
        }

        // Step 5 (idx 4): 3 pending exchanges -> checkpoint 1 advances watermark to 3.
        // idx 0 (failing shell) is pinned and stays verbatim; idx 1 & 2 (file_read) are pruned.
        transcript.push_tool_success(
            "call-5",
            "file_edit",
            &json!({"path": "src/fix.rs"}),
            "edited".into(),
            "\n\ncontinue".into(),
        );
        let r5 = transcript.render(config);
        assert!(r5.checkpoint_advanced);
        assert_eq!(r5.prune_watermark, 3);
        assert!(r5.prompt.contains(&failing_shell));
        assert_eq!(r5.pruned_count, 2);

        // Step 6 (idx 5): newer passing shell runs BETWEEN checkpoints (pending = 1 < 3).
        // Pinning must remain frozen until the next checkpoint so prefix stays byte-identical.
        let passing_shell = make_shell_json_output("cargo test", 0, "");
        transcript.push_tool_success(
            "call-6",
            "shell",
            &json!({"command": "cargo test"}),
            passing_shell.clone(),
            "\n\ncontinue".into(),
        );
        let r6 = transcript.render(config);
        assert!(!r6.checkpoint_advanced);
        assert_eq!(r6.prune_watermark, 3);
        assert!(
            r6.prompt.starts_with(&r5.prompt),
            "step 6 broke prefix stability between checkpoints"
        );
        assert!(r6.prompt.contains(&failing_shell));

        // Step 7 (idx 6): still between checkpoints (pending = 2 < 3) -> byte-identical prefix.
        transcript.push_tool_success(
            "call-7",
            "file_read",
            &json!({"path": "src/other.rs"}),
            "ok".into(),
            "\n\ncontinue".into(),
        );
        let r7 = transcript.render(config);
        assert!(!r7.checkpoint_advanced);
        assert!(
            r7.prompt.starts_with(&r6.prompt),
            "step 7 broke prefix stability between checkpoints"
        );

        // Step 8 (idx 7): pending = 3 == interval -> checkpoint 2 advances watermark to 6.
        // The earlier failing shell is now unpinned and truncated cleanly.
        transcript.push_tool_success(
            "call-8",
            "file_read",
            &json!({"path": "src/final.rs"}),
            "done".into(),
            "\n\ncontinue".into(),
        );
        let r8 = transcript.render(config);
        assert!(r8.checkpoint_advanced);
        assert_eq!(r8.prune_watermark, 6);
        assert!(!r8.prompt.contains("FAIL_DIAG_STABLE"));
        assert!(r8.prompt.contains(&format!(
            "[pruned tool result: shell ({} chars); re-read if needed]",
            failing_shell.chars().count()
        )));
    }

    #[test]
    fn extract_shell_exit_code_handles_json_and_plain_text() {
        assert_eq!(
            extract_shell_exit_code(&make_shell_json_output("cargo test", 101, "boom")),
            Some(101)
        );
        assert_eq!(
            extract_shell_exit_code(&make_shell_json_output("cargo test", 0, "")),
            Some(0)
        );
        assert_eq!(
            extract_shell_exit_code("exit_code: 2\nstderr: failed"),
            Some(2)
        );
        assert_eq!(extract_shell_exit_code("stdout ok\nexit_code=1\n"), Some(1));
        assert_eq!(extract_shell_exit_code("PAYLOAD_1_PAYLOAD_1_"), None);
    }

    #[test]
    fn pinned_failing_shell_expires_after_max_age_exchanges() {
        let mut transcript = ToolLoopTranscript::new("base\n".into());
        let config = PruneConfig {
            recent_tool_results_to_keep: 2,
            stale_tool_result_max_chars: 100,
            checkpoint_interval: 3,
            checkpoint_max_unpruned_chars: 0,
        };
        let failing_shell =
            make_shell_json_output("cargo clippy", 101, &"ERR_TTL_CHECK ".repeat(40));

        transcript.push_tool_success(
            "call-0",
            "shell",
            &json!({"command": "cargo clippy"}),
            failing_shell.clone(),
            "\n\ncontinue".into(),
        );

        // Push 6 subsequent file_read exchanges -> checkpoint advances, still <= 12 -> pinned.
        for i in 1..=6 {
            transcript.push_tool_success(
                format!("call-{i}"),
                "file_read",
                &json!({"path": format!("src/f{i}.rs")}),
                "short".into(),
                "\n\ncontinue".into(),
            );
        }
        let mid = transcript.render(config);
        assert!(mid.checkpoint_advanced);
        assert!(
            mid.prompt.contains("ERR_TTL_CHECK"),
            "failing shell output should stay pinned within max age"
        );

        // Push 9 more exchanges (total 15 > PINNED_FAILING_SHELL_MAX_AGE_EXCHANGES = 12).
        // Next checkpoint must release the pin and prune the stale shell output.
        for i in 7..=15 {
            transcript.push_tool_success(
                format!("call-{i}"),
                "file_read",
                &json!({"path": format!("src/f{i}.rs")}),
                "short".into(),
                "\n\ncontinue".into(),
            );
        }
        let expired = transcript.render(config);
        assert!(expired.checkpoint_advanced);
        assert!(
            !expired.prompt.contains("ERR_TTL_CHECK"),
            "failing shell pin must expire after PINNED_FAILING_SHELL_MAX_AGE_EXCHANGES"
        );
        assert!(expired.prompt.contains(&format!(
            "[pruned tool result: shell ({} chars); re-read if needed]",
            failing_shell.chars().count()
        )));
    }
}
