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
