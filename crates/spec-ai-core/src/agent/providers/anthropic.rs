//! Anthropic Model Provider
//!
//! Integration with Anthropic's API (Claude models).
//! Supports Claude 3 family models including Opus, Sonnet, and Haiku.

use crate::agent::model::{
    GenerationConfig, ImageAttachment, ModelProvider, ModelResponse, ModelStreamItem, ProviderKind,
    ProviderMetadata, TokenUsage, ToolCall, parse_thinking_tokens,
};
use anyhow::{Result, anyhow};
use async_stream::stream;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::Stream;
use serde::{Deserialize, Serialize};
use std::pin::Pin;

const ANTHROPIC_API_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const MAX_CACHE_CONTROL_BREAKPOINTS: usize = 4;

/// Cache control marker for Anthropic prompt caching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: String,
}

impl CacheControl {
    /// Create an ephemeral prompt-caching breakpoint (`{"type": "ephemeral"}`).
    pub fn ephemeral() -> Self {
        Self {
            kind: "ephemeral".to_string(),
        }
    }
}

/// System content block in an Anthropic Messages API request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SystemBlock {
    #[serde(rename = "type")]
    block_type: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// Message in an Anthropic conversation
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    role: String,
    content: serde_json::Value,
}

/// Tool definition for Anthropic function calling
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// Serialized tool definition with optional prompt-caching breakpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RequestTool {
    name: String,
    description: String,
    input_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// Anthropic API request
#[derive(Debug, Clone, Serialize)]
struct AnthropicRequest {
    model: String,
    messages: Vec<Message>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<SystemBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<RequestTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

/// Content block in Anthropic response
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
}

/// Anthropic API response
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct AnthropicResponse {
    id: String,
    model: String,
    content: Vec<ContentBlock>,
    stop_reason: Option<String>,
    usage: Usage,
}

/// Token usage in Anthropic response
#[derive(Debug, Clone, Deserialize)]
struct Usage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
}

impl Usage {
    /// Convert Anthropic API usage into normalized [`TokenUsage`].
    ///
    /// Anthropic reports `input_tokens` excluding `cache_creation_input_tokens` and
    /// `cache_read_input_tokens`, so both are added into `prompt_tokens` and `total_tokens`.
    fn to_token_usage(&self) -> TokenUsage {
        let cache_creation_input_tokens = self.cache_creation_input_tokens.unwrap_or(0);
        let cache_read_input_tokens = self.cache_read_input_tokens.unwrap_or(0);
        let total_input_tokens =
            self.input_tokens + cache_creation_input_tokens + cache_read_input_tokens;

        TokenUsage {
            prompt_tokens: total_input_tokens,
            completion_tokens: self.output_tokens,
            total_tokens: total_input_tokens + self.output_tokens,
            cached_tokens: cache_read_input_tokens,
        }
    }

    /// Merge streaming `message_start` and `message_delta` usage into normalized [`TokenUsage`].
    fn merge_streaming_usage(start_usage: Option<&Usage>, delta_usage: &Usage) -> TokenUsage {
        let input_tokens = if delta_usage.input_tokens > 0 {
            delta_usage.input_tokens
        } else {
            start_usage.map(|u| u.input_tokens).unwrap_or(0)
        };
        let cache_creation_input_tokens = delta_usage
            .cache_creation_input_tokens
            .or_else(|| start_usage.and_then(|u| u.cache_creation_input_tokens));
        let cache_read_input_tokens = delta_usage
            .cache_read_input_tokens
            .or_else(|| start_usage.and_then(|u| u.cache_read_input_tokens));

        Usage {
            input_tokens,
            output_tokens: delta_usage.output_tokens,
            cache_creation_input_tokens,
            cache_read_input_tokens,
        }
        .to_token_usage()
    }
}

/// Streaming event from Anthropic
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code)]
enum StreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: MessageInfo },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: usize,
        content_block: ContentBlock,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta { index: usize, delta: Delta },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop { index: usize },
    #[serde(rename = "message_delta")]
    MessageDelta { delta: MessageDelta, usage: Usage },
    #[serde(rename = "message_stop")]
    MessageStop,
    #[serde(rename = "ping")]
    Ping,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct MessageInfo {
    id: String,
    model: String,
    usage: Usage,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code)]
enum Delta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct MessageDelta {
    stop_reason: Option<String>,
}

/// Anthropic provider for Claude models
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    /// HTTP client for API requests
    client: reqwest::Client,
    /// API key for authentication
    api_key: String,
    /// Default model to use
    model: String,
    /// Optional system message for all requests
    system_message: Option<String>,
    /// Optional tools available for function calling
    tools: Option<Vec<Tool>>,
}

impl AnthropicProvider {
    /// Create a new Anthropic provider with the default configuration
    ///
    /// This will use the ANTHROPIC_API_KEY environment variable for authentication
    /// and default to the "claude-sonnet-4-6" model.
    pub fn new() -> Result<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .map_err(|_| anyhow!("ANTHROPIC_API_KEY environment variable not set"))?;

        Ok(Self {
            client: reqwest::Client::new(),
            api_key,
            model: "claude-sonnet-4-6".to_string(),
            system_message: None,
            tools: None,
        })
    }

    /// Create a new Anthropic provider with a custom API key
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            api_key: api_key.into(),
            model: "claude-sonnet-4-6".to_string(),
            system_message: None,
            tools: None,
        }
    }

    /// Set the model to use
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Set a system message to be included in all requests
    pub fn with_system_message(mut self, message: impl Into<String>) -> Self {
        self.system_message = Some(message.into());
        self
    }

    /// Set tools available for function calling (deterministically ordered by name)
    pub fn with_tools(mut self, mut tools: Vec<Tool>) -> Self {
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        self.tools = if tools.is_empty() { None } else { Some(tools) };
        self
    }

    /// Build the request for the Anthropic API
    fn build_request(
        &self,
        prompt: &str,
        config: &GenerationConfig,
        stream: bool,
    ) -> AnthropicRequest {
        let messages = vec![Message {
            role: "user".to_string(),
            content: serde_json::Value::String(prompt.to_string()),
        }];

        self.build_request_from_messages(messages, config, stream)
    }

    /// Build an Anthropic API request from explicit conversation messages with
    /// prompt-caching breakpoints attached within Anthropic's 4-breakpoint limit.
    fn build_request_from_messages(
        &self,
        mut messages: Vec<Message>,
        config: &GenerationConfig,
        stream: bool,
    ) -> AnthropicRequest {
        // Ensure pre-existing message breakpoints do not exceed Anthropic's cap.
        let mut used_breakpoints =
            trim_message_cache_control(&mut messages, MAX_CACHE_CONTROL_BREAKPOINTS);

        // 1. System prompt breakpoint (array of content blocks with cache_control on last block).
        let system = self
            .system_message
            .as_ref()
            .filter(|msg| !msg.is_empty())
            .map(|msg| {
                let cache_control = if used_breakpoints < MAX_CACHE_CONTROL_BREAKPOINTS {
                    used_breakpoints += 1;
                    Some(CacheControl::ephemeral())
                } else {
                    None
                };
                vec![SystemBlock {
                    block_type: "text".to_string(),
                    text: msg.clone(),
                    cache_control,
                }]
            });

        // 2. Final tool definition breakpoint in deterministically ordered tool list.
        let tools = self.tools.as_ref().filter(|t| !t.is_empty()).map(|tools| {
            let mut ordered: Vec<RequestTool> = tools
                .iter()
                .map(|tool| RequestTool {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    cache_control: None,
                })
                .collect();
            ordered.sort_by(|a, b| a.name.cmp(&b.name));
            if used_breakpoints < MAX_CACHE_CONTROL_BREAKPOINTS
                && let Some(last_tool) = ordered.last_mut()
            {
                last_tool.cache_control = Some(CacheControl::ephemeral());
                used_breakpoints += 1;
            }
            ordered
        });

        // 3. Stable conversation prefix / history boundary breakpoint.
        if used_breakpoints < MAX_CACHE_CONTROL_BREAKPOINTS {
            if messages.len() >= 2 {
                // Attach to the last historical message before the newest message.
                let boundary_idx = messages.len() - 2;
                if attach_cache_control_to_message(&mut messages[boundary_idx]) {
                    used_breakpoints += 1;
                }
            } else if messages.len() == 1
                && messages[0].role == "user"
                && let Some(prompt) = messages[0].content.as_str()
                && let Some(content_blocks) = build_history_content_blocks(prompt)
            {
                messages[0].content = content_blocks;
                used_breakpoints += 1;
            }
        }
        let _ = used_breakpoints;

        AnthropicRequest {
            model: self.model.clone(),
            messages,
            max_tokens: config.max_tokens.unwrap_or(2048),
            system,
            temperature: config.temperature,
            top_p: config.top_p,
            stop_sequences: config.stop_sequences.clone(),
            tools,
            stream: if stream { Some(true) } else { None },
        }
    }

    /// Parse SSE (Server-Sent Events) line
    fn parse_sse_line(line: &str) -> Option<StreamEvent> {
        if let Some(data) = line.strip_prefix("data: ") {
            serde_json::from_str(data).ok()
        } else {
            None
        }
    }
}

/// Count `cache_control` keys recursively inside a JSON value.
fn count_cache_control_in_value(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => {
            let self_count = usize::from(map.contains_key("cache_control"));
            self_count
                + map
                    .values()
                    .map(count_cache_control_in_value)
                    .sum::<usize>()
        },
        serde_json::Value::Array(items) => items.iter().map(count_cache_control_in_value).sum(),
        _ => 0,
    }
}

/// Remove `cache_control` markers from a JSON value until `remaining_to_remove` reaches zero.
fn strip_cache_control_from_value(value: &mut serde_json::Value, remaining_to_remove: &mut usize) {
    if *remaining_to_remove == 0 {
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            if map.remove("cache_control").is_some() {
                *remaining_to_remove -= 1;
                if *remaining_to_remove == 0 {
                    return;
                }
            }
            for child in map.values_mut() {
                strip_cache_control_from_value(child, remaining_to_remove);
                if *remaining_to_remove == 0 {
                    return;
                }
            }
        },
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                strip_cache_control_from_value(item, remaining_to_remove);
                if *remaining_to_remove == 0 {
                    return;
                }
            }
        },
        _ => {},
    }
}

/// Ensure pre-existing `cache_control` markers across `messages` never exceed `max_breakpoints`,
/// trimming earliest markers first when over budget, and return the resulting count.
fn trim_message_cache_control(messages: &mut [Message], max_breakpoints: usize) -> usize {
    let total: usize = messages
        .iter()
        .map(|m| count_cache_control_in_value(&m.content))
        .sum();
    if total <= max_breakpoints {
        return total;
    }

    let mut excess = total - max_breakpoints;
    for message in messages.iter_mut() {
        strip_cache_control_from_value(&mut message.content, &mut excess);
        if excess == 0 {
            break;
        }
    }
    max_breakpoints
}

/// Attach `cache_control: {"type": "ephemeral"}` to the last non-empty content block of a message.
fn attach_cache_control_to_message(message: &mut Message) -> bool {
    match &mut message.content {
        serde_json::Value::String(text) if !text.is_empty() => {
            let text = std::mem::take(text);
            message.content = serde_json::json!([
                {
                    "type": "text",
                    "text": text,
                    "cache_control": CacheControl::ephemeral(),
                }
            ]);
            true
        },
        serde_json::Value::Array(blocks) => {
            if let Some(last_obj) = blocks.iter_mut().rev().find_map(|block| {
                let obj = block.as_object_mut()?;
                let is_empty_text = obj.get("type").and_then(|v| v.as_str()) == Some("text")
                    && obj
                        .get("text")
                        .and_then(|v| v.as_str())
                        .is_some_and(str::is_empty);
                (!is_empty_text).then_some(obj)
            }) {
                if last_obj.contains_key("cache_control") {
                    return false;
                }
                last_obj.insert(
                    "cache_control".to_string(),
                    serde_json::to_value(CacheControl::ephemeral())
                        .expect("CacheControl serialization should not fail"),
                );
                true
            } else {
                false
            }
        },
        _ => false,
    }
}

/// Split a single formatted prompt at `\nuser: ` turn boundaries into stable text blocks
/// so completed historical turns preserve identical block boundaries across subsequent requests.
fn split_prompt_history_blocks(prompt: &str) -> Option<Vec<&str>> {
    const BOUNDARY: &str = "\nuser: ";
    let mut blocks = Vec::new();
    let mut start = 0;

    for (idx, _) in prompt.match_indices(BOUNDARY) {
        if idx > start && !prompt[start..idx].trim().is_empty() {
            blocks.push(&prompt[start..idx]);
            start = idx;
        }
    }

    if blocks.is_empty() || prompt[start..].trim().is_empty() {
        return None;
    }

    blocks.push(&prompt[start..]);
    Some(blocks)
}

/// Build Anthropic content blocks from a single formatted prompt, attaching
/// `cache_control: {"type": "ephemeral"}` to the last completed historical turn block.
fn build_history_content_blocks(prompt: &str) -> Option<serde_json::Value> {
    let blocks = split_prompt_history_blocks(prompt)?;
    let last_historical_idx = blocks.len() - 2;
    let content_blocks: Vec<serde_json::Value> = blocks
        .into_iter()
        .enumerate()
        .map(|(idx, text)| {
            if idx == last_historical_idx {
                serde_json::json!({
                    "type": "text",
                    "text": text,
                    "cache_control": CacheControl::ephemeral(),
                })
            } else {
                serde_json::json!({
                    "type": "text",
                    "text": text,
                })
            }
        })
        .collect();
    Some(serde_json::Value::Array(content_blocks))
}

impl Default for AnthropicProvider {
    fn default() -> Self {
        Self::new().expect("Failed to create default Anthropic provider")
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn supports_images(&self) -> bool {
        true
    }
    fn has_native_tools(&self) -> bool {
        self.tools.as_ref().is_some_and(|t| !t.is_empty())
    }
    fn with_synced_tools(
        &self,
        registry: &crate::tools::ToolRegistry,
    ) -> Option<std::sync::Arc<dyn ModelProvider>> {
        self.tools.as_ref()?;
        Some(std::sync::Arc::new(
            self.clone().with_tools(registry.to_anthropic_tools()),
        ))
    }
    fn native_tool_names(&self) -> Vec<String> {
        self.tools
            .as_ref()
            .map(|tools| tools.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default()
    }
    fn model_name(&self) -> Option<String> {
        Some(self.model.clone())
    }
    // A13: provider-level span.
    #[tracing::instrument(name = "gen_ai.anthropic.messages", skip_all, fields(gen_ai.system = "anthropic", gen_ai.operation.name = "chat"))]
    async fn generate(&self, prompt: &str, config: &GenerationConfig) -> Result<ModelResponse> {
        self.generate_with_attachments(prompt, &[], config).await
    }

    async fn generate_with_attachments(
        &self,
        prompt: &str,
        attachments: &[ImageAttachment],
        config: &GenerationConfig,
    ) -> Result<ModelResponse> {
        let mut request = self.build_request(prompt, config, false);
        if !attachments.is_empty() {
            let mut blocks = match request.messages[0].content.take() {
                serde_json::Value::Array(existing) => existing,
                serde_json::Value::String(text) => {
                    vec![serde_json::json!({"type":"text","text":text})]
                },
                other => vec![other],
            };
            for image in attachments {
                if matches!(
                    image.mime.as_str(),
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                ) {
                    blocks.push(serde_json::json!({"type":"image","source":{"type":"base64","media_type":image.mime,"data":STANDARD.encode(&image.data)}}));
                } else {
                    blocks.push(serde_json::json!({"type":"text","text":format!("[image {} {} bytes: not supported by this provider]",image.mime,image.data.len())}));
                }
            }
            request.messages[0].content = serde_json::Value::Array(blocks);
        }

        // Make the API call
        let response = self
            .client
            .post(ANTHROPIC_API_URL)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header("content-type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                crate::agent::telemetry::record_llm_error("anthropic", "request");
                anyhow!("Anthropic API request failed: {}", e)
            })?;

        // Check for HTTP errors
        if !response.status().is_success() {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow!("Anthropic API error ({}): {}", status, error_text));
        }

        // Parse the response
        let api_response: AnthropicResponse = response
            .json()
            .await
            .map_err(|e| anyhow!("Failed to parse Anthropic response: {}", e))?;

        // Extract text content and tool calls
        let mut raw_content = String::new();
        let mut tool_calls = Vec::new();

        for block in api_response.content {
            match block {
                ContentBlock::Text { text } => {
                    raw_content.push_str(&text);
                },
                ContentBlock::ToolUse { id, name, input } => {
                    tool_calls.push(ToolCall {
                        id,
                        function_name: name,
                        arguments: input,
                    });
                },
            }
        }

        // Parse thinking tokens if present
        let (reasoning, content) = parse_thinking_tokens(&raw_content);

        if api_response.usage.cache_creation_input_tokens.is_some()
            || api_response.usage.cache_read_input_tokens.is_some()
        {
            tracing::debug!(
                cache_creation_input_tokens =
                    api_response.usage.cache_creation_input_tokens.unwrap_or(0),
                cache_read_input_tokens = api_response.usage.cache_read_input_tokens.unwrap_or(0),
                "Anthropic prompt cache usage"
            );
        }

        let usage = api_response.usage.to_token_usage();

        Ok(ModelResponse {
            content,
            model: api_response.model,
            usage: Some(usage),
            finish_reason: api_response.stop_reason,
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
            reasoning,
        })
    }

    async fn stream_with_attachments(
        &self,
        prompt: &str,
        attachments: &[ImageAttachment],
        config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        if attachments.is_empty() {
            return self.stream(prompt, config).await;
        }
        let response = self
            .generate_with_attachments(prompt, attachments, config)
            .await?;
        let mut items = vec![Ok(ModelStreamItem::Content(response.content))];
        if let Some(usage) = response.usage {
            items.push(Ok(ModelStreamItem::Usage(usage)));
        }
        if let Some(reason) = response.finish_reason {
            items.push(Ok(ModelStreamItem::FinishReason(reason)));
        }
        Ok(Box::pin(futures::stream::iter(items)))
    }

    // A13: streaming span (per-request, not per-chunk).
    #[tracing::instrument(name = "gen_ai.anthropic.messages", skip_all, fields(gen_ai.system = "anthropic", gen_ai.operation.name = "stream"))]
    async fn stream(
        &self,
        prompt: &str,
        config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        let request = self.build_request(prompt, config, true);

        // Make the streaming API call
        let response = self
            .client
            .post(ANTHROPIC_API_URL)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header("content-type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                crate::agent::telemetry::record_llm_error("anthropic", "stream");
                anyhow!("Anthropic streaming API request failed: {}", e)
            })?;

        // Check for HTTP errors
        if !response.status().is_success() {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Anthropic streaming API error ({}): {}",
                status,
                error_text
            ));
        }

        // Convert the response into a stream
        let byte_stream = response.bytes_stream();

        let stream = stream! {
            use futures::StreamExt;
            use crate::agent::model::ModelStreamItem;

            let mut buffer = String::new();
            let mut line_buffer = String::new();
            let mut in_think_block = false;
            let mut think_ended = false;
            let mut start_usage: Option<Usage> = None;

            let mut stream = byte_stream;
            while let Some(result) = stream.next().await {
                match result {
                    Ok(chunk) => {
                        let chunk_str = String::from_utf8_lossy(&chunk);
                        line_buffer.push_str(&chunk_str);

                        // Process complete lines
                        while let Some(newline_pos) = line_buffer.find('\n') {
                            let line = line_buffer[..newline_pos].trim().to_string();
                            line_buffer = line_buffer[newline_pos + 1..].to_string();

                            // Parse SSE line
                            if let Some(event) = Self::parse_sse_line(&line) {
                                match event {
                                    StreamEvent::MessageStart { message } => {
                                        start_usage = Some(message.usage);
                                    }
                                    StreamEvent::ContentBlockDelta { delta: Delta::TextDelta { text }, .. } => {
                                        buffer.push_str(&text);

                                        if buffer.contains("<think>") && !in_think_block {
                                            in_think_block = true;
                                        }

                                        if buffer.contains("</think>") && in_think_block {
                                            in_think_block = false;
                                            think_ended = true;
                                            if let Some(idx) = buffer.find("</think>") {
                                                buffer = buffer[idx + "</think>".len()..].to_string();
                                            }
                                        }

                                        if !in_think_block && (think_ended || !buffer.contains("<think>")) {
                                            let output = buffer.clone();
                                            buffer.clear();
                                            if !output.is_empty() {
                                                yield Ok(ModelStreamItem::Content(output));
                                            }
                                        }
                                    }
                                    StreamEvent::MessageDelta { delta, usage } => {
                                        if let Some(reason) = delta.stop_reason {
                                            yield Ok(ModelStreamItem::FinishReason(reason));
                                        }
                                        let cache_read_input_tokens = usage
                                            .cache_read_input_tokens
                                            .or_else(|| {
                                                start_usage
                                                    .as_ref()
                                                    .and_then(|u| u.cache_read_input_tokens)
                                            });
                                        let cache_creation_input_tokens = usage
                                            .cache_creation_input_tokens
                                            .or_else(|| {
                                                start_usage
                                                    .as_ref()
                                                    .and_then(|u| u.cache_creation_input_tokens)
                                            });
                                        if cache_creation_input_tokens.is_some()
                                            || cache_read_input_tokens.is_some()
                                        {
                                            tracing::debug!(
                                                cache_creation_input_tokens =
                                                    cache_creation_input_tokens.unwrap_or(0),
                                                cache_read_input_tokens =
                                                    cache_read_input_tokens.unwrap_or(0),
                                                "Anthropic streaming prompt cache usage"
                                            );
                                        }
                                        yield Ok(ModelStreamItem::Usage(
                                            Usage::merge_streaming_usage(
                                                start_usage.as_ref(),
                                                &usage,
                                            ),
                                        ));
                                    }
                                    StreamEvent::MessageStop => {
                                        // Yield any remaining buffered content
                                        if !buffer.is_empty() && !in_think_block {
                                            yield Ok(ModelStreamItem::Content(buffer.clone()));
                                            buffer.clear();
                                        }
                                    }
                                    _ => {
                                        // Ignore other event types
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        crate::agent::telemetry::record_llm_error("anthropic", "stream");
                        yield Err(anyhow!("Stream error: {}", e));
                        break;
                    }
                }
            }

            // Yield any remaining buffered content
            if !buffer.is_empty() && !in_think_block {
                yield Ok(ModelStreamItem::Content(buffer));
            }
        };

        Ok(Box::pin(stream))
    }

    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            name: "Anthropic".to_string(),
            supported_models: vec![
                "claude-opus-4-8".to_string(),
                "claude-opus-4-7".to_string(),
                "claude-opus-4-6".to_string(),
                "claude-sonnet-4-6".to_string(),
                "claude-sonnet-4-5".to_string(),
                "claude-haiku-4-5".to_string(),
            ],
            supports_streaming: true,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anthropic_provider_creation() {
        // SAFETY: This unit test mutates a process-wide environment variable before
        // constructing the provider and does not concurrently inspect this value.
        unsafe {
            std::env::set_var("ANTHROPIC_API_KEY", "test-key");
        }
        let provider = AnthropicProvider::new().unwrap();
        assert_eq!(provider.model, "claude-sonnet-4-6");
        assert!(provider.system_message.is_none());
    }

    #[test]
    fn test_anthropic_provider_with_api_key() {
        let provider = AnthropicProvider::with_api_key("custom-key");
        assert_eq!(provider.api_key, "custom-key");
    }

    #[test]
    fn test_anthropic_provider_with_model() {
        let provider = AnthropicProvider::with_api_key("test-key").with_model("claude-opus-4-8");
        assert_eq!(provider.model, "claude-opus-4-8");
    }

    #[test]
    fn test_anthropic_provider_with_system_message() {
        let provider = AnthropicProvider::with_api_key("test-key")
            .with_system_message("You are a helpful assistant.");
        assert_eq!(
            provider.system_message,
            Some("You are a helpful assistant.".to_string())
        );
    }

    #[test]
    fn test_anthropic_provider_metadata() {
        let provider = AnthropicProvider::with_api_key("test-key");
        let metadata = provider.metadata();

        assert_eq!(metadata.name, "Anthropic");
        assert!(metadata.supports_streaming);
        assert!(
            metadata
                .supported_models
                .contains(&"claude-sonnet-4-6".to_string())
        );
        assert!(
            metadata
                .supported_models
                .contains(&"claude-opus-4-8".to_string())
        );
    }

    #[test]
    fn test_anthropic_provider_kind() {
        let provider = AnthropicProvider::with_api_key("test-key");
        assert_eq!(provider.kind(), ProviderKind::Anthropic);
    }

    #[test]
    fn test_build_request() {
        let provider =
            AnthropicProvider::with_api_key("test-key").with_system_message("System prompt");
        let config = GenerationConfig {
            temperature: Some(0.8),
            max_tokens: Some(1024),
            ..Default::default()
        };

        let request = provider.build_request("Hello", &config, false);

        assert_eq!(request.model, "claude-sonnet-4-6");
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].role, "user");
        assert_eq!(request.messages[0].content, "Hello");
        assert_eq!(
            request.system,
            Some(vec![SystemBlock {
                block_type: "text".to_string(),
                text: "System prompt".to_string(),
                cache_control: Some(CacheControl::ephemeral()),
            }])
        );
        assert_eq!(request.temperature, Some(0.8));
        assert_eq!(request.max_tokens, 1024);
        assert_eq!(request.stream, None);
    }

    #[test]
    fn test_build_request_streaming() {
        let provider = AnthropicProvider::with_api_key("test-key");
        let config = GenerationConfig::default();

        let request = provider.build_request("Hello", &config, true);

        assert_eq!(request.stream, Some(true));
    }

    #[test]
    fn test_build_request_serializes_system_tools_and_history_cache_control() {
        let provider = AnthropicProvider::with_api_key("test-key")
            .with_system_message("You are a coding assistant.")
            .with_tools(vec![
                Tool {
                    name: "write_file".to_string(),
                    description: "Write a file".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
                Tool {
                    name: "read_file".to_string(),
                    description: "Read a file".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
            ]);
        let config = GenerationConfig::default();

        let messages = vec![
            Message {
                role: "user".to_string(),
                content: serde_json::json!("First turn"),
            },
            Message {
                role: "assistant".to_string(),
                content: serde_json::json!("First reply"),
            },
            Message {
                role: "user".to_string(),
                content: serde_json::json!("Newest question"),
            },
        ];

        let request = provider.build_request_from_messages(messages, &config, false);
        let serialized = serde_json::to_value(&request).unwrap();

        // 1. System prompt is an array of blocks with ephemeral cache_control on last block.
        assert_eq!(
            serialized["system"],
            serde_json::json!([
                {
                    "type": "text",
                    "text": "You are a coding assistant.",
                    "cache_control": { "type": "ephemeral" }
                }
            ])
        );

        // 2. Tools are deterministically sorted by name with cache_control only on final tool.
        let tools = serialized["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "read_file");
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["name"], "write_file");
        assert_eq!(
            tools[1]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );

        // 3. Penultimate historical message has cache_control on its last content block.
        assert_eq!(
            serialized["messages"][1]["content"],
            serde_json::json!([
                {
                    "type": "text",
                    "text": "First reply",
                    "cache_control": { "type": "ephemeral" }
                }
            ])
        );
        // Newest user message remains uncached.
        assert_eq!(serialized["messages"][2]["content"], "Newest question");

        // Total breakpoints must be 3 and never exceed Anthropic's 4-breakpoint limit.
        let total_breakpoints = count_cache_control_in_value(&serialized);
        assert_eq!(total_breakpoints, 3);
        assert!(total_breakpoints <= MAX_CACHE_CONTROL_BREAKPOINTS);
    }

    #[test]
    fn test_build_request_splits_single_prompt_history_prefix_with_cache_control() {
        let provider =
            AnthropicProvider::with_api_key("test-key").with_system_message("System instructions");
        let config = GenerationConfig::default();

        let prompt = "Previous conversation:\nuser: Hello\nassistant: Hi there\n\nuser: Summarize this\nassistant:";
        let request = provider.build_request(prompt, &config, false);
        let serialized = serde_json::to_value(&request).unwrap();

        let blocks = serialized["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert!(blocks[0].get("cache_control").is_none());
        assert_eq!(
            blocks[1]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        assert!(blocks[2].get("cache_control").is_none());

        // Concatenating the blocks reproduces the original prompt losslessly.
        let reconstructed: String = blocks.iter().map(|b| b["text"].as_str().unwrap()).collect();
        assert_eq!(reconstructed, prompt);

        let total_breakpoints = count_cache_control_in_value(&serialized);
        assert_eq!(total_breakpoints, 2);
        assert!(total_breakpoints <= MAX_CACHE_CONTROL_BREAKPOINTS);
    }

    #[test]
    fn test_build_request_preserves_stable_history_prefix_blocks_across_turns() {
        let provider =
            AnthropicProvider::with_api_key("test-key").with_system_message("System instructions");
        let config = GenerationConfig::default();

        let turn_1_prompt =
            "user: First question\nassistant: First answer\n\nuser: Second question\nassistant:";
        let turn_2_prompt = "user: First question\nassistant: First answer\n\nuser: Second question\nassistant: Second answer\n\nuser: Third question\nassistant:";

        let req_1 = provider.build_request(turn_1_prompt, &config, false);
        let req_2 = provider.build_request(turn_2_prompt, &config, false);

        let val_1 = serde_json::to_value(&req_1).unwrap();
        let val_2 = serde_json::to_value(&req_2).unwrap();

        let blocks_1 = val_1["messages"][0]["content"].as_array().unwrap();
        let blocks_2 = val_2["messages"][0]["content"].as_array().unwrap();

        assert_eq!(blocks_1.len(), 2);
        assert_eq!(
            blocks_1[0]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        assert!(blocks_1[1].get("cache_control").is_none());

        // On turn 2, the first turn's text block is preserved verbatim as a stable prefix block.
        assert_eq!(blocks_2.len(), 3);
        assert_eq!(blocks_2[0]["text"], blocks_1[0]["text"]);
        assert!(blocks_2[0].get("cache_control").is_none());
        assert_eq!(
            blocks_2[1]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        assert!(blocks_2[2].get("cache_control").is_none());

        let reconstructed_2: String = blocks_2
            .iter()
            .map(|b| b["text"].as_str().unwrap())
            .collect();
        assert_eq!(reconstructed_2, turn_2_prompt);

        assert_eq!(count_cache_control_in_value(&val_2), 2);
        assert!(count_cache_control_in_value(&val_2) <= MAX_CACHE_CONTROL_BREAKPOINTS);
    }

    #[test]
    fn test_build_request_omits_empty_system_prompt() {
        let provider = AnthropicProvider::with_api_key("test-key").with_system_message("");
        let config = GenerationConfig::default();

        let request = provider.build_request("Hello", &config, false);
        let serialized = serde_json::to_value(&request).unwrap();

        assert!(serialized.get("system").is_none());
        assert_eq!(count_cache_control_in_value(&serialized), 0);
    }

    #[test]
    fn test_build_request_never_exceeds_four_cache_control_breakpoints() {
        let provider = AnthropicProvider::with_api_key("test-key")
            .with_system_message("System prompt")
            .with_tools(vec![Tool {
                name: "search".to_string(),
                description: "Search docs".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
            }]);
        let config = GenerationConfig::default();

        // Pre-populate 5 existing breakpoints across messages to verify hard cap at 4.
        let messages = (0..5)
            .map(|i| Message {
                role: if i % 2 == 0 { "user" } else { "assistant" }.to_string(),
                content: serde_json::json!([
                    {
                        "type": "text",
                        "text": format!("turn {i}"),
                        "cache_control": { "type": "ephemeral" }
                    }
                ]),
            })
            .collect();

        let request = provider.build_request_from_messages(messages, &config, false);
        let serialized = serde_json::to_value(&request).unwrap();

        let total_breakpoints = count_cache_control_in_value(&serialized);
        assert!(
            total_breakpoints <= MAX_CACHE_CONTROL_BREAKPOINTS,
            "expected <= {MAX_CACHE_CONTROL_BREAKPOINTS} cache_control breakpoints, got {total_breakpoints}"
        );
        assert_eq!(total_breakpoints, MAX_CACHE_CONTROL_BREAKPOINTS);
    }

    #[test]
    fn test_build_request_attaches_cache_control_to_last_block_of_array_message() {
        let provider = AnthropicProvider::with_api_key("test-key");
        let config = GenerationConfig::default();

        let messages = vec![
            Message {
                role: "user".to_string(),
                content: serde_json::json!([
                    { "type": "text", "text": "part 1" },
                    { "type": "text", "text": "part 2" }
                ]),
            },
            Message {
                role: "user".to_string(),
                content: serde_json::json!("newest"),
            },
        ];

        let request = provider.build_request_from_messages(messages, &config, false);
        let serialized = serde_json::to_value(&request).unwrap();

        let first_blocks = serialized["messages"][0]["content"].as_array().unwrap();
        assert!(first_blocks[0].get("cache_control").is_none());
        assert_eq!(
            first_blocks[1]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        assert_eq!(count_cache_control_in_value(&serialized), 1);
    }

    #[test]
    fn test_anthropic_usage_deserializes_and_normalizes_cache_tokens() {
        let payload = serde_json::json!({
            "input_tokens": 500,
            "output_tokens": 120,
            "cache_creation_input_tokens": 150,
            "cache_read_input_tokens": 400
        });
        let usage: Usage = serde_json::from_value(payload).unwrap();
        assert_eq!(usage.input_tokens, 500);
        assert_eq!(usage.output_tokens, 120);
        assert_eq!(usage.cache_creation_input_tokens, Some(150));
        assert_eq!(usage.cache_read_input_tokens, Some(400));

        let normalized = usage.to_token_usage();
        assert_eq!(normalized.prompt_tokens, 1050);
        assert_eq!(normalized.completion_tokens, 120);
        assert_eq!(normalized.total_tokens, 1170);
        assert_eq!(normalized.cached_tokens, 400);

        let payload_without_cache = serde_json::json!({
            "input_tokens": 50,
            "output_tokens": 20
        });
        let usage_without_cache: Usage = serde_json::from_value(payload_without_cache).unwrap();
        assert_eq!(usage_without_cache.cache_creation_input_tokens, None);
        assert_eq!(usage_without_cache.cache_read_input_tokens, None);

        let normalized_without_cache = usage_without_cache.to_token_usage();
        assert_eq!(normalized_without_cache.prompt_tokens, 50);
        assert_eq!(normalized_without_cache.completion_tokens, 20);
        assert_eq!(normalized_without_cache.total_tokens, 70);
        assert_eq!(normalized_without_cache.cached_tokens, 0);
    }

    #[test]
    fn test_anthropic_streaming_usage_normalizes_cache_tokens() {
        let start_line = r#"data: {"type":"message_start","message":{"id":"msg_1","model":"claude-sonnet-4-6","usage":{"input_tokens":500,"output_tokens":0,"cache_creation_input_tokens":150,"cache_read_input_tokens":400}}}"#;
        let delta_line = r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":120}}"#;

        let start_usage = match AnthropicProvider::parse_sse_line(start_line) {
            Some(StreamEvent::MessageStart { message }) => message.usage,
            other => panic!("expected MessageStart, got {other:?}"),
        };
        let delta_usage = match AnthropicProvider::parse_sse_line(delta_line) {
            Some(StreamEvent::MessageDelta { usage, .. }) => usage,
            other => panic!("expected MessageDelta, got {other:?}"),
        };

        let normalized = Usage::merge_streaming_usage(Some(&start_usage), &delta_usage);
        assert_eq!(normalized.prompt_tokens, 1050);
        assert_eq!(normalized.completion_tokens, 120);
        assert_eq!(normalized.total_tokens, 1170);
        assert_eq!(normalized.cached_tokens, 400);

        // When cache fields are absent/0, streaming counts remain unchanged.
        let start_no_cache = Usage {
            input_tokens: 50,
            output_tokens: 0,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        };
        let delta_no_cache = Usage {
            input_tokens: 0,
            output_tokens: 20,
            cache_creation_input_tokens: Some(0),
            cache_read_input_tokens: Some(0),
        };
        let normalized_no_cache =
            Usage::merge_streaming_usage(Some(&start_no_cache), &delta_no_cache);
        assert_eq!(normalized_no_cache.prompt_tokens, 50);
        assert_eq!(normalized_no_cache.completion_tokens, 20);
        assert_eq!(normalized_no_cache.total_tokens, 70);
        assert_eq!(normalized_no_cache.cached_tokens, 0);
    }
}
