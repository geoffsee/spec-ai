//! Conversions between Spec-AI types and ACP v1 wire schema types.

use std::path::{Path, PathBuf};

use agent_client_protocol::Error;
use agent_client_protocol::v1::schema as v1;
use base64::Engine as _;
use spec_ai_core::agent::{ImageAttachment, SafetyLimitHit};

/// Normalized user prompt extracted from an ACP `session/prompt` request.
#[derive(Debug, Clone)]
pub struct ConvertedPrompt {
    /// Combined textual prompt including inline resource context.
    pub text: String,
    /// Decoded binary image attachments, when present.
    pub images: Vec<ImageAttachment>,
}

/// Convert ACP v1 `ContentBlock` items into Spec-AI text and image inputs.
pub fn extract_prompt_input(blocks: &[v1::ContentBlock]) -> Result<ConvertedPrompt, Error> {
    if blocks.is_empty() {
        return Err(Error::invalid_params().data("prompt must contain at least one content block"));
    }

    let mut parts: Vec<String> = Vec::with_capacity(blocks.len());
    let mut images: Vec<ImageAttachment> = Vec::new();

    for block in blocks {
        match block {
            v1::ContentBlock::Text(text) => {
                if !text.text.is_empty() {
                    parts.push(text.text.clone());
                }
            },
            v1::ContentBlock::ResourceLink(link) => {
                let mut entry = format!("[Referenced resource: {} ({})]", link.name, link.uri);
                if let Some(desc) = &link.description
                    && !desc.trim().is_empty()
                {
                    entry.push_str(&format!(" — {}", desc.trim()));
                }
                parts.push(entry);
            },
            v1::ContentBlock::Resource(embedded) => match &embedded.resource {
                v1::EmbeddedResourceResource::TextResourceContents(res) => {
                    parts.push(format!(
                        "<resource uri=\"{}\">\n{}\n</resource>",
                        res.uri, res.text
                    ));
                },
                v1::EmbeddedResourceResource::BlobResourceContents(blob) => {
                    if let Some(mime) = &blob.mime_type
                        && mime.starts_with("image/")
                    {
                        let data = decode_base64(&blob.blob)?;
                        images.push(ImageAttachment {
                            mime: mime.clone(),
                            data,
                        });
                    } else {
                        let mime = blob
                            .mime_type
                            .as_deref()
                            .unwrap_or("application/octet-stream");
                        parts.push(format!("[Embedded binary resource: {} ({mime})]", blob.uri));
                    }
                },
                _ => {
                    parts.push("[Embedded resource]".to_string());
                },
            },
            v1::ContentBlock::Image(image) => {
                let data = decode_base64(&image.data)?;
                images.push(ImageAttachment {
                    mime: image.mime_type.clone(),
                    data,
                });
            },
            v1::ContentBlock::Audio(_) => {
                return Err(Error::invalid_params().data("audio content blocks are not supported"));
            },
            _ => {
                return Err(Error::invalid_params().data("unsupported content block variant"));
            },
        }
    }

    let mut text = parts.join("\n\n");
    if text.trim().is_empty() {
        if images.is_empty() {
            return Err(
                Error::invalid_params().data("prompt must contain non-empty text or image content")
            );
        }
        text = "[Image attachment]".to_string();
    }

    Ok(ConvertedPrompt { text, images })
}

fn decode_base64(encoded: &str) -> Result<Vec<u8>, Error> {
    let trimmed = encoded.trim();
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .map_err(|err| Error::invalid_params().data(format!("invalid base64 payload: {err}")))
}

/// Map a Spec-AI tool name to an ACP `ToolKind` hint for editor UIs.
pub fn infer_tool_kind(tool_name: &str) -> v1::ToolKind {
    match tool_name {
        "file_read" | "file_extract" | "mcp_read_resource" | "mcp_list_resources" => {
            v1::ToolKind::Read
        },
        "file_write" | "file_edit" => v1::ToolKind::Edit,
        "grep" | "rg" | "search" | "web_search" => v1::ToolKind::Search,
        "web_scraper" => v1::ToolKind::Fetch,
        "shell" | "bash" => v1::ToolKind::Execute,
        "graph" | "generate_code" => v1::ToolKind::Think,
        _ => v1::ToolKind::Other,
    }
}

/// Build a concise human-readable title for an ACP tool call card.
pub fn format_tool_title(tool_name: &str, args: &serde_json::Value) -> String {
    if let Some(path) = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(serde_json::Value::as_str)
        && !path.is_empty()
    {
        return format!("{tool_name}: {path}");
    }
    if let Some(cmd) = args.get("command").and_then(serde_json::Value::as_str)
        && !cmd.trim().is_empty()
    {
        let single_line = cmd.lines().next().unwrap_or("").trim();
        let preview: String = single_line.chars().take(60).collect();
        let ellipsis = if single_line.chars().count() > 60 {
            "…"
        } else {
            ""
        };
        return format!("{tool_name}: {preview}{ellipsis}");
    }
    tool_name.to_string()
}

/// Extract absolute file locations referenced by a tool call for editor follow-along.
pub fn extract_tool_locations(
    tool_name: &str,
    args: &serde_json::Value,
    cwd: &Path,
) -> Vec<v1::ToolCallLocation> {
    if !matches!(
        tool_name,
        "file_read" | "file_write" | "file_edit" | "file_extract" | "grep" | "rg" | "search"
    ) {
        return Vec::new();
    }
    let Some(raw_path) = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("root"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Vec::new();
    };
    let candidate = Path::new(raw_path);
    let abs: PathBuf = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    let mut loc = v1::ToolCallLocation::new(abs);
    let one_based_line =
        if let Some(offset) = args.get("offset").and_then(serde_json::Value::as_u64) {
            offset.checked_add(1).and_then(|n| u32::try_from(n).ok())
        } else {
            args.get("line")
                .and_then(serde_json::Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0)
        };
    if let Some(line) = one_based_line {
        loc = loc.line(line);
    }
    vec![loc]
}

/// Extract the process `exit_code` from a `bash`/`shell` tool result payload, if present.
///
/// Preserves non-zero exit codes in ACP `rawOutput` metadata even when the tool
/// itself executed cleanly (`status: "completed"`).
pub fn extract_shell_exit_code(
    tool_name: &str,
    output: Option<&str>,
    error: Option<&str>,
) -> Option<i32> {
    if !matches!(tool_name, "bash" | "shell") {
        return None;
    }
    output
        .or(error)
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text.trim()).ok())
        .and_then(|val| val.get("exit_code")?.as_i64())
        .and_then(|code| i32::try_from(code).ok())
}

/// Map a Spec-AI model/safety finish reason to an ACP `StopReason`.
pub fn map_stop_reason(finish_reason: Option<&str>) -> v1::StopReason {
    let Some(reason) = finish_reason else {
        return v1::StopReason::EndTurn;
    };
    let normalized = reason.trim().to_ascii_lowercase();
    if normalized == "length"
        || normalized == "max_tokens"
        || normalized.starts_with("safety_limit:max_total_tokens")
        || normalized.starts_with("safety_limit:max_uncached_tokens")
    {
        v1::StopReason::MaxTokens
    } else if normalized.starts_with("safety_limit:") {
        v1::StopReason::MaxTurnRequests
    } else if normalized == "refusal" || normalized == "content_filter" {
        v1::StopReason::Refusal
    } else {
        v1::StopReason::EndTurn
    }
}

/// Build the structured `_meta.safetyLimit` JSON payload for an ACP `session/prompt`
/// response when a turn stopped due to a safety limit.
///
/// Prefers the structured [`SafetyLimitHit`] (including `configured`, `observed`,
/// and `message`) and falls back to parsing `safety_limit:<name>` from `finish_reason`
/// when `limit_hit` is absent. Returns `None` for normal or non-safety stops.
pub fn extract_safety_limit_meta(
    finish_reason: Option<&str>,
    limit_hit: Option<&SafetyLimitHit>,
) -> Option<serde_json::Value> {
    if let Some(hit) = limit_hit {
        return Some(serde_json::json!({
            "limit": hit.limit,
            "configured": hit.configured,
            "observed": hit.observed,
            "message": hit.message,
        }));
    }
    let normalized = finish_reason?.trim().to_ascii_lowercase();
    let limit = normalized.strip_prefix("safety_limit:")?.trim();
    if limit.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "limit": limit,
    }))
}

/// Format a millisecond Unix epoch timestamp as ISO 8601 / RFC 3339 UTC.
pub fn format_timestamp_ms(timestamp_ms: i64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(timestamp_ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// Derive a concise session title from the first non-empty line of a user message.
pub fn derive_session_title(text: &str) -> Option<String> {
    const MAX_CHARS: usize = 60;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut title: String = line.chars().take(MAX_CHARS).collect();
    if line.chars().count() > MAX_CHARS {
        title.push('…');
    }
    Some(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_resources_and_images_from_content_blocks() {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n");
        let blocks = vec![
            v1::ContentBlock::Text(v1::TextContent::new("Inspect this module")),
            v1::ContentBlock::ResourceLink(
                v1::ResourceLink::new("lib.rs", "file:///repo/src/lib.rs")
                    .description("crate entrypoint"),
            ),
            v1::ContentBlock::Resource(v1::EmbeddedResource::new(
                v1::EmbeddedResourceResource::TextResourceContents(v1::TextResourceContents::new(
                    "pub fn add(a: i32, b: i32) -> i32 { a + b }",
                    "file:///repo/src/lib.rs",
                )),
            )),
            v1::ContentBlock::Image(v1::ImageContent::new(png_b64, "image/png")),
        ];

        let converted = extract_prompt_input(&blocks).unwrap();
        assert!(converted.text.contains("Inspect this module"));
        assert!(converted.text.contains(
            "[Referenced resource: lib.rs (file:///repo/src/lib.rs)] — crate entrypoint"
        ));
        assert!(converted.text.contains("pub fn add"));
        assert_eq!(converted.images.len(), 1);
        assert_eq!(converted.images[0].mime, "image/png");
        assert_eq!(converted.images[0].data, b"\x89PNG\r\n");
    }

    #[test]
    fn rejects_empty_or_invalid_prompt_blocks() {
        assert!(extract_prompt_input(&[]).is_err());
        assert!(
            extract_prompt_input(&[v1::ContentBlock::Text(v1::TextContent::new("   "))]).is_err()
        );
        assert!(
            extract_prompt_input(&[v1::ContentBlock::Image(v1::ImageContent::new(
                "%%%not-base64%%%",
                "image/png"
            ))])
            .is_err()
        );
    }

    #[test]
    fn maps_tool_kinds_locations_and_stop_reasons() {
        assert_eq!(infer_tool_kind("file_read"), v1::ToolKind::Read);
        assert_eq!(infer_tool_kind("file_edit"), v1::ToolKind::Edit);
        assert_eq!(infer_tool_kind("rg"), v1::ToolKind::Search);
        assert_eq!(infer_tool_kind("shell"), v1::ToolKind::Execute);

        let args = serde_json::json!({ "path": "src/main.rs", "line": 42 });
        let locs = extract_tool_locations("file_read", &args, Path::new("/workspace/app"));
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, PathBuf::from("/workspace/app/src/main.rs"));
        assert_eq!(locs[0].line, Some(42));
        assert_eq!(
            format_tool_title("file_read", &args),
            "file_read: src/main.rs"
        );

        let zero_offset = serde_json::json!({ "path": "src/main.rs", "offset": 0, "limit": 20 });
        let zero_locs =
            extract_tool_locations("file_read", &zero_offset, Path::new("/workspace/app"));
        assert_eq!(zero_locs[0].line, Some(1));

        let nonzero_offset = serde_json::json!({ "path": "src/main.rs", "offset": 41, "limit": 1 });
        let nonzero_locs =
            extract_tool_locations("file_read", &nonzero_offset, Path::new("/workspace/app"));
        assert_eq!(nonzero_locs[0].line, Some(42));

        assert_eq!(map_stop_reason(Some("stop")), v1::StopReason::EndTurn);
        assert_eq!(map_stop_reason(Some("length")), v1::StopReason::MaxTokens);
        assert_eq!(
            map_stop_reason(Some("safety_limit:max_total_tokens_per_run")),
            v1::StopReason::MaxTokens
        );
        assert_eq!(
            map_stop_reason(Some("safety_limit:max_uncached_tokens_per_run")),
            v1::StopReason::MaxTokens
        );
        assert_eq!(
            map_stop_reason(Some("safety_limit:max_tool_calls_per_run")),
            v1::StopReason::MaxTurnRequests
        );
        assert_eq!(map_stop_reason(Some("refusal")), v1::StopReason::Refusal);
    }

    #[test]
    fn extracts_shell_exit_code_only_for_shell_tools_with_json_payload() {
        let nonzero = r#"{"command":"cargo test","stdout":"","stderr":"failed","exit_code":1,"duration_ms":42}"#;
        assert_eq!(
            extract_shell_exit_code("bash", Some(nonzero), None),
            Some(1)
        );
        assert_eq!(
            extract_shell_exit_code("shell", Some(nonzero), None),
            Some(1)
        );
        assert_eq!(
            extract_shell_exit_code("bash", None, Some("Command timed out after 1000 ms")),
            None
        );
        assert_eq!(
            extract_shell_exit_code("file_read", Some(nonzero), None),
            None
        );
    }

    #[test]
    fn extracts_safety_limit_meta_from_structured_hit_and_fallback() {
        let cases = [
            (
                "max_tool_output_bytes",
                65_536_u64,
                120_000_u64,
                v1::StopReason::MaxTurnRequests,
            ),
            (
                "max_repeated_tool_calls",
                3_u64,
                4_u64,
                v1::StopReason::MaxTurnRequests,
            ),
            (
                "max_tool_loop_iterations",
                12_u64,
                13_u64,
                v1::StopReason::MaxTurnRequests,
            ),
            (
                "max_total_tokens_per_run",
                100_000_u64,
                104_320_u64,
                v1::StopReason::MaxTokens,
            ),
        ];

        for (limit, configured, observed, expected_stop) in cases {
            let hit = SafetyLimitHit {
                limit: limit.to_string(),
                configured,
                observed,
                message: format!(
                    "Stopped because recursion/cost safety limit was reached: {limit} (configured {configured}, observed {observed})."
                ),
            };
            let finish_reason = hit.finish_reason();
            assert_eq!(map_stop_reason(Some(&finish_reason)), expected_stop);
            assert_eq!(
                extract_safety_limit_meta(Some(&finish_reason), Some(&hit)),
                Some(serde_json::json!({
                    "limit": limit,
                    "configured": configured,
                    "observed": observed,
                    "message": hit.message,
                }))
            );
        }

        // Fallback when only finish_reason carries the safety_limit prefix.
        assert_eq!(
            extract_safety_limit_meta(Some("safety_limit:max_model_calls_per_run"), None),
            Some(serde_json::json!({
                "limit": "max_model_calls_per_run",
            }))
        );

        // Omitted for normal and non-safety stop reasons.
        assert_eq!(extract_safety_limit_meta(None, None), None);
        assert_eq!(extract_safety_limit_meta(Some("stop"), None), None);
        assert_eq!(extract_safety_limit_meta(Some("length"), None), None);
        assert_eq!(extract_safety_limit_meta(Some("refusal"), None), None);
        assert_eq!(extract_safety_limit_meta(Some("safety_limit:"), None), None);
    }
}
