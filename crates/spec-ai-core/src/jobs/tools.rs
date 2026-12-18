use super::{JobRuntime, ParentServices, is_reportable_failure};
use crate::tools::{Tool, ToolExecutionContext, ToolResult};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{Value, json};
use spec_ai_supervisor::{
    AgentTask, Dependency, JobBackend, JobId, JobLimits, JobPayload, JobState, JobSubmission,
    Owner, ProcessTask, ReasonCode,
};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// Parent-only job tools. No entry in this list is installed in workers.
pub const JOB_TOOLS: [&str; 9] = [
    "spawn_agent",
    "start_process",
    "list_jobs",
    "get_job",
    "read_job_output",
    "wait_job",
    "cancel_job",
    "submit_job_graph",
    "apply_job_artifact",
];

/// Job tool definitions are registered before provider function schemas are
/// built; the CLI then binds them to its single parent runtime.
pub struct JobTool {
    name: &'static str,
    runtime: Weak<JobRuntime>,
    services: Weak<ParentServices>,
}

impl JobTool {
    pub fn unbound(name: &'static str) -> Self {
        Self {
            name,
            runtime: Weak::new(),
            services: Weak::new(),
        }
    }
    pub fn bound(
        name: &'static str,
        runtime: Arc<JobRuntime>,
        services: Arc<ParentServices>,
    ) -> Self {
        Self {
            name,
            runtime: Arc::downgrade(&runtime),
            services: Arc::downgrade(&services),
        }
    }

    async fn invoke(&self, args: Value, context: ToolExecutionContext) -> Result<Value> {
        let runtime = self
            .runtime
            .upgrade()
            .context("job supervision is not configured")?;
        let services = self
            .services
            .upgrade()
            .context("parent authority has ended")?;
        let session = &services.session_id;
        let id = || -> Result<JobId> {
            Ok(JobId::new(
                args["job_id"].as_str().context("missing job_id")?,
            ))
        };
        match self.name {
            "spawn_agent" | "start_process" => {
                let payload = if self.name == "spawn_agent" {
                    JobPayload::Agent(serde_json::from_value::<AgentTask>(args.clone())?)
                } else {
                    JobPayload::Process(serde_json::from_value::<ProcessTask>(args.clone())?)
                };
                let mut sub = JobSubmission::new(
                    Owner {
                        session_id: session.clone(),
                        run_id: None,
                        parent_job: None,
                    },
                    payload,
                );
                sub.invocation_key = args["invocation_key"].as_str().map(str::to_string);
                sub.label = args["label"].as_str().map(str::to_string);
                sub.required = args["required"].as_bool().unwrap_or(true);
                sub.limits = args
                    .get("limits")
                    .map(|v| serde_json::from_value::<JobLimits>(v.clone()))
                    .transpose()?
                    .unwrap_or_default();
                if let Some(timeout) = args["timeout_ms"].as_u64() {
                    sub.limits.timeout_ms = Some(timeout);
                }
                sub.depends_on = args
                    .get("depends_on")
                    .map(|v| serde_json::from_value::<Vec<Dependency>>(v.clone()))
                    .transpose()?
                    .unwrap_or_default();
                let has_dependencies = !sub.depends_on.is_empty();
                let submitted = runtime.submit(services.clone(), sub, &context).await?;
                if has_dependencies {
                    return Ok(submitted);
                }
                settle_launch(&runtime, session, submitted).await
            },
            "submit_job_graph" => {
                runtime
                    .submit_graph(services, serde_json::from_value(args)?, &context)
                    .await
            },
            "list_jobs" => Ok(serde_json::to_value(runtime.backend.list(session))?),
            "get_job" => Ok(serde_json::to_value(runtime.backend.get(session, &id()?)?)?),
            "read_job_output" => Ok(serde_json::to_value(
                runtime.backend.read_output(
                    session,
                    &id()?,
                    args["cursor"].as_str(),
                    args["max_bytes"]
                        .as_u64()
                        .unwrap_or(16_384)
                        .clamp(16, 65_536) as usize,
                )?,
            )?),
            "wait_job" => {
                let ids = args
                    .get("job_ids")
                    .map(|v| serde_json::from_value::<Vec<JobId>>(v.clone()))
                    .transpose()?
                    .unwrap_or_default();
                let ids = if args["job_id"].is_string() {
                    vec![id()?]
                } else {
                    ids
                };
                let (jobs, complete) = runtime
                    .backend
                    .wait(
                        session,
                        &ids,
                        Duration::from_millis(
                            args["timeout_ms"].as_u64().unwrap_or(30_000).min(3_600_000),
                        ),
                    )
                    .await?;
                Ok(json!({"jobs":jobs,"complete":complete}))
            },
            "cancel_job" => {
                let out = runtime
                    .backend
                    .cancel(session, &id()?, ReasonCode::CancelRequested)
                    .await?;
                Ok(json!({"job":out.record,"already_terminal":out.already_terminal}))
            },
            "apply_job_artifact" => {
                runtime
                    .apply(
                        &services,
                        &id()?,
                        args["path"].as_str().context("missing artifact path")?,
                        args["force"].as_bool().unwrap_or(false),
                    )
                    .await
            },
            _ => unreachable!(),
        }
    }
}

/// How long a new job may take to leave `queued`/`starting` before the tool returns anyway.
const LAUNCH_SETTLE: Duration = Duration::from_secs(2);

/// Waits briefly for a just-submitted job to launch so that launch failures
/// (missing program, bad cwd) come back as the tool's own failure instead of
/// a handle the model would assume is running.
async fn settle_launch(runtime: &JobRuntime, session: &str, submitted: Value) -> Result<Value> {
    let Some(id) = submitted["job"]["id"].as_str().map(JobId::new) else {
        return Ok(submitted);
    };
    let deadline = tokio::time::Instant::now() + LAUNCH_SETTLE;
    let mut record = runtime.backend.get(session, &id)?;
    while matches!(record.state, JobState::Queued | JobState::Starting)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
        record = runtime.backend.get(session, &id)?;
    }
    if is_reportable_failure(record.state) {
        runtime.mark_failure_reported(&id);
        anyhow::bail!(
            "job did not start\n{}",
            runtime.describe_failures(session, std::slice::from_ref(&record))
        );
    }
    let mut submitted = submitted;
    submitted["job"] = serde_json::to_value(record)?;
    Ok(submitted)
}
#[async_trait]
impl Tool for JobTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        match self.name {
            "spawn_agent" => {
                "Start a supervised LLM worker using an explicit profile, task, context, input manifest and narrowed tools. Return immediately; no automatic artifact application."
            },
            "start_process" => {
                "Start a supervised background command. Shell syntax requires shell=true. Return a job handle immediately."
            },
            "list_jobs" => "List this session's supervised jobs and dependency states.",
            "get_job" => "Get a job's state, activity, usage, result and artifacts.",
            "read_job_output" => {
                "Read bounded stdout/stderr pages, with an opaque cursor and truncation markers."
            },
            "wait_job" => "Wait for jobs to finish. A waiting timeout does not cancel jobs.",
            "cancel_job" => "Request cancellation and process-group cleanup, idempotently.",
            "submit_job_graph" => {
                "Atomically submit a dependency network. Each node has key, submission (payload tagged kind=agent/process, limits, owner), and after edges {key,condition}. Owners are assigned by the parent. Unknown keys and cycles reject the whole graph."
            },
            "apply_job_artifact" => {
                "Apply one manifested artifact through parent approval and destination digest checks. force requires a fresh human decision."
            },
            _ => "",
        }
    }
    fn parameters(&self) -> Value {
        let mut properties = json!({
            "job_id":{"type":"string"},"job_ids":{"type":"array","items":{"type":"string"}},
            "timeout_ms":{"type":"integer","minimum":0},"label":{"type":"string"},"required":{"type":"boolean"},
            "limits":{"type":"object","description":"timeout_ms, output_limit_bytes, cancel_grace_ms, budget {model_calls,tool_calls,total_tokens,prompt_bytes}"},
            "depends_on":{"type":"array","items":{"type":"object","properties":{"job_id":{"type":"string"},"condition":{"type":"string","enum":["succeeded","completed"]}},"required":["job_id"]}},
            "cursor":{"type":"string"},"max_bytes":{"type":"integer"},"force":{"type":"boolean"},"path":{"type":"string"}
        });
        let required = match self.name {
            "spawn_agent" => {
                properties["profile"] = json!({"type":"string"});
                properties["task"] = json!({"type":"string"});
                properties["context"] = json!({"type":"array","items":{"type":"string"}});
                properties["inputs"] = json!({"type":"array","items":{"type":"object","properties":{"path":{"type":"string"},"sensitive":{"type":"boolean"}},"required":["path"]}});
                properties["tools"] = json!({"type":"array","items":{"type":"string"}});
                properties["allow_shell"] = json!({"type":"boolean"});
                vec!["profile", "task"]
            },
            "start_process" => {
                properties["program"] = json!({"type":"string"});
                properties["args"] = json!({"type":"array","items":{"type":"string"}});
                properties["shell"] = json!({"type":"boolean"});
                properties["cwd"] = json!({"type":"string"});
                properties["env"] =
                    json!({"type":"object","additionalProperties":{"type":"string"}});
                vec!["program"]
            },
            "submit_job_graph" => {
                properties = json!({"nodes":{"type":"array","items":{"type":"object","properties":{"key":{"type":"string"},"submission":{"type":"object"},"after":{"type":"array","items":{"type":"object","properties":{"key":{"type":"string"},"condition":{"type":"string","enum":["succeeded","completed"]}},"required":["key"]}}},"required":["key","submission"]}}});
                vec!["nodes"]
            },
            "apply_job_artifact" => vec!["job_id", "path"],
            "get_job" | "read_job_output" | "cancel_job" => vec!["job_id"],
            _ => vec![],
        };
        json!({"type":"object","properties":properties,"required":required})
    }
    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, Default::default()).await
    }
    async fn execute_with_context(
        &self,
        args: Value,
        context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        match self.invoke(args, context).await {
            Ok(value) => Ok(ToolResult::success(serde_json::to_string(&value)?)),
            Err(e) => Ok(ToolResult::failure(e.to_string())),
        }
    }
}

/// Supported actions for the categorical [`JobsTool`].
pub const JOBS_ACTIONS: [&str; 9] = [
    "list",
    "get",
    "output",
    "wait",
    "cancel",
    "start_process",
    "spawn_agent",
    "submit_graph",
    "apply_artifact",
];

/// Categorical tool grouping all supervised job operations behind an `action` discriminator.
pub struct JobsTool {
    runtime: Weak<JobRuntime>,
    services: Weak<ParentServices>,
}

impl JobsTool {
    pub fn unbound() -> Self {
        Self {
            runtime: Weak::new(),
            services: Weak::new(),
        }
    }

    pub fn bound(runtime: Arc<JobRuntime>, services: Arc<ParentServices>) -> Self {
        Self {
            runtime: Arc::downgrade(&runtime),
            services: Arc::downgrade(&services),
        }
    }

    /// Map a categorical `action` value (or legacy job tool name) to its underlying `JobTool` name.
    pub fn resolve_action(action: &str) -> Option<&'static str> {
        match action {
            "list" | "list_jobs" => Some("list_jobs"),
            "get" | "status" | "get_job" => Some("get_job"),
            "output" | "read_output" | "read_job_output" => Some("read_job_output"),
            "wait" | "wait_job" => Some("wait_job"),
            "cancel" | "cancel_job" => Some("cancel_job"),
            "start_process" => Some("start_process"),
            "spawn_agent" => Some("spawn_agent"),
            "submit_graph" | "submit_job_graph" => Some("submit_job_graph"),
            "apply_artifact" | "apply_job_artifact" => Some("apply_job_artifact"),
            _ => None,
        }
    }
}

#[async_trait]
impl Tool for JobsTool {
    fn name(&self) -> &str {
        "jobs"
    }

    fn description(&self) -> &str {
        "Manage supervised background processes and worker agents. Pass action: list, get, output, wait, cancel, start_process, spawn_agent, submit_graph, or apply_artifact."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": JOBS_ACTIONS,
                    "description": "Job operation to execute"
                },
                "job_id": { "type": "string" },
                "job_ids": { "type": "array", "items": { "type": "string" } },
                "timeout_ms": { "type": "integer", "minimum": 0 },
                "label": { "type": "string" },
                "required": { "type": "boolean" },
                "limits": { "type": "object" },
                "depends_on": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "job_id": { "type": "string" },
                            "condition": { "type": "string", "enum": ["succeeded", "completed"] }
                        },
                        "required": ["job_id"]
                    }
                },
                "cursor": { "type": "string" },
                "max_bytes": { "type": "integer" },
                "force": { "type": "boolean" },
                "path": { "type": "string" },
                "profile": { "type": "string" },
                "task": { "type": "string" },
                "context": { "type": "array", "items": { "type": "string" } },
                "inputs": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "sensitive": { "type": "boolean" }
                        },
                        "required": ["path"]
                    }
                },
                "tools": { "type": "array", "items": { "type": "string" } },
                "allow_shell": { "type": "boolean" },
                "program": { "type": "string" },
                "args": { "type": "array", "items": { "type": "string" } },
                "shell": { "type": "boolean" },
                "cwd": { "type": "string" },
                "env": { "type": "object", "additionalProperties": { "type": "string" } },
                "nodes": { "type": "array", "items": { "type": "object" } }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, Default::default()).await
    }

    async fn execute_with_context(
        &self,
        args: Value,
        context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        let Some(action) = args.get("action").and_then(Value::as_str) else {
            return Ok(ToolResult::failure(format!(
                "jobs requires an 'action' string parameter (one of: {})",
                JOBS_ACTIONS.join(", ")
            )));
        };
        let Some(canonical) = Self::resolve_action(action) else {
            return Ok(ToolResult::failure(format!(
                "Unknown jobs action '{action}'. Expected one of: {}",
                JOBS_ACTIONS.join(", ")
            )));
        };
        let delegate = JobTool {
            name: canonical,
            runtime: self.runtime.clone(),
            services: self.services.clone(),
        };
        delegate.execute_with_context(args, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_action_maps_short_and_legacy_names() {
        assert_eq!(JobsTool::resolve_action("list"), Some("list_jobs"));
        assert_eq!(JobsTool::resolve_action("list_jobs"), Some("list_jobs"));
        assert_eq!(JobsTool::resolve_action("get"), Some("get_job"));
        assert_eq!(JobsTool::resolve_action("status"), Some("get_job"));
        assert_eq!(JobsTool::resolve_action("output"), Some("read_job_output"));
        assert_eq!(JobsTool::resolve_action("wait"), Some("wait_job"));
        assert_eq!(JobsTool::resolve_action("cancel"), Some("cancel_job"));
        assert_eq!(
            JobsTool::resolve_action("start_process"),
            Some("start_process")
        );
        assert_eq!(JobsTool::resolve_action("spawn_agent"), Some("spawn_agent"));
        assert_eq!(
            JobsTool::resolve_action("submit_graph"),
            Some("submit_job_graph")
        );
        assert_eq!(
            JobsTool::resolve_action("apply_artifact"),
            Some("apply_job_artifact")
        );
        assert_eq!(JobsTool::resolve_action("bogus"), None);
    }

    #[tokio::test]
    async fn jobs_tool_rejects_missing_and_invalid_actions() {
        let tool = JobsTool::unbound();

        let missing = tool.execute(json!({})).await.unwrap();
        assert!(!missing.success);
        assert!(missing.error.unwrap().contains("requires an 'action'"));

        let invalid = tool.execute(json!({"action": "reboot"})).await.unwrap();
        assert!(!invalid.success);
        assert!(
            invalid
                .error
                .unwrap()
                .contains("Unknown jobs action 'reboot'")
        );
    }

    #[tokio::test]
    async fn jobs_tool_dispatches_valid_action_to_underlying_job_tool() {
        let tool = JobsTool::unbound();
        let res = tool.execute(json!({"action": "list"})).await.unwrap();
        assert!(!res.success);
        assert!(
            res.error
                .as_deref()
                .unwrap_or("")
                .contains("job supervision is not configured")
        );
    }
}
