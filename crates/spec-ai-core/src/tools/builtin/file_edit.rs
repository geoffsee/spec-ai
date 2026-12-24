use crate::files::{EditOutcome, EditRequest, FileScope, FileService};
use crate::tools::{Tool, ToolExecutionContext, ToolResult};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct FileEditItemArgs {
    #[serde(alias = "file_path")]
    path: Option<String>,
    #[serde(alias = "old_text")]
    old_string: String,
    #[serde(alias = "new_text")]
    new_string: String,
    expected_replacements: Option<usize>,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug, Deserialize)]
struct FileEditArgs {
    #[serde(alias = "file_path")]
    path: Option<String>,
    #[serde(alias = "old_text")]
    old_string: Option<String>,
    #[serde(alias = "new_text")]
    new_string: Option<String>,
    expected_replacements: Option<usize>,
    #[serde(default)]
    replace_all: bool,
    edits: Option<Vec<FileEditItemArgs>>,
}

#[derive(Debug, serde::Serialize)]
struct FileEditOutput {
    path: String,
    replacements: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    no_op: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct FileEditBatchOutput {
    edit_count: usize,
    file_count: usize,
    total_replacements: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    no_op: bool,
    message: String,
    files: Vec<FileEditOutput>,
}

fn outcome_to_output(outcome: EditOutcome) -> FileEditOutput {
    let message = if outcome.no_op {
        "No changes needed: file already matches the requested text.".to_string()
    } else {
        format!("Replaced {} occurrence(s)", outcome.replacements)
    };
    FileEditOutput {
        path: outcome.path.to_string_lossy().into_owned(),
        replacements: outcome.replacements,
        no_op: outcome.no_op,
        message,
        warning: outcome.checkpoint_warning,
    }
}

/// Exact search-and-replace edits on text files (single edit or atomic multi-edit batch).
pub struct FileEditTool {
    files: Arc<FileService>,
}

impl FileEditTool {
    pub fn new() -> Self {
        Self::with_service(Arc::new(FileService::default()))
    }

    pub fn with_service(files: Arc<FileService>) -> Self {
        Self { files }
    }
}

impl Default for FileEditTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for FileEditTool {
    fn name(&self) -> &str {
        "file_edit"
    }

    fn description(&self) -> &str {
        "Exact search-and-replace in text files (read with file_read first). Pass path, old_string, new_string for one edit, or edits[] (with optional top-level path) to batch atomically."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path (default for edits[])."
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact text to replace."
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text."
                },
                "expected_replacements": {
                    "type": "integer",
                    "description": "Expected match count (default 1)."
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace all matches."
                },
                "edits": {
                    "type": "array",
                    "description": "Atomic batch of edits.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Path override."
                            },
                            "old_string": {
                                "type": "string",
                                "description": "Exact text to replace."
                            },
                            "new_string": {
                                "type": "string",
                                "description": "Replacement text."
                            },
                            "expected_replacements": {
                                "type": "integer",
                                "description": "Expected match count."
                            },
                            "replace_all": {
                                "type": "boolean",
                                "description": "Replace all matches."
                            }
                        },
                        "required": ["old_string", "new_string"]
                    }
                }
            }
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, ToolExecutionContext::default())
            .await
    }

    async fn execute_with_context(
        &self,
        args: Value,
        context: ToolExecutionContext,
    ) -> Result<ToolResult> {
        let args: FileEditArgs =
            serde_json::from_value(args).context("Failed to parse file_edit arguments")?;
        let scope = FileScope::from_context(&context);

        if let Some(edits) = args.edits {
            if args.old_string.is_some() || args.new_string.is_some() {
                return Ok(ToolResult::failure(
                    "Provide either (old_string, new_string) for a single edit or edits[] for batch edits, not both.",
                ));
            }
            if edits.is_empty() {
                return Ok(ToolResult::failure("edits must not be empty."));
            }

            let mut requests = Vec::with_capacity(edits.len());
            for (index, item) in edits.iter().enumerate() {
                let Some(path) = item.path.as_deref().or(args.path.as_deref()) else {
                    return Ok(ToolResult::failure(format!(
                        "edits[{index}] is missing 'path' and no top-level 'path' was provided"
                    )));
                };
                requests.push(EditRequest {
                    path,
                    old_string: &item.old_string,
                    new_string: &item.new_string,
                    expected_replacements: item.expected_replacements,
                    replace_all: item.replace_all,
                });
            }

            let outcomes = match self.files.edit_batch(&scope, &requests).await {
                Ok(outcomes) => outcomes,
                Err(e) => return Ok(ToolResult::failure(format!("{e:#}"))),
            };

            let edit_count = edits.len();
            let file_count = outcomes.len();
            let total_replacements: usize = outcomes.iter().map(|o| o.replacements).sum();
            let all_no_op = outcomes.iter().all(|o| o.no_op);

            if edit_count > 1 {
                tracing::info!(
                    event = "file_edit_multi_applied",
                    edit_count = edit_count,
                    file_count = file_count,
                    total_replacements = total_replacements,
                    no_op = all_no_op,
                    "Applied multi-edit batch"
                );
            }

            let files: Vec<FileEditOutput> = outcomes.into_iter().map(outcome_to_output).collect();
            let message = if all_no_op {
                "No changes needed: all files already match the requested text.".to_string()
            } else {
                format!(
                    "Applied {edit_count} edit(s) ({total_replacements} replacement(s)) across {file_count} file(s)"
                )
            };
            let output = FileEditBatchOutput {
                edit_count,
                file_count,
                total_replacements,
                no_op: all_no_op,
                message,
                files,
            };
            return Ok(ToolResult::success(
                serde_json::to_string(&output)
                    .context("Failed to serialize file_edit batch output")?,
            ));
        }

        let (Some(path), Some(old_string), Some(new_string)) =
            (args.path, args.old_string, args.new_string)
        else {
            return Ok(ToolResult::failure(
                "Missing required parameters: provide either (path, old_string, new_string) for a single edit or edits[] for batch edits.",
            ));
        };

        let outcome = match self
            .files
            .edit(
                &scope,
                EditRequest {
                    path: &path,
                    old_string: &old_string,
                    new_string: &new_string,
                    expected_replacements: args.expected_replacements,
                    replace_all: args.replace_all,
                },
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(e) => return Ok(ToolResult::failure(format!("{e:#}"))),
        };
        let output = outcome_to_output(outcome);
        Ok(ToolResult::success(
            serde_json::to_string(&output).context("Failed to serialize file_edit output")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::Persistence;
    use crate::tools::builtin::FileReadTool;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;

    struct EditHarness {
        _dir: tempfile::TempDir,
        root: PathBuf,
        files: Arc<FileService>,
        read: FileReadTool,
        edit: FileEditTool,
    }

    impl EditHarness {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("project");
            fs::create_dir_all(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let persistence = Persistence::new(dir.path().join("edit.duckdb")).unwrap();
            let files = Arc::new(FileService::new(Some(root.clone()), Some(persistence)));
            Self {
                read: FileReadTool::with_service(files.clone()),
                edit: FileEditTool::with_service(files.clone()),
                files,
                root,
                _dir: dir,
            }
        }

        fn path(&self, name: &str) -> String {
            self.root.join(name).to_string_lossy().into_owned()
        }

        fn ctx(session: &str, run: &str) -> ToolExecutionContext {
            ToolExecutionContext {
                session_id: Some(session.into()),
                run_id: Some(run.into()),
                ..Default::default()
            }
        }

        async fn read_file(&self, name: &str, session: &str) -> ToolResult {
            self.read
                .execute_with_context(json!({"path": self.path(name)}), Self::ctx(session, "read"))
                .await
                .unwrap()
        }

        async fn edit_file(&self, args: Value, session: &str, run: &str) -> ToolResult {
            self.edit
                .execute_with_context(args, Self::ctx(session, run))
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn identical_edit_returns_clean_noop_when_text_matches() {
        let h = EditHarness::new();
        let original = "fn greet() {\n    println!(\"hello\");\n}\n";
        fs::write(h.root.join("lib.rs"), original).unwrap();
        assert!(h.read_file("lib.rs", "s1").await.success);

        let res = h
            .edit_file(
                json!({
                    "path": h.path("lib.rs"),
                    "old_string": "    println!(\"hello\");",
                    "new_string": "    println!(\"hello\");"
                }),
                "s1",
                "r1",
            )
            .await;

        assert!(res.success, "expected no-op success, got {res:?}");
        let parsed: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["replacements"], 0);
        assert_eq!(parsed["no_op"], true);
        assert_eq!(
            parsed["message"],
            "No changes needed: file already matches the requested text."
        );
        assert_eq!(fs::read_to_string(h.root.join("lib.rs")).unwrap(), original);
        assert!(
            h.files.checkpoints("s1").unwrap().is_empty(),
            "no-op edit must not record an empty checkpoint"
        );
    }

    #[tokio::test]
    async fn identical_edit_succeeds_as_noop_even_with_multiple_occurrences() {
        let h = EditHarness::new();
        fs::write(h.root.join("dup.txt"), "alpha\nalpha\n").unwrap();
        assert!(h.read_file("dup.txt", "s1").await.success);

        let res = h
            .edit_file(
                json!({
                    "path": h.path("dup.txt"),
                    "old_string": "alpha",
                    "new_string": "alpha"
                }),
                "s1",
                "r1",
            )
            .await;

        assert!(res.success, "expected no-op success, got {res:?}");
        let parsed: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["replacements"], 0);
        assert_eq!(parsed["no_op"], true);
    }

    #[tokio::test]
    async fn identical_edit_still_fails_when_text_is_absent_or_unread() {
        let h = EditHarness::new();
        fs::write(h.root.join("app.rs"), "let count = 1;\nlet total = 2;\n").unwrap();

        // Unread file must still enforce read-before-edit.
        let unread = h
            .edit_file(
                json!({
                    "path": h.path("app.rs"),
                    "old_string": "let count = 1;",
                    "new_string": "let count = 1;"
                }),
                "s1",
                "r1",
            )
            .await;
        assert!(!unread.success);
        assert!(
            unread
                .error
                .as_deref()
                .unwrap()
                .contains("has not been read")
        );

        // Once read, an identical edit whose text is NOT in the file must fail with diagnostics.
        assert!(h.read_file("app.rs", "s1").await.success);
        let absent = h
            .edit_file(
                json!({
                    "path": h.path("app.rs"),
                    "old_string": "let count = 99;",
                    "new_string": "let count = 99;"
                }),
                "s1",
                "r2",
            )
            .await;
        assert!(!absent.success, "absent text must not report no-op success");
        let err = absent.error.as_deref().unwrap();
        assert!(err.contains("0 matches"), "{err}");
        assert!(err.contains("L1: let count = 1;"), "{err}");
    }

    #[tokio::test]
    async fn zero_match_includes_five_line_surrounding_snippet_for_quoting_and_typos() {
        let h = EditHarness::new();
        let content = "\
// header
fn build_greeting(name: &str) -> String {
    let prefix = \"Hello\";
    let message = format!(\"{prefix}, {name}!\");
    message
}
// footer
";
        fs::write(h.root.join("greet.rs"), content).unwrap();
        assert!(h.read_file("greet.rs", "s1").await.success);

        // Single-quoted vs double-quoted near-match includes 5-line window (L1..L5).
        let quote_err = h
            .edit_file(
                json!({
                    "path": h.path("greet.rs"),
                    "old_string": "    let prefix = 'Hello';",
                    "new_string": "    let prefix = \"Hi\";"
                }),
                "s1",
                "r1",
            )
            .await;
        assert!(!quote_err.success);
        let msg = quote_err.error.as_deref().unwrap();
        assert!(msg.contains("Closest match near line 3"), "{msg}");
        assert!(msg.contains("L1: // header"), "{msg}");
        assert!(msg.contains("L3:     let prefix = \"Hello\";"), "{msg}");
        assert!(msg.contains("L5:     message"), "{msg}");

        // Identifier typo caught via character-bigram similarity.
        fs::write(
            h.root.join("camel.ts"),
            "const alpha = 1;\nconst computeWidgetScore = 42;\nconst omega = 2;\n",
        )
        .unwrap();
        assert!(h.read_file("camel.ts", "s1").await.success);
        let typo_err = h
            .edit_file(
                json!({
                    "path": h.path("camel.ts"),
                    "old_string": "computeWidgetScroe",
                    "new_string": "computeWidgetTotal"
                }),
                "s1",
                "r2",
            )
            .await;
        assert!(!typo_err.success);
        let typo_msg = typo_err.error.as_deref().unwrap();
        assert!(typo_msg.contains("Closest match near line 2"), "{typo_msg}");
        assert!(
            typo_msg.contains("L2: const computeWidgetScore = 42;"),
            "{typo_msg}"
        );
    }

    #[tokio::test]
    async fn zero_match_multiline_generic_first_line_selects_informative_anchor() {
        let h = EditHarness::new();
        let content = "\
fn first() {
    let a = 1;
}

fn second() {
    let target_widget = 10;
    let delta = 2;
}
";
        fs::write(h.root.join("blocks.rs"), content).unwrap();
        assert!(h.read_file("blocks.rs", "s1").await.success);

        let err = h
            .edit_file(
                json!({
                    "path": h.path("blocks.rs"),
                    "old_string": "{\n    let target_widget = 11;\n    let delta = 2;\n}",
                    "new_string": "{\n    let target_widget = 20;\n}"
                }),
                "s1",
                "r1",
            )
            .await;
        assert!(!err.success);
        let msg = err.error.as_deref().unwrap();
        assert!(msg.contains("Closest match near line 6"), "{msg}");
        assert!(msg.contains("L6:     let target_widget = 10;"), "{msg}");
    }

    #[tokio::test]
    async fn zero_match_handles_empty_minified_and_multibyte_utf8_files_safely() {
        let h = EditHarness::new();

        // 1. Empty file.
        fs::write(h.root.join("empty.txt"), "").unwrap();
        assert!(h.read_file("empty.txt", "s1").await.success);
        let empty_err = h
            .edit_file(
                json!({
                    "path": h.path("empty.txt"),
                    "old_string": "anything",
                    "new_string": "else"
                }),
                "s1",
                "r1",
            )
            .await;
        assert!(!empty_err.success);
        let empty_msg = empty_err.error.as_deref().unwrap();
        assert!(empty_msg.contains("0 matches"), "{empty_msg}");
        assert!(empty_msg.contains("File is empty"), "{empty_msg}");

        // 2. Huge minified single-line file stays bounded.
        let minified = format!("const target = 1;{}", "a".repeat(10_000));
        fs::write(h.root.join("min.js"), &minified).unwrap();
        assert!(h.read_file("min.js", "s1").await.success);
        let min_err = h
            .edit_file(
                json!({
                    "path": h.path("min.js"),
                    "old_string": "const target = 2;",
                    "new_string": "const target = 3;"
                }),
                "s1",
                "r2",
            )
            .await;
        assert!(!min_err.success);
        let min_msg = min_err.error.as_deref().unwrap();
        assert!(min_msg.contains("L1: const target = 1;"), "{min_msg}");
        assert!(min_msg.contains("..."), "{min_msg}");
        assert!(
            min_msg.len() < 1200,
            "minified diagnostic should remain bounded, got {} bytes",
            min_msg.len()
        );

        // 3. Multi-byte UTF-8 (emoji / CJK) lines truncate cleanly on char boundaries and stay bounded.
        let wide_line = format!("let greeting = \"{}\";", "🚀日本語".repeat(80));
        let utf8_file =
            format!("{wide_line}\n{wide_line}\n{wide_line}\n{wide_line}\n{wide_line}\n");
        fs::write(h.root.join("utf8.rs"), &utf8_file).unwrap();
        assert!(h.read_file("utf8.rs", "s1").await.success);
        let utf8_err = h
            .edit_file(
                json!({
                    "path": h.path("utf8.rs"),
                    "old_string": "let greeting = \"different\";",
                    "new_string": "let greeting = \"updated\";"
                }),
                "s1",
                "r3",
            )
            .await;
        assert!(!utf8_err.success);
        let utf8_msg = utf8_err.error.as_deref().unwrap();
        assert!(utf8_msg.contains("L1: let greeting = "), "{utf8_msg}");
        assert!(
            utf8_msg.len() < 1400,
            "multi-byte UTF-8 diagnostic should remain bounded, got {} bytes",
            utf8_msg.len()
        );
    }

    #[tokio::test]
    async fn single_edit_backwards_compatible_replaces_text() {
        let h = EditHarness::new();
        fs::write(h.root.join("single.rs"), "let x = 1;\nlet y = 2;\n").unwrap();
        assert!(h.read_file("single.rs", "s1").await.success);

        let res = h
            .edit_file(
                json!({
                    "path": h.path("single.rs"),
                    "old_string": "let x = 1;",
                    "new_string": "let x = 42;"
                }),
                "s1",
                "r1",
            )
            .await;

        assert!(res.success, "expected single edit success, got {res:?}");
        let parsed: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["replacements"], 1);
        assert_eq!(parsed["message"], "Replaced 1 occurrence(s)");
        assert!(parsed.get("files").is_none());
        assert_eq!(
            fs::read_to_string(h.root.join("single.rs")).unwrap(),
            "let x = 42;\nlet y = 2;\n"
        );
    }

    #[tokio::test]
    async fn multi_edit_applies_multiple_hunks_in_arbitrary_order_atomically() {
        let h = EditHarness::new();
        let original = "\
fn alpha() -> i32 {
    let val = 1;
    val
}

fn beta() -> i32 {
    let tag = \"old\";
    let tag2 = \"old\";
    0
}

fn gamma() -> i32 {
    let result = 100;
    result
}
";
        fs::write(h.root.join("multi.rs"), original).unwrap();
        assert!(h.read_file("multi.rs", "s1").await.success);

        // Hunks intentionally listed out of file order (gamma -> alpha -> beta with replace_all).
        let res = h
            .edit_file(
                json!({
                    "path": h.path("multi.rs"),
                    "edits": [
                        {
                            "old_string": "let result = 100;",
                            "new_string": "let result = 200;"
                        },
                        {
                            "old_text": "let val = 1;",
                            "new_text": "let val = 2;"
                        },
                        {
                            "old_string": "\"old\"",
                            "new_string": "\"new\"",
                            "replace_all": true
                        }
                    ]
                }),
                "s1",
                "r1",
            )
            .await;

        assert!(res.success, "expected multi-edit success, got {res:?}");
        let parsed: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["edit_count"], 3);
        assert_eq!(parsed["file_count"], 1);
        assert_eq!(parsed["total_replacements"], 4);
        assert_eq!(parsed["files"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["files"][0]["replacements"], 4);

        let updated = fs::read_to_string(h.root.join("multi.rs")).unwrap();
        assert!(updated.contains("let val = 2;"));
        assert!(updated.contains("let tag = \"new\";"));
        assert!(updated.contains("let tag2 = \"new\";"));
        assert!(updated.contains("let result = 200;"));
        assert!(!updated.contains("\"old\""));
        assert_eq!(h.files.checkpoints("s1").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn multi_edit_batches_edits_across_multiple_files_and_supports_default_path() {
        let h = EditHarness::new();
        fs::write(
            h.root.join("a.rs"),
            "pub const A: i32 = 1;\npub const A2: i32 = 2;\n",
        )
        .unwrap();
        fs::write(h.root.join("b.rs"), "pub const B: i32 = 10;\n").unwrap();
        assert!(h.read_file("a.rs", "s1").await.success);
        assert!(h.read_file("b.rs", "s1").await.success);

        let res = h
            .edit_file(
                json!({
                    "path": h.path("a.rs"),
                    "edits": [
                        {
                            "old_string": "pub const A: i32 = 1;",
                            "new_string": "pub const A: i32 = 11;"
                        },
                        {
                            "path": h.path("b.rs"),
                            "old_string": "pub const B: i32 = 10;",
                            "new_string": "pub const B: i32 = 20;"
                        },
                        {
                            "old_string": "pub const A2: i32 = 2;",
                            "new_string": "pub const A2: i32 = 22;"
                        }
                    ]
                }),
                "s1",
                "r1",
            )
            .await;

        assert!(res.success, "expected multi-file edit success, got {res:?}");
        let parsed: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["edit_count"], 3);
        assert_eq!(parsed["file_count"], 2);
        assert_eq!(parsed["total_replacements"], 3);
        assert_eq!(
            fs::read_to_string(h.root.join("a.rs")).unwrap(),
            "pub const A: i32 = 11;\npub const A2: i32 = 22;\n"
        );
        assert_eq!(
            fs::read_to_string(h.root.join("b.rs")).unwrap(),
            "pub const B: i32 = 20;\n"
        );

        // Undo reverts both files together from the single run checkpoint.
        let undo = h.files.undo("s1", None).await.unwrap();
        assert!(
            matches!(undo, crate::files::UndoOutcome::Restored { ref restored, .. } if restored.len() == 2),
            "expected both files restored, got {undo:?}"
        );
        assert_eq!(
            fs::read_to_string(h.root.join("a.rs")).unwrap(),
            "pub const A: i32 = 1;\npub const A2: i32 = 2;\n"
        );
        assert_eq!(
            fs::read_to_string(h.root.join("b.rs")).unwrap(),
            "pub const B: i32 = 10;\n"
        );
    }

    #[tokio::test]
    async fn multi_edit_rejects_overlapping_hunks_without_modifying_file() {
        let h = EditHarness::new();
        let original = "fn demo() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n";
        fs::write(h.root.join("overlap.rs"), original).unwrap();
        assert!(h.read_file("overlap.rs", "s1").await.success);

        // Partial overlap across line 3.
        let partial = h
            .edit_file(
                json!({
                    "path": h.path("overlap.rs"),
                    "edits": [
                        {
                            "old_string": "    let a = 1;\n    let b = 2;",
                            "new_string": "    let a = 10;\n    let b = 20;"
                        },
                        {
                            "old_string": "    let b = 2;\n    let c = 3;",
                            "new_string": "    let b = 200;\n    let c = 300;"
                        }
                    ]
                }),
                "s1",
                "r1",
            )
            .await;

        assert!(!partial.success, "overlapping hunks must be rejected");
        let err = partial.error.as_deref().unwrap();
        assert!(err.contains("Overlapping edits"), "{err}");
        assert!(err.contains("edits[0]"), "{err}");
        assert!(err.contains("edits[1]"), "{err}");
        assert_eq!(
            fs::read_to_string(h.root.join("overlap.rs")).unwrap(),
            original,
            "file must remain untouched after overlap rejection"
        );
        assert!(h.files.checkpoints("s1").unwrap().is_empty());

        // Duplicate identical target span is also rejected.
        let duplicate = h
            .edit_file(
                json!({
                    "path": h.path("overlap.rs"),
                    "edits": [
                        {
                            "old_string": "let a = 1;",
                            "new_string": "let a = 10;"
                        },
                        {
                            "old_string": "let a = 1;",
                            "new_string": "let a = 20;"
                        }
                    ]
                }),
                "s1",
                "r2",
            )
            .await;

        assert!(!duplicate.success);
        let dup_err = duplicate.error.as_deref().unwrap();
        assert!(dup_err.contains("Overlapping edits"), "{dup_err}");
        assert_eq!(
            fs::read_to_string(h.root.join("overlap.rs")).unwrap(),
            original
        );
    }

    #[tokio::test]
    async fn multi_edit_rejects_mismatched_hunk_with_index_diagnostic_and_rolls_back_all_files() {
        let h = EditHarness::new();
        let orig_a = "let alpha = 1;\nlet beta = 2;\n";
        let orig_b = "let gamma = 3;\nlet delta = 4;\n";
        fs::write(h.root.join("a.rs"), orig_a).unwrap();
        fs::write(h.root.join("b.rs"), orig_b).unwrap();
        assert!(h.read_file("a.rs", "s1").await.success);
        assert!(h.read_file("b.rs", "s1").await.success);

        // Hunk 0 in a.rs matches, but hunk 1 in b.rs fails with 0 matches.
        let res = h
            .edit_file(
                json!({
                    "edits": [
                        {
                            "path": h.path("a.rs"),
                            "old_string": "let alpha = 1;",
                            "new_string": "let alpha = 99;"
                        },
                        {
                            "path": h.path("b.rs"),
                            "old_string": "let gamma = 999;",
                            "new_string": "let gamma = 30;"
                        }
                    ]
                }),
                "s1",
                "r1",
            )
            .await;

        assert!(!res.success);
        let err = res.error.as_deref().unwrap();
        assert!(err.contains("edits[1] failed"), "{err}");
        assert!(err.contains("0 matches"), "{err}");
        assert!(err.contains("L1: let gamma = 3;"), "{err}");

        // Atomic rollback: neither a.rs nor b.rs was modified.
        assert_eq!(fs::read_to_string(h.root.join("a.rs")).unwrap(), orig_a);
        assert_eq!(fs::read_to_string(h.root.join("b.rs")).unwrap(), orig_b);
        assert!(h.files.checkpoints("s1").unwrap().is_empty());

        // Unexpected occurrence count also cites hunk index and leaves file untouched.
        fs::write(h.root.join("dup.rs"), "let v = 1;\nlet v = 1;\n").unwrap();
        assert!(h.read_file("dup.rs", "s1").await.success);
        let count_err = h
            .edit_file(
                json!({
                    "path": h.path("dup.rs"),
                    "edits": [
                        {
                            "old_string": "let v = 1;",
                            "new_string": "let v = 2;"
                        }
                    ]
                }),
                "s1",
                "r2",
            )
            .await;
        assert!(!count_err.success);
        let msg = count_err.error.as_deref().unwrap();
        assert!(msg.contains("edits[0] failed"), "{msg}");
        assert!(msg.contains("matched 2 times"), "{msg}");
        assert_eq!(
            fs::read_to_string(h.root.join("dup.rs")).unwrap(),
            "let v = 1;\nlet v = 1;\n"
        );
    }

    #[tokio::test]
    async fn multi_edit_validates_argument_combinations_and_noop_batch() {
        let h = EditHarness::new();
        fs::write(h.root.join("val.rs"), "let a = 1;\nlet b = 2;\n").unwrap();
        assert!(h.read_file("val.rs", "s1").await.success);

        // Empty edits array.
        let empty = h
            .edit_file(json!({"path": h.path("val.rs"), "edits": []}), "s1", "r1")
            .await;
        assert!(!empty.success);
        assert!(
            empty
                .error
                .as_deref()
                .unwrap()
                .contains("must not be empty")
        );

        // Both edits and single-edit fields.
        let both = h
            .edit_file(
                json!({
                    "path": h.path("val.rs"),
                    "old_string": "let a = 1;",
                    "new_string": "let a = 2;",
                    "edits": [{"old_string": "let b = 2;", "new_string": "let b = 3;"}]
                }),
                "s1",
                "r2",
            )
            .await;
        assert!(!both.success);
        assert!(both.error.as_deref().unwrap().contains("not both"));

        // Missing path on an edit item when no top-level path is set.
        let no_path = h
            .edit_file(
                json!({
                    "edits": [{"old_string": "let a = 1;", "new_string": "let a = 2;"}]
                }),
                "s1",
                "r3",
            )
            .await;
        assert!(!no_path.success);
        assert!(
            no_path
                .error
                .as_deref()
                .unwrap()
                .contains("edits[0] is missing 'path'")
        );

        // Neither single-edit nor edits provided.
        let neither = h
            .edit_file(json!({"path": h.path("val.rs")}), "s1", "r4")
            .await;
        assert!(!neither.success);
        assert!(
            neither
                .error
                .as_deref()
                .unwrap()
                .contains("Missing required parameters")
        );

        // All no-op batch succeeds without writing or recording a checkpoint.
        let noop = h
            .edit_file(
                json!({
                    "path": h.path("val.rs"),
                    "edits": [
                        {"old_string": "let a = 1;", "new_string": "let a = 1;"},
                        {"old_string": "let b = 2;", "new_string": "let b = 2;"}
                    ]
                }),
                "s1",
                "r5",
            )
            .await;
        assert!(noop.success, "expected no-op batch success, got {noop:?}");
        let parsed: Value = serde_json::from_str(&noop.output).unwrap();
        assert_eq!(parsed["no_op"], true);
        assert_eq!(parsed["total_replacements"], 0);
        assert!(h.files.checkpoints("s1").unwrap().is_empty());
    }

    #[derive(Clone, Default)]
    struct SharedLogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[tokio::test]
    async fn multi_edit_emits_tracing_event_when_multiple_hunks_succeed() {
        let h = EditHarness::new();
        fs::write(h.root.join("t1.rs"), "let x = 1;\n").unwrap();
        fs::write(h.root.join("t2.rs"), "let y = 2;\n").unwrap();
        assert!(h.read_file("t1.rs", "s1").await.success);
        assert!(h.read_file("t2.rs", "s1").await.success);

        let writer = SharedLogWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(writer.clone())
            .finish();

        let (res, logged) = {
            let _guard = tracing::subscriber::set_default(subscriber);
            tracing::callsite::rebuild_interest_cache();
            let first = futures::executor::block_on(h.edit_file(
                json!({
                    "edits": [
                        {"path": h.path("t1.rs"), "old_string": "let x = 1;", "new_string": "let x = 10;"},
                        {"path": h.path("t2.rs"), "old_string": "let y = 2;", "new_string": "let y = 20;"}
                    ]
                }),
                "s1",
                "r1",
            ));
            let mut logged = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
            if logged.is_empty() {
                // Under parallel `cargo test`, another test thread with NoSubscriber can
                // register this callsite concurrently right before we hit it; rebuild the
                // interest cache now that the callsite is registered and verify again.
                tracing::callsite::rebuild_interest_cache();
                let second = futures::executor::block_on(h.edit_file(
                    json!({
                        "edits": [
                            {"path": h.path("t1.rs"), "old_string": "let x = 10;", "new_string": "let x = 11;"},
                            {"path": h.path("t2.rs"), "old_string": "let y = 20;", "new_string": "let y = 21;"}
                        ]
                    }),
                    "s1",
                    "r2",
                ));
                assert!(
                    second.success,
                    "expected second edit success, got {second:?}"
                );
                logged = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
            }
            (first, logged)
        };
        assert!(res.success, "expected success, got {res:?}");
        assert!(
            logged.contains("event=\"file_edit_multi_applied\""),
            "expected file_edit_multi_applied event in logs, got: {logged}"
        );
        assert!(logged.contains("edit_count=2"), "{logged}");
        assert!(logged.contains("file_count=2"), "{logged}");
    }

    #[test]
    fn schema_exposes_single_and_multi_edit_parameters() {
        let tool = FileEditTool::default();
        assert_eq!(tool.name(), "file_edit");
        assert!(tool.description().contains("edits"));
        let schema = tool.parameters();
        assert_eq!(schema["type"], "object");
        assert!(schema.get("oneOf").is_none());
        assert!(schema.get("anyOf").is_none());
        assert!(schema.get("$defs").is_none());

        let props = schema["properties"].as_object().unwrap();
        for expected in [
            "path",
            "old_string",
            "new_string",
            "expected_replacements",
            "replace_all",
            "edits",
        ] {
            assert!(
                props.contains_key(expected),
                "missing file_edit parameter {expected}"
            );
        }
        let item_props = props["edits"]["items"]["properties"].as_object().unwrap();
        for expected in [
            "path",
            "old_string",
            "new_string",
            "expected_replacements",
            "replace_all",
        ] {
            assert!(
                item_props.contains_key(expected),
                "missing file_edit edits[] item parameter {expected}"
            );
        }

        let tool_def = serde_json::json!({
            "type": "function",
            "function": {
                "name": tool.name(),
                "description": tool.description(),
                "parameters": schema
            }
        });
        let serialized = serde_json::to_string(&tool_def).unwrap();
        assert!(
            serialized.len() <= 1250,
            "file_edit tool definition grew too large: {} bytes",
            serialized.len()
        );
    }
}
