pub mod mock;

#[cfg(feature = "openai")]
pub mod openai;

#[cfg(feature = "anthropic")]
pub mod anthropic;

#[cfg(feature = "ollama")]
pub mod ollama;

#[cfg(feature = "mlx")]
pub mod mlx;

#[cfg(feature = "lmstudio")]
pub mod lmstudio;

pub use mock::MockProvider;

#[cfg(feature = "openai")]
pub use openai::OpenAIProvider;

#[cfg(feature = "mlx")]
pub use mlx::MLXProvider;

#[cfg(feature = "lmstudio")]
pub use lmstudio::LMStudioProvider;

#[cfg(feature = "anthropic")]
pub use anthropic::AnthropicProvider;

#[cfg(feature = "ollama")]
pub use ollama::OllamaProvider;

/// Tolerant OpenAI-compatible chat completion response types for `async-openai`'s
/// `create_byot` / `create_stream_byot` APIs.
///
/// Upstream `async-openai` deserializes `service_tier` into a strict enum that
/// rejects non-OpenAI values such as Groq's `"service_tier": "on_demand"`.
/// Using BYOT response structs that omit `service_tier` (serde ignores unknown
/// fields by default) keeps compatibility with Groq and other OpenAI-compatible
/// providers without patching or vendoring `async-openai`.
#[cfg(any(feature = "openai", feature = "mlx", feature = "lmstudio"))]
pub(crate) mod openai_compat {
    use async_openai::{
        error::OpenAIError,
        types::chat::{ChatChoice, ChatChoiceStream, CompletionUsage},
    };
    use futures::Stream;
    use serde::Deserialize;
    use std::pin::Pin;

    #[derive(Debug, Clone, Deserialize)]
    pub(crate) struct CompatChatCompletionResponse {
        pub choices: Vec<ChatChoice>,
        pub model: String,
        #[serde(default)]
        pub usage: Option<CompletionUsage>,
    }

    #[derive(Debug, Clone, Deserialize)]
    pub(crate) struct CompatChatCompletionStreamResponse {
        pub choices: Vec<ChatChoiceStream>,
        pub model: String,
        #[serde(default)]
        pub usage: Option<CompletionUsage>,
    }

    pub(crate) type CompatChatCompletionResponseStream =
        Pin<Box<dyn Stream<Item = Result<CompatChatCompletionStreamResponse, OpenAIError>> + Send>>;

    pub(crate) fn token_usage_from_openai(
        usage: &CompletionUsage,
    ) -> crate::agent::model::TokenUsage {
        crate::agent::model::TokenUsage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            cached_tokens: usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0),
        }
    }
}
