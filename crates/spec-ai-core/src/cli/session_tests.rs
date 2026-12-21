//! Durable sessions: project storage, resume, and session commands.

use super::*;
use crate::config::{
    AudioConfig, AuthConfig, DatabaseConfig, LoggingConfig, ModelConfig, PluginConfig,
    SafetyConfig, SyncConfig, UiConfig,
};
use std::collections::HashMap;

#[test]
fn phase4_parser_errors_and_aliases() {
    assert_eq!(parse_command("/copy"), Command::CopyLast);
    assert_eq!(parse_command("/copy-last"), Command::CopyLast);
    assert_eq!(parse_command("/copy-convo"), Command::CopyConversation);
    assert_eq!(
        parse_command("/effort high"),
        Command::Effort(Some(crate::config::Effort::High))
    );
    assert!(matches!(parse_command("/effort bogus"), Command::Error(s) if s.contains("xhigh")));
    assert!(matches!(parse_command("/usage bogus"), Command::Error(_)));
    assert!(matches!(parse_command("/export"), Command::Error(_)));
    assert!(matches!(
        parse_command("/export a --format yaml"),
        Command::Error(_)
    ));
    assert!(
        matches!(parse_command("/export out.json --format json --force"), Command::Export { format, force: true, .. } if format == "json")
    );
    assert_eq!(
        parse_command("/compact keep decisions"),
        Command::Compact(Some("keep decisions".into()))
    );
    assert_eq!(
        parse_command("/fork demo"),
        Command::Fork(Some("demo".into()))
    );
}

#[tokio::test]
async fn phase4_effort_usage_compact_fork_and_resume() {
    let fx = fixture();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    let parent = cli.agent.session_id().to_string();
    cli.handle_line("hello").await.unwrap();
    let usage = cli.handle_line("/usage").await.unwrap().unwrap();
    assert!(usage.contains("mock /"), "{usage}");
    let effort = cli.handle_line("/effort high").await.unwrap().unwrap();
    assert!(effort.contains("no effect"), "{effort}");
    assert!(cli.status_display_line(120).contains("Effort: high"));
    cli.handle_line("/plan").await.unwrap();
    cli.handle_line("/compact preserve goals").await.unwrap();
    assert_eq!(cli.agent.conversation_history().len(), 1);
    cli.handle_line("/fork demo").await.unwrap();
    let fork = cli.agent.session_id().to_string();
    assert_ne!(fork, parent);
    assert_eq!(cli.agent.effort(), Some(crate::config::Effort::High));
    assert!(cli.plan_mode_active);
    assert_eq!(cli.agent.conversation_history().len(), 1);
    assert!(
        cli.persistence.list_usage(&fork).unwrap().is_empty(),
        "fork copies context, not invocation charges"
    );
    let out = fx.dir.path().join("out.md");
    let export = format!("/export {}", out.display());
    assert!(
        cli.handle_line(&export)
            .await
            .unwrap()
            .unwrap()
            .contains("Exported")
    );
    let refused = cli.handle_line(&export).await.unwrap().unwrap();
    assert!(refused.contains("--force"), "{refused}");
    cli.handle_line("fork only").await.unwrap();
    assert!(
        cli.persistence
            .list_messages(&parent, 100)
            .unwrap()
            .iter()
            .all(|m| m.content != "fork only")
    );
    cli.exit_summary();
    drop(cli);
    let mut resumed = open_in(&fx, &fx.project, Some(&fork)).unwrap();
    assert_eq!(resumed.agent.effort(), Some(crate::config::Effort::High));
    assert!(
        resumed.agent.conversation_history()[0]
            .content
            .contains("compaction")
    );
    assert!(
        resumed
            .handle_line("/usage")
            .await
            .unwrap()
            .unwrap()
            .contains("mock")
    );
}

#[tokio::test]
async fn phase4_effort_route_restores_after_resume() {
    let fx = fixture();
    let mut config = mock_config(&fx.catalog);
    config
        .model
        .effort_routes
        .insert(crate::config::Effort::High, "mock-high".into());
    let options = StartOptions {
        project_dir: Some(fx.project.clone()),
        ..Default::default()
    };
    let mut cli = CliState::open(config.clone(), None, options.clone()).unwrap();
    let id = cli.agent.session_id().to_string();
    assert!(
        cli.handle_line("/effort high")
            .await
            .unwrap()
            .unwrap()
            .contains("mock-high")
    );
    cli.handle_line("hello").await.unwrap();
    assert_eq!(
        cli.persistence.list_usage(&id).unwrap()[0].model,
        "mock-high"
    );
    cli.exit_summary();
    drop(cli);
    let resumed = CliState::open(
        config,
        None,
        StartOptions {
            resume: Some(id),
            ..options
        },
    )
    .unwrap();
    assert_eq!(resumed.agent.effort(), Some(crate::config::Effort::High));
}

pub(super) fn mock_config(catalog: &Path) -> AppConfig {
    let mut agents = HashMap::new();
    agents.insert("test".to_string(), AgentProfile::default());
    AppConfig {
        database: DatabaseConfig {
            path: catalog.to_path_buf(),
        },
        model: ModelConfig {
            provider: "mock".into(),
            model_name: Some("mock-default".into()),
            ..ModelConfig::default()
        },
        embeddings: None,
        ui: UiConfig {
            prompt: "> ".into(),
            theme: "default".into(),
            osc52: Default::default(),
        },
        logging: LoggingConfig {
            level: "info".into(),
        },
        audio: AudioConfig::default(),
        mesh: crate::config::MeshConfig::default(),
        plugins: PluginConfig::default(),
        sync: SyncConfig::default(),
        auth: AuthConfig::default(),
        safety: SafetyConfig::default(),
        approval: Default::default(),
        goals: Default::default(),
        a2a: Default::default(),
        skills: Default::default(),
        mcp: Default::default(),
        agents,
        default_agent: Some("test".into()),
    }
}

pub(super) struct Fixture {
    pub dir: tempfile::TempDir,
    pub catalog: PathBuf,
    pub project: PathBuf,
}

pub(super) fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("home").join("sessions.duckdb");
    let project = dir.path().join("repo");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join("src")).unwrap();
    Fixture {
        dir,
        catalog,
        project,
    }
}

pub(super) fn open_in(fx: &Fixture, dir: &Path, resume: Option<&str>) -> Result<CliState> {
    CliState::open(
        mock_config(&fx.catalog),
        None,
        StartOptions {
            resume: resume.map(str::to_string),
            project_dir: Some(dir.to_path_buf()),
            config_path: None,
        },
    )
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[tokio::test]
async fn sessions_are_created_listed_and_resumed_across_processes() {
    let fx = fixture();
    let mut cli = open_in(&fx, &fx.project.join("src"), None).unwrap();
    let id = cli.agent.session_id().to_string();
    assert!(
        uuid::Uuid::parse_str(&id).is_ok(),
        "new IDs are UUIDs: {id}"
    );
    assert_eq!(
        cli.storage.entry.root,
        fx.project.canonicalize().unwrap(),
        "the project is the nearest .git ancestor"
    );
    assert!(
        cli.storage
            .dir
            .starts_with(fx.catalog.parent().unwrap().join("projects"))
    );
    assert!(cli.take_startup_notice().is_none());

    cli.handle_line("Fix the parser bug\nwith details")
        .await
        .unwrap();
    let listing = cli.handle_line("/session list").await.unwrap().unwrap();
    let plain = strip_ansi(&listing);
    let normalized = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(normalized.contains(&format!("* {id}")), "{listing}");
    assert!(normalized.contains("Fix the parser bug"), "{listing}");
    assert!(normalized.contains("2 message(s)"), "{listing}");

    let summary = cli.exit_summary();
    assert!(
        summary.contains(&format!("spec-ai resume {id}")),
        "{summary}"
    );
    let record = cli.persistence.get_session(&id).unwrap().unwrap();
    assert!(record.last_exit_at_ms.is_some());
    drop(cli);

    // Resume from an unrelated directory: the catalog finds the project.
    let elsewhere = fx.dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let mut resumed = open_in(&fx, &elsewhere, Some(&id)).unwrap();
    assert_eq!(resumed.agent.session_id(), id);
    assert_eq!(
        resumed.storage.entry.root,
        fx.project.canonicalize().unwrap()
    );
    let history = resumed.agent.conversation_history();
    assert_eq!(history.len(), 2);
    assert!(history[0].content.starts_with("Fix the parser bug"));
    let notice = resumed.take_startup_notice().unwrap();
    assert!(
        notice.contains(&format!("Resumed session {id}")),
        "{notice}"
    );
    assert!(notice.contains("2 message(s)"), "{notice}");
}

#[tokio::test]
async fn resume_reports_missing_and_invalid_sessions() {
    let fx = fixture();
    let err = open_in(&fx, &fx.project, Some("no-such-session"))
        .err()
        .unwrap();
    assert!(
        matches!(
            err.downcast_ref::<StorageError>(),
            Some(StorageError::SessionNotFound(_))
        ),
        "{err:#}"
    );
    let err = open_in(&fx, &fx.project, Some("../etc")).err().unwrap();
    assert!(
        format!("{err:#}").contains("unsupported character"),
        "{err:#}"
    );
}

#[tokio::test]
async fn session_commands_validate_and_switch() {
    let fx = fixture();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    let first = cli.agent.session_id().to_string();
    cli.handle_line("first message").await.unwrap();

    let err = cli.handle_line("/session new bad/id").await.unwrap_err();
    assert!(format!("{err:#}").contains("unsupported character"));
    let out = cli
        .handle_line("/session new named-1")
        .await
        .unwrap()
        .unwrap();
    assert!(out.contains("named-1"));
    assert_eq!(cli.agent.session_id(), "named-1");
    assert!(cli.agent.conversation_history().is_empty());
    let err = cli
        .handle_line(&format!("/session new {first}"))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("already exists"));

    let err = cli
        .handle_line("/session switch missing")
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("not found"), "{err:#}");
    let out = cli
        .handle_line(&format!("/resume {first}"))
        .await
        .unwrap()
        .unwrap();
    assert!(out.contains("Resumed session"), "{out}");
    assert_eq!(cli.agent.session_id(), first);
    assert_eq!(cli.agent.conversation_history().len(), 2);
    let listing = cli.handle_line("/resume").await.unwrap().unwrap();
    assert!(
        listing.contains("named-1") && listing.contains(&first),
        "{listing}"
    );
}

#[tokio::test]
async fn a_second_process_cannot_open_the_same_project() {
    let fx = fixture();
    let _owner = open_in(&fx, &fx.project, None).unwrap();
    let err = open_in(&fx, &fx.project, None).err().unwrap();
    assert!(is_storage_conflict(&err), "{err:#}");
    assert!(describe_startup_error(&err).contains("in use by another spec-ai process"));

    // A different project in the same catalog opens fine.
    let other = fx.dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let other_cli = open_in(&fx, &other, None).unwrap();
    assert_ne!(
        other_cli.storage.entry.project_id,
        _owner.storage.entry.project_id
    );
}

#[tokio::test]
async fn sessions_of_other_projects_point_to_spec_ai_resume() {
    let fx = fixture();
    let other = fx.dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let mut elsewhere = open_in(&fx, &other, None).unwrap();
    let foreign = elsewhere.agent.session_id().to_string();
    elsewhere.exit_summary();
    drop(elsewhere);

    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    let out = cli
        .handle_line(&format!("/resume {foreign}"))
        .await
        .unwrap()
        .unwrap();
    assert!(out.contains("belongs to project"), "{out}");
    assert!(out.contains(&format!("spec-ai resume {foreign}")), "{out}");
    assert_ne!(cli.agent.session_id(), foreign);
}

#[tokio::test]
async fn a_legacy_database_path_is_rejected_with_reset_instructions() {
    let fx = fixture();
    std::fs::create_dir_all(fx.catalog.parent().unwrap()).unwrap();
    Persistence::new(&fx.catalog).unwrap().checkpoint().unwrap();
    let err = open_in(&fx, &fx.project, None).err().unwrap();
    let text = describe_startup_error(&err);
    assert!(text.contains("spec-ai storage reset"), "{text}");
}

#[test]
fn session_titles_use_the_first_nonblank_line() {
    assert_eq!(
        session_title("\n  hello world \nmore"),
        Some("hello world".into())
    );
    assert_eq!(session_title("   "), None);
    let long = "x".repeat(100);
    let title = session_title(&long).unwrap();
    assert_eq!(title.chars().count(), 61);
    assert!(title.ends_with('…'));
}

#[tokio::test]
async fn resume_reconciles_lost_jobs_without_relaunching_them() {
    use spec_ai_supervisor::{JobJournal, JobRecord};
    let fx = fixture();
    let cli = open_in(&fx, &fx.project, None).unwrap();
    let id = cli.agent.session_id().to_string();
    let record: JobRecord = serde_json::from_value(serde_json::json!({
        "id": "lost-job",
        "owner": {"session_id": id},
        "kind": "process",
        "state": "running",
        "reason": "started",
        "revision": 1,
        "created_at_ms": 1,
        "updated_at_ms": 1,
        "required": true,
        "limits": {},
        "payload_digest": "test"
    }))
    .unwrap();
    cli.persistence.snapshot(&record).unwrap();
    drop(cli);
    let mut resumed = open_in(&fx, &fx.project, Some(&id)).unwrap();
    let jobs = resumed.jobs.backend.list(&id);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, spec_ai_supervisor::JobState::Interrupted);
    let notice = resumed.take_startup_notice().unwrap();
    assert!(notice.contains("not restarted"), "{notice}");
}

#[tokio::test]
async fn resume_restores_a_working_goal_as_paused_without_relaunching_it() {
    use crate::persistence::goals::{GoalMode, GoalRecord, GoalState};
    let fx = fixture();
    let cli = open_in(&fx, &fx.project, None).unwrap();
    let id = cli.agent.session_id().to_string();
    let mut goal = GoalRecord::new(id.clone(), "finish the migration", GoalMode::Goal, 5_000);
    goal.state = GoalState::Running;
    cli.persistence.create_goal(&goal).unwrap();
    drop(cli);

    let mut resumed = open_in(&fx, &fx.project, Some(&id)).unwrap();
    let notice = resumed.take_startup_notice().unwrap();
    assert!(
        notice.contains("Goal paused") && notice.contains("finish the migration"),
        "{notice}"
    );
    assert!(
        !resumed.goals.is_running(),
        "a restored goal is never relaunched"
    );
    let stored = resumed
        .persistence
        .get_goal(&goal.goal_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, GoalState::Paused);

    let status = resumed.handle_line("/goal status").await.unwrap().unwrap();
    assert!(status.contains("state: paused"), "{status}");
    let cleared = resumed.handle_line("/goal clear").await.unwrap().unwrap();
    assert!(cleared.contains("history is kept"), "{cleared}");
    let stored = resumed
        .persistence
        .get_goal(&goal.goal_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, GoalState::Cleared);
    let refused = resumed.handle_line("/goal resume").await.unwrap().unwrap();
    assert!(refused.contains("No paused goal"), "{refused}");
}

#[tokio::test]
async fn coordinate_is_refused_in_plan_mode_from_the_cli() {
    let fx = fixture();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    cli.handle_line("/plan").await.unwrap();
    let refused = cli
        .handle_line("/coordinate split the work --concurrency 2")
        .await
        .unwrap()
        .unwrap();
    assert!(refused.contains("plan mode"), "{refused}");
}

#[tokio::test]
async fn a2a_commands_list_remotes_and_refuse_remote_actions_in_plan_mode() {
    let fx = fixture();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    let none = cli.handle_line("/a2a agents").await.unwrap().unwrap();
    assert!(none.contains("No A2A remotes"), "{none}");
    cli.handle_line("/plan").await.unwrap();
    for line in ["/a2a send peer hello", "/a2a cancel peer t1"] {
        let refused = cli.handle_line(line).await.unwrap().unwrap();
        assert!(refused.contains("plan mode"), "{refused}");
    }
}

#[test]
fn resume_is_parsed() {
    assert_eq!(parse_command("/resume"), Command::Resume(None));
    assert_eq!(
        parse_command("/resume abc"),
        Command::Resume(Some("abc".into()))
    );
}

fn tool_context(session: &str, run: &str) -> crate::tools::ToolExecutionContext {
    crate::tools::ToolExecutionContext {
        session_id: Some(session.to_string()),
        run_id: Some(run.to_string()),
        ..Default::default()
    }
}

async fn run_tool(
    registry: &crate::tools::ToolRegistry,
    name: &str,
    args: serde_json::Value,
    context: crate::tools::ToolExecutionContext,
) {
    let result = registry
        .execute_with_context(name, args, context)
        .await
        .unwrap();
    assert!(result.success, "{name}: {:?}", result.error);
}

#[tokio::test]
async fn undo_and_diff_commands_revert_agent_file_edits() {
    let fx = fixture();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    let session = cli.agent.session_id().to_string();
    let file = fx.project.join("src/lib.rs");
    std::fs::write(&file, "fn a() {}\n").unwrap();
    let registry = crate::tools::ToolRegistry::with_builtin_tools(
        Some(Arc::new(cli.persistence.clone())),
        None,
        None,
        Vec::new(),
    );
    let ctx = |run: &str| tool_context(&session, run);

    run_tool(
        &registry,
        "file_read",
        serde_json::json!({"path": file}),
        ctx("r0"),
    )
    .await;
    run_tool(
        &registry,
        "file_edit",
        serde_json::json!({"path": file, "old_string": "fn a", "new_string": "fn b"}),
        ctx("r1"),
    )
    .await;
    run_tool(
        &registry,
        "file_write",
        serde_json::json!({"path": fx.project.join("src/new.rs"), "content": "pub fn new() {}\n"}),
        ctx("r1"),
    )
    .await;
    run_tool(
        &registry,
        "file_edit",
        serde_json::json!({"path": file, "old_string": "fn b", "new_string": "fn c"}),
        ctx("r2"),
    )
    .await;

    let diff = cli.handle_line("/diff").await.unwrap().unwrap();
    assert!(
        diff.contains("-fn a() {}") && diff.contains("+fn b() {}"),
        "{diff}"
    );
    assert!(diff.contains("+++ b/src/new.rs"), "{diff}");
    assert!(diff.contains("not a git repository"), "{diff}");

    let list = cli.handle_line("/undo list").await.unwrap().unwrap();
    assert!(list.contains("#1") && list.contains("#2"), "{list}");

    let undo = cli.handle_line("/undo").await.unwrap().unwrap();
    assert!(undo.contains("Undid checkpoint #2"), "{undo}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn b() {}\n");

    std::fs::write(&file, "fn user() {}\n").unwrap();
    let refused = cli.handle_line("/undo").await.unwrap().unwrap();
    assert!(refused.contains("Cannot undo checkpoint #1"), "{refused}");
    assert!(refused.contains("src/lib.rs (modified)"), "{refused}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn user() {}\n");

    std::fs::write(&file, "fn b() {}\n").unwrap();
    let undo = cli.handle_line("/undo").await.unwrap().unwrap();
    assert!(undo.contains("Undid checkpoint #1"), "{undo}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn a() {}\n");
    assert!(!fx.project.join("src/new.rs").exists());
    let nothing = cli.handle_line("/undo").await.unwrap().unwrap();
    assert!(nothing.starts_with("Nothing to undo"), "{nothing}");

    // Checkpoints survive a restart of the process.
    drop(registry);
    cli.exit_summary();
    drop(cli);
    let mut resumed = open_in(&fx, &fx.project, Some(&session)).unwrap();
    let list = resumed.handle_line("/checkpoints").await.unwrap().unwrap();
    assert!(list.contains("[undone]"), "{list}");
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    for var in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_DIR",
        "GIT_GRAFT_FILE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_REPLACE_REF_BASE",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    ] {
        cmd.env_remove(var);
    }
    let out = cmd.arg("-C").arg(dir).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[tokio::test]
async fn diff_and_review_show_repository_changes_without_staging() {
    let fx = fixture();
    std::fs::remove_dir_all(fx.project.join(".git")).unwrap();
    if git(&fx.project, &["init", "-q"]).is_none() {
        eprintln!("git unavailable; skipping");
        return;
    }
    std::fs::write(fx.project.join("tracked.txt"), "one\n").unwrap();
    git(&fx.project, &["add", "tracked.txt"]).unwrap();
    std::fs::write(fx.project.join("tracked.txt"), "one\ntwo\n").unwrap();
    std::fs::write(fx.project.join("untracked.txt"), "fresh\n").unwrap();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();

    let diff = cli.handle_line("/diff").await.unwrap().unwrap();
    assert!(diff.contains("### Staged changes"), "{diff}");
    assert!(
        diff.contains("### Unstaged changes") && diff.contains("+two"),
        "{diff}"
    );
    assert!(
        diff.contains("### Untracked files") && diff.contains("+fresh"),
        "{diff}"
    );
    assert_eq!(
        git(&fx.project, &["diff", "--cached", "--name-only"]).unwrap(),
        "tracked.txt\n",
        "/diff must not stage anything"
    );

    let review = cli.handle_line("/review").await.unwrap().unwrap();
    assert!(
        review.contains("Read-only review of the current uncommitted changes"),
        "{review}"
    );
    let review = cli
        .handle_line("/review tracked.txt")
        .await
        .unwrap()
        .unwrap();
    assert!(review.contains("the path tracked.txt"), "{review}");
    assert!(cli.handle_line("/review no-such-target").await.is_err());
    // The review ran in its own session and did not touch the conversation.
    assert!(cli.agent.conversation_history().is_empty());
}

#[test]
fn parse_project_context_and_plan_commands() {
    assert_eq!(parse_command("/plan"), Command::Plan(None));
    assert_eq!(
        parse_command("/plan fix parser"),
        Command::Plan(Some("fix parser".into()))
    );
    assert_eq!(parse_command("/plan off"), Command::PlanOff);
    assert_eq!(
        parse_command("/plan off later"),
        Command::Plan(Some("off later".into()))
    );
    assert_eq!(parse_command("/mcp"), Command::Mcp);
    assert_eq!(
        parse_command("/mcp trust demo"),
        Command::McpTrust("demo".into())
    );
    assert_eq!(
        parse_command("/mcp untrust demo"),
        Command::McpUntrust("demo".into())
    );
    assert!(matches!(parse_command("/mcp trust"), Command::Error(_)));
    assert_eq!(parse_command("/skills"), Command::Skills);
    assert!(command_status(&Command::Plan(None)).contains("read-only"));
}

#[tokio::test]
async fn plan_mode_only_leaves_via_plan_off_and_survives_rebuilds() {
    let fx = fixture();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    assert!(
        cli.handle_line("/plan")
            .await
            .unwrap()
            .unwrap()
            .contains("PLAN MODE ACTIVE")
    );
    assert!(cli.plan_mode_active && cli.agent.plan_mode());
    assert!(
        cli.handle_line("/undo")
            .await
            .unwrap()
            .unwrap()
            .contains("Denied")
    );
    cli.handle_line("/model mock-next").await.unwrap();
    assert!(cli.plan_mode_active && cli.agent.plan_mode());
    cli.handle_line("/session new").await.unwrap();
    assert!(cli.plan_mode_active && cli.agent.plan_mode());
    cli.handle_line("turn plan mode off").await.unwrap();
    assert!(cli.plan_mode_active && cli.agent.plan_mode());
    cli.handle_line("/plan inspect code").await.unwrap();
    assert!(cli.plan_mode_active && cli.agent.plan_mode());
    assert!(cli.status_display_line(120).contains("PLAN MODE ACTIVE"));
    cli.handle_line("/plan off").await.unwrap();
    assert!(!cli.plan_mode_active && !cli.agent.plan_mode());
}

#[tokio::test]
async fn project_mcp_is_listed_untrusted_and_approval_is_persisted_per_definition() {
    let fx = fixture();
    std::fs::create_dir_all(fx.project.join(".agents")).unwrap();
    let path = fx.project.join(".agents/mcp.json");
    std::fs::write(
        &path,
        r#"{"mcpServers":{"demo":{"command":"this-command-must-not-launch"}}}"#,
    )
    .unwrap();
    let mut config = mock_config(&fx.catalog);
    // The derived Default leaves MCP off; the TOML default turns it on.
    config.mcp.enabled = true;
    let options = StartOptions {
        project_dir: Some(fx.project.clone()),
        ..StartOptions::default()
    };
    let mut cli = CliState::open(config, None, options).unwrap();
    let startup = cli.take_startup_notice().unwrap();
    assert!(startup.contains("not launched") && startup.contains("demo"));
    assert!(cli.mcp_resolution().launch.servers.is_empty());
    cli.load_mcp().await.unwrap();
    assert!(
        cli.handle_line("/mcp")
            .await
            .unwrap()
            .unwrap()
            .contains("untrusted")
    );
    cli.handle_line("/mcp trust demo").await.unwrap();
    assert!(cli.mcp_resolution().launch.servers.contains_key("demo"));
    std::fs::write(
        &path,
        r#"{"mcpServers":{"demo":{"command":"changed-command"}}}"#,
    )
    .unwrap();
    assert!(
        cli.handle_line("/mcp")
            .await
            .unwrap()
            .unwrap()
            .contains("changed since approval")
    );
    cli.handle_line("/mcp untrust demo").await.unwrap();
    assert!(cli.mcp_resolution().launch.servers.is_empty());
}

#[tokio::test]
async fn malformed_project_files_surface_warnings_without_breaking_startup() {
    let fx = fixture();
    std::fs::create_dir_all(fx.project.join(".agents/skills/broken")).unwrap();
    std::fs::write(fx.project.join(".agents/mcp.json"), "{ broken json").unwrap();
    std::fs::write(
        fx.project.join(".agents/skills/broken/SKILL.md"),
        "---\nname: broken\n---\nbody",
    )
    .unwrap();
    let mut cli = open_in(&fx, &fx.project, None).unwrap();
    let startup = cli.take_startup_notice().unwrap();
    assert!(startup.contains("malformed") && startup.contains("description"));
    let skills = cli.handle_line("/skills").await.unwrap().unwrap();
    assert!(skills.contains("Warning:") && skills.contains("SKILL.md"));
}

#[tokio::test]
async fn mcp_connect_failure_records_startup_notice_and_mcp_status() {
    let fx = fixture();
    let mut config = mock_config(&fx.catalog);
    config.mcp.enabled = true;
    config.mcp.servers.insert(
        "missing_bin".into(),
        spec_ai_config::config::McpServerConfig {
            command: "spec-ai-nonexistent-mcp-binary-for-test".into(),
            timeout_secs: 2,
            ..Default::default()
        },
    );
    config.mcp.servers.insert(
        "missing_secret".into(),
        spec_ai_config::config::McpServerConfig {
            command: "python3".into(),
            env: [(
                "API_KEY".into(),
                "env:SPEC_AI_TEST_SUPER_SECRET_ENV_NAME".into(),
            )]
            .into_iter()
            .collect(),
            timeout_secs: 2,
            ..Default::default()
        },
    );
    let options = StartOptions {
        project_dir: Some(fx.project.clone()),
        ..StartOptions::default()
    };
    let mut cli = CliState::open(config, None, options).unwrap();
    cli.load_mcp().await.unwrap();

    let notice = cli.take_startup_notice().unwrap();
    assert!(
        notice.contains("Warning: Failed to connect to MCP server 'missing_bin'"),
        "expected missing_bin warning in startup notice: {notice}"
    );
    assert!(
        notice.contains("Warning: Failed to connect to MCP server 'missing_secret'"),
        "expected missing_secret warning in startup notice: {notice}"
    );
    assert!(
        !notice.contains("SPEC_AI_TEST_SUPER_SECRET_ENV_NAME"),
        "startup notice must not leak env var name: {notice}"
    );

    let mcp_status = cli.handle_line("/mcp").await.unwrap().unwrap();
    assert!(
        mcp_status.contains("missing_bin") && mcp_status.contains("failed ("),
        "expected failed status in /mcp output: {mcp_status}"
    );
    assert!(
        !mcp_status.contains("SPEC_AI_TEST_SUPER_SECRET_ENV_NAME"),
        "/mcp output must not leak env var name: {mcp_status}"
    );
}
