pub mod model2vec;
pub mod ort_backend;

use crate::agent::factory::resolve_api_key;
use crate::config::{AppConfig, EmbeddingsConfig};
use anyhow::{Context, Result, anyhow};
use async_openai::{
    Client as OpenAIClient,
    config::OpenAIConfig,
    types::embeddings::{CreateEmbeddingRequestArgs, CreateEmbeddingResponse},
};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::debug;

pub use model2vec::Model2VecEmbeddingsService;
pub use ort_backend::{DEFAULT_ONNX_CANDIDATES, OrtEmbeddingsService};

/// Trait that describes an embeddings-capable service.
#[async_trait]
pub trait EmbeddingsService: Send + Sync + 'static {
    /// Generate embeddings for the provided inputs using the given model name.
    async fn create_embeddings(&self, model: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>>;

    /// Bounded provider label recorded in telemetry (e.g. `"openai"`, `"mlx"`,
    /// `"lmstudio"`, `"model2vec"`, `"ort"`).
    fn provider_name(&self) -> &str {
        "openai"
    }
}

/// Client that wraps an embeddings service and keeps track of the model name.
#[derive(Clone)]
pub struct EmbeddingsClient {
    model: String,
    service: Arc<dyn EmbeddingsService>,
}

#[async_trait::async_trait]
impl spec_ai_neocortex::EmbeddingProvider for EmbeddingsClient {
    async fn embed(&self, input: &str) -> Result<Vec<f32>> {
        EmbeddingsClient::embed(self, input).await
    }
}

impl EmbeddingsClient {
    /// Create a client that uses the default OpenAI configuration (OPENAI_API_KEY).
    pub fn new(model: impl Into<String>) -> Self {
        Self::with_service(
            model,
            Arc::new(OpenAIEmbeddingsService::new()) as Arc<dyn EmbeddingsService>,
        )
    }

    /// Create a client that uses the provided API key.
    pub fn with_api_key(model: impl Into<String>, api_key: impl Into<String>) -> Self {
        let service = OpenAIEmbeddingsService::with_api_key(api_key);
        Self::with_service(model, Arc::new(service))
    }

    /// Create a client that uses the provided OpenAI configuration.
    pub fn with_config(model: impl Into<String>, config: OpenAIConfig) -> Self {
        let service = OpenAIEmbeddingsService::with_config(config);
        Self::with_service(model, Arc::new(service))
    }

    /// Create a client around a custom embeddings service implementation.
    pub fn with_service(model: impl Into<String>, service: Arc<dyn EmbeddingsService>) -> Self {
        Self {
            model: model.into(),
            service,
        }
    }

    /// Return the configured model identifier.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Return the bounded provider label for telemetry and diagnostics.
    pub fn provider_name(&self) -> &str {
        self.service.provider_name()
    }

    /// Ask the underlying service for embeddings for a batch of inputs.
    pub async fn embed_batch<T>(&self, inputs: &[T]) -> Result<Vec<Vec<f32>>>
    where
        T: AsRef<str>,
    {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        let raw_inputs = inputs
            .iter()
            .map(|input| input.as_ref().to_string())
            .collect::<Vec<_>>();

        // A31: embeddings API latency and batch size (bounded provider label).
        let started = std::time::Instant::now();
        let result = self
            .service
            .create_embeddings(&self.model, raw_inputs)
            .await;
        let outcome = if result.is_ok() {
            spec_ai_otel::Outcome::Success
        } else {
            spec_ai_otel::Outcome::Error
        };
        crate::agent::telemetry::record_embeddings(
            self.service.provider_name(),
            inputs.len(),
            started.elapsed().as_secs_f64() * 1000.0,
            outcome,
        );
        result
    }

    /// Ask the underlying service for an embedding for a single input.
    pub async fn embed(&self, input: &str) -> Result<Vec<f32>> {
        let inputs = [input];
        let mut embeddings = self.embed_batch(&inputs).await?;
        Ok(embeddings.pop().unwrap_or_default())
    }
}

/// Normalize a vector in-place to unit L2 norm. Leaves zero vectors unchanged.
pub(crate) fn l2_normalize(vec: &mut [f32]) {
    let norm_sq: f32 = vec.iter().map(|v| v * v).sum();
    let norm = norm_sq.sqrt();
    if norm > 0.0 && norm.is_finite() {
        for v in vec.iter_mut() {
            *v /= norm;
        }
    }
}

fn sanitize_embedding_input(input: &str) -> String {
    const MAX_LEN: usize = 4096;
    let mut processed = input
        .replace('\\', "\\\\")
        .replace('\r', "\\r")
        .replace('\n', "\\n");

    if processed.len() > MAX_LEN {
        processed.truncate(MAX_LEN);
        processed.push_str("\\n[truncated]");
        // A46: silent truncation affects recall quality.
        spec_ai_otel::instrument::record_counter("embeddings.input.truncated", 1, &[]);
    }

    processed
}

/// Default service implementation that uses the async-openai client.
#[derive(Clone)]
pub struct OpenAIEmbeddingsService {
    client: OpenAIClient<OpenAIConfig>,
    provider_label: String,
}

impl Default for OpenAIEmbeddingsService {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenAIEmbeddingsService {
    /// Create a service with the default OpenAI configuration.
    pub fn new() -> Self {
        Self {
            client: OpenAIClient::new(),
            provider_label: "openai".to_string(),
        }
    }

    /// Create a service backed by a specific API key.
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        let config = OpenAIConfig::new().with_api_key(api_key);
        Self::with_config(config)
    }

    /// Create a service with a custom OpenAI configuration.
    pub fn with_config(config: OpenAIConfig) -> Self {
        Self::with_config_and_provider(config, "openai")
    }

    /// Create a service with a custom OpenAI-compatible configuration and telemetry provider label.
    pub fn with_config_and_provider(
        config: OpenAIConfig,
        provider_label: impl Into<String>,
    ) -> Self {
        Self {
            client: OpenAIClient::with_config(config),
            provider_label: provider_label.into(),
        }
    }
}

#[async_trait]
impl EmbeddingsService for OpenAIEmbeddingsService {
    async fn create_embeddings(&self, model: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        let sanitized_inputs = inputs
            .iter()
            .map(|input| sanitize_embedding_input(input))
            .collect::<Vec<_>>();

        let request = CreateEmbeddingRequestArgs::default()
            .model(model)
            .input(sanitized_inputs)
            .build()
            .context("Failed to build embedding request")?;

        let response: CreateEmbeddingResponse = self
            .client
            .embeddings()
            .create(request)
            .await
            .context("OpenAI embeddings request failed")?;

        let embeddings = response
            .data
            .into_iter()
            .map(|item| item.embedding)
            .collect::<Vec<_>>();

        if embeddings.is_empty() {
            Err(anyhow!("OpenAI embeddings response was empty"))
        } else {
            Ok(embeddings)
        }
    }

    fn provider_name(&self) -> &str {
        &self.provider_label
    }
}

/// Shared factory that builds an [`EmbeddingsClient`] from [`AppConfig`].
///
/// Precedence:
/// 1. Explicit `[embeddings]` section (`config.embeddings`), completely decoupled
///    from the chat `[model]` provider and API key. Setting `provider = "none"`
///    or `"off"` disables embeddings explicitly.
/// 2. Legacy `model.embeddings_model` fallback for backwards compatibility.
///    When falling back, `model.api_key_source` is ONLY forwarded to OpenAI
///    embeddings when `model.provider` is `"openai"` (never leaking non-OpenAI
///    chat credentials such as Anthropic keys into OpenAI embeddings).
/// 3. Default local embeddings (`model2vec` / `minishlab/blink-code-16M`) for
///    non-mock chat providers so semantic memory and Neocortex novelty recall
///    work out of the box without an external proxy. When `model.provider` is
///    `"mock"`, returns `Ok(None)` so unit tests and offline mock runs never
///    touch Hugging Face.
pub fn create_embeddings_client_from_config(
    config: &AppConfig,
) -> Result<Option<EmbeddingsClient>> {
    if let Some(ref embeddings_cfg) = config.embeddings {
        embeddings_cfg.validate()?;
        if embeddings_cfg.is_disabled() {
            return Ok(None);
        }
        return create_from_embeddings_config(embeddings_cfg).map(Some);
    }

    let model = &config.model;
    let chat_provider = model.provider.trim().to_ascii_lowercase();
    let Some(model_name) = &model.embeddings_model else {
        if chat_provider == "mock" || chat_provider.is_empty() {
            return Ok(None);
        }
        let default_cfg = EmbeddingsConfig::default_local();
        return create_from_embeddings_config(&default_cfg).map(Some);
    };
    match chat_provider.as_str() {
        "mlx" => Ok(Some(build_mlx_embeddings_client(model_name, None, None)?)),
        "lmstudio" => Ok(Some(build_lmstudio_embeddings_client(
            model_name, None, None,
        )?)),
        "openai" => {
            let client = if let Some(source) = &model.api_key_source {
                let api_key = resolve_legacy_openai_api_key(source)?;
                EmbeddingsClient::with_api_key(model_name.clone(), api_key)
            } else {
                EmbeddingsClient::new(model_name.clone())
            };
            Ok(Some(client))
        },
        other => {
            if model.api_key_source.is_some() {
                debug!(
                    chat_provider = other,
                    "Ignoring non-OpenAI model.api_key_source for legacy OpenAI embeddings; \
                     falling back to OPENAI_API_KEY (configure [embeddings] to customize)"
                );
            }
            Ok(Some(EmbeddingsClient::new(model_name.clone())))
        },
    }
}

fn create_from_embeddings_config(cfg: &EmbeddingsConfig) -> Result<EmbeddingsClient> {
    cfg.validate()?;
    let provider = cfg.provider.trim().to_ascii_lowercase();
    match provider.as_str() {
        "openai" => {
            let mut openai_cfg = OpenAIConfig::new();
            if let Some(ref base_url) = cfg.base_url {
                openai_cfg = openai_cfg.with_api_base(base_url.clone());
            }
            if let Some(ref source) = cfg.api_key_source {
                let api_key = resolve_api_key(source)?;
                openai_cfg = openai_cfg.with_api_key(api_key);
            }
            let service = OpenAIEmbeddingsService::with_config_and_provider(openai_cfg, "openai");
            Ok(EmbeddingsClient::with_service(
                cfg.model.clone(),
                Arc::new(service),
            ))
        },
        "mlx" => build_mlx_embeddings_client(
            &cfg.model,
            cfg.base_url.as_deref(),
            cfg.api_key_source.as_deref(),
        ),
        "lmstudio" => build_lmstudio_embeddings_client(
            &cfg.model,
            cfg.base_url.as_deref(),
            cfg.api_key_source.as_deref(),
        ),
        "model2vec" => {
            let service =
                Model2VecEmbeddingsService::new(cfg.model.clone(), cfg.effective_cache_dir());
            Ok(EmbeddingsClient::with_service(
                cfg.model.clone(),
                Arc::new(service),
            ))
        },
        "ort" => {
            let service = OrtEmbeddingsService::new(
                cfg.model.clone(),
                cfg.effective_cache_dir(),
                cfg.onnx_file.clone(),
            );
            Ok(EmbeddingsClient::with_service(
                cfg.model.clone(),
                Arc::new(service),
            ))
        },
        other => Err(anyhow!(
            "Unsupported embeddings provider: '{}'. Supported providers: {}",
            other,
            EmbeddingsConfig::SUPPORTED_PROVIDERS.join(", ")
        )),
    }
}

fn resolve_legacy_openai_api_key(source: &str) -> Result<String> {
    if source.starts_with("env:") || source.starts_with("file:") {
        return resolve_api_key(source);
    }

    if let Ok(value) = std::env::var(source) {
        return Ok(value);
    }

    let expanded_path = if let Some(stripped) = source.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join(stripped)
        } else {
            PathBuf::from(source)
        }
    } else {
        PathBuf::from(source)
    };

    if expanded_path.is_file() {
        return std::fs::read_to_string(&expanded_path)
            .with_context(|| format!("Failed to read API key from file: {}", source))
            .map(|s| s.trim().to_string());
    }

    resolve_api_key(source)
}

fn normalize_v1_endpoint(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

fn build_mlx_embeddings_client(
    model_name: &str,
    base_url: Option<&str>,
    api_key_source: Option<&str>,
) -> Result<EmbeddingsClient> {
    let endpoint = base_url
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("MLX_ENDPOINT").ok())
        .unwrap_or_else(|| "http://localhost:10240".to_string());
    let api_base = normalize_v1_endpoint(&endpoint);
    let api_key = match api_key_source {
        Some(source) => resolve_api_key(source)?,
        None => "mlx-key".to_string(),
    };

    let config = OpenAIConfig::new()
        .with_api_base(api_base)
        .with_api_key(api_key);

    let service = OpenAIEmbeddingsService::with_config_and_provider(config, "mlx");
    Ok(EmbeddingsClient::with_service(
        model_name.to_string(),
        Arc::new(service),
    ))
}

fn build_lmstudio_embeddings_client(
    model_name: &str,
    base_url: Option<&str>,
    api_key_source: Option<&str>,
) -> Result<EmbeddingsClient> {
    let endpoint = base_url
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("LMSTUDIO_ENDPOINT").ok())
        .unwrap_or_else(|| "http://localhost:1234".to_string());
    let api_base = normalize_v1_endpoint(&endpoint);
    let api_key = match api_key_source {
        Some(source) => resolve_api_key(source)?,
        None => "lmstudio-key".to_string(),
    };

    let config = OpenAIConfig::new()
        .with_api_base(api_base)
        .with_api_key(api_key);

    let service = OpenAIEmbeddingsService::with_config_and_provider(config, "lmstudio");
    Ok(EmbeddingsClient::with_service(
        model_name.to_string(),
        Arc::new(service),
    ))
}

#[cfg(test)]
mod embedding_sanitizer_tests {
    use super::sanitize_embedding_input;

    #[test]
    fn sanitizes_newlines_and_backslashes() {
        let raw = "line1\nline2\r\npath\\to\\file";
        let sanitized = sanitize_embedding_input(raw);
        assert_eq!(sanitized, "line1\\nline2\\r\\npath\\\\to\\\\file");
    }

    #[test]
    fn truncates_long_payloads() {
        let raw = "a".repeat(5000);
        let sanitized = sanitize_embedding_input(&raw);
        assert!(sanitized.ends_with("\\n[truncated]"));
        assert!(sanitized.len() <= 4096 + "\\n[truncated]".len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, EmbeddingsConfig};
    use anyhow::anyhow;
    use async_trait::async_trait;
    use std::sync::Arc;

    #[derive(Clone)]
    struct DummyService {
        embeddings: Vec<Vec<f32>>,
        fail: bool,
        provider: &'static str,
    }

    impl DummyService {
        fn ok_single(embedding: Vec<f32>) -> Self {
            Self {
                embeddings: vec![embedding],
                fail: false,
                provider: "openai",
            }
        }

        fn ok_batch(embeddings: Vec<Vec<f32>>) -> Self {
            Self {
                embeddings,
                fail: false,
                provider: "openai",
            }
        }

        fn err() -> Self {
            Self {
                embeddings: Vec::new(),
                fail: true,
                provider: "openai",
            }
        }
    }

    #[async_trait]
    impl EmbeddingsService for DummyService {
        async fn create_embeddings(
            &self,
            _model: &str,
            _inputs: Vec<String>,
        ) -> Result<Vec<Vec<f32>>> {
            if self.fail {
                return Err(anyhow!("boom"));
            }

            if self.embeddings.is_empty() {
                return Ok(Vec::new());
            }

            Ok(self.embeddings.clone())
        }

        fn provider_name(&self) -> &str {
            self.provider
        }
    }

    #[tokio::test]
    async fn embed_returns_the_service_embedding() {
        let embedding = vec![0.1, 0.2];
        let service = Arc::new(DummyService::ok_single(embedding.clone()));
        let client = EmbeddingsClient::with_service("model", service);

        let result = client.embed("input").await.unwrap();

        assert_eq!(result, embedding);
    }

    #[tokio::test]
    async fn embed_propagates_errors() {
        let service = Arc::new(DummyService::err());
        let client = EmbeddingsClient::with_service("model", service);

        let result = client.embed("input").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn embed_batch_returns_all_embeddings() {
        let service = Arc::new(DummyService::ok_batch(vec![vec![0.1, 0.2], vec![0.3, 0.4]]));
        let client = EmbeddingsClient::with_service("model", service);

        let inputs = ["first", "second"];
        let result = client.embed_batch(&inputs).await.unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0], vec![0.1, 0.2]);
        assert_eq!(result[1], vec![0.3, 0.4]);
    }

    #[test]
    fn factory_returns_none_when_unconfigured() {
        let config = AppConfig::default();
        let client = create_embeddings_client_from_config(&config).unwrap();
        assert!(client.is_none());
    }

    #[test]
    fn factory_defaults_to_local_model2vec_for_non_mock_chat_provider() {
        let mut config = AppConfig::default();
        config.model.provider = "openai".to_string();

        let client = create_embeddings_client_from_config(&config)
            .unwrap()
            .expect("non-mock provider should default to local model2vec embeddings");
        assert_eq!(client.provider_name(), "model2vec");
        assert_eq!(client.model(), "minishlab/blink-code-16M");
    }

    #[test]
    fn factory_respects_explicit_none_and_off_opt_out() {
        for provider in ["none", "off", "NONE", "Off"] {
            let mut config = AppConfig::default();
            config.model.provider = "openai".to_string();
            config.embeddings = Some(EmbeddingsConfig {
                provider: provider.to_string(),
                ..Default::default()
            });

            let client = create_embeddings_client_from_config(&config).unwrap();
            assert!(
                client.is_none(),
                "provider={provider} should disable embeddings"
            );
        }
    }

    #[test]
    fn factory_embeddings_section_overrides_legacy_model_field() {
        let mut config = AppConfig::default();
        config.model.provider = "anthropic".to_string();
        config.model.embeddings_model = Some("text-embedding-3-small".to_string());
        config.model.api_key_source = Some("env:NONEXISTENT_ANTHROPIC_KEY_XYZ".to_string());
        config.embeddings = Some(EmbeddingsConfig {
            provider: "model2vec".to_string(),
            model: "minishlab/blink-code-16M".to_string(),
            ..Default::default()
        });

        let client = create_embeddings_client_from_config(&config)
            .unwrap()
            .expect("client should be created");
        assert_eq!(client.provider_name(), "model2vec");
        assert_eq!(client.model(), "minishlab/blink-code-16M");
    }

    #[test]
    fn factory_routes_all_providers_with_accurate_labels() {
        for (provider, model) in [
            ("openai", "text-embedding-3-small"),
            ("mlx", "mlx-community/embed"),
            ("lmstudio", "text-embedding-nomic"),
            ("model2vec", "minishlab/blink-code-16M"),
            ("ort", "ibm-granite/granite-embedding-small-english-r2"),
        ] {
            let mut config = AppConfig::default();
            config.embeddings = Some(EmbeddingsConfig {
                provider: provider.to_string(),
                model: model.to_string(),
                ..Default::default()
            });

            let client = create_embeddings_client_from_config(&config)
                .unwrap()
                .expect("client should be created");
            assert_eq!(client.provider_name(), provider);
            assert_eq!(client.model(), model);
        }
    }

    #[test]
    fn factory_does_not_leak_non_openai_chat_api_key_to_legacy_openai_embeddings() {
        let mut config = AppConfig::default();
        config.model.provider = "anthropic".to_string();
        config.model.embeddings_model = Some("text-embedding-3-small".to_string());
        // If this key source were erroneously resolved for OpenAI embeddings,
        // `resolve_api_key` would fail because the env var does not exist.
        config.model.api_key_source = Some("env:SPEC_AI_TEST_MISSING_ANTHROPIC_KEY".to_string());

        let client = create_embeddings_client_from_config(&config)
            .expect("non-OpenAI api_key_source must not be resolved for OpenAI embeddings")
            .expect("client should be created");
        assert_eq!(client.provider_name(), "openai");
        assert_eq!(client.model(), "text-embedding-3-small");
    }

    #[test]
    fn factory_resolves_openai_chat_api_key_for_legacy_openai_embeddings() {
        let mut config = AppConfig::default();
        config.model.provider = "openai".to_string();
        config.model.embeddings_model = Some("text-embedding-3-small".to_string());
        // When chat provider IS openai, resolving a missing env var should fail as expected.
        config.model.api_key_source = Some("env:SPEC_AI_TEST_MISSING_OPENAI_KEY".to_string());

        let err = create_embeddings_client_from_config(&config);
        assert!(err.is_err());
    }

    #[test]
    fn factory_legacy_mlx_and_lmstudio_route_to_matching_provider_label() {
        for provider in ["mlx", "lmstudio"] {
            let mut config = AppConfig::default();
            config.model.provider = provider.to_string();
            config.model.embeddings_model = Some("local-embed".to_string());

            let client = create_embeddings_client_from_config(&config)
                .unwrap()
                .expect("client should be created");
            assert_eq!(client.provider_name(), provider);
            assert_eq!(client.model(), "local-embed");
        }
    }

    #[test]
    fn legacy_openai_api_key_resolves_bare_env_var_and_bare_file_path() {
        let env_var = "SPEC_AI_TEST_LEGACY_BARE_OPENAI_KEY";
        // SAFETY: Test-scoped unique environment variable name.
        unsafe {
            std::env::set_var(env_var, "sk-from-bare-env");
        }
        let resolved_env = resolve_legacy_openai_api_key(env_var).unwrap();
        // SAFETY: Clean up test-scoped environment variable.
        unsafe {
            std::env::remove_var(env_var);
        }
        assert_eq!(resolved_env, "sk-from-bare-env");

        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("openai.key");
        std::fs::write(&key_file, "sk-from-bare-file\n").unwrap();
        let key_path = key_file.to_string_lossy().to_string();

        let resolved_file = resolve_legacy_openai_api_key(&key_path).unwrap();
        assert_eq!(resolved_file, "sk-from-bare-file");

        // Verify factory accepts bare file path for legacy OpenAI provider.
        let mut config = AppConfig::default();
        config.model.provider = "openai".to_string();
        config.model.embeddings_model = Some("text-embedding-3-small".to_string());
        config.model.api_key_source = Some(key_path);
        let client = create_embeddings_client_from_config(&config)
            .unwrap()
            .expect("client should be created");
        assert_eq!(client.provider_name(), "openai");
        assert_eq!(client.model(), "text-embedding-3-small");

        // Direct literal key fallback when neither env var nor file exists.
        let literal = resolve_legacy_openai_api_key("sk-literal-fallback").unwrap();
        assert_eq!(literal, "sk-literal-fallback");
    }
}
