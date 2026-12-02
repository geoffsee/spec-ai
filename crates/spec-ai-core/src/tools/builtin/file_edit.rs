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
        let output = FileEditOutput {
            path: outcome.path.to_string_lossy().into_owned(),
            replacements: outcome.replacements,
            message: format!("Replaced {} occurrence(s)", outcome.replacements),
            warning: outcome.checkpoint_warning,
        };
        Ok(ToolResult::success(
            serde_json::to_string(&output).context("Failed to serialize file_edit output")?,
        ))
    }
}
