use crate::tools::{Tool, ToolResult};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
struct FileExtractArgs {
    path: String,
    #[serde(default)]
    include_metadata: bool,
    #[serde(default)]
    xml_output: bool,
    #[serde(default)]
    max_chars: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FileExtractOutput {
    path: String,
    content: String,
    metadata: Option<HashMap<String, Vec<String>>>,
}

/// Extracts text files and text-based PDFs directly, and OCRs images with Nemotron.
pub struct FileExtractTool;

impl Default for FileExtractTool {
    fn default() -> Self {
        Self::new()
    }
}

impl FileExtractTool {
    pub fn new() -> Self {
        Self
    }

    fn normalize_path(&self, input: &str) -> Result<PathBuf> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("file_extract requires a valid path"));
        }
        Ok(PathBuf::from(trimmed))
    }
}

#[async_trait]
impl Tool for FileExtractTool {
    fn name(&self) -> &str {
        "file_extract"
    }

    fn is_read_only(&self, _args: &Value) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Extracts text from text files and PDFs, and performs local OCR on images with Nemotron OCR v2"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Relative or absolute path to extract" },
                "include_metadata": { "type": "boolean", "default": false },
                "xml_output": { "type": "boolean", "description": "Deprecated; extraction always returns plain text", "default": false },
                "max_chars": { "type": "integer", "minimum": 1 }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let args: FileExtractArgs =
            serde_json::from_value(args).context("Failed to parse file_extract arguments")?;
        let path = self.normalize_path(&args.path)?;
        let metadata =
            fs::metadata(&path).with_context(|| format!("File not found: {}", path.display()))?;
        if !metadata.is_file() {
            return Ok(ToolResult::failure(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        if args.max_chars.is_some_and(|limit| limit <= 0) {
            return Ok(ToolResult::failure(
                "max_chars must be greater than zero".to_string(),
            ));
        }
        let display_path = path.to_string_lossy().into_owned();
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let path_for_task = path.clone();
        let mut content = tokio::task::spawn_blocking(move || -> Result<String> {
            match extension.as_str() {
                "png" | "jpg" | "jpeg" | "tif" | "tiff" | "bmp" | "gif" | "webp" => {
                    crate::ocr::extract_image(&path_for_task)
                },
                "pdf" => {
                    pdf_extract::extract_text(&path_for_task).context("Failed to extract PDF text")
                },
                _ => fs::read_to_string(&path_for_task)
                    .context("Unsupported binary document or invalid UTF-8 text file"),
            }
        })
        .await
        .context("Extraction task failed")??;
        if let Some(limit) = args.max_chars {
            content = content.chars().take(limit as usize).collect();
        }
        let extracted_metadata = args
            .include_metadata
            .then(|| HashMap::from([("size".to_string(), vec![metadata.len().to_string()])]));
        let output = FileExtractOutput {
            path: display_path,
            content,
            metadata: extracted_metadata,
        };
        Ok(ToolResult::success(serde_json::to_string(&output)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn name_and_description() {
        let tool = FileExtractTool::new();
        assert_eq!(tool.name(), "file_extract");
        assert!(tool.description().contains("Nemotron"));
    }

    #[tokio::test]
    async fn parameters_require_path() {
        let params = FileExtractTool::new().parameters();
        assert!(
            params["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "path")
        );
    }

    #[tokio::test]
    async fn invalid_max_chars_returns_failure() {
        let tmp = NamedTempFile::new().unwrap();
        let result = FileExtractTool::new()
            .execute(serde_json::json!({
                "path": tmp.path().to_string_lossy(), "max_chars": 0
            }))
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(result.error.unwrap(), "max_chars must be greater than zero");
    }

    #[tokio::test]
    async fn extract_plain_text_file() {
        let tmp = NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "Hello, World!").unwrap();
        let result = FileExtractTool::new()
            .execute(serde_json::json!({
                "path": tmp.path().to_string_lossy()
            }))
            .await
            .unwrap();
        assert!(result.success);
        let output: FileExtractOutput = serde_json::from_str(&result.output).unwrap();
        assert!(output.content.contains("Hello, World!"));
    }

    #[tokio::test]
    async fn max_chars_counts_unicode_characters() {
        let tmp = NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "héllo").unwrap();
        let result = FileExtractTool::new()
            .execute(serde_json::json!({
                "path": tmp.path().to_string_lossy(), "max_chars": 2
            }))
            .await
            .unwrap();
        let output: FileExtractOutput = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output.content, "hé");
    }
}
