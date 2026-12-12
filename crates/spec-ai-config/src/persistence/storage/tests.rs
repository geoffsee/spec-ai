use super::*;
use crate::persistence::MessageRole;
use std::process::{Child, Command, Stdio};

const CHILD_ENV: &str = "SPEC_AI_STORAGE_TEST_CHILD";

fn layout_in(dir: &Path) -> StorageLayout {
    StorageLayout::new(dir.join("home").join(CATALOG_FILE_NAME)).unwrap()
}

fn project_root(dir: &Path, name: &str) -> PathBuf {
    let root = dir.join(name);
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

/// Spawn this test binary to run `child_helper` with the given action.
fn spawn_child(action: &str, args: &[&Path]) -> Child {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "persistence::storage::tests::child_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(CHILD_ENV, action)
    .stdout(Stdio::null())
    .stderr(Stdio::inherit());
    for (i, arg) in args.iter().enumerate() {
        cmd.env(format!("{CHILD_ENV}_{i}"), arg);
    }
    cmd.spawn().expect("spawn child test process")
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Entry point for child processes; a no-op when run as a normal test.
#[test]
fn child_helper() {
    let Ok(action) = std::env::var(CHILD_ENV) else {
        return;
    };
    let arg = |i: usize| PathBuf::from(std::env::var(format!("{CHILD_ENV}_{i}")).unwrap());
    match action.as_str() {
        // Open the project, create a session with a message, then exit.
        "write-session" => {
            let layout = StorageLayout::new(arg(0)).unwrap();
            let (store, persistence) = open_project(&layout, &arg(1)).unwrap();
            let record = persistence
                .create_session(&SessionRecord::new("child-session", Some("tester".into())))
                .unwrap();
            persistence
                .insert_message("child-session", MessageRole::User, "from child")
                .unwrap();
            store.publish_session(&record).unwrap();
            persistence.checkpoint().unwrap();
        },
        // Hold the project open until the release file appears.
        "hold-project" => {
            let layout = StorageLayout::new(arg(0)).unwrap();
            let (_store, _persistence) = open_project(&layout, &arg(1)).unwrap();
            std::fs::write(arg(2), "ready").unwrap();
            wait_for(&arg(3));
        },
        // Hold a raw DuckDB file open until the release file appears.
        "hold-duckdb" => {
            let _conn = Connection::open(arg(0)).unwrap();
            std::fs::write(arg(1), "ready").unwrap();
            wait_for(&arg(2));
        },
        other => panic!("unknown child action {other}"),
    }
}

#[test]
fn fresh_home_creates_catalog_and_private_project_database() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let root = project_root(dir.path(), "repo");
    let (store, persistence) = open_project(&layout, &root).unwrap();
    assert!(layout.catalog_path.is_file());
    assert_eq!(store.entry.root, root);
    assert_eq!(
        store.entry.db_path,
        layout
            .project_dir(&store.entry.project_id)
            .join(PROJECT_DB_FILE_NAME)
    );
    assert!(store.entry.db_path.is_file());
    assert!(uuid::Uuid::parse_str(&store.entry.project_id).is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&store.dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "project dir must be owner-only");
    }
    assert!(persistence.list_session_records().unwrap().is_empty());
    assert_eq!(
        layout.catalog().list_projects().unwrap(),
        vec![store.entry.clone()]
    );
}

#[test]
fn simultaneous_first_launches_reserve_one_project() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let root = project_root(dir.path(), "repo");
    let barrier = std::sync::Barrier::new(2);
    let outcomes = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    open_project(&layout, &root)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
    let failure = outcomes.iter().find_map(|r| r.as_ref().err()).unwrap();
    assert!(
        matches!(
            failure.downcast_ref::<StorageError>(),
            Some(StorageError::ProjectInUse { .. })
        ),
        "{failure:#}"
    );
    assert_eq!(layout.catalog().list_projects().unwrap().len(), 1);
}

#[test]
fn two_projects_keep_separate_databases_and_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let (a, pa) = open_project(&layout, &project_root(dir.path(), "a")).unwrap();
    let (b, pb) = open_project(&layout, &project_root(dir.path(), "b")).unwrap();
    assert_ne!(a.entry.project_id, b.entry.project_id);
    assert_ne!(a.entry.db_path, b.entry.db_path);
    a.publish_session(&pa.create_session(&SessionRecord::new("sa", None)).unwrap())
        .unwrap();
    b.publish_session(&pb.create_session(&SessionRecord::new("sb", None)).unwrap())
        .unwrap();
    assert!(pa.get_session("sb").unwrap().is_none());
    assert_eq!(locate_session(&layout, "sa").unwrap().project, a.entry);
    assert_eq!(locate_session(&layout, "sb").unwrap().project, b.entry);
    let catalog = layout.catalog();
    assert_eq!(
        catalog
            .list_sessions(Some(&a.entry.project_id))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(catalog.list_sessions(None).unwrap().len(), 2);
}

#[test]
fn nested_directories_share_the_git_root_project() {
    let dir = tempfile::tempdir().unwrap();
    let root = project_root(dir.path(), "repo");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join("src/deep")).unwrap();
    assert_eq!(resolve_project_root(&root.join("src/deep")).unwrap(), root);
    let plain = project_root(dir.path(), "plain");
    assert_eq!(resolve_project_root(&plain).unwrap(), plain);
}

#[test]
fn catalog_path_override_expands_home_and_anchors_relative_paths() {
    let home = directories::BaseDirs::new()
        .unwrap()
        .home_dir()
        .to_path_buf();
    let layout = StorageLayout::new("~/custom/cat.duckdb").unwrap();
    assert_eq!(layout.catalog_path, home.join("custom/cat.duckdb"));
    assert_eq!(layout.projects_root, home.join("custom/projects"));
    let relative = StorageLayout::new("rel/cat.duckdb").unwrap();
    assert!(relative.catalog_path.is_absolute());
    let default = StorageLayout::new(default_catalog_path()).unwrap();
    assert_eq!(default.catalog_path, home.join(".spec-ai/sessions.duckdb"));
    assert_eq!(default.projects_root, home.join(".spec-ai/projects"));
}

#[test]
fn reopening_a_project_in_a_separate_process_preserves_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let root = project_root(dir.path(), "repo");
    let status = spawn_child("write-session", &[&layout.catalog_path, &root])
        .wait()
        .unwrap();
    assert!(status.success());
    let lookup = locate_session(&layout, "child-session").unwrap();
    assert_eq!(lookup.project.root, root);
    let (_store, persistence) = open_project(&layout, &root).unwrap();
    let record = persistence.get_session("child-session").unwrap().unwrap();
    assert_eq!(record.agent.as_deref(), Some("tester"));
    assert_eq!(record.message_count, 1);
}

#[test]
fn project_lock_conflicts_are_reported_within_and_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let root = project_root(dir.path(), "repo");
    {
        let (_held, _p) = open_project(&layout, &root).unwrap();
        let err = open_project(&layout, &root).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<StorageError>(),
                Some(StorageError::ProjectInUse { .. })
            ),
            "{err:#}"
        );
    }
    let ready = dir.path().join("ready");
    let release = dir.path().join("release");
    let mut child = spawn_child(
        "hold-project",
        &[&layout.catalog_path, &root, &ready, &release],
    );
    wait_for(&ready);
    let err = open_project(&layout, &root).unwrap_err();
    match err.downcast_ref::<StorageError>() {
        Some(StorageError::ProjectInUse { holder, .. }) => {
            assert!(holder.contains(&format!("pid {}", child.id())), "{holder}")
        },
        _ => panic!("expected ProjectInUse, got {err:#}"),
    }
    // The catalog itself stays usable while a project is owned elsewhere.
    assert_eq!(layout.catalog().list_projects().unwrap().len(), 1);
    std::fs::write(&release, "go").unwrap();
    assert!(child.wait().unwrap().success());
    open_project(&layout, &root).expect("lock released after owner exits");
}

#[test]
fn catalog_lock_is_serialized_with_a_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let catalog = layout
        .catalog()
        .with_lock_timeout(Duration::from_millis(100));
    catalog.list_projects().unwrap();
    let lock_path = catalog.lock_path.clone();
    let holder = acquire_lock(&lock_path, Duration::from_secs(1))
        .ok()
        .unwrap();
    let err = catalog.list_projects().unwrap_err();
    assert!(matches!(
        err.downcast_ref::<StorageError>(),
        Some(StorageError::CatalogBusy { .. })
    ));
    drop(holder);
    catalog.list_projects().unwrap();
}

#[test]
fn interrupted_catalog_updates_are_recovered_from_project_records() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let root = project_root(dir.path(), "repo");
    let project_id = {
        let (store, persistence) = open_project(&layout, &root).unwrap();
        // The session exists in the project database but its catalog update never ran.
        persistence
            .create_session(&SessionRecord::new("orphan", None))
            .unwrap();
        store.entry.project_id.clone()
    };
    assert!(layout.catalog().find_session("orphan").unwrap().is_empty());
    assert_eq!(
        locate_session(&layout, "orphan")
            .unwrap()
            .project
            .project_id,
        project_id
    );

    // Losing the whole catalog keeps the project identity and its sessions.
    std::fs::remove_file(&layout.catalog_path).unwrap();
    let (store, _p) = open_project(&layout, &root).unwrap();
    assert_eq!(store.entry.project_id, project_id);
    drop((store, _p));
    std::fs::remove_file(&layout.catalog_path).unwrap();
    assert_eq!(
        locate_session(&layout, "orphan").unwrap().project.root,
        root
    );
}

#[test]
fn unknown_and_invalid_sessions_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let err = locate_session(&layout, "missing").unwrap_err();
    assert!(matches!(
        err.downcast_ref::<StorageError>(),
        Some(StorageError::SessionNotFound(_))
    ));
    assert!(locate_session(&layout, "../etc").is_err());
}

#[test]
fn duplicate_session_ids_across_projects_are_ambiguous() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    for name in ["a", "b"] {
        let (store, p) = open_project(&layout, &project_root(dir.path(), name)).unwrap();
        store
            .publish_session(&p.create_session(&SessionRecord::new("same", None)).unwrap())
            .unwrap();
    }
    let err = locate_session(&layout, "same").unwrap_err();
    assert!(matches!(
        err.downcast_ref::<StorageError>(),
        Some(StorageError::AmbiguousSession { .. })
    ));
}

fn make_legacy_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    crate::persistence::migrations::run(&conn).unwrap();
    conn.execute(
        "INSERT INTO messages (session_id, role, content) VALUES ('old', 'user', 'x')",
        [],
    )
    .unwrap();
}

#[test]
fn legacy_database_at_catalog_path_is_reported_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    std::fs::create_dir_all(layout.catalog_path.parent().unwrap()).unwrap();
    make_legacy_db(&layout.catalog_path);
    let err = open_project(&layout, &project_root(dir.path(), "repo")).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<StorageError>(),
        Some(StorageError::LegacyDatabase { .. })
    ));
    let conn = Connection::open(&layout.catalog_path).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn storage_reset_deletes_only_unused_legacy_spec_ai_databases() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let root = project_root(dir.path(), "repo");
    std::fs::create_dir_all(layout.catalog_path.parent().unwrap()).unwrap();

    let legacy = dir.path().join("old.db");
    make_legacy_db(&legacy);
    let wal = dir.path().join("old.db.wal");
    std::fs::write(&wal, b"wal").unwrap();
    let unrelated = dir.path().join("unrelated.duckdb");
    Connection::open(&unrelated)
        .unwrap()
        .execute_batch("CREATE TABLE notes (x INT)")
        .unwrap();
    let source = dir.path().join("main.rs");
    std::fs::write(&source, "fn main() {}").unwrap();
    let busy = dir.path().join("busy.db");
    make_legacy_db(&busy);
    let (_store, _p) = open_project(&layout, &root).unwrap();
    let project_db = _store.entry.db_path.clone();

    let ready = dir.path().join("ready");
    let release = dir.path().join("release");
    let mut child = spawn_child("hold-duckdb", &[&busy, &ready, &release]);
    wait_for(&ready);

    let extra = vec![
        legacy.clone(),
        unrelated.clone(),
        source.clone(),
        busy.clone(),
        project_db.clone(),
        dir.path().join("missing.db"),
    ];
    let before = std::fs::read(&legacy).unwrap();
    let wal_before = std::fs::read(&wal).unwrap();
    let plan = plan_storage_reset(&layout, &extra);
    assert_eq!(
        std::fs::read(&legacy).unwrap(),
        before,
        "dry run changed database"
    );
    assert_eq!(
        std::fs::read(&wal).unwrap(),
        wal_before,
        "dry run changed WAL"
    );
    let status_of = |p: &Path| plan.iter().find(|c| c.path == p).map(|c| c.status.clone());
    assert_eq!(status_of(&legacy), Some(ResetStatus::Delete));
    assert_eq!(
        plan.iter().find(|c| c.path == legacy).unwrap().wal,
        Some(wal.clone())
    );
    assert!(matches!(status_of(&unrelated), Some(ResetStatus::Skip(_))));
    assert!(matches!(status_of(&source), Some(ResetStatus::Skip(_))));
    assert!(matches!(status_of(&project_db), Some(ResetStatus::Skip(_))));
    assert!(matches!(
        status_of(&layout.catalog_path),
        Some(ResetStatus::Skip(_))
    ));
    assert_eq!(status_of(&busy), Some(ResetStatus::InUse));
    assert_eq!(status_of(&dir.path().join("missing.db")), None);

    let removed = execute_storage_reset(&layout, &plan).unwrap();
    assert_eq!(removed, vec![legacy.clone(), wal.clone()]);
    assert!(!legacy.exists() && !wal.exists());
    for kept in [
        &unrelated,
        &source,
        &busy,
        &project_db,
        &layout.catalog_path,
    ] {
        assert!(kept.exists(), "{} was deleted", kept.display());
    }
    std::fs::write(&release, "go").unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn resume_commands_are_shell_quoted() {
    assert_eq!(shell_quote("abc-1.2"), "abc-1.2");
    assert_eq!(shell_quote("a b"), "'a b'");
    assert_eq!(shell_quote("it's"), "'it'\\''s'");
    assert_eq!(shell_quote(""), "''");
    assert_eq!(resume_command("s1", None), "spec-ai resume s1");
    assert_eq!(
        resume_command("s1", Some(Path::new("/tmp/my config.toml"))),
        "spec-ai --config '/tmp/my config.toml' resume s1"
    );
}

#[test]
fn catalog_schema_migrates_token_columns_and_increments_cumulatively() {
    let dir = tempfile::tempdir().unwrap();
    let layout = layout_in(dir.path());
    let root = project_root(dir.path(), "token-repo");

    // Simulate a pre-migration catalog database without token usage columns.
    std::fs::create_dir_all(layout.catalog_path.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&layout.catalog_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE catalog_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO catalog_meta VALUES ('format', 'spec-ai-catalog-v1');
             CREATE TABLE catalog_projects (
                 project_id TEXT PRIMARY KEY,
                 root TEXT NOT NULL UNIQUE,
                 db_path TEXT NOT NULL,
                 last_opened_at_ms BIGINT
             );
             CREATE TABLE catalog_sessions (
                 project_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 title TEXT,
                 agent TEXT,
                 created_at_ms BIGINT,
                 updated_at_ms BIGINT,
                 cwd TEXT,
                 PRIMARY KEY (project_id, session_id)
             );",
        )
        .unwrap();
    }

    // Opening the project runs ensure_catalog_schema and applies idempotent ALTER TABLE migrations.
    let (store, persistence) = open_project(&layout, &root).unwrap();
    let record = persistence
        .create_session(&SessionRecord::new("tok-sess", Some("default".into())))
        .unwrap();
    store.publish_session(&record).unwrap();

    // Initial totals are 0.
    let initial = layout.catalog().find_session("tok-sess").unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].input_tokens, 0);
    assert_eq!(initial[0].output_tokens, 0);
    assert_eq!(initial[0].cached_tokens, 0);

    // Record two turns and verify atomic cumulative increment.
    layout
        .catalog()
        .record_session_token_usage("tok-sess", 100, 25, 60)
        .unwrap();
    store
        .record_session_token_usage("tok-sess", 250, 75, 140)
        .unwrap();

    let updated = layout.catalog().find_session("tok-sess").unwrap();
    assert_eq!(updated[0].input_tokens, 350);
    assert_eq!(updated[0].output_tokens, 100);
    assert_eq!(updated[0].cached_tokens, 200);

    // Subsequent metadata updates and full project sync preserve accumulated token totals.
    store.publish_session(&record).unwrap();
    store.publish_all(&persistence).unwrap();

    let after_sync = layout.catalog().find_session("tok-sess").unwrap();
    assert_eq!(after_sync[0].input_tokens, 350);
    assert_eq!(after_sync[0].output_tokens, 100);
    assert_eq!(after_sync[0].cached_tokens, 200);
}
