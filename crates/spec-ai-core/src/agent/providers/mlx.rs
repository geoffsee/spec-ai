//! MLX Model Provider
//!
//! Integration with MLX (Apple's machine learning framework) via OpenAI-compatible API.
//! MLX provides local inference on Apple Silicon with an OpenAI-compatible server.

use super::openai_compat::{CompatChatCompletionResponse, CompatChatCompletionResponseStream};
use crate::agent::model::{
    GenerationConfig, ModelProvider, ModelResponse, ModelStreamItem, ProviderKind,
    ProviderMetadata, TokenUsage, ToolCall, parse_thinking_tokens,
};
use anyhow::{Result, anyhow};
use async_openai::{
    Client,
    config::OpenAIConfig,
    types::chat::{
        ChatCompletionMessageToolCalls, ChatCompletionRequestMessage,
        ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestUserMessageArgs,
        ChatCompletionTool, ChatCompletionTools, CreateChatCompletionRequestArgs,
    },
};
use async_stream::stream;
use async_trait::async_trait;
use futures::Stream;
use std::pin::Pin;

/// MLX provider that uses OpenAI-compatible API
#[derive(Debug, Clone)]
pub struct MLXProvider {
    /// The async-openai client configured for MLX endpoint
    client: Client<OpenAIConfig>,
    /// Model name (e.g., "mlx-community/Llama-3.2-3B-Instruct-4bit")
    model: String,
    /// Optional system message for all requests
    system_message: Option<String>,
    /// Optional tool definitions for OpenAI-compatible function calling
    tools: std::sync::Arc<std::sync::RwLock<Option<Vec<ChatCompletionTool>>>>,
}

impl MLXProvider {
    /// Create a new MLX provider with the default configuration
    ///
    /// This will connect to http://localhost:10240 by default.
    /// The model must be specified since MLX can serve various models.
    pub fn new(model: impl Into<String>) -> Self {
        let config = OpenAIConfig::new()
            .with_api_base("http://localhost:10240/v1")
            .with_api_key("mlx-key"); // MLX doesn't require a real key, but the client needs one

        Self {
            client: Client::with_config(config),
            model: model.into(),
            system_message: None,
            tools: std::sync::Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Create a new MLX provider with a custom endpoint
    pub fn with_endpoint(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        let endpoint_str = endpoint.into();
        let api_base = if endpoint_str.ends_with("/v1") {
            endpoint_str
        } else {
            format!("{}/v1", endpoint_str)
        };

        let config = OpenAIConfig::new()
            .with_api_base(api_base)
            .with_api_key("mlx-key");

        Self {
            client: Client::with_config(config),
            model: model.into(),
            system_message: None,
            tools: std::sync::Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Create a new MLX provider with a custom configuration
    pub fn with_config(config: OpenAIConfig, model: impl Into<String>) -> Self {
        Self {
            client: Client::with_config(config),
            model: model.into(),
            system_message: None,
            tools: std::sync::Arc::new(std::sync::RwLock::new(None)),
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

    /// Attach function-calling tools (OpenAI-compatible) for this provider.
    ///
    /// When tools are present, MLX will receive them in the ChatCompletion
    /// request and can respond with tool_calls, which the agent core will
    /// execute just like with the OpenAI provider.
    pub fn with_tools(self, tools: Vec<ChatCompletionTool>) -> Self {
        *self.tools.write().unwrap() = if tools.is_empty() { None } else { Some(tools) };
        self
    }

    #[cfg(test)]
    pub(crate) fn tool_names(&self) -> Vec<String> {
        self.tools
            .read()
            .unwrap()
            .as_ref()
            .map(|tools| tools.iter().map(|t| t.function.name.clone()).collect())
            .unwrap_or_default()
    }

    /// Build the messages for the chat completion request
    fn build_messages(&self, prompt: &str) -> Result<Vec<ChatCompletionRequestMessage>> {
        let mut messages = Vec::new();

        // Add system message if present
        if let Some(system_msg) = &self.system_message {
            let system_message = ChatCompletionRequestSystemMessageArgs::default()
                .content(system_msg.clone())
                .build()
                .map_err(|e| anyhow!("Failed to build system message: {}", e))?;
            messages.push(ChatCompletionRequestMessage::System(system_message));
        }

        // Add user prompt
        let user_message = ChatCompletionRequestUserMessageArgs::default()
            .content(prompt)
            .build()
            .map_err(|e| anyhow!("Failed to build user message: {}", e))?;
        messages.push(ChatCompletionRequestMessage::User(user_message));

        Ok(messages)
    }
}

#[async_trait]
impl ModelProvider for MLXProvider {
    fn has_native_tools(&self) -> bool {
        self.tools
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|t| !t.is_empty())
    }
    fn sync_tools(&self, registry: &crate::tools::ToolRegistry) {
        let tools = registry.to_openai_tools();
        *self.tools.write().unwrap() = if tools.is_empty() { None } else { Some(tools) };
    }
    fn model_name(&self) -> Option<String> {
        Some(self.model.clone())
    }
    // A15: provider-level span.
    #[tracing::instrument(name = "gen_ai.mlx.chat", skip_all, fields(gen_ai.system = "mlx", gen_ai.operation.name = "chat"))]
    async fn generate(&self, prompt: &str, config: &GenerationConfig) -> Result<ModelResponse> {
        let messages = self.build_messages(prompt)?;

        // Build the request with configuration
        let mut request_builder = CreateChatCompletionRequestArgs::default();
        request_builder.model(&self.model).messages(messages);

        if let Some(temp) = config.temperature {
            request_builder.temperature(temp);
        }
        if let Some(max_tokens) = config.max_tokens {
            request_builder.max_tokens(max_tokens);
        }
        if let Some(top_p) = config.top_p {
            request_builder.top_p(top_p);
        }
        if let Some(freq_penalty) = config.frequency_penalty {
            request_builder.frequency_penalty(freq_penalty);
        }
        if let Some(pres_penalty) = config.presence_penalty {
            request_builder.presence_penalty(pres_penalty);
        }
        if let Some(stop) = &config.stop_sequences {
            request_builder.stop(stop.clone());
        }

        // Add tools to the request if available (native function calling)
        if let Some(tools) = self.tools.read().unwrap().clone() {
            let openai_tools: Vec<ChatCompletionTools> = tools
                .into_iter()
                .map(ChatCompletionTools::Function)
                .collect();
            request_builder.tools(openai_tools);
        }

        let request = request_builder
            .build()
            .map_err(|e| anyhow!("Failed to build request: {}", e))?;

        // Make the API call
        let response: CompatChatCompletionResponse =
            self.client.chat().create_byot(request).await.map_err(|e| {
                crate::agent::telemetry::record_llm_error("mlx", "request");
                anyhow!("MLX API error: {}", e)
            })?;

        // Extract the response
        let choice = response
            .choices
            .first()
            .ok_or_else(|| anyhow!("No response choices returned"))?;

        let raw_content = choice.message.content.clone().unwrap_or_default();

        // Parse thinking tokens if present
        let (reasoning, content) = parse_thinking_tokens(&raw_content);

        // Parse tool calls if present (OpenAI-compatible)
        let tool_calls = choice
            .message
            .tool_calls
            .as_ref()
            .map(|calls: &Vec<ChatCompletionMessageToolCalls>| {
                calls
                    .iter()
                    .filter_map(|call| {
                        if let ChatCompletionMessageToolCalls::Function(f) = call {
                            let arguments = serde_json::from_str(&f.function.arguments).ok()?;
                            Some(ToolCall {
                                id: f.id.clone(),
                                function_name: f.function.name.clone(),
                                arguments,
                            })
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|calls| !calls.is_empty());

        let usage = response
            .usage
            .as_ref()
            .map(super::openai_compat::token_usage_from_openai);

        Ok(ModelResponse {
            content,
            model: response.model,
            usage,
            finish_reason: choice.finish_reason.as_ref().map(|r| format!("{:?}", r)),
            tool_calls,
            reasoning,
        })
    }

    // A15: streaming span (per-request, not per-chunk).
    #[tracing::instrument(name = "gen_ai.mlx.chat", skip_all, fields(gen_ai.system = "mlx", gen_ai.operation.name = "stream"))]
    async fn stream(
        &self,
        prompt: &str,
        config: &GenerationConfig,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ModelStreamItem>> + Send>>> {
        let messages = self.build_messages(prompt)?;

        // Build the streaming request
        let mut request_builder = CreateChatCompletionRequestArgs::default();
        request_builder
            .model(&self.model)
            .messages(messages)
            .stream(true);

        if let Some(temp) = config.temperature {
            request_builder.temperature(temp);
        }
        if let Some(max_tokens) = config.max_tokens {
            request_builder.max_tokens(max_tokens);
        }
        if let Some(top_p) = config.top_p {
            request_builder.top_p(top_p);
        }
        if let Some(freq_penalty) = config.frequency_penalty {
            request_builder.frequency_penalty(freq_penalty);
        }
        if let Some(pres_penalty) = config.presence_penalty {
            request_builder.presence_penalty(pres_penalty);
        }
        if let Some(stop) = &config.stop_sequences {
            request_builder.stop(stop.clone());
        }

        let request = request_builder
            .build()
            .map_err(|e| anyhow!("Failed to build streaming request: {}", e))?;

        // Make the streaming API call
        let mut response_stream: CompatChatCompletionResponseStream = self
            .client
            .chat()
            .create_stream_byot(request)
            .await
            .map_err(|e| {
                crate::agent::telemetry::record_llm_error("mlx", "stream");
                anyhow!("MLX streaming API error: {}", e)
            })?;

        // Convert the OpenAI-compatible stream to our stream format
        // Buffer to track if we're in a <think> block
        let stream = stream! {
            use futures::StreamExt;
            use crate::agent::model::ModelStreamItem;

            let mut buffer = String::new();
            let mut in_think_block = false;
            let mut think_ended = false;

            while let Some(result) = response_stream.next().await {
                match result {
                    Ok(response) => {
                        if let Some(usage) = response.usage {
                            yield Ok(ModelStreamItem::Usage(
                                super::openai_compat::token_usage_from_openai(&usage),
                            ));
                        }

                        if let Some(choice) = response.choices.first() {
                            if let Some(reason) = &choice.finish_reason {
                                yield Ok(ModelStreamItem::FinishReason(format!("{:?}", reason)));
                            }

                            if let Some(content) = &choice.delta.content {
                                buffer.push_str(content);

                                // Check if we're entering a think block
                                if buffer.contains("<think>") && !in_think_block {
                                    in_think_block = true;
                                }

                                // Check if we're exiting a think block
                                if buffer.contains("</think>") && in_think_block {
                                    in_think_block = false;
                                    think_ended = true;
                                    // Clear buffer up to and including </think>
                                    if let Some(idx) = buffer.find("</think>") {
                                        buffer = buffer[idx + "</think>".len()..].to_string();
                                    }
                                }

                                // Only yield content if we're not in a think block and think has ended
                                // or if we never encountered think tags
                                if !in_think_block && (think_ended || !buffer.contains("<think>")) {
                                    let output = buffer.clone();
                                    buffer.clear();
                                    if !output.is_empty() {
                                        yield Ok(ModelStreamItem::Content(output));
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        crate::agent::telemetry::record_llm_error("mlx", "stream");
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
            name: "MLX".to_string(),
            supported_models: vec![
                "mlx-community/Llama-3.2-3B-Instruct-4bit".to_string(),
                "mlx-community/Llama-3.2-1B-Instruct-4bit".to_string(),
                "mlx-community/Mistral-7B-Instruct-v0.3-4bit".to_string(),
                "mlx-community/gemma-2-2b-it-4bit".to_string(),
                // MLX supports many models - these are just examples
            ],
            supports_streaming: true,
        }
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::MLX
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_mlx_provider_creation() {
        let provider = MLXProvider::new("mlx-community/Llama-3.2-3B-Instruct-4bit");
        assert_eq!(provider.model, "mlx-community/Llama-3.2-3B-Instruct-4bit");
        assert!(provider.system_message.is_none());
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_mlx_provider_with_custom_endpoint() {
        let provider = MLXProvider::with_endpoint(
            "http://192.168.1.100:8080",
            "mlx-community/Llama-3.2-3B-Instruct-4bit",
        );
        assert_eq!(provider.model, "mlx-community/Llama-3.2-3B-Instruct-4bit");
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_mlx_provider_with_model() {
        let provider = MLXProvider::new("model-1").with_model("model-2");
        assert_eq!(provider.model, "model-2");
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_mlx_provider_with_system_message() {
        let provider =
            MLXProvider::new("test-model").with_system_message("You are a helpful assistant.");
        assert_eq!(
            provider.system_message,
            Some("You are a helpful assistant.".to_string())
        );
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_mlx_provider_metadata() {
        let provider = MLXProvider::new("test-model");
        let metadata = provider.metadata();

        assert_eq!(metadata.name, "MLX");
        assert!(metadata.supports_streaming);
        assert!(!metadata.supported_models.is_empty());
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_mlx_provider_kind() {
        let provider = MLXProvider::new("test-model");
        assert_eq!(provider.kind(), ProviderKind::MLX);
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_build_messages_without_system() {
        let provider = MLXProvider::new("test-model");
        let messages = provider.build_messages("Hello, world!").unwrap();

        assert_eq!(messages.len(), 1);
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "system proxy APIs unavailable in this environment"
    )]
    fn test_build_messages_with_system() {
        let provider =
            MLXProvider::new("test-model").with_system_message("You are a helpful assistant.");
        let messages = provider.build_messages("Hello, world!").unwrap();

        assert_eq!(messages.len(), 2);
    }
}
