use crate::files::{FileScope, FileService, MAX_FILE_BYTES, WriteRequest};
use crate::tools::{Tool, ToolExecutionContext, ToolResult};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
enum WriteMode {
    #[default]
    Overwrite,
    Append,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
enum ContentEncoding {
    #[default]
    Text,
    Base64,
}

#[derive(Debug, Deserialize)]
struct FileWriteArgs {
    path: String,
    content: String,
    #[serde(default)]
    mode: WriteMode,
    #[serde(default)]
    encoding: ContentEncoding,
    #[serde(default = "FileWriteArgs::default_create_dirs")]
    create_dirs: bool,
}

impl FileWriteArgs {
    fn default_create_dirs() -> bool {
        true
    }
}

#[derive(Debug, serde::Serialize)]
struct FileWriteOutput {
    path: String,
    mode: &'static str,
    bytes_written: usize,
    existed: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

/// Tool for writing files to disk with safeguards
pub struct FileWriteTool {
    max_bytes: usize,
    files: Arc<FileService>,
}

impl FileWriteTool {
    pub fn new() -> Self {
        Self::with_service(Arc::new(FileService::default()))
    }

    pub fn with_service(files: Arc<FileService>) -> Self {
        Self {
            max_bytes: MAX_FILE_BYTES,
            files,
        }
    }

    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    fn decode_content(&self, args: &FileWriteArgs) -> Result<Vec<u8>> {
        let bytes = match args.encoding {
            ContentEncoding::Text => args.content.clone().into_bytes(),
            ContentEncoding::Base64 => general_purpose::STANDARD
                .decode(&args.content)
                .context("Failed to decode base64 content for file_write")?,
        };

        if bytes.len() > self.max_bytes {
            return Err(anyhow!(
                "Content exceeds maximum allowed size of {} bytes",
                self.max_bytes
            ));
        }

        Ok(bytes)
    }
}

impl Default for FileWriteTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for FileWriteTool {
    fn name(&self) -> &str {
        "file_write"
    }

    fn description(&self) -> &str {
        "Writes text or base64-decoded content to a file inside the project, creating or appending. Overwriting an existing file requires reading the whole file with file_read first in this session; prefer file_edit for small changes."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative or absolute file path to write"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                },
                "mode": {
                    "type": "string",
                    "enum": ["overwrite", "append"],
                    "description": "Overwrite (default) or append to existing files",
                    "default": "overwrite"
                },
                "encoding": {
                    "type": "string",
                    "enum": ["text", "base64"],
                    "description": "Encoding for the provided content",
                    "default": "text"
                },
                "create_dirs": {
                    "type": "boolean",
                    "description": "Create parent directories when needed",
                    "default": true
                }
            },
            "required": ["path", "content"]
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
        let args: FileWriteArgs =
            serde_json::from_value(args).context("Failed to parse file_write arguments")?;
        let bytes = match self.decode_content(&args) {
            Ok(bytes) => bytes,
            Err(e) => return Ok(ToolResult::failure(format!("{e:#}"))),
        };
        let append = matches!(args.mode, WriteMode::Append);
        let scope = FileScope::from_context(&context);
        let outcome = match self
            .files
            .write(
                &scope,
                WriteRequest {
                    path: &args.path,
                    bytes: &bytes,
                    append,
                    create_dirs: args.create_dirs,
                },
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(e) => return Ok(ToolResult::failure(format!("{e:#}"))),
        };

        let message = match (append, outcome.existed) {
            (false, true) => "File overwritten",
            (false, false) => "File created",
            (true, true) => "Content appended to existing file",
            (true, false) => "Content appended to new file",
        }
        .to_string();

        let output = FileWriteOutput {
            path: outcome.path.to_string_lossy().into_owned(),
            mode: if append { "append" } else { "overwrite" },
            bytes_written: bytes.len(),
            existed: outcome.existed,
            message,
            warning: outcome.checkpoint_warning,
        };

        Ok(ToolResult::success(
            serde_json::to_string(&output).context("Failed to serialize file_write output")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn tool_in(dir: &std::path::Path) -> FileWriteTool {
        FileWriteTool::with_service(Arc::new(FileService::new(Some(dir.to_path_buf()), None)))
    }

    #[tokio::test]
    async fn test_file_write_overwrite() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file.txt");
        let tool = tool_in(dir.path());

        let args = serde_json::json!({
            "path": path.to_string_lossy(),
            "content": "hello world",
            "create_dirs": true
        });

        let result = tool.execute(args).await.unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello world");
    }

    #[tokio::test]
    async fn test_file_write_append() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("append.txt");
        fs::write(&path, "line1\n").unwrap();
        let tool = tool_in(dir.path());

        let args = serde_json::json!({
            "path": path.to_string_lossy(),
            "content": "line2\n",
            "mode": "append"
        });

        let result = tool.execute(args).await.unwrap();
        assert!(result.success, "{:?}", result.error);
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents, "line1\nline2\n");
    }

    #[tokio::test]
    async fn test_file_write_base64() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("binary.bin");
        let tool = tool_in(dir.path());

        let args = serde_json::json!({
            "path": path.to_string_lossy(),
            "content": "AQID",
            "encoding": "base64"
        });

        let result = tool.execute(args).await.unwrap();
        assert!(result.success, "{:?}", result.error);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn create_dirs_false_rejects_missing_parent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("missing/file.txt");
        let result = tool_in(dir.path())
            .execute(serde_json::json!({
                "path": path.to_string_lossy(), "content": "x", "create_dirs": false
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("create_dirs=true"));
        assert!(!dir.path().join("missing").exists());
    }
}
