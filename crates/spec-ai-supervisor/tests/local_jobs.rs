#![cfg(unix)]
use spec_ai_supervisor::backend::{DenyAllAuthority, ProcessPreparer};
use spec_ai_supervisor::graph::{GraphEdge, JobGraphNode, JobGraphSubmission};
use spec_ai_supervisor::*;
use std::{path::PathBuf, sync::Arc, time::Duration};

fn backend(root: &std::path::Path) -> LocalJobBackend {
    LocalJobBackend::new(
        BackendConfig {
            guardian_program: PathBuf::from(env!("CARGO_BIN_EXE_spec-ai-guardian")),
            guardian_args: vec![],
            worker_program: PathBuf::from("/bin/false"),
            worker_args: vec![],
            root: root.join("jobs"),
            admission: Default::default(),
            heartbeat_ms: 100,
        },
        Arc::new(MemoryJournal::new()),
        Arc::new(ProcessPreparer {
            working_root: root.to_path_buf(),
        }),
        Arc::new(DenyAllAuthority),
    )
    .unwrap()
}

fn command(text: &str, key: &str) -> JobSubmission {
    let mut s = JobSubmission::new(
        Owner {
            session_id: "test".into(),
            run_id: Some("run".into()),
            parent_job: None,
        },
        JobPayload::Process(ProcessTask {
            program: text.into(),
            args: vec![],
            shell: true,
            cwd: None,
            env: Default::default(),
        }),
    );
    s.invocation_key = Some(key.into());
    s.limits.cancel_grace_ms = 50;
    s
}

#[tokio::test]
async fn commands_complete_and_replay_without_reexecution() {
    let temp = tempfile::tempdir().unwrap();
    let b = backend(temp.path());
    let s = command("printf hello", "one");
    let first = b.submit(s.clone()).await.unwrap();
    let (records, done) = b
        .wait(
            "test",
            std::slice::from_ref(&first.record.id),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(done, "{records:?}");
    assert_eq!(records[0].state, JobState::Succeeded);
    assert!(records[0].cleanup_complete);
    assert_eq!(
        b.read_output("test", &first.record.id, None, 1024)
            .unwrap()
            .stdout,
        "hello"
    );
    let replay = b.submit(s).await.unwrap();
    assert!(replay.existing);
    assert_eq!(first.record.id, replay.record.id);
    assert!(
        b.cancel("other", &first.record.id, ReasonCode::CancelRequested)
            .await
            .is_err()
    );
    b.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn graph_orders_work_and_cascades_failure() {
    let temp = tempfile::tempdir().unwrap();
    let b = backend(temp.path());
    let graph = JobGraphSubmission {
        nodes: vec![
            JobGraphNode {
                key: "first".into(),
                submission: command("exit 2", "first"),
                after: vec![],
            },
            JobGraphNode {
                key: "second".into(),
                submission: command("touch should-not-exist", "second"),
                after: vec![GraphEdge {
                    key: "first".into(),
                    condition: DependencyCondition::Succeeded,
                }],
            },
            JobGraphNode {
                key: "third".into(),
                submission: command("touch completed", "third"),
                after: vec![GraphEdge {
                    key: "first".into(),
                    condition: DependencyCondition::Completed,
                }],
            },
        ],
    };
    let admitted = b.submit_graph(graph.clone()).await.unwrap();
    let ids: Vec<_> = admitted.iter().map(|(_, r)| r.record.id.clone()).collect();
    let (records, done) = b.wait("test", &ids, Duration::from_secs(5)).await.unwrap();
    assert!(done, "{records:?}");
    assert_eq!(
        records.iter().map(|r| r.state).collect::<Vec<_>>(),
        vec![JobState::Failed, JobState::Skipped, JobState::Succeeded]
    );
    assert!(!temp.path().join("should-not-exist").exists());
    assert!(temp.path().join("completed").exists());
    let replay = b.submit_graph(graph).await.unwrap();
    assert!(replay.iter().all(|(_, r)| r.existing));
    b.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn cancellation_escalates_and_deadlines_expire() {
    let temp = tempfile::tempdir().unwrap();
    let b = backend(temp.path());
    let mut s = command("trap '' TERM; sleep 30 & wait", "timeout");
    s.limits.timeout_ms = Some(150);
    let id = b.submit(s).await.unwrap().record.id;
    let (records, done) = b.wait("test", &[id], Duration::from_secs(5)).await.unwrap();
    assert!(done, "{records:?}");
    assert_eq!(records[0].state, JobState::TimedOut);
    assert!(records[0].cleanup_complete);
    let id = b
        .submit(command("sleep 30 & wait", "cancel"))
        .await
        .unwrap()
        .record
        .id;
    b.cancel("test", &id, ReasonCode::CancelRequested)
        .await
        .unwrap();
    let (records, done) = b
        .wait("test", std::slice::from_ref(&id), Duration::from_secs(5))
        .await
        .unwrap();
    assert!(done, "{records:?}");
    assert_eq!(records[0].state, JobState::Cancelled);
    assert!(
        b.cancel("test", &id, ReasonCode::CancelRequested)
            .await
            .unwrap()
            .already_terminal
    );
    b.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn restart_marks_live_jobs_interrupted() {
    let temp = tempfile::tempdir().unwrap();
    let journal = Arc::new(MemoryJournal::new());
    let make = |journal: Arc<MemoryJournal>| {
        LocalJobBackend::new(
            BackendConfig {
                guardian_program: PathBuf::from(env!("CARGO_BIN_EXE_spec-ai-guardian")),
                guardian_args: vec![],
                worker_program: PathBuf::from("/bin/false"),
                worker_args: vec![],
                root: temp.path().join("jobs"),
                admission: Default::default(),
                heartbeat_ms: 100,
            },
            journal,
            Arc::new(ProcessPreparer {
                working_root: temp.path().to_path_buf(),
            }),
            Arc::new(DenyAllAuthority),
        )
        .unwrap()
    };
    let first = make(journal.clone());
    let id = first
        .submit(command("sleep 30", "live"))
        .await
        .unwrap()
        .record
        .id;
    let second = make(journal.clone());
    second.load_session("test").unwrap();
    let record = second.get("test", &id).unwrap();
    assert_eq!(record.state, JobState::Interrupted);
    assert_eq!(record.reason, ReasonCode::StaleAfterRestart);
    // The replayed key returns the interrupted job instead of re-running it.
    assert!(
        second
            .submit(command("sleep 30", "live"))
            .await
            .unwrap()
            .existing
    );
    first.shutdown(Duration::from_secs(2)).await;
}

#[test]
fn guardian_stops_job_groups_when_lifeline_closes() {
    use spec_ai_supervisor::ipc::{SeqState, read_frame, write_frame};
    use spec_ai_supervisor::protocol::*;
    use std::process::{Command, Stdio};
    let temp = tempfile::tempdir().unwrap();
    let pidfile = temp.path().join("pids");
    let mut guardian = Command::new(env!("CARGO_BIN_EXE_spec-ai-guardian"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = guardian.stdin.take().unwrap();
    let mut output = guardian.stdout.take().unwrap();
    let (out_state, in_state) = (SeqState::new(), SeqState::new());
    write_frame(
        &mut input,
        &out_state,
        &ParentMsg::Hello {
            worker_program: "/bin/false".into(),
            worker_args: vec![],
            heartbeat_ms: 1000,
        },
    )
    .unwrap();
    let ready = read_frame::<GuardianMsg, _>(&mut output, &in_state)
        .unwrap()
        .unwrap();
    assert!(matches!(ready.msg, GuardianMsg::Ready));
    let script = format!(
        "sleep 30 & echo $! > {0}.child; echo $$ > {0}; wait",
        pidfile.display()
    );
    write_frame(
        &mut input,
        &out_state,
        &ParentMsg::Launch(LaunchRequest {
            job_id: JobId::generate(),
            parent_job: None,
            kind: LaunchKind::Command {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script],
            },
            cwd: temp.path().to_path_buf(),
            env: allowlisted_env(),
            log_dir: temp.path().join("logs"),
            limits: JobLimits {
                cancel_grace_ms: 100,
                ..JobLimits::default()
            },
        }),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let child_file = PathBuf::from(format!("{}.child", pidfile.display()));
    while !(pidfile.exists() && child_file.exists()) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(50));
    let pids: Vec<i32> = [&pidfile, &child_file]
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap().trim().parse().unwrap())
        .collect();
    // Closing stdin is exactly what the kernel does when the parent is SIGKILLed.
    drop(input);
    let status = guardian.wait().unwrap();
    assert!(status.success());
    for pid in pids {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        // SAFETY: signal 0 only probes for existence.
        while unsafe { libc_kill(pid, 0) } == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_ne!(
            unsafe { libc_kill(pid, 0) },
            0,
            "pid {pid} survived the lifeline"
        );
    }
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}
