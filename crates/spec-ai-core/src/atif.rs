//! Native ATIF-v1.6 (Agent Trajectory Interchange Format) trajectory writer.
//!
//! Writes incremental, atomically-replaced `trajectory.json` files compatible
//! with Harbor and `harness-hub/harness-leaderboard` (`atif-scan`).

use crate::agent::RunEvent;
use crate::agent::model::parse_thinking_tokens;
use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const ATIF_SCHEMA_VERSION: &str = "ATIF-v1.6";

#[derive(Debug, Clone, Serialize)]
pub struct AtifAgent {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtifToolCall {
    pub tool_call_id: String,
    pub function_name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtifObservationResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtifObservation {
    pub results: Vec<AtifObservationResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtifStep {
    pub step_id: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<AtifToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<AtifObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtifFinalMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cached_tokens: Option<u64>,
    pub total_steps: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct AtifTrajectory {
    pub schema_version: String,
    pub session_id: String,
    pub agent: AtifAgent,
    pub steps: Vec<AtifStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_metrics: Option<AtifFinalMetrics>,
}

/// Incrementally records [`RunEvent`]s and atomically flushes an ATIF-v1.6
/// `trajectory.json` file so partial trajectories survive timeouts or signals.
#[derive(Debug)]
pub struct AtifRecorder {
    path: PathBuf,
    trajectory: AtifTrajectory,
    next_call_seq: usize,
    /// Pending `(tool_name, tool_call_id, step_index)` for matching `ToolResult`s.
    pending_calls: VecDeque<(String, String, usize)>,
    /// Index of the currently active `agent` step in `trajectory.steps`.
    current_agent_step: Option<usize>,
}

impl AtifRecorder {
    pub fn new(
        path: impl Into<PathBuf>,
        session_id: impl Into<String>,
        agent_version: impl Into<String>,
        model_name: Option<String>,
    ) -> Self {
        Self {
            path: path.into(),
            trajectory: AtifTrajectory {
                schema_version: ATIF_SCHEMA_VERSION.to_string(),
                session_id: session_id.into(),
                agent: AtifAgent {
                    name: "spec-ai".to_string(),
                    version: agent_version.into(),
                    model_name,
                },
                steps: Vec::new(),
                final_metrics: None,
            },
            next_call_seq: 1,
            pending_calls: VecDeque::new(),
            current_agent_step: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn trajectory(&self) -> &AtifTrajectory {
        &self.trajectory
    }

    fn now_iso() -> String {
        Utc::now().to_rfc3339()
    }

    fn start_agent_step(&mut self) -> usize {
        let step_id = self.trajectory.steps.len() + 1;
        let idx = self.trajectory.steps.len();
        self.trajectory.steps.push(AtifStep {
            step_id,
            timestamp: Some(Self::now_iso()),
            source: "agent".to_string(),
            model_name: self.trajectory.agent.model_name.clone(),
            message: String::new(),
            reasoning_content: None,
            tool_calls: None,
            observation: None,
            extra: None,
        });
        self.current_agent_step = Some(idx);
        idx
    }

    fn ensure_agent_step(&mut self) -> usize {
        match self.current_agent_step {
            Some(idx) => idx,
            None => self.start_agent_step(),
        }
    }

    fn normalize_arguments(arguments: &Value) -> Value {
        if arguments.is_object() {
            arguments.clone()
        } else {
            json!({ "value": arguments })
        }
    }

    /// Record a [`RunEvent`] and flush `trajectory.json` on structural boundaries.
    pub fn record_event(&mut self, event: &RunEvent) -> Result<()> {
        let mut should_flush = false;
        match event {
            RunEvent::RunStarted { instruction, .. } => {
                let step_id = self.trajectory.steps.len() + 1;
                self.trajectory.steps.push(AtifStep {
                    step_id,
                    timestamp: Some(Self::now_iso()),
                    source: "user".to_string(),
                    model_name: None,
                    message: instruction.clone(),
                    reasoning_content: None,
                    tool_calls: None,
                    observation: None,
                    extra: None,
                });
                self.current_agent_step = None;
                should_flush = true;
            },
            RunEvent::MessageStarted { .. } => {
                self.start_agent_step();
            },
            RunEvent::MessageDelta { content, .. } => {
                let idx = self.ensure_agent_step();
                self.trajectory.steps[idx].message.push_str(content);
            },
            RunEvent::ToolCall {
                tool_name,
                arguments,
                ..
            } => {
                let idx = match self.current_agent_step {
                    Some(i) if self.trajectory.steps[i].observation.is_none() => i,
                    _ => self.start_agent_step(),
                };
                let call_id = format!("call_{}", self.next_call_seq);
                self.next_call_seq += 1;
                let call = AtifToolCall {
                    tool_call_id: call_id.clone(),
                    function_name: tool_name.clone(),
                    arguments: Self::normalize_arguments(arguments),
                };
                self.trajectory.steps[idx]
                    .tool_calls
                    .get_or_insert_with(Vec::new)
                    .push(call);
                self.pending_calls
                    .push_back((tool_name.clone(), call_id, idx));
                should_flush = true;
            },
            RunEvent::ToolResult {
                tool_name,
                success,
                output,
                error,
                ..
            } => {
                let matched = self
                    .pending_calls
                    .iter()
                    .position(|(name, _, _)| name == tool_name)
                    .and_then(|pos| self.pending_calls.remove(pos));
                let (source_call_id, step_idx) = match matched {
                    Some((_, call_id, idx)) => (Some(call_id), idx),
                    None => (None, self.ensure_agent_step()),
                };
                let content = match (output.as_deref(), error.as_deref()) {
                    (Some(out), Some(err)) if !out.is_empty() && !err.is_empty() => {
                        Some(format!("{out}\nerror: {err}"))
                    },
                    (Some(out), _) if !out.is_empty() => Some(out.to_string()),
                    (_, Some(err)) => Some(err.to_string()),
                    (Some(_), None) => Some(String::new()),
                    (None, None) => None,
                };
                let extra = if !success {
                    let mut map = Map::new();
                    map.insert("is_error".to_string(), Value::Bool(true));
                    if let Some(err) = error {
                        map.insert("error".to_string(), Value::String(err.clone()));
                    }
                    Some(map)
                } else {
                    None
                };
                let obs = self.trajectory.steps[step_idx]
                    .observation
                    .get_or_insert_with(|| AtifObservation {
                        results: Vec::new(),
                    });
                obs.results.push(AtifObservationResult {
                    source_call_id,
                    content,
                    extra,
                });
                should_flush = true;
            },
            RunEvent::MessageFinal {
                content,
                finish_reason,
                ..
            } => {
                let idx = self.ensure_agent_step();
                let (thinking, clean) = parse_thinking_tokens(content);
                self.trajectory.steps[idx].message = clean;
                if let Some(reasoning) = thinking.filter(|s| !s.is_empty()) {
                    self.trajectory.steps[idx].reasoning_content = Some(reasoning);
                }
                if let Some(reason) = finish_reason {
                    self.trajectory.steps[idx]
                        .extra
                        .get_or_insert_with(Map::new)
                        .insert("stop_reason".to_string(), Value::String(reason.clone()));
                }
                self.current_agent_step = None;
                should_flush = true;
            },
            RunEvent::Error { message, .. } => {
                let step_id = self.trajectory.steps.len() + 1;
                let mut extra = Map::new();
                extra.insert("error".to_string(), Value::Bool(true));
                self.trajectory.steps.push(AtifStep {
                    step_id,
                    timestamp: Some(Self::now_iso()),
                    source: "system".to_string(),
                    model_name: None,
                    message: message.clone(),
                    reasoning_content: None,
                    tool_calls: None,
                    observation: None,
                    extra: Some(extra),
                });
                self.current_agent_step = None;
                should_flush = true;
            },
            RunEvent::RunCompleted { .. } => {
                self.current_agent_step = None;
                should_flush = true;
            },
            RunEvent::ToolOutput { .. }
            | RunEvent::ApprovalRequested { .. }
            | RunEvent::ApprovalDecision { .. } => {},
        }

        if should_flush {
            self.update_final_metrics(None, None, None);
            self.flush()?;
        }
        Ok(())
    }

    fn update_final_metrics(
        &mut self,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        cached_tokens: Option<u64>,
    ) {
        self.trajectory.final_metrics = Some(AtifFinalMetrics {
            total_prompt_tokens: prompt_tokens.filter(|&n| n > 0),
            total_completion_tokens: completion_tokens.filter(|&n| n > 0),
            total_cached_tokens: cached_tokens.filter(|&n| n > 0),
            total_steps: self.trajectory.steps.len(),
        });
    }

    /// Populate final token totals and write the completed `trajectory.json` atomically.
    pub fn finalize_with_usage(
        &mut self,
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
    ) -> Result<()> {
        self.update_final_metrics(
            Some(prompt_tokens),
            Some(completion_tokens),
            Some(cached_tokens),
        );
        self.flush()
    }

    /// Atomically serialize and persist `trajectory.json` via temp file + rename.
    pub fn flush(&self) -> Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating ATIF directory {}", parent.display()))?;
        let payload = serde_json::to_vec_pretty(&self.trajectory)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("creating temp ATIF file in {}", parent.display()))?;
        temp.write_all(&payload)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)
            .map_err(|e| e.error)
            .with_context(|| format!("persisting ATIF trajectory to {}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_atif_v1_6_steps_tool_calls_and_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trajectory.json");
        let mut rec = AtifRecorder::new(
            &path,
            "sess-42",
            "1.6.0",
            Some("deepseek-ai/DeepSeek-V4.1-Flash:prov".to_string()),
        );

        rec.record_event(&RunEvent::RunStarted {
            run_id: "run-1".into(),
            instruction: "Fix the failing test".into(),
        })
        .unwrap();
        rec.record_event(&RunEvent::MessageStarted {
            run_id: "run-1".into(),
        })
        .unwrap();
        rec.record_event(&RunEvent::ToolCall {
            run_id: "run-1".into(),
            tool_name: "shell".into(),
            arguments: json!({"command": "cargo test"}),
        })
        .unwrap();
        rec.record_event(&RunEvent::ToolResult {
            run_id: "run-1".into(),
            tool_name: "shell".into(),
            success: true,
            output: Some("test result: ok.".into()),
            error: None,
        })
        .unwrap();
        rec.record_event(&RunEvent::MessageStarted {
            run_id: "run-1".into(),
        })
        .unwrap();
        rec.record_event(&RunEvent::MessageFinal {
            run_id: "run-1".into(),
            content: "<think>All tests pass.</think>Done!".into(),
            finish_reason: Some("stop".into()),
        })
        .unwrap();
        rec.finalize_with_usage(1200, 350, 400).unwrap();

        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["schema_version"], "ATIF-v1.6");
        assert_eq!(raw["session_id"], "sess-42");
        assert_eq!(raw["agent"]["name"], "spec-ai");
        assert_eq!(raw["agent"]["version"], "1.6.0");
        assert_eq!(
            raw["agent"]["model_name"],
            "deepseek-ai/DeepSeek-V4.1-Flash:prov"
        );

        let steps = raw["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0]["step_id"], 1);
        assert_eq!(steps[0]["source"], "user");
        assert_eq!(steps[0]["message"], "Fix the failing test");

        assert_eq!(steps[1]["step_id"], 2);
        assert_eq!(steps[1]["source"], "agent");
        assert_eq!(steps[1]["tool_calls"][0]["tool_call_id"], "call_1");
        assert_eq!(steps[1]["tool_calls"][0]["function_name"], "shell");
        assert_eq!(
            steps[1]["observation"]["results"][0]["source_call_id"],
            "call_1"
        );
        assert_eq!(
            steps[1]["observation"]["results"][0]["content"],
            "test result: ok."
        );

        assert_eq!(steps[2]["step_id"], 3);
        assert_eq!(steps[2]["source"], "agent");
        assert_eq!(steps[2]["message"], "Done!");
        assert_eq!(steps[2]["reasoning_content"], "All tests pass.");
        assert_eq!(steps[2]["extra"]["stop_reason"], "stop");

        assert_eq!(raw["final_metrics"]["total_prompt_tokens"], 1200);
        assert_eq!(raw["final_metrics"]["total_completion_tokens"], 350);
        assert_eq!(raw["final_metrics"]["total_cached_tokens"], 400);
        assert_eq!(raw["final_metrics"]["total_steps"], 3);
    }
}
