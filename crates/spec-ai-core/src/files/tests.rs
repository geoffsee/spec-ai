//! Safety, atomicity, and checkpoint behavior of the shared file service.

use super::*;
use crate::tools::builtin::{FileEditTool, FileReadTool, FileWriteTool};
use crate::tools::{Tool, ToolResult};
use serde_json::{Value, json};

struct Harness {
    _dir: tempfile::TempDir,
    root: PathBuf,
    files: Arc<FileService>,
    read: FileReadTool,
    write: FileWriteTool,
    edit: FileEditTool,
}

fn harness() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project").canonicalize_or_create();
    let persistence = Persistence::new(dir.path().join("files.duckdb")).unwrap();
    let files = Arc::new(FileService::new(Some(root.clone()), Some(persistence)));
    Harness {
        read: FileReadTool::with_service(files.clone()),
        write: FileWriteTool::with_service(files.clone()),
        edit: FileEditTool::with_service(files.clone()),
        files,
        root,
        _dir: dir,
    }
}

trait CanonicalizeOrCreate {
    fn canonicalize_or_create(self) -> PathBuf;
}

impl CanonicalizeOrCreate for PathBuf {
    fn canonicalize_or_create(self) -> PathBuf {
        fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap()
    }
}

fn ctx(session: &str, run: &str) -> ToolExecutionContext {
    ToolExecutionContext {
        session_id: Some(session.into()),
        run_id: Some(run.into()),
        ..Default::default()
    }
}

async fn call(tool: &dyn Tool, args: Value, context: ToolExecutionContext) -> ToolResult {
    tool.execute_with_context(args, context).await.unwrap()
}

impl Harness {
    fn path(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }

    async fn read(&self, name: &str, session: &str) -> ToolResult {
        call(
            &self.read,
            json!({"path": self.path(name)}),
            ctx(session, "read"),
        )
        .await
    }

    async fn write(&self, name: &str, content: &str, session: &str, run: &str) -> ToolResult {
        call(
            &self.write,
            json!({"path": self.path(name), "content": content}),
            ctx(session, run),
        )
        .await
    }

    async fn edit(&self, args: Value, session: &str, run: &str) -> ToolResult {
        call(&self.edit, args, ctx(session, run)).await
    }

    fn content(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }
}

fn error(result: &ToolResult) -> &str {
    assert!(!result.success, "expected failure, got {}", result.output);
    result.error.as_deref().unwrap()
}

#[tokio::test]
async fn overwrite_requires_a_full_read_in_the_same_session() {
    let h = harness();
    fs::write(h.root.join("a.txt"), "original\nline2\n").unwrap();

    let unread = h.write("a.txt", "new", "s1", "r1").await;
    assert!(error(&unread).contains("has not been read"), "{unread:?}");
    assert_eq!(h.content("a.txt"), "original\nline2\n");

    // A partial read does not count as having seen the file.
    let partial = call(
        &h.read,
        json!({"path": h.path("a.txt"), "head": 1}),
        ctx("s1", "read"),
    )
    .await;
    assert!(partial.success);
    assert!(!h.write("a.txt", "new", "s1", "r1").await.success);

    assert!(h.read("a.txt", "s1").await.success);
    // Reads do not carry over to another session.
    assert!(!h.write("a.txt", "new", "s2", "r1").await.success);
    let ok = h.write("a.txt", "new", "s1", "r1").await;
    assert!(ok.success, "{ok:?}");
    assert_eq!(h.content("a.txt"), "new");

    // The tool's own write keeps the file fresh for further writes.
    assert!(h.write("a.txt", "newer", "s1", "r1").await.success);
}

#[tokio::test]
async fn stale_reads_are_rejected_for_write_and_edit() {
    let h = harness();
    fs::write(h.root.join("a.txt"), "one\n").unwrap();
    assert!(h.read("a.txt", "s1").await.success);
    fs::write(h.root.join("a.txt"), "changed by user\n").unwrap();

    let write = h.write("a.txt", "agent", "s1", "r1").await;
    assert!(error(&write).contains("changed on disk"), "{write:?}");
    let edit = h
        .edit(
            json!({"path": h.path("a.txt"), "old_string": "user", "new_string": "agent"}),
            "s1",
            "r1",
        )
        .await;
    assert!(error(&edit).contains("changed on disk"), "{edit:?}");
    assert_eq!(h.content("a.txt"), "changed by user\n");

    let unread_edit = h
        .edit(
            json!({"path": h.path("a.txt"), "old_string": "user", "new_string": "agent"}),
            "s9",
            "r1",
        )
        .await;
    assert!(error(&unread_edit).contains("has not been read"));
}

#[tokio::test]
async fn file_edit_counts_matches() {
    let h = harness();
    fs::write(h.root.join("e.txt"), "foo bar foo baz foo\n").unwrap();
    assert!(h.read("e.txt", "s").await.success);
    let p = h.path("e.txt");

    let zero = h
        .edit(
            json!({"path": p, "old_string": "nope", "new_string": "x"}),
            "s",
            "r",
        )
        .await;
    assert!(error(&zero).contains("0 matches"), "{zero:?}");

    let multiple = h
        .edit(
            json!({"path": p, "old_string": "foo", "new_string": "x"}),
            "s",
            "r",
        )
        .await;
    assert!(error(&multiple).contains("matched 3 times"), "{multiple:?}");

    let wrong_count = h
        .edit(
            json!({"path": p, "old_string": "foo", "new_string": "x", "expected_replacements": 2}),
            "s",
            "r",
        )
        .await;
    assert!(error(&wrong_count).contains("matched 3 times"));
    assert_eq!(h.content("e.txt"), "foo bar foo baz foo\n");

    let single = h
        .edit(
            json!({"path": p, "old_string": "bar", "new_string": "BAR"}),
            "s",
            "r",
        )
        .await;
    assert!(single.success, "{single:?}");
    assert_eq!(h.content("e.txt"), "foo BAR foo baz foo\n");

    let counted = h
        .edit(
            json!({"path": p, "old_string": "foo", "new_string": "f", "expected_replacements": 3}),
            "s",
            "r",
        )
        .await;
    assert!(counted.success, "{counted:?}");
    let value: Value = serde_json::from_str(&counted.output).unwrap();
    assert_eq!(value["replacements"], 3);
    assert_eq!(h.content("e.txt"), "f BAR f baz f\n");

    let all = h
        .edit(
            json!({"path": p, "old_string": "f", "new_string": "g", "replace_all": true}),
            "s",
            "r",
        )
        .await;
    assert!(all.success, "{all:?}");
    assert_eq!(h.content("e.txt"), "g BAR g baz g\n");

    let missing = h
        .edit(
            json!({"path": h.path("nope.txt"), "old_string": "a", "new_string": "b"}),
            "s",
            "r",
        )
        .await;
    assert!(error(&missing).contains("use file_write to create"));
}

#[tokio::test]
async fn file_edit_mismatch_provides_actionable_diagnostics() {
    let h = harness();
    fs::write(
        h.root.join("sample.rs"),
        "fn first() {\n    let value = 42;\n    println!(\"{value}\");\n}\n",
    )
    .unwrap();
    assert!(h.read("sample.rs", "s").await.success);
    let p = h.path("sample.rs");

    // 1. Indentation / whitespace mismatch gives trimmed-whitespace match lines.
    let ws_err = h
        .edit(
            json!({
                "path": p,
                "old_string": "  let value = 42;\n  println!(\"{value}\");",
                "new_string": "    let value = 99;"
            }),
            "s",
            "r",
        )
        .await;
    let ws_msg = error(&ws_err);
    assert!(ws_msg.contains("0 matches"), "{ws_msg}");
    assert!(ws_msg.contains("4 line(s)"), "{ws_msg}");
    assert!(ws_msg.contains("trimmed-whitespace match"), "{ws_msg}");
    assert!(ws_msg.contains("lines 2-3"), "{ws_msg}");
    assert!(ws_msg.contains("L2:     let value = 42;"), "{ws_msg}");

    // 2. Slight content typo gives closest matching line with surrounding context.
    let near_err = h
        .edit(
            json!({
                "path": p,
                "old_string": "    let value = 43;",
                "new_string": "    let value = 99;"
            }),
            "s",
            "r",
        )
        .await;
    let near_msg = error(&near_err);
    assert!(near_msg.contains("0 matches"), "{near_msg}");
    assert!(near_msg.contains("Closest match near line 2"), "{near_msg}");
    assert!(near_msg.contains("L2:     let value = 42;"), "{near_msg}");

    // 3. CRLF vs LF mismatch is called out explicitly.
    fs::write(h.root.join("crlf.txt"), "alpha\r\nbeta\r\n").unwrap();
    assert!(h.read("crlf.txt", "s").await.success);
    let crlf_err = h
        .edit(
            json!({
                "path": h.path("crlf.txt"),
                "old_string": "alpha\nbeta",
                "new_string": "gamma"
            }),
            "s",
            "r",
        )
        .await;
    let crlf_msg = error(&crlf_err);
    assert!(crlf_msg.contains("0 matches"), "{crlf_msg}");
    assert!(crlf_msg.contains("CRLF/LF"), "{crlf_msg}");
}

#[tokio::test]
async fn injected_replace_failure_leaves_the_original_intact() {
    let h = harness();
    fs::write(h.root.join("a.txt"), "original").unwrap();
    assert!(h.read("a.txt", "s").await.success);
    FAIL_BEFORE_RENAME.with(|f| f.set(true));
    let failed = h.write("a.txt", "replacement", "s", "r").await;
    assert!(error(&failed).contains("injected failure"));
    assert_eq!(h.content("a.txt"), "original");
    let leftovers: Vec<_> = fs::read_dir(&h.root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, ["a.txt"], "temp files must be cleaned up");
    // Nothing was recorded, so there is nothing to undo.
    assert!(h.files.checkpoints("s").unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn failure_in_a_read_only_directory_leaves_the_original_intact() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness();
    let dir = h.root.join("ro");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("a.txt"), "original").unwrap();
    assert!(h.read("ro/a.txt", "s").await.success);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let writable = fs::File::create(dir.join("probe")).is_ok();
    let result = h.write("ro/a.txt", "replacement", "s", "r").await;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    if writable {
        eprintln!("running with privileges that ignore directory permissions; skipping");
        return;
    }
    assert!(error(&result).contains("temporary file"), "{result:?}");
    assert_eq!(h.content("ro/a.txt"), "original");
}

#[cfg(unix)]
#[tokio::test]
async fn overwrite_and_edit_preserve_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness();
    let path = h.root.join("run.sh");
    fs::write(&path, "echo one\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).unwrap();
    assert!(h.read("run.sh", "s").await.success);
    assert!(h.write("run.sh", "echo two\n", "s", "r").await.success);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o751
    );
    let edited = h
        .edit(
            json!({"path": h.path("run.sh"), "old_string": "two", "new_string": "three"}),
            "s",
            "r",
        )
        .await;
    assert!(edited.success, "{edited:?}");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o751
    );

    // New files get ordinary permissions, not the private temp-file mode.
    assert!(h.write("new.txt", "x", "s", "r").await.success);
    let mode = fs::metadata(h.root.join("new.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(
        mode & 0o044,
        0,
        "new files should be group/world readable under a normal umask: {mode:o}"
    );
}

#[tokio::test]
async fn append_and_base64_round_trip() {
    let h = harness();
    let p = h.path("log.txt");
    let first = call(
        &h.write,
        json!({"path": p, "content": "a\n", "mode": "append"}),
        ctx("s", "r1"),
    )
    .await;
    assert!(first.success, "{first:?}");
    fs::write(h.root.join("log.txt"), "a\nuser\n").unwrap();
    // Appending does not require a fresh read.
    let second = call(
        &h.write,
        json!({"path": p, "content": "b\n", "mode": "append"}),
        ctx("s", "r1"),
    )
    .await;
    assert!(second.success, "{second:?}");
    assert_eq!(h.content("log.txt"), "a\nuser\nb\n");

    let bin = h.path("blob.bin");
    let wrote = call(
        &h.write,
        json!({"path": bin, "content": "AAH/gA==", "encoding": "base64"}),
        ctx("s", "r1"),
    )
    .await;
    assert!(wrote.success, "{wrote:?}");
    assert_eq!(fs::read(h.root.join("blob.bin")).unwrap(), [0, 1, 255, 128]);
    let read = call(
        &h.read,
        json!({"path": bin, "format": "base64"}),
        ctx("s", "r1"),
    )
    .await;
    assert!(read.success);
    let replaced = call(
        &h.write,
        json!({"path": bin, "content": "Ag==", "encoding": "base64"}),
        ctx("s", "r2"),
    )
    .await;
    assert!(replaced.success, "{replaced:?}");

    let diff = diff::render_tracked_diff(&h.files.checkpoints("s").unwrap(), &h.root);
    assert!(
        diff.contains("Binary file blob.bin changed (4 -> 1 bytes)"),
        "{diff}"
    );
    assert!(diff.contains("+b"), "{diff}");
}

#[cfg(unix)]
#[tokio::test]
async fn writes_cannot_escape_the_project_root() {
    let h = harness();
    let outside = h._dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "secret").unwrap();
    std::os::unix::fs::symlink(&outside, h.root.join("link")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), h.root.join("secret-link")).unwrap();

    let via_dir = h.write("link/new.txt", "x", "s", "r").await;
    assert!(error(&via_dir).contains("symbolic link"), "{via_dir:?}");
    assert!(!outside.join("new.txt").exists());

    let via_file = call(
        &h.write,
        json!({"path": h.path("secret-link"), "content": "x", "mode": "append"}),
        ctx("s", "r"),
    )
    .await;
    assert!(error(&via_file).contains("outside the project root"));
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "secret"
    );

    let dotdot = h.write("sub/../../outside/x.txt", "x", "s", "r").await;
    assert!(
        error(&dotdot).contains("outside the project root"),
        "{dotdot:?}"
    );
    let created_dirs = h
        .write("missing/dir/../../../outside/y.txt", "x", "s", "r")
        .await;
    assert!(!created_dirs.success);
    assert!(
        !h.root.join("missing").exists(),
        "validation happens before directories are created"
    );

    // Absolute paths and symlinks that stay inside the root are fine.
    fs::create_dir(h.root.join("real")).unwrap();
    std::os::unix::fs::symlink(h.root.join("real"), h.root.join("inner")).unwrap();
    assert!(h.write("inner/ok.txt", "ok", "s", "r").await.success);
    assert_eq!(h.content("real/ok.txt"), "ok");
    assert!(h.write("nested/dir/file.txt", "ok", "s", "r").await.success);
}

#[tokio::test]
async fn undo_walks_back_through_checkpoints_and_removes_created_files() {
    let h = harness();
    fs::write(h.root.join("a.txt"), "v0\n").unwrap();
    assert!(h.read("a.txt", "s").await.success);

    // Turn 1: edit a.txt twice and create b.txt.
    assert!(h.write("a.txt", "v1\n", "s", "turn-1").await.success);
    let edit = h
        .edit(
            json!({"path": h.path("a.txt"), "old_string": "v1", "new_string": "v2"}),
            "s",
            "turn-1",
        )
        .await;
    assert!(edit.success, "{edit:?}");
    assert!(h.write("b.txt", "created\n", "s", "turn-1").await.success);
    // Turn 2: edit a.txt again.
    assert!(h.write("a.txt", "v3\n", "s", "turn-2").await.success);

    let cps = h.files.checkpoints("s").unwrap();
    assert_eq!(cps.len(), 2);
    assert_eq!(cps[0].entries.len(), 2);
    let listing = diff::render_checkpoint_list(&cps, &h.root);
    assert!(
        listing.contains("#1") && listing.contains("created  b.txt"),
        "{listing}"
    );

    let first = h.files.undo("s", None).await.unwrap();
    assert!(
        matches!(first, UndoOutcome::Restored { seq: 2, .. }),
        "{first}"
    );
    assert_eq!(h.content("a.txt"), "v2\n");

    let second = h.files.undo("s", None).await.unwrap();
    assert!(
        matches!(second, UndoOutcome::Restored { seq: 1, .. }),
        "{second}"
    );
    assert!(second.to_string().contains("removed"), "{second}");
    assert_eq!(h.content("a.txt"), "v0\n");
    assert!(!h.root.join("b.txt").exists());

    let none = h.files.undo("s", None).await.unwrap();
    assert!(matches!(none, UndoOutcome::Nothing(_)));
    let again = h.files.undo("s", Some("1")).await.unwrap();
    assert!(again.to_string().contains("already undone"));
    assert!(h.files.undo("s", Some("7")).await.is_err());
}

#[tokio::test]
async fn undo_refuses_to_overwrite_later_user_edits() {
    let h = harness();
    fs::write(h.root.join("a.txt"), "v0\n").unwrap();
    fs::write(h.root.join("c.txt"), "c0\n").unwrap();
    assert!(h.read("a.txt", "s").await.success);
    assert!(h.read("c.txt", "s").await.success);
    assert!(h.write("a.txt", "agent\n", "s", "t1").await.success);
    assert!(h.write("c.txt", "agent\n", "s", "t1").await.success);
    fs::write(h.root.join("a.txt"), "user edit\n").unwrap();

    let outcome = h.files.undo("s", None).await.unwrap();
    let UndoOutcome::Conflict { files, .. } = &outcome else {
        panic!("expected conflict, got {outcome}");
    };
    assert_eq!(files.len(), 1);
    assert!(
        outcome.to_string().contains("a.txt (modified)"),
        "{outcome}"
    );
    // Nothing was restored, not even the unconflicted file.
    assert_eq!(h.content("a.txt"), "user edit\n");
    assert_eq!(h.content("c.txt"), "agent\n");

    fs::remove_file(h.root.join("a.txt")).unwrap();
    let deleted = h.files.undo("s", None).await.unwrap();
    assert!(deleted.to_string().contains("(deleted)"), "{deleted}");

    fs::write(h.root.join("a.txt"), "agent\n").unwrap();
    let restored = h.files.undo("s", None).await.unwrap();
    assert!(
        matches!(restored, UndoOutcome::Restored { .. }),
        "{restored}"
    );
    assert_eq!(h.content("a.txt"), "v0\n");
    assert_eq!(h.content("c.txt"), "c0\n");
}

#[tokio::test]
async fn edits_without_a_run_are_not_checkpointed() {
    let h = harness();
    let result = call(
        &h.write,
        json!({"path": h.path("x.txt"), "content": "x"}),
        ToolExecutionContext::default(),
    )
    .await;
    assert!(result.success, "{result:?}");
    assert!(h.files.checkpoints("default").unwrap().is_empty());
}
