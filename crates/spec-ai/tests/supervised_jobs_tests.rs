//! End-to-end supervision through the packaged binary's guardian and worker
//! entry points, with a scripted parent-side model and temporary storage.
#![cfg(unix)]

use anyhow::Result;
use async_trait::async_trait;
use futures::Stream;
use serde_json::{Value, json};
use spec_ai_core::agent::RunSafetyBudget;
use spec_ai_core::agent::model::{
    GenerationConfig, ModelProvider, ModelResponse, ModelStreamItem, ProviderKind,
    ProviderMetadata, TokenUsage, ToolCall,
};
use spec_ai_core::config::{AgentProfile, AppConfig, ApprovalMode, SafetyConfig};
use spec_ai_core::jobs::{JobRuntime, ParentServices};
use spec_ai_core::persistence::Persistence;
use spec_ai_core::policy::{PolicyEffect, PolicyEngine, PolicyRule};
use spec_ai_core::tools::{ToolExecutionContext, ToolRegistry};
use spec_ai_supervisor::table::AdmissionConfig;
use spec_ai_supervisor::{
    AgentTask, BackendConfig, BudgetAllowance, ENTRY_GUARDIAN, ENTRY_WORKER, JobBackend, JobId,
    JobPayload, JobState, JobSubmission, Owner, ProcessTask,
};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// First call asks for `file_write`; later calls answer.
struct ScriptedProvider {
    calls: AtomicUsize,
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    async fn generate(&self, prompt: &str, _config: &GenerationConfig) -> Result<ModelResponse> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let tool_calls = (n == 0).then(|| {
            vec![ToolCall {
                id: "call-1".into(),
                function_name: "file_write".into(),
                arguments: json!({"path": "out.txt", "content": "from worker"}),
            }]
        });
        Ok(ModelResponse {
            content: if n == 0 {
                String::new()
            } else {
                "worker done".into()
            },
            model: "scripted".into(),
            usage: Some(TokenUsage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                cached_tokens: 0,
            }),
            finish_reason: Some(if n == 0 { "tool_calls" } else { "stop" }.into()),
            tool_calls,
            reasoning: None,
        })
    }
    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("not used")
    }
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "scripted".into(),
            supported_models: vec![],
            supports_streaming: false,
        }
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    work: std::path::PathBuf,
    runtime: Arc<JobRuntime>,
    services: Arc<ParentServices>,
    approvals: Arc<Mutex<Vec<String>>>,
    provider: Arc<ScriptedProvider>,
}

fn harness(mode: ApprovalMode) -> Harness {
    harness_with(mode, false)
}

/// `deny_worker_tools` refuses approvals for tool calls coming from a job.
fn harness_with(mode: ApprovalMode, deny_worker_tools: bool) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("input.txt"), "dirty input").unwrap();
    let persistence = Persistence::new(dir.path().join("parent.duckdb")).unwrap();
    let exe = std::path::PathBuf::from(env!("CARGO_BIN_EXE_spec-ai"));
    let config = BackendConfig {
        guardian_program: exe.clone(),
        guardian_args: vec![ENTRY_GUARDIAN.into()],
        worker_program: exe,
        worker_args: vec![ENTRY_WORKER.into()],
        root: dir.path().join("jobs"),
        admission: AdmissionConfig::default(),
        heartbeat_ms: 500,
    };
    let runtime =
        JobRuntime::with_backend_config(persistence.clone(), work.clone(), config).unwrap();
    let mut app = AppConfig::default();
    app.agents.insert("helper".into(), AgentProfile::default());
    let mut policy = PolicyEngine::new();
    policy.add_rule(PolicyRule {
        agent: "*".into(),
        action: "tool_call".into(),
        resource: "*".into(),
        effect: PolicyEffect::Allow,
    });
    let (tx, mut rx) =
        tokio::sync::mpsc::unbounded_channel::<spec_ai_core::agent::output::ToolApprovalRequest>();
    let approvals = Arc::new(Mutex::new(Vec::new()));
    let seen = approvals.clone();
    tokio::spawn(async move {
        while let Some(request) = rx.recv().await {
            seen.lock().unwrap().push(request.description.clone());
            let from_job = request.description.starts_with("Job job_");
            let _ = request.response.send(!(deny_worker_tools && from_job));
        }
    });
    let provider = Arc::new(ScriptedProvider {
        calls: AtomicUsize::new(0),
        prompts: Mutex::new(Vec::new()),
    });
    let services = Arc::new(ParentServices {
        config: app,
        profile: AgentProfile::default(),
        agent_name: "parent".into(),
        session_id: "session-a".into(),
        provider: provider.clone(),
        persistence,
        effort: RwLock::new(None),
        tools: Arc::new(ToolRegistry::with_builtin_tools(None, None, None, vec![])),
        policy: RwLock::new(Arc::new(policy)),
        approval_override: RwLock::new(Some(mode)),
        approval_sender: RwLock::new(Some(tx)),
        event_sender: RwLock::new(None),
    });
    runtime.bind(services.clone()).unwrap();
    Harness {
        _dir: dir,
        work,
        runtime,
        services,
        approvals,
        provider,
    }
}

fn context(budget: &RunSafetyBudget, key: &str) -> ToolExecutionContext {
    ToolExecutionContext {
        safety: Some(budget.clone()),
        delegation_depth: 0,
        invocation_key: Some(key.into()),
        run_id: Some("run-1".into()),
        ..Default::default()
    }
}

fn agent(tools: &[&str]) -> JobSubmission {
    let mut sub = JobSubmission::new(
        Owner {
            session_id: "ignored".into(),
            run_id: None,
            parent_job: None,
        },
        JobPayload::Agent(AgentTask {
            profile: "helper".into(),
            task: "write out.txt".into(),
            context: vec!["only this context".into()],
            inputs: vec![spec_ai_supervisor::InputSpec {
                path: "input.txt".into(),
                sensitive: false,
            }],
            tools: tools.iter().map(|s| s.to_string()).collect(),
            allow_shell: false,
        }),
    );
    sub.limits.budget = Some(BudgetAllowance {
        model_calls: 4,
        tool_calls: 4,
        total_tokens: 40_000,
        prompt_bytes: 64_000,
    });
    sub.limits.timeout_ms = Some(60_000);
    sub
}

fn job_id(value: &Value) -> JobId {
    JobId::new(value["job"]["id"].as_str().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_agent_worker_runs_through_parent_authority_and_applies_artifact() {
    let h = harness(ApprovalMode::Ask);
    let budget = RunSafetyBudget::new(SafetyConfig::default());
    let started = std::time::Instant::now();
    let out = h
        .runtime
        .submit(
            h.services.clone(),
            agent(&["file_write"]),
            &context(&budget, "k1"),
        )
        .await
        .unwrap();
    let id = job_id(&out);

    // A retry with the same invocation identity returns the same job.
    let again = h
        .runtime
        .submit(
            h.services.clone(),
            agent(&["file_write"]),
            &context(&budget, "k1"),
        )
        .await
        .unwrap();
    assert_eq!(job_id(&again), id);
    assert_eq!(again["existing"], true);

    let (records, done) = h
        .runtime
        .backend
        .wait(
            "session-a",
            std::slice::from_ref(&id),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    eprintln!("agent job finished in {:?}", started.elapsed());
    assert!(done);
    let record = &records[0];
    assert_eq!(record.state, JobState::Succeeded, "{record:?}");
    assert!(record.cleanup_complete);
    let result = record.result.as_ref().unwrap();
    assert_eq!(result.summary.as_deref(), Some("worker done"));
    assert!(result.artifacts.entries.iter().any(|e| e.path == "out.txt"));
    assert_eq!(record.usage.model_calls, 2);
    assert_eq!(record.usage.tool_calls, 1);
    assert_eq!(h.provider.calls.load(Ordering::SeqCst), 2);
    let usage = h.services.persistence.list_usage("session-a").unwrap();
    assert_eq!(
        usage.len(),
        2,
        "parent records once; workers never double count"
    );
    assert!(
        usage
            .iter()
            .all(|r| r.purpose == "delegated" && r.run_id.as_deref() == Some("run-1"))
    );

    // The child wrote only inside its workspace, and the approval named the job.
    assert!(!h.work.join("out.txt").exists());
    assert!(
        h.approvals
            .lock()
            .unwrap()
            .iter()
            .any(|d| d.contains(id.as_str()) && d.contains("file_write"))
    );

    // The reservation was reconciled into actual parent usage.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(budget.stats().model_calls, 2);
    assert_eq!(budget.stats().tool_calls, 1);

    h.runtime
        .apply(&h.services, &id, "out.txt", false)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(h.work.join("out.txt")).unwrap(),
        "from worker"
    );
    h.runtime.backend.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_allow_all_skips_worker_approval_prompts() {
    let h = harness_with(ApprovalMode::AllowAll, true);
    assert_eq!(h.services.config.approval.mode, ApprovalMode::Ask);
    let budget = RunSafetyBudget::new(SafetyConfig::default());
    let out = h
        .runtime
        .submit(
            h.services.clone(),
            agent(&["file_write"]),
            &context(&budget, "allow-all"),
        )
        .await
        .unwrap();
    let id = job_id(&out);
    let (records, done) = h
        .runtime
        .backend
        .wait(
            "session-a",
            std::slice::from_ref(&id),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(done);
    assert_eq!(records[0].state, JobState::Succeeded, "{:?}", records[0]);
    let workspace = h.runtime.backend.paths("session-a", &id).unwrap().workspace;
    assert_eq!(
        std::fs::read_to_string(workspace.join("out.txt")).unwrap(),
        "from worker"
    );
    assert!(h.approvals.lock().unwrap().is_empty());
    h.runtime.backend.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_denied_approval_fails_closed_inside_worker() {
    let h = harness_with(ApprovalMode::Ask, true);
    let budget = RunSafetyBudget::new(SafetyConfig::default());
    let out = h
        .runtime
        .submit(
            h.services.clone(),
            agent(&["file_write"]),
            &context(&budget, "k2"),
        )
        .await
        .unwrap();
    let id = job_id(&out);
    let (records, _) = h
        .runtime
        .backend
        .wait("session-a", &[id], Duration::from_secs(60))
        .await
        .unwrap();
    let record = &records[0];
    assert!(record.is_terminal());
    assert!(
        h.approvals
            .lock()
            .unwrap()
            .iter()
            .any(|d| d.starts_with("Job job_")),
        "the worker's tool call reached the parent approval route"
    );
    let workspace = h
        .runtime
        .backend
        .paths("session-a", &record.id)
        .unwrap()
        .workspace;
    assert!(!workspace.join("out.txt").exists());
    h.runtime.backend.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_scope_budget_and_recursion_are_enforced_at_admission() {
    let h = harness(ApprovalMode::Allow);
    let budget = RunSafetyBudget::new(SafetyConfig::default());
    for tools in [["spawn_agent"], ["delegate_task"], ["bash"]] {
        let err = h
            .runtime
            .submit(
                h.services.clone(),
                agent(&tools),
                &context(&budget, tools[0]),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("authority") || err.to_string().contains("shell"));
    }
    let mut nested = context(&budget, "nested");
    nested.delegation_depth = 1;
    assert!(
        h.runtime
            .submit(h.services.clone(), agent(&[]), &nested)
            .await
            .is_err()
    );
    let mut greedy = agent(&[]);
    greedy.limits.budget = Some(BudgetAllowance {
        model_calls: 100,
        tool_calls: 1,
        total_tokens: 1,
        prompt_bytes: 1,
    });
    let err = h
        .runtime
        .submit(h.services.clone(), greedy, &context(&budget, "greedy"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("max_model_calls_per_run"), "{err}");
    assert!(h.runtime.backend.list("session-a").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_background_command_output_and_cancel() {
    let h = harness(ApprovalMode::Allow);
    let budget = RunSafetyBudget::new(SafetyConfig::default());
    let process = |program: &str| {
        JobSubmission::new(
            Owner {
                session_id: "ignored".into(),
                run_id: None,
                parent_job: None,
            },
            JobPayload::Process(ProcessTask {
                program: program.into(),
                args: vec![],
                shell: true,
                cwd: None,
                env: Default::default(),
            }),
        )
    };
    let quick = job_id(
        &h.runtime
            .submit(
                h.services.clone(),
                process("echo hello"),
                &context(&budget, "p1"),
            )
            .await
            .unwrap(),
    );
    let slow = job_id(
        &h.runtime
            .submit(
                h.services.clone(),
                process("sleep 30"),
                &context(&budget, "p2"),
            )
            .await
            .unwrap(),
    );
    let (records, _) = h
        .runtime
        .backend
        .wait(
            "session-a",
            std::slice::from_ref(&quick),
            Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert_eq!(records[0].state, JobState::Succeeded);
    let page = h
        .runtime
        .backend
        .read_output("session-a", &quick, None, 4096)
        .unwrap();
    assert!(page.stdout.contains("hello"));
    // Another session cannot see or cancel these jobs.
    assert!(h.runtime.backend.get("session-b", &slow).is_err());
    let cancelled = h
        .runtime
        .backend
        .cancel(
            "session-a",
            &slow,
            spec_ai_supervisor::ReasonCode::CancelRequested,
        )
        .await
        .unwrap();
    assert!(!cancelled.already_terminal);
    let (records, done) = h
        .runtime
        .backend
        .wait("session-a", &[slow], Duration::from_secs(20))
        .await
        .unwrap();
    assert!(done);
    assert_eq!(records[0].state, JobState::Cancelled);
    assert!(records[0].cleanup_complete);
    h.runtime.backend.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_job_failures_reach_the_parent_once() {
    let h = harness(ApprovalMode::AllowAll);
    let budget = RunSafetyBudget::new(SafetyConfig::default());

    // A launch failure is the tool's own failure, not a handle that looks alive.
    let launch = h
        .services
        .tools
        .execute_with_context(
            "jobs",
            json!({"action": "start_process", "program": "definitely-not-a-program", "env": {"PATH": "$HOME/.bun/bin:$PATH"}}),
            context(&budget, "launch"),
        )
        .await
        .unwrap();
    assert!(!launch.success, "{launch:?}");
    let error = launch.error.unwrap();
    assert!(error.contains("job did not start"), "{error}");
    assert!(error.contains("launch_failed"), "{error}");
    assert!(error.contains("definitely-not-a-program"), "{error}");
    assert!(error.contains("not expanded"), "{error}");
    assert!(h.runtime.take_unreported_failures("session-a").is_empty());

    let mut parent = spec_ai_core::agent::AgentCore::new(
        AgentProfile {
            enable_graph: false,
            ..Default::default()
        },
        h.provider.clone(),
        None,
        Persistence::new(h._dir.path().join("agent.duckdb")).unwrap(),
        "session-a".into(),
        Some("parent".into()),
        h.services.tools.clone(),
        h.services.policy.read().unwrap().clone(),
        false,
        vec![],
    );
    parent
        .configure_jobs(h.services.config.clone(), h.runtime.clone())
        .unwrap();
    h.provider.calls.store(1, Ordering::SeqCst);

    // A failure after launch is reported later, exactly once, with stderr.
    let started = h
        .services
        .tools
        .execute_with_context(
            "jobs",
            json!({"action": "start_process", "program": "/bin/sh", "args": ["-c", "sleep 0.5; i=0; while [ $i -lt 600 ]; do echo noise >&2; i=$((i+1)); done; echo boom >&2; exit 3"]}),
            context(&budget, "late"),
        )
        .await
        .unwrap();
    assert!(started.success, "{started:?}");
    let id = job_id(&serde_json::from_str(&started.output).unwrap());
    let (records, done) = h
        .runtime
        .backend
        .wait(
            "session-a",
            std::slice::from_ref(&id),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert!(done && records[0].state == JobState::Failed, "{records:?}");
    assert!(h.runtime.has_unreported_failures("session-a"));
    parent.run_step("Continue the task").await.unwrap();
    parent.run_step("Continue again").await.unwrap();
    let prompts = h.provider.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].contains("JOB_FAILURE:"), "{}", prompts[0]);
    assert!(prompts[0].contains("exit code 3"), "{}", prompts[0]);
    assert!(prompts[0].contains("boom"), "{}", prompts[0]);
    assert!(!prompts[1].contains("JOB_FAILURE:"), "{}", prompts[1]);
    assert!(h.runtime.take_unreported_failures("session-a").is_empty());
    assert!(!h.runtime.has_unreported_failures("session-a"));
    h.runtime.backend.shutdown(Duration::from_secs(5)).await;
}
