//! Provider Factory
//!
//! Creates model provider instances based on configuration.

use crate::agent::model::{ModelProvider, ProviderKind};
#[cfg(feature = "anthropic")]
use crate::agent::providers::AnthropicProvider;
#[cfg(feature = "lmstudio")]
use crate::agent::providers::LMStudioProvider;
#[cfg(feature = "mlx")]
use crate::agent::providers::MLXProvider;
use crate::agent::providers::MockProvider;
#[cfg(feature = "ollama")]
use crate::agent::providers::OllamaProvider;
#[cfg(feature = "openai")]
use crate::agent::providers::OpenAIProvider;
use crate::config::ModelConfig;
use anyhow::{Context, Result, anyhow};
use std::sync::Arc;

/// Create a model provider from configuration
pub fn create_provider(config: &ModelConfig) -> Result<Arc<dyn ModelProvider>> {
    // A11: provider creation counter (bounded provider label).
    let provider_kind = ProviderKind::from_str(&config.provider);
    spec_ai_otel::instrument::record_counter(
        "gen_ai.provider.create",
        1,
        &[spec_ai_otel::KeyValue::new(
            "provider",
            provider_kind
                .map(|k| k.as_str().to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        )],
    );
    let provider_kind =
        provider_kind.ok_or_else(|| anyhow!("Unknown provider: {}", config.provider))?;

    match provider_kind {
        ProviderKind::Mock => {
            // Create mock provider with optional custom responses
            let provider = if let Some(model_name) = &config.model_name {
                MockProvider::default().with_model_name(model_name.clone())
            } else {
                MockProvider::default()
            };
            Ok(Arc::new(provider))
        },

        #[cfg(feature = "openai")]
        ProviderKind::OpenAI => {
            // Get API key from config
            let api_key = if let Some(source) = &config.api_key_source {
                resolve_api_key(source)?
            } else {
                // Default to OPENAI_API_KEY environment variable
                load_api_key_from_env("OPENAI_API_KEY")?
            };

            let api_base = config
                .base_url
                .clone()
                .or_else(|| std::env::var("OPENAI_API_BASE").ok())
                .or_else(|| std::env::var("OPENAI_BASE_URL").ok());

            // Create OpenAI provider
            let mut provider = OpenAIProvider::with_api_key_and_base(api_key, api_base)
                .with_force_reasoning_effort(config.send_reasoning_effort);

            // Set model if specified in config
            if let Some(model_name) = &config.model_name {
                provider = provider.with_model(model_name.clone());
            }

            Ok(Arc::new(provider))
        },

        #[cfg(feature = "anthropic")]
        ProviderKind::Anthropic => {
            // Get API key from config
            let api_key = if let Some(source) = &config.api_key_source {
                resolve_api_key(source)?
            } else {
                // Default to ANTHROPIC_API_KEY environment variable
                load_api_key_from_env("ANTHROPIC_API_KEY")?
            };

            // Create Anthropic provider
            let mut provider = AnthropicProvider::with_api_key(api_key);

            // Set model if specified in config
            if let Some(model_name) = &config.model_name {
                provider = provider.with_model(model_name.clone());
            }

            Ok(Arc::new(provider))
        },

        #[cfg(feature = "ollama")]
        ProviderKind::Ollama => {
            // Create Ollama provider with optional custom base URL
            let mut provider = if let Some(base_url) = resolve_ollama_endpoint() {
                OllamaProvider::with_base_url(base_url)
            } else {
                OllamaProvider::new()
            };

            // Set model if specified in config
            if let Some(model_name) = &config.model_name {
                provider = provider.with_model(model_name.clone());
            }

            Ok(Arc::new(provider))
        },

        #[cfg(feature = "mlx")]
        ProviderKind::MLX => {
            // MLX requires a model name
            let model_name = config
                .model_name
                .as_ref()
                .ok_or_else(|| anyhow!("MLX provider requires a model_name to be specified"))?;

            // Create MLX provider with default endpoint (localhost:10240)
            // Users can customize this by setting MLX_ENDPOINT environment variable
            let provider = if let Ok(endpoint) = std::env::var("MLX_ENDPOINT") {
                MLXProvider::with_endpoint(endpoint, model_name)
            } else {
                MLXProvider::new(model_name)
            };

            Ok(Arc::new(provider))
        },

        #[cfg(feature = "lmstudio")]
        ProviderKind::LMStudio => {
            let model_name = config.model_name.as_ref().ok_or_else(|| {
                anyhow!("LM Studio provider requires a model_name to be specified")
            })?;

            let provider = if let Some(endpoint) = resolve_lmstudio_endpoint() {
                LMStudioProvider::with_endpoint(endpoint, model_name)
            } else {
                LMStudioProvider::new(model_name)
            };

            Ok(Arc::new(provider))
        },
    }
}

/// Resolve API key from a source string
///
/// Supports the following formats:
/// - `env:VAR_NAME` - Load from environment variable
/// - `file:PATH` - Load from file
/// - Any other string - Use as-is (direct API key)
pub fn resolve_api_key(source: &str) -> Result<String> {
    let result = resolve_api_key_inner(source);
    if result.is_err() {
        // A11: missing/misconfigured credentials (no secret attributes).
        spec_ai_otel::instrument::record_counter(
            "llm.credentials.resolve_failed",
            1,
            &[spec_ai_otel::KeyValue::new("outcome", "error")],
        );
    }
    result
}

fn resolve_api_key_inner(source: &str) -> Result<String> {
    #[cfg(feature = "cloud")]
    if let Some(profile) = source.strip_prefix(crate::cloud::CLOUD_KEY_SOURCE_PREFIX) {
        return crate::cloud::resolve_key_source(profile);
    }
    if let Some(env_var) = source.strip_prefix("env:") {
        load_api_key_from_env(env_var)
    } else if let Some(path) = source.strip_prefix("file:") {
        load_api_key_from_file(path)
    } else {
        // Treat as direct API key
        Ok(source.to_string())
    }
}

/// Load API key from environment variable
pub fn load_api_key_from_env(env_var: &str) -> Result<String> {
    std::env::var(env_var).context(format!("Environment variable {} not set", env_var))
}

/// Load API key from file
pub fn load_api_key_from_file(path: &str) -> Result<String> {
    // Handle tilde expansion manually
    let expanded_path = if let Some(stripped) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            std::path::PathBuf::from(home).join(stripped)
        } else {
            std::path::PathBuf::from(path)
        }
    } else {
        std::path::PathBuf::from(path)
    };

    std::fs::read_to_string(&expanded_path)
        .context(format!("Failed to read API key from file: {}", path))
        .map(|s| s.trim().to_string())
}

/// Discover available models for the configured provider asynchronously.
///
/// For OpenAI-compatible endpoints (including custom `base_url`s such as Groq),
/// LM Studio, and Ollama, queries the provider's live model-listing endpoint
/// with a short timeout. Falls back to static provider metadata only when live
/// discovery is unavailable and no custom OpenAI `base_url` is configured (so
/// OpenAI-compatible third-party endpoints do not show hardcoded OpenAI models).
pub async fn discover_provider_models(config: &ModelConfig) -> Vec<String> {
    let Some(provider_kind) = ProviderKind::from_str(&config.provider) else {
        return Vec::new();
    };

    match provider_kind {
        #[cfg(feature = "openai")]
        ProviderKind::OpenAI => {
            let api_base = config
                .base_url
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    std::env::var("OPENAI_API_BASE")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                })
                .or_else(|| {
                    std::env::var("OPENAI_BASE_URL")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                });

            let api_key = match config.api_key_source.as_deref() {
                Some(source) => {
                    let source = source.to_string();
                    let resolved = tokio::task::spawn_blocking(move || resolve_api_key(&source))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .filter(|key| !key.trim().is_empty());
                    match resolved {
                        Some(key) => Some(key),
                        None => {
                            return if api_base.is_none() {
                                static_provider_models(config)
                            } else {
                                Vec::new()
                            };
                        },
                    }
                },
                None => load_api_key_from_env("OPENAI_API_KEY")
                    .ok()
                    .filter(|key| !key.trim().is_empty()),
            };

            let url = api_base
                .as_deref()
                .map(openai_models_url)
                .unwrap_or_else(|| "https://api.openai.com/v1/models".to_string());

            if let Some(models) = fetch_openai_compatible_models(
                &url,
                api_key.as_deref(),
                std::time::Duration::from_secs(3),
            )
            .await
            {
                return models;
            }

            if api_base.is_none() {
                static_provider_models(config)
            } else {
                Vec::new()
            }
        },
        #[cfg(feature = "lmstudio")]
        ProviderKind::LMStudio => {
            let endpoint =
                resolve_lmstudio_endpoint().unwrap_or_else(|| "http://localhost:1234".to_string());
            let url = lmstudio_models_url(&endpoint);
            if let Some(models) =
                fetch_openai_compatible_models(&url, None, std::time::Duration::from_secs(1)).await
            {
                return models;
            }
            static_provider_models(config)
        },
        #[cfg(feature = "ollama")]
        ProviderKind::Ollama => {
            let endpoint =
                resolve_ollama_endpoint().unwrap_or_else(|| "http://localhost:11434".to_string());
            let url = ollama_models_url(&endpoint);
            if let Some(models) = fetch_ollama_models(&url, std::time::Duration::from_secs(1)).await
            {
                return models;
            }
            static_provider_models(config)
        },
        _ => static_provider_models(config),
    }
}

#[cfg(feature = "lmstudio")]
fn resolve_lmstudio_endpoint() -> Option<String> {
    std::env::var("LMSTUDIO_ENDPOINT")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

#[cfg(feature = "ollama")]
fn resolve_ollama_endpoint() -> Option<String> {
    std::env::var("OLLAMA_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn static_provider_models(config: &ModelConfig) -> Vec<String> {
    let probe = ModelConfig {
        provider: config.provider.clone(),
        model_name: config
            .model_name
            .clone()
            .or_else(|| Some("default-model".to_string())),
        api_key_source: Some("spec-ai-model-discovery".to_string()),
        ..ModelConfig::default()
    };
    create_provider(&probe)
        .map(|provider| provider.metadata().supported_models)
        .unwrap_or_default()
}

#[cfg(feature = "openai")]
fn openai_models_url(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/models")
    }
}

#[cfg(feature = "lmstudio")]
fn lmstudio_models_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/models") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/models")
    } else {
        format!("{trimmed}/v1/models")
    }
}

#[cfg(feature = "ollama")]
fn ollama_models_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/api/tags") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/api/tags")
    }
}

#[cfg(any(feature = "openai", feature = "lmstudio"))]
async fn fetch_openai_compatible_models(
    url: &str,
    api_key: Option<&str>,
    timeout: std::time::Duration,
) -> Option<Vec<String>> {
    let client = reqwest::Client::builder().timeout(timeout).build().ok()?;
    let mut request = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let payload: serde_json::Value = response.json().await.ok()?;
    let mut models: Vec<String> = payload
        .get("data")?
        .as_array()?
        .iter()
        .filter_map(|item| item.get("id").and_then(|id| id.as_str()))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    models.sort();
    models.dedup();
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

#[cfg(feature = "ollama")]
async fn fetch_ollama_models(url: &str, timeout: std::time::Duration) -> Option<Vec<String>> {
    let client = reqwest::Client::builder().timeout(timeout).build().ok()?;
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let payload: serde_json::Value = response.json().await.ok()?;
    let mut models: Vec<String> = payload
        .get("models")?
        .as_array()?
        .iter()
        .filter_map(|item| item.get("name").and_then(|name| name.as_str()))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    models.sort();
    models.dedup();
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelConfig;

    #[test]
    fn test_create_mock_provider() {
        let config = ModelConfig {
            provider: "mock".to_string(),
            model_name: Some("test-model".to_string()),
            temperature: 0.8,
            ..ModelConfig::default()
        };

        let provider = create_provider(&config).unwrap();
        assert_eq!(provider.kind(), ProviderKind::Mock);
    }

    #[test]
    fn test_create_unknown_provider() {
        let config = ModelConfig {
            provider: "unknown-provider".to_string(),
            ..ModelConfig::default()
        };

        let result = create_provider(&config);
        assert!(result.is_err());
    }

    #[test]
    fn test_load_api_key_from_env() {
        unsafe {
            std::env::set_var("TEST_API_KEY", "env-key-value");
        }
        let key = load_api_key_from_env("TEST_API_KEY").unwrap();
        assert_eq!(key, "env-key-value");
        unsafe {
            std::env::remove_var("TEST_API_KEY");
        }
    }

    #[test]
    fn test_load_api_key_env_var_missing() {
        let result = load_api_key_from_env("NONEXISTENT_VAR");
        assert!(result.is_err());
    }

    #[test]
    fn test_resolve_api_key_direct() {
        let key = resolve_api_key("sk-direct-api-key").unwrap();
        assert_eq!(key, "sk-direct-api-key");
    }

    #[test]
    fn test_resolve_api_key_from_env() {
        unsafe {
            std::env::set_var("TEST_RESOLVE_KEY", "env-resolved-value");
        }
        let key = resolve_api_key("env:TEST_RESOLVE_KEY").unwrap();
        assert_eq!(key, "env-resolved-value");
        unsafe {
            std::env::remove_var("TEST_RESOLVE_KEY");
        }
    }

    #[test]
    fn test_resolve_api_key_from_file() {
        use std::io::Write;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test_api_key.txt");
        let mut file = std::fs::File::create(&file_path).unwrap();
        writeln!(file, "file-api-key-value").unwrap();

        let key = resolve_api_key(&format!("file:{}", file_path.display())).unwrap();
        assert_eq!(key, "file-api-key-value");
    }

    #[test]
    fn test_load_api_key_from_file_with_whitespace() {
        use std::io::Write;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test_key_whitespace.txt");
        let mut file = std::fs::File::create(&file_path).unwrap();
        writeln!(file, "  api-key-with-spaces  ").unwrap();

        let key = load_api_key_from_file(file_path.to_str().unwrap()).unwrap();
        assert_eq!(key, "api-key-with-spaces");
    }

    #[cfg(feature = "openai")]
    #[test]
    fn test_openai_models_url_normalization() {
        assert_eq!(
            openai_models_url("https://api.groq.com/openai/v1"),
            "https://api.groq.com/openai/v1/models"
        );
        assert_eq!(
            openai_models_url("https://api.groq.com/openai/v1/"),
            "https://api.groq.com/openai/v1/models"
        );
        assert_eq!(
            openai_models_url("https://api.groq.com/openai/v1/models"),
            "https://api.groq.com/openai/v1/models"
        );
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn discover_provider_models_queries_custom_openai_base_url_with_auth() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"data":[{"id":"openai/gpt-oss-120b"},{"id":"llama-3.3-70b-versatile"},{"id":"openai/gpt-oss-120b"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            req
        });

        let config = ModelConfig {
            provider: "openai".to_string(),
            model_name: Some("openai/gpt-oss-120b".to_string()),
            base_url: Some(format!("http://{addr}/openai/v1")),
            api_key_source: Some("test-groq-token".to_string()),
            ..ModelConfig::default()
        };

        let models = discover_provider_models(&config).await;
        let received_request = server.await.unwrap();

        assert!(
            received_request.starts_with("GET /openai/v1/models HTTP/1.1"),
            "unexpected request line: {received_request}"
        );
        assert!(
            received_request
                .to_ascii_lowercase()
                .contains("authorization: bearer test-groq-token"),
            "missing bearer auth header in request: {received_request}"
        );
        assert_eq!(
            models,
            vec![
                "llama-3.3-70b-versatile".to_string(),
                "openai/gpt-oss-120b".to_string(),
            ]
        );
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn discover_provider_models_does_not_fallback_to_gpt5_on_unreachable_custom_base_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let config = ModelConfig {
            provider: "openai".to_string(),
            model_name: Some("openai/gpt-oss-120b".to_string()),
            base_url: Some(format!("http://{addr}/openai/v1")),
            api_key_source: Some("test-token".to_string()),
            ..ModelConfig::default()
        };

        let models = discover_provider_models(&config).await;
        assert!(
            models.is_empty(),
            "custom base_url failure must not return hardcoded OpenAI gpt-5 models: {models:?}"
        );
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn discover_provider_models_does_not_fallback_to_openai_api_key_when_explicit_source_fails()
     {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accepted_flag = accepted.clone();
        let server = tokio::spawn(async move {
            if let Ok(Ok((_socket, _))) =
                tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept()).await
            {
                accepted_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let config = ModelConfig {
            provider: "openai".to_string(),
            model_name: Some("openai/gpt-oss-120b".to_string()),
            base_url: Some(format!("http://{addr}/openai/v1")),
            api_key_source: Some("env:SPEC_AI_TEST_MISSING_EXPLICIT_CREDENTIAL".to_string()),
            ..ModelConfig::default()
        };

        let models = discover_provider_models(&config).await;
        server.await.unwrap();

        assert!(models.is_empty());
        assert!(
            !accepted.load(std::sync::atomic::Ordering::SeqCst),
            "discovery must not contact custom endpoint when explicit api_key_source fails"
        );
    }
}
