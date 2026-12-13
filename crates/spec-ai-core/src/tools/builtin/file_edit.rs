use crate::files::{EditRequest, FileScope, FileService};
use crate::tools::{Tool, ToolExecutionContext, ToolResult};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct FileEditArgs {
    path: String,
    old_string: String,
    new_string: String,
    expected_replacements: Option<usize>,
    #[serde(default)]
    replace_all: bool,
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

/// Exact search-and-replace edits on text files.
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
        "Edits a text file by replacing an exact old_string with new_string. Read the whole file with file_read first in this session. Fails when old_string is not found or matches a different number of times than expected_replacements (default 1); set replace_all to replace every occurrence."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative or absolute path of the file to edit"
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact text to replace, including whitespace and indentation"
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text"
                },
                "expected_replacements": {
                    "type": "integer",
                    "description": "How many occurrences old_string must match (default 1)",
                    "minimum": 1
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace every occurrence of old_string",
                    "default": false
                }
            },
            "required": ["path", "old_string", "new_string"]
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
        let outcome = match self
            .files
            .edit(
                &scope,
                EditRequest {
                    path: &args.path,
                    old_string: &args.old_string,
                    new_string: &args.new_string,
                    expected_replacements: args.expected_replacements,
                    replace_all: args.replace_all,
                },
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(e) => return Ok(ToolResult::failure(format!("{e:#}"))),
        };
        let message = if outcome.no_op {
            "No changes needed: file already matches the requested text.".to_string()
        } else {
            format!("Replaced {} occurrence(s)", outcome.replacements)
        };
        let output = FileEditOutput {
            path: outcome.path.to_string_lossy().into_owned(),
            replacements: outcome.replacements,
            no_op: outcome.no_op,
            message,
            warning: outcome.checkpoint_warning,
        };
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
}
