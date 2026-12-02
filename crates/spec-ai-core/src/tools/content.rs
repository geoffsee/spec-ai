//! Bounded, serializable multimodal tool content. Blob references are
//! content-addressed filenames under the project store's `blobs` directory.
use super::ToolResult;
use crate::agent::model::ImageAttachment;
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub const MAX_BLOCK_BYTES: usize = 5 * 1024 * 1024;
const MAX_RESULT_BYTES: usize = 20 * 1024 * 1024;
const INLINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    Text {
        text: String,
    },
    Image {
        mime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob_ref: Option<String>,
        size_bytes: usize,
    },
    Resource {
        uri: String,
        mime: Option<String>,
        text: Option<String>,
        blob: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob_ref: Option<String>,
        size_bytes: usize,
    },
}

impl ToolContent {
    pub fn placeholder(&self, source: &str, supported: bool) -> String {
        match self {
            Self::Text { text } => text.clone(),
            Self::Image {
                mime, size_bytes, ..
            } => format!(
                "[image {mime} {size_bytes} bytes from {source}: {}]",
                if supported {
                    "attached"
                } else {
                    "not supported by this provider"
                }
            ),
            Self::Resource {
                uri,
                mime,
                size_bytes,
                text,
                ..
            } => format!(
                "[resource {} {size_bytes} bytes uri={uri} from {source}]{}",
                mime.as_deref().unwrap_or("application/octet-stream"),
                text.as_ref().map(|s| format!("\n{s}")).unwrap_or_default()
            ),
        }
    }

    fn binary(&self) -> Option<&str> {
        match self {
            Self::Image { data, .. } => data.as_deref(),
            Self::Resource { blob, .. } => blob.as_deref(),
            _ => None,
        }
    }

    fn reference(&self) -> Option<&str> {
        match self {
            Self::Image { blob_ref, .. } | Self::Resource { blob_ref, .. } => blob_ref.as_deref(),
            _ => None,
        }
    }

    fn bytes(&self, root: Option<&Path>) -> Option<Vec<u8>> {
        if let Some(data) = self.binary() {
            if data.len() > MAX_BLOCK_BYTES.div_ceil(3) * 4 {
                return None;
            }
            return STANDARD
                .decode(data)
                .ok()
                .filter(|b| b.len() <= MAX_BLOCK_BYTES);
        }
        let reference = self.reference()?;
        // Never read a server-supplied path: only our own blake3 filenames.
        if reference.len() != 64 || !reference.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let path = root?.join(reference);
        if std::fs::metadata(&path).ok()?.len() > MAX_BLOCK_BYTES as u64 {
            return None;
        }
        std::fs::read(path).ok()
    }
}

impl ToolResult {
    /// Move large binaries out of JSON rows. The root is supplied by the
    /// application, never by tool arguments or a remote server.
    pub fn store_blobs(&mut self, root: &Path) -> Result<()> {
        for block in &mut self.content {
            let Some(data) = block.bytes(None) else {
                continue;
            };
            if data.len() <= INLINE_BYTES {
                continue;
            }
            std::fs::create_dir_all(root)?;
            let hash = blake3::hash(&data).to_hex().to_string();
            let path = root.join(&hash);
            if !path.exists() {
                std::fs::write(path, &data)?;
            }
            match block {
                ToolContent::Image { data, blob_ref, .. } => {
                    *data = None;
                    *blob_ref = Some(hash);
                },
                ToolContent::Resource { blob, blob_ref, .. } => {
                    *blob = None;
                    *blob_ref = Some(hash);
                },
                _ => {},
            }
        }
        Ok(())
    }

    pub fn images(&self, root: Option<&Path>) -> Vec<ImageAttachment> {
        self.content
            .iter()
            .filter_map(|block| match block {
                ToolContent::Image { mime, .. } => block.bytes(root).map(|data| ImageAttachment {
                    mime: mime.clone(),
                    data,
                }),
                _ => None,
            })
            .collect()
    }

    pub fn provider_fallback(&self, source: &str, supports_images: bool) -> String {
        self.content
            .iter()
            .filter(|b| !matches!(b, ToolContent::Text { .. }))
            .map(|b| b.placeholder(source, supports_images))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn bounded_text(text: &str) -> String {
    if text.len() <= MAX_BLOCK_BYTES {
        return text.to_string();
    }
    let mut end = MAX_BLOCK_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated: MCP block exceeds 5 MB]", &text[..end])
}

pub fn from_mcp(response: Value, source: &str) -> ToolResult {
    let failed = response["isError"].as_bool().unwrap_or(false);
    let mut result = ToolResult::success("");
    result.success = !failed;
    let mut total = 0;
    for item in response["content"]
        .as_array()
        .into_iter()
        .flatten()
        .take(100)
    {
        let block = match item["type"].as_str().unwrap_or("") {
            "text" => ToolContent::Text {
                text: bounded_text(item["text"].as_str().unwrap_or("")),
            },
            "image" => {
                let encoded = item["data"].as_str().unwrap_or("");
                let data = if encoded.len() <= MAX_BLOCK_BYTES.div_ceil(3) * 4 {
                    STANDARD
                        .decode(encoded)
                        .ok()
                        .filter(|b| b.len() <= MAX_BLOCK_BYTES)
                } else {
                    None
                };
                match data {
                    Some(data) => ToolContent::Image {
                        mime: item["mimeType"]
                            .as_str()
                            .unwrap_or("application/octet-stream")
                            .to_string(),
                        size_bytes: data.len(),
                        data: Some(STANDARD.encode(data)),
                        blob_ref: None,
                    },
                    None => ToolContent::Text {
                        text: "[image omitted: invalid base64 or exceeds 5 MB]".into(),
                    },
                }
            },
            "resource" => {
                let r = &item["resource"];
                let text = r["text"].as_str().map(bounded_text);
                let blob = r["blob"].as_str().and_then(|b| {
                    (b.len() <= MAX_BLOCK_BYTES.div_ceil(3) * 4)
                        .then(|| STANDARD.decode(b).ok())
                        .flatten()
                        .filter(|b| b.len() <= MAX_BLOCK_BYTES)
                });
                if r["blob"].is_string() && blob.is_none() {
                    ToolContent::Text {
                        text: "[resource blob omitted: invalid base64 or exceeds 5 MB]".into(),
                    }
                } else {
                    ToolContent::Resource {
                        uri: bounded_text(r["uri"].as_str().unwrap_or("")),
                        mime: r["mimeType"].as_str().map(str::to_string),
                        size_bytes: text
                            .as_ref()
                            .map(String::len)
                            .unwrap_or_else(|| blob.as_ref().map(Vec::len).unwrap_or(0)),
                        text,
                        blob: blob.map(|b| STANDARD.encode(b)),
                        blob_ref: None,
                    }
                }
            },
            "resource_link" => ToolContent::Resource {
                uri: bounded_text(item["uri"].as_str().unwrap_or("")),
                mime: item["mimeType"].as_str().map(str::to_string),
                text: None,
                blob: None,
                blob_ref: None,
                size_bytes: 0,
            },
            _ => ToolContent::Text {
                text: "[unsupported MCP content block]".into(),
            },
        };
        total += serde_json::to_vec(&block).map(|b| b.len()).unwrap_or(0);
        if total > MAX_RESULT_BYTES {
            result.content.push(ToolContent::Text {
                text: "[truncated: MCP result exceeds 20 MB]".into(),
            });
            break;
        }
        result.content.push(block);
    }
    if response["content"]
        .as_array()
        .is_some_and(|a| a.len() > 100)
    {
        result.content.push(ToolContent::Text {
            text: "[truncated: more than 100 MCP content blocks]".into(),
        });
    }
    if let Some(structured) = response.get("structuredContent").filter(|v| !v.is_null()) {
        if serde_json::to_vec(structured).is_ok_and(|b| b.len() <= MAX_BLOCK_BYTES) {
            result.structured_content = Some(structured.clone());
        } else {
            result.content.push(ToolContent::Text {
                text: "[structured content omitted: exceeds 5 MB]".into(),
            });
        }
    }
    result.output = result
        .content
        .iter()
        .map(|b| b.placeholder(source, false))
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(structured) = &result.structured_content {
        result
            .output
            .push_str(&format!("\nStructured content:\n{structured}"));
    }
    if failed {
        result.error = Some("MCP tool reported an error; see output".into());
    }
    result
}
