//! Acceptance tests for the standing-goal controller, driven by a scripted
//! provider that returns real tool calls so evidence comes from actual tool
//! results rather than from what the model says.

use super::*;
use crate::agent::model::{
    GenerationConfig, ModelProvider, ModelResponse, ModelStreamItem, ProviderKind,
    ProviderMetadata, TokenUsage, ToolCall,
};
use futures::Stream;
use serde_json::json;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use tokio::sync::Semaphore;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verify {
    /// Run a tool, then report VERDICT: VERIFIED.
    Evidence,
    /// Report VERDICT: VERIFIED without running anything.
    ClaimOnly,
    /// The first verification runs a tool and fails; later ones pass.
    FailOnce,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Plan,
    Work,
    Verify,
}

struct Scripted {
    verify: Verify,
    steps: usize,
    tokens: u32,
    tool: &'static str,
    /// When set, every work turn waits for a permit before answering, which
    /// keeps a turn in flight for as long as a test needs.
    hold: Option<Arc<Semaphore>>,
    calls: AtomicUsize,
    work_calls: AtomicUsize,
    verify_turns: AtomicUsize,
    pending: Mutex<Option<Kind>>,
}

impl Scripted {
    fn new(verify: Verify, steps: usize) -> Self {
        Self {
            verify,
            steps,
            tokens: 50,
            tool: "shell",
            hold: None,
            calls: AtomicUsize::new(0),
            work_calls: AtomicUsize::new(0),
            verify_turns: AtomicUsize::new(0),
            pending: Mutex::new(None),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn response(&self, content: String, tool: Option<(&str, serde_json::Value)>) -> ModelResponse {
        ModelResponse {
            content,
            model: "scripted-goal".into(),
            usage: Some(TokenUsage {
                prompt_tokens: self.tokens.saturating_sub(1),
                completion_tokens: 1,
                total_tokens: self.tokens,
                cached_tokens: 0,
            }),
            finish_reason: Some(if tool.is_some() { "tool_calls" } else { "stop" }.into()),
            tool_calls: tool.map(|(name, arguments)| {
                vec![ToolCall {
                    id: format!("call-{}", self.calls()),
                    function_name: name.to_string(),
                    arguments,
                }]
            }),
            reasoning: None,
        }
    }
}

/// The kind of turn is whichever controller prompt appears last, since the
/// conversation history repeats earlier prompts.
fn kind_of(prompt: &str) -> Kind {
    let markers = [
        (Kind::Plan, "this is the planning step"),
        (Kind::Work, "You are working on a standing goal"),
        (Kind::Verify, "You are the evaluator for a standing goal"),
    ];
    markers
        .iter()
        .filter_map(|(kind, marker)| prompt.rfind(marker).map(|at| (at, *kind)))
        .max_by_key(|(at, _)| *at)
        .map(|(_, kind)| kind)
        .unwrap_or(Kind::Work)
}

#[async_trait::async_trait]
impl ModelProvider for Scripted {
    async fn generate(&self, prompt: &str, _config: &GenerationConfig) -> Result<ModelResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let follow_up = self.pending.lock().unwrap().take();
        if let Some(kind) = follow_up {
            return Ok(match kind {
                Kind::Verify => {
                    let turn = self.verify_turns.load(Ordering::SeqCst);
                    if self.verify == Verify::FailOnce && turn == 1 {
                        self.response(
                            "The check failed.\nVERDICT: FAILED tests are red".into(),
                            None,
                        )
                    } else {
                        self.response(
                            "The tool output shows it works.\nVERDICT: VERIFIED".into(),
                            None,
                        )
                    }
                },
                _ => self.response("Step done.".into(), None),
            });
        }
        match kind_of(prompt) {
            Kind::Plan => {
                let steps: Vec<_> = (0..self.steps)
                    .map(|index| json!({"title": format!("step {index}"), "validate": "echo ok"}))
                    .collect();
                Ok(self.response(
                    format!("Here is the plan:\n{}", json!({"checklist": steps})),
                    None,
                ))
            },
            Kind::Work => {
                self.work_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(hold) = &self.hold {
                    let _permit = hold.acquire().await?;
                }
                *self.pending.lock().unwrap() = Some(Kind::Work);
                Ok(self.response(
                    String::new(),
                    Some((self.tool, json!({"command": "echo work"}))),
                ))
            },
            Kind::Verify => {
                self.verify_turns.fetch_add(1, Ordering::SeqCst);
                if self.verify == Verify::ClaimOnly {
                    return Ok(self.response("All done.\nVERDICT: VERIFIED".into(), None));
                }
                *self.pending.lock().unwrap() = Some(Kind::Verify);
                Ok(self.response(
                    String::new(),
                    Some((self.tool, json!({"command": "echo check passed"}))),
                ))
            },
        }
    }

    async fn stream(
        &self,
        _prompt: &str,
        _config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        anyhow::bail!("the scripted goal provider only supports generate")
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "Scripted goal provider".into(),
            supported_models: vec!["scripted-goal".into()],
            supports_streaming: false,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    persistence: Persistence,
    config: AppConfig,
    session: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let persistence = Persistence::new(dir.path().join("goals.duckdb")).unwrap();
        let mut config = AppConfig::default();
        config.goals.max_turns = 6;
        config.goals.turn_reserve_tokens = 1_000;
        // The built-in tool catalogue makes every agent prompt large.
        config.safety.max_prompt_bytes_per_run = 50_000_000;
        Self {
            _dir: dir,
            persistence,
            config,
            session: "goal-session".into(),
        }
    }

    fn setup(&self, provider: Arc<Scripted>) -> GoalSetup {
        GoalSetup {
            persistence: self.persistence.clone(),
            config: self.config.clone(),
            profile: AgentProfile {
                enable_graph: false,
                ..Default::default()
            },
            agent_name: Some("test".into()),
            session_id: self.session.clone(),
            engine_type: None,
            provider: Some(provider),
            jobs: None,
            job_services: None,
            plan_mode: false,
            approval_override: Some(ApprovalMode::Allow),
            effort: None,
            approval_sender: None,
            project_root: None,
        }
    }

    fn goal(&self) -> GoalRecord {
        self.persistence
            .list_goals(&self.session)
            .unwrap()
            .into_iter()
            .max_by_key(|goal| goal.created_at_ms)
            .unwrap()
    }

    fn notes(&self, goal_id: &str) -> Vec<GoalNote> {
        self.persistence.goal_notes(goal_id, 200).unwrap()
    }
}

async fn finished(manager: &GoalManager) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while manager.is_running() {
        assert!(
            Instant::now() < deadline,
            "the goal controller did not stop"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn goal_completes_only_after_tool_evidence() -> Result<()> {
    let fx = Fixture::new();
    let provider = Arc::new(Scripted::new(Verify::Evidence, 2));
    let mut manager = GoalManager::default();
    manager
        .start(
            fx.setup(provider.clone()),
            "make it work",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    finished(&manager).await;

    let goal = fx.goal();
    assert_eq!(
        goal.state,
        GoalState::Completed,
        "{:?}",
        fx.notes(&goal.goal_id)
    );
    let items = fx.persistence.checklist(&goal.goal_id)?;
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| item.status == ItemStatus::Done));
    let evidence = fx.persistence.goal_evidence(&goal.goal_id)?;
    assert!(
        evidence.iter().any(|e| e.outcome == "success"
            && e.command.as_deref().is_some_and(|c| c.starts_with("shell")))
    );
    assert!(goal.consumed_tokens > 0);
    assert_eq!(goal.estimated_tokens, 0, "the provider reported every call");
    let status = status(&fx.persistence, &fx.session)?;
    assert!(status.contains("not an exact billing limit"), "{status}");
    Ok(())
}

#[tokio::test]
async fn a_done_claim_without_evidence_never_completes() -> Result<()> {
    let mut fx = Fixture::new();
    fx.config.goals.max_turns = 2;
    let provider = Arc::new(Scripted::new(Verify::ClaimOnly, 1));
    let mut manager = GoalManager::default();
    manager
        .start(
            fx.setup(provider),
            "claim victory",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    finished(&manager).await;

    let goal = fx.goal();
    assert_eq!(goal.state, GoalState::Paused);
    let items = fx.persistence.checklist(&goal.goal_id)?;
    assert_ne!(items[0].status, ItemStatus::Done);
    assert!(
        !fx.notes(&goal.goal_id)
            .iter()
            .any(|note| note.kind == "complete")
    );
    Ok(())
}

#[test]
fn a_verified_claim_needs_a_successful_tool_result() {
    assert_eq!(
        judge("Done!\nVERDICT: VERIFIED", 0),
        Verdict::Failed(UNBACKED_CLAIM.to_string())
    );
    assert_eq!(judge("Done!\nVERDICT: VERIFIED", 1), Verdict::Verified);
    assert_eq!(
        judge("VERDICT: FAILED build broke", 3),
        Verdict::Failed("build broke".to_string())
    );
    assert!(matches!(
        judge("It is all finished.", 2),
        Verdict::Failed(_)
    ));
}

#[tokio::test]
async fn failed_verification_returns_to_running_and_retries() -> Result<()> {
    let fx = Fixture::new();
    let provider = Arc::new(Scripted::new(Verify::FailOnce, 1));
    let mut manager = GoalManager::default();
    manager
        .start(
            fx.setup(provider.clone()),
            "fix the tests",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    finished(&manager).await;

    let goal = fx.goal();
    assert_eq!(goal.state, GoalState::Completed);
    let notes = fx.notes(&goal.goal_id);
    assert!(
        notes
            .iter()
            .any(|note| note.text.contains("not verified") && note.text.contains("tests are red"))
    );
    assert_eq!(
        provider.work_calls.load(Ordering::SeqCst),
        2,
        "the step was worked again"
    );
    assert!(
        fx.persistence
            .goal_evidence(&goal.goal_id)?
            .iter()
            .any(|e| e.kind == EvidenceKind::Other
                || e.kind == EvidenceKind::Script
                || e.kind == EvidenceKind::Review)
    );
    Ok(())
}

#[tokio::test]
async fn exact_budget_exhaustion_pauses_before_the_next_call() -> Result<()> {
    let fx = Fixture::new();
    let provider = Arc::new(Scripted::new(Verify::Evidence, 1));
    let mut manager = GoalManager::default();
    // The planning call reports exactly 50 tokens, which is the whole budget.
    manager
        .start(
            fx.setup(provider.clone()),
            "tiny budget",
            GoalMode::Goal,
            Some(50),
            None,
        )
        .await?;
    finished(&manager).await;

    let goal = fx.goal();
    assert_eq!(goal.state, GoalState::Paused);
    assert_eq!(goal.pause_reason.as_deref(), Some(BUDGET_EXHAUSTED));
    assert_eq!(goal.consumed_tokens, 50);
    assert_eq!(
        provider.calls(),
        1,
        "no call was dispatched after exhaustion"
    );

    let refused = manager.resume(fx.setup(provider.clone()), None).await;
    let message = format!("{:#}", refused.unwrap_err());
    assert!(
        message.contains("exhausted") && message.contains("--budget"),
        "{message}"
    );
    let lower = manager.resume(fx.setup(provider.clone()), Some(40)).await;
    assert!(lower.is_err(), "a lower total is refused");
    assert_eq!(provider.calls(), 1);

    manager
        .resume(fx.setup(provider.clone()), Some(100_000))
        .await?;
    finished(&manager).await;
    let goal = fx.goal();
    assert_eq!(
        goal.state,
        GoalState::Completed,
        "{:?}",
        fx.notes(&goal.goal_id)
    );
    assert_eq!(goal.budget_total_tokens, 100_000);
    assert_eq!(
        goal.consumed_tokens as usize,
        provider.calls() * 50,
        "consumption carried over instead of resetting"
    );
    Ok(())
}

#[tokio::test]
async fn controls_answer_while_a_turn_is_in_flight() -> Result<()> {
    let fx = Fixture::new();
    let mut scripted = Scripted::new(Verify::Evidence, 1);
    let hold = Arc::new(Semaphore::new(0));
    scripted.hold = Some(hold.clone());
    let provider = Arc::new(scripted);
    let mut manager = GoalManager::default();
    manager
        .start(
            fx.setup(provider.clone()),
            "long step",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    until("the work turn", || {
        provider.work_calls.load(Ordering::SeqCst) == 1
    })
    .await;

    let quick = Duration::from_millis(500);
    let text =
        tokio::time::timeout(quick, async { status(&fx.persistence, &fx.session) }).await??;
    assert!(text.contains("state: running"), "{text}");
    let paused = tokio::time::timeout(
        quick,
        manager.pause(&fx.persistence, &fx.session, "paused by the user"),
    )
    .await??;
    assert!(paused.contains("Goal paused"), "{paused}");
    finished(&manager).await;

    let goal = fx.goal();
    assert_eq!(goal.state, GoalState::Paused);
    assert_eq!(goal.pause_reason.as_deref(), Some("paused by the user"));
    let calls = provider.calls();
    hold.add_permits(10);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        provider.calls(),
        calls,
        "nothing is dispatched after a pause"
    );
    assert!(
        uncertain_effects(&fx.persistence, &goal.goal_id)?
            .iter()
            .any(|note| note.contains("may have taken effect"))
    );

    // Resuming surfaces the interrupted step and re-checks it instead of
    // repeating the work.
    let resumed = manager.resume(fx.setup(provider.clone()), None).await?;
    assert!(resumed.contains("re-checked"), "{resumed}");
    finished(&manager).await;
    assert_eq!(fx.goal().state, GoalState::Completed);
    assert_eq!(
        provider.work_calls.load(Ordering::SeqCst),
        1,
        "the step was not replayed"
    );
    Ok(())
}

#[tokio::test]
async fn controls_answer_while_an_approval_is_pending() -> Result<()> {
    let fx = Fixture::new();
    let provider = Arc::new(Scripted::new(Verify::Evidence, 1));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut setup = fx.setup(provider.clone());
    setup.approval_override = Some(ApprovalMode::Ask);
    setup.approval_sender = Some(tx);
    let mut manager = GoalManager::default();
    manager
        .start(setup, "needs approval", GoalMode::Goal, Some(100_000), None)
        .await?;
    let request = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await?
        .expect("approval request");
    assert_eq!(request.tool_name, "shell");

    let quick = Duration::from_millis(500);
    let cleared =
        tokio::time::timeout(quick, manager.clear(&fx.persistence, &fx.session)).await??;
    assert!(cleared.contains("cleared"), "{cleared}");
    finished(&manager).await;
    let _ = request.response.send(true);
    assert_eq!(fx.goal().state, GoalState::Cleared);
    Ok(())
}

#[tokio::test]
async fn a_new_goal_stops_the_previous_controller_and_keeps_history() -> Result<()> {
    let fx = Fixture::new();
    let mut scripted = Scripted::new(Verify::Evidence, 1);
    let hold = Arc::new(Semaphore::new(0));
    scripted.hold = Some(hold.clone());
    let first = Arc::new(scripted);
    let mut manager = GoalManager::default();
    manager
        .start(
            fx.setup(first.clone()),
            "first goal",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    until("the first goal's work turn", || {
        first.work_calls.load(Ordering::SeqCst) == 1
    })
    .await;
    let first_id = fx.goal().goal_id;

    let second = Arc::new(Scripted::new(Verify::Evidence, 1));
    let message = manager
        .start(
            fx.setup(second.clone()),
            "second goal",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    assert!(message.contains("Stopped the previous goal"), "{message}");
    let first_goal = fx.persistence.get_goal(&first_id)?.unwrap();
    assert_eq!(first_goal.state, GoalState::Cleared);
    let calls = first.calls();
    hold.add_permits(10);
    finished(&manager).await;
    assert_eq!(
        first.calls(),
        calls,
        "the replaced controller dispatched nothing more"
    );
    assert!(
        fx.notes(&first_id)
            .iter()
            .any(|note| note.kind == "replaced")
    );
    assert_eq!(
        fx.persistence.list_goals(&fx.session)?.len(),
        2,
        "history is kept"
    );
    assert_eq!(fx.goal().state, GoalState::Completed);
    Ok(())
}

#[tokio::test]
async fn clear_leaves_goal_mode_but_keeps_the_audit_trail() -> Result<()> {
    let fx = Fixture::new();
    let provider = Arc::new(Scripted::new(Verify::Evidence, 1));
    let mut manager = GoalManager::default();
    manager
        .start(
            fx.setup(provider),
            "audit me",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    finished(&manager).await;
    let goal = fx.goal();
    assert_eq!(goal.state, GoalState::Completed);
    let message = manager.clear(&fx.persistence, &fx.session).await?;
    assert!(message.contains("history is kept"), "{message}");
    let cleared = fx.persistence.get_goal(&goal.goal_id)?.unwrap();
    assert_eq!(cleared.state, GoalState::Cleared);
    assert!(fx.persistence.active_goal(&fx.session)?.is_none());
    assert!(!fx.persistence.goal_evidence(&goal.goal_id)?.is_empty());
    assert!(!fx.persistence.checklist(&goal.goal_id)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn user_intervention_pauses_autonomous_work() -> Result<()> {
    let fx = Fixture::new();
    let mut scripted = Scripted::new(Verify::Evidence, 1);
    let hold = Arc::new(Semaphore::new(0));
    scripted.hold = Some(hold.clone());
    let provider = Arc::new(scripted);
    let mut manager = GoalManager::default();
    manager
        .start(
            fx.setup(provider.clone()),
            "keep going",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    until("the work turn", || {
        provider.work_calls.load(Ordering::SeqCst) == 1
    })
    .await;
    let notice = manager.intervene().await.expect("a running goal is paused");
    assert!(notice.contains(USER_INTERVENTION), "{notice}");
    finished(&manager).await;
    let goal = fx.goal();
    assert_eq!(goal.state, GoalState::Paused);
    assert_eq!(goal.pause_reason.as_deref(), Some(USER_INTERVENTION));
    assert!(manager.intervene().await.is_none(), "nothing left to pause");
    hold.add_permits(10);
    Ok(())
}

#[tokio::test]
async fn restart_restores_goals_paused_and_never_relaunches_them() -> Result<()> {
    let fx = Fixture::new();
    let mut record = GoalRecord::new(
        fx.session.clone(),
        "survive a restart",
        GoalMode::Goal,
        1_000,
    );
    record.state = GoalState::Running;
    fx.persistence.create_goal(&record)?;
    fx.persistence
        .replace_checklist(&record.goal_id, &[ChecklistItem::new(0, "only step")])?;

    let notice = restore_after_restart(&fx.persistence, &fx.session)?.expect("a notice");
    assert!(
        notice.contains("Goal paused") && notice.contains("/goal resume"),
        "{notice}"
    );
    let goal = fx.persistence.get_goal(&record.goal_id)?.unwrap();
    assert_eq!(goal.state, GoalState::Paused);
    assert_eq!(goal.pause_reason.as_deref(), Some(PROCESS_EXITED));
    assert!(!uncertain_effects(&fx.persistence, &goal.goal_id)?.is_empty());
    // Nothing runs until the user resumes explicitly.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        fx.persistence.get_goal(&record.goal_id)?.unwrap().state,
        GoalState::Paused
    );
    Ok(())
}

#[tokio::test]
async fn plan_mode_goals_cannot_use_write_tools() -> Result<()> {
    let fx = Fixture::new();
    let mut scripted = Scripted::new(Verify::Evidence, 1);
    scripted.tool = "file_write";
    let provider = Arc::new(scripted);
    let mut setup = fx.setup(provider);
    setup.plan_mode = true;
    let mut manager = GoalManager::default();
    manager
        .start(
            setup,
            "write in plan mode",
            GoalMode::Goal,
            Some(100_000),
            None,
        )
        .await?;
    finished(&manager).await;
    let goal = fx.goal();
    assert_ne!(
        goal.state,
        GoalState::Completed,
        "denied tool calls are not evidence"
    );
    let evidence = fx.persistence.goal_evidence(&goal.goal_id)?;
    assert!(!evidence.is_empty());
    assert!(
        evidence.iter().all(|e| e.outcome == "failure"),
        "{evidence:?}"
    );
    Ok(())
}

#[tokio::test]
async fn coordinate_is_refused_in_plan_mode() -> Result<()> {
    let fx = Fixture::new();
    let mut setup = fx.setup(Arc::new(Scripted::new(Verify::Evidence, 1)));
    setup.plan_mode = true;
    let mut manager = GoalManager::default();
    let refused = manager
        .start(setup, "parallel work", GoalMode::Coordinate, None, Some(2))
        .await;
    assert!(format!("{:#}", refused.unwrap_err()).contains("plan mode"));
    assert!(fx.persistence.list_goals(&fx.session)?.is_empty());
    Ok(())
}

#[test]
fn checklist_parsing_accepts_chatty_responses_and_rejects_empty_plans() {
    let items = parse_checklist(
        "Sure!\n```json\n{\"steps\":[{\"title\":\"build\",\"validate\":\"cargo build\"},{\"step\":\"test\"}]}\n```",
    )
    .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].validate_command.as_deref(), Some("cargo build"));
    assert_eq!(items[1].title, "test");
    assert!(parse_checklist("{\"checklist\":[]}").is_err());
    assert!(parse_checklist("no json here").is_err());
}

#[test]
fn task_graphs_round_trip_through_the_checklist() {
    let graph = TaskGraph::parse(
        r#"{"tasks":[{"id":"api","agent":"backend","instruction":"build the api"},
            {"id":"ui","instruction":"build the ui","depends_on":["api"]}]}"#,
    )
    .unwrap();
    let items = checklist_from_graph(&graph);
    let rebuilt = graph_from_checklist(&items).unwrap();
    assert_eq!(rebuilt.tasks, graph.tasks);
    assert!(
        TaskGraph::parse(r#"{"tasks":[{"id":"a","instruction":"x","depends_on":["b"]},{"id":"b","instruction":"y","depends_on":["a"]}]}"#)
            .is_err(),
        "cycles are rejected"
    );
}

#[test]
fn verdicts_need_the_exact_marker() {
    assert!(claims_verified("ok\nVERDICT: VERIFIED"));
    assert!(!claims_verified("I verified it, all done"));
    assert_eq!(
        failure_reason("x\nVERDICT: FAILED build broke"),
        "build broke"
    );
}
