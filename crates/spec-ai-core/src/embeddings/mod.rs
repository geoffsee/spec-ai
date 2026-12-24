pub mod model2vec;
pub mod ort_backend;

use crate::agent::factory::resolve_api_key;
use crate::config::{AppConfig, EmbeddingsConfig};
use anyhow::{Context, Result, anyhow};
use async_openai::{
    config::{Config as _, OpenAIConfig},
    error::WrappedError,
    types::embeddings::{CreateEmbeddingRequestArgs, CreateEmbeddingResponse},
};
use async_trait::async_trait;
use reqwest_openai::StatusCode;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{debug, info, warn};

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

/// Returns `true` when `base_url` targets a host known not to expose an
/// OpenAI-compatible `/embeddings` endpoint (for example Groq or the
/// `spec-ai.cloud` chat gateway).
pub fn is_known_unsupported_embeddings_base_url(base_url: &str) -> bool {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return false;
    }

    let host = extract_host_lowercase(trimmed);
    let Some(host) = host else {
        return false;
    };

    host == "api.groq.com"
        || host == "groq.com"
        || host.ends_with(".groq.com")
        || host == "spec-ai.cloud"
        || host.ends_with(".spec-ai.cloud")
}

fn extract_host_lowercase(raw: &str) -> Option<String> {
    let without_scheme = raw.split_once("://").map(|(_, rest)| rest).unwrap_or(raw);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    if authority.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn is_unsupported_embeddings_response(status: StatusCode, body: &[u8]) -> bool {
    match status {
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => true,
        StatusCode::NOT_FOUND => {
            if let Ok(wrapped) = serde_json::from_slice::<WrappedError>(body)
                && wrapped
                    .error
                    .code
                    .as_deref()
                    .is_some_and(|code| code.eq_ignore_ascii_case("model_not_found"))
            {
                return false;
            }
            true
        },
        _ => false,
    }
}

const MAX_TRANSIENT_ATTEMPTS: usize = 3;
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(200);
const MAX_RETRY_AFTER_DELAY: Duration = Duration::from_secs(5);

fn is_retryable_embeddings_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || (status.is_server_error() && status != StatusCode::NOT_IMPLEMENTED)
}

fn parse_retry_after(headers: &reqwest_openai::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER_DELAY));
    }
    if let Ok(secs) = raw.parse::<f64>()
        && secs.is_finite()
        && secs >= 0.0
    {
        let capped = secs.min(MAX_RETRY_AFTER_DELAY.as_secs_f64());
        return Some(Duration::from_secs_f64(capped));
    }
    None
}

fn retry_delay(base: Duration, attempt: usize, retry_after: Option<Duration>) -> Duration {
    let exp = base.saturating_mul(1u32 << attempt.min(4));
    retry_after.unwrap_or(exp).min(MAX_RETRY_AFTER_DELAY)
}

/// Default service implementation that calls an OpenAI-compatible `/embeddings` endpoint.
#[derive(Clone)]
pub struct OpenAIEmbeddingsService {
    http_client: reqwest_openai::Client,
    config: OpenAIConfig,
    provider_label: String,
    api_base: String,
    retry_base_delay: Duration,
    unsupported: Arc<AtomicBool>,
    unsupported_logged: Arc<AtomicBool>,
}

impl Default for OpenAIEmbeddingsService {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenAIEmbeddingsService {
    /// Create a service with the default OpenAI configuration.
    pub fn new() -> Self {
        Self::with_config(OpenAIConfig::new())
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
        let api_base = config.api_base().to_string();
        let known_unsupported = is_known_unsupported_embeddings_base_url(&api_base);
        Self {
            http_client: reqwest_openai::Client::new(),
            config,
            provider_label: provider_label.into(),
            api_base,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            unsupported: Arc::new(AtomicBool::new(known_unsupported)),
            unsupported_logged: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    /// Returns `true` when remote `/embeddings` calls have been circuit-broken
    /// for this endpoint (either up front for a known unsupported host or after
    /// receiving an HTTP 404/405/501 response).
    pub fn is_unsupported(&self) -> bool {
        self.unsupported.load(Ordering::Acquire)
    }

    fn log_unsupported_once(&self, reason: &str) {
        if !self.unsupported_logged.swap(true, Ordering::AcqRel) {
            warn!(
                provider = %self.provider_label,
                api_base = %self.api_base,
                reason = %reason,
                "Disabling remote OpenAI /embeddings requests for unsupported endpoint"
            );
        }
    }
}

#[async_trait]
impl EmbeddingsService for OpenAIEmbeddingsService {
    async fn create_embeddings(&self, model: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        if self.unsupported.load(Ordering::Acquire) {
            self.log_unsupported_once("endpoint does not support /embeddings");
            return Err(anyhow!(
                "OpenAI embeddings disabled: endpoint '{}' does not support /embeddings",
                self.api_base
            ));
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

        let url = self.config.url("/embeddings");
        let query = self.config.query();
        let headers = self.config.headers();

        for attempt in 0..MAX_TRANSIENT_ATTEMPTS {
            let has_more_attempts = attempt + 1 < MAX_TRANSIENT_ATTEMPTS;
            let http_response = match self
                .http_client
                .post(&url)
                .headers(headers.clone())
                .query(&query)
                .json(&request)
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    if has_more_attempts {
                        let delay = retry_delay(self.retry_base_delay, attempt, None);
                        debug!(
                            provider = %self.provider_label,
                            attempt = attempt + 1,
                            delay_ms = delay.as_millis() as u64,
                            error = %err,
                            "Transient OpenAI embeddings transport error; retrying"
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(err).context("OpenAI embeddings request failed");
                },
            };

            let status = http_response.status();
            let retry_after = parse_retry_after(http_response.headers());
            if matches!(
                status,
                StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
            ) {
                self.unsupported.store(true, Ordering::Release);
                let reason = status.to_string();
                self.log_unsupported_once(&reason);
                return Err(anyhow!(
                    "OpenAI embeddings endpoint does not support /embeddings ({reason}); disabling further remote requests"
                ));
            }

            let bytes = match http_response.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    let should_retry =
                        status.is_success() || is_retryable_embeddings_status(status);
                    if should_retry && has_more_attempts {
                        let delay = retry_delay(self.retry_base_delay, attempt, retry_after);
                        debug!(
                            provider = %self.provider_label,
                            status = %status,
                            attempt = attempt + 1,
                            delay_ms = delay.as_millis() as u64,
                            error = %err,
                            "Transient error reading OpenAI embeddings response body; retrying"
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(err).with_context(|| {
                        format!("Failed to read OpenAI embeddings response body (HTTP {status})")
                    });
                },
            };

            if !status.is_success() {
                let detail = serde_json::from_slice::<WrappedError>(&bytes)
                    .map(|wrapped| wrapped.error.to_string())
                    .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).trim().to_string());

                if is_unsupported_embeddings_response(status, &bytes) {
                    self.unsupported.store(true, Ordering::Release);
                    let reason = format!("{status}: {detail}");
                    self.log_unsupported_once(&reason);
                    return Err(anyhow!(
                        "OpenAI embeddings endpoint does not support /embeddings ({reason}); disabling further remote requests"
                    ));
                }

                if is_retryable_embeddings_status(status) && has_more_attempts {
                    let delay = retry_delay(self.retry_base_delay, attempt, retry_after);
                    debug!(
                        provider = %self.provider_label,
                        status = %status,
                        attempt = attempt + 1,
                        delay_ms = delay.as_millis() as u64,
                        "Transient OpenAI embeddings HTTP error; retrying"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }

                return Err(anyhow!(
                    "OpenAI embeddings request failed ({status}): {detail}"
                ));
            }

            let response: CreateEmbeddingResponse = serde_json::from_slice(&bytes)
                .context("Failed to deserialize OpenAI embeddings response")?;

            let embeddings = response
                .data
                .into_iter()
                .map(|item| item.embedding)
                .collect::<Vec<_>>();

            if embeddings.is_empty() {
                return Err(anyhow!("OpenAI embeddings response was empty"));
            }
            return Ok(embeddings);
        }

        Err(anyhow!("OpenAI embeddings request failed after retries"))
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
        if embeddings_cfg
            .provider
            .trim()
            .eq_ignore_ascii_case("openai")
        {
            let env_base = std::env::var("OPENAI_BASE_URL").ok();
            let effective_base = embeddings_cfg.base_url.as_deref().or(env_base.as_deref());
            if let Some(base_url) = effective_base
                && is_known_unsupported_embeddings_base_url(base_url)
            {
                info!(
                    base_url = %base_url,
                    "Embeddings endpoint does not support OpenAI /embeddings; disabling remote embeddings"
                );
                return Ok(None);
            }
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
            let env_base = std::env::var("OPENAI_BASE_URL").ok();
            let effective_base = model.base_url.as_deref().or(env_base.as_deref());
            if let Some(base_url) = effective_base
                && is_known_unsupported_embeddings_base_url(base_url)
            {
                info!(
                    base_url = %base_url,
                    "Chat model endpoint does not support OpenAI /embeddings; disabling legacy remote embeddings (configure [embeddings] with provider = \"model2vec\" for local embeddings)"
                );
                return Ok(None);
            }
            let mut openai_cfg = OpenAIConfig::new();
            if let Some(ref base_url) = model.base_url {
                openai_cfg = openai_cfg.with_api_base(base_url.clone());
            }
            if let Some(source) = &model.api_key_source {
                let api_key = resolve_legacy_openai_api_key(source)?;
                openai_cfg = openai_cfg.with_api_key(api_key);
            }
            Ok(Some(EmbeddingsClient::with_config(
                model_name.clone(),
                openai_cfg,
            )))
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

    #[test]
    fn known_unsupported_embeddings_base_urls_are_detected() {
        for url in [
            "https://api.groq.com/openai/v1",
            "https://API.GROQ.COM/openai/v1/",
            "https://groq.com/v1",
            "https://spec-ai.cloud/v1",
            "https://api.spec-ai.cloud/v1",
            "https://dev.spec-ai.cloud:443/v1",
        ] {
            assert!(
                is_known_unsupported_embeddings_base_url(url),
                "expected {url} to be detected as unsupported"
            );
        }

        for url in [
            "https://api.openai.com/v1",
            "http://127.0.0.1:8080/v1",
            "http://localhost:1234/v1",
            "https://mygroq.example.com/v1",
            "https://not-spec-ai.cloud.example.com/v1",
            "",
        ] {
            assert!(
                !is_known_unsupported_embeddings_base_url(url),
                "expected {url} NOT to be detected as unsupported"
            );
        }
    }

    #[test]
    fn factory_fast_skips_remote_embeddings_for_groq_and_cloud_base_urls() {
        for base_url in ["https://api.groq.com/openai/v1", "https://spec-ai.cloud/v1"] {
            // Legacy model.embeddings_model path
            let mut legacy = AppConfig::default();
            legacy.model.provider = "openai".to_string();
            legacy.model.base_url = Some(base_url.to_string());
            legacy.model.embeddings_model = Some("text-embedding-3-small".to_string());
            legacy.model.api_key_source = Some("env:SPEC_AI_TEST_MISSING_GROQ_KEY".to_string());
            assert!(
                create_embeddings_client_from_config(&legacy)
                    .unwrap()
                    .is_none(),
                "legacy config for {base_url} should fast-skip remote embeddings"
            );

            // Explicit [embeddings] provider = "openai" path
            let mut explicit = AppConfig::default();
            explicit.embeddings = Some(EmbeddingsConfig {
                provider: "openai".to_string(),
                model: "text-embedding-3-small".to_string(),
                base_url: Some(base_url.to_string()),
                api_key_source: Some("env:SPEC_AI_TEST_MISSING_GROQ_KEY".to_string()),
                ..Default::default()
            });
            assert!(
                create_embeddings_client_from_config(&explicit)
                    .unwrap()
                    .is_none(),
                "explicit [embeddings] for {base_url} should fast-skip remote embeddings"
            );
        }
    }

    #[tokio::test]
    async fn openai_service_fast_skips_known_unsupported_base_url_without_http() {
        let cfg = OpenAIConfig::new()
            .with_api_base("https://api.groq.com/openai/v1")
            .with_api_key("test-key");
        let service = OpenAIEmbeddingsService::with_config(cfg);
        assert!(service.is_unsupported());

        let err = service
            .create_embeddings("text-embedding-3-small", vec!["hello".to_string()])
            .await
            .expect_err("known unsupported endpoint should fail immediately without HTTP");
        assert!(err.to_string().contains("does not support /embeddings"));
    }

    async fn spawn_mock_embeddings_sequence(
        responses: &'static [(&'static str, &'static str, &'static str)],
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let idx = hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let (status_line, content_type, body) =
                    responses[idx.min(responses.len().saturating_sub(1))];
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        (format!("http://{addr}/v1"), hits)
    }

    async fn spawn_mock_embeddings_server(
        status_line: &'static str,
        content_type: &'static str,
        body: &'static str,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let responses: &'static [(&'static str, &'static str, &'static str)] =
            Box::leak(Box::new([(status_line, content_type, body)]));
        spawn_mock_embeddings_sequence(responses).await
    }

    #[tokio::test]
    async fn openai_service_circuit_breaks_after_http_404_json() {
        let (base_url, hits) = spawn_mock_embeddings_server(
            "404 Not Found",
            "application/json",
            r#"{"error":{"message":"Unknown request URL: POST /v1/embeddings.","type":"invalid_request_error"}}"#,
        )
        .await;

        let cfg = OpenAIConfig::new()
            .with_api_base(base_url)
            .with_api_key("test-key");
        let service = Arc::new(OpenAIEmbeddingsService::with_config(cfg));
        let client = EmbeddingsClient::with_service("text-embedding-3-small", service.clone());

        assert!(!service.is_unsupported());
        assert!(client.embed("first turn").await.is_err());
        assert!(service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Subsequent calls must short-circuit without issuing another HTTP request.
        assert!(client.embed("second turn").await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn openai_service_circuit_breaks_after_http_405_plain_text_and_501() {
        for (status_line, body) in [
            ("405 Method Not Allowed", "405 Method Not Allowed"),
            ("501 Not Implemented", "Not Implemented"),
        ] {
            let (base_url, hits) =
                spawn_mock_embeddings_server(status_line, "text/plain", body).await;

            let cfg = OpenAIConfig::new()
                .with_api_base(base_url)
                .with_api_key("test-key");
            let service = Arc::new(OpenAIEmbeddingsService::with_config(cfg));
            let client = EmbeddingsClient::with_service("text-embedding-3-small", service.clone());

            assert!(client.embed("first").await.is_err());
            assert!(
                service.is_unsupported(),
                "expected circuit breaker to trip for {status_line}"
            );
            let hits_after_first = hits.load(Ordering::SeqCst);
            assert!(
                hits_after_first >= 1,
                "expected at least one HTTP call for {status_line}"
            );

            assert!(client.embed("second").await.is_err());
            assert_eq!(
                hits.load(Ordering::SeqCst),
                hits_after_first,
                "expected no additional HTTP calls after circuit break for {status_line}"
            );
        }
    }

    #[tokio::test]
    async fn openai_service_does_not_circuit_break_on_http_404_model_not_found() {
        let (base_url, hits) = spawn_mock_embeddings_server(
            "404 Not Found",
            "application/json",
            r#"{"error":{"message":"The model `missing-embed` does not exist","type":"invalid_request_error","code":"model_not_found"}}"#,
        )
        .await;

        let cfg = OpenAIConfig::new()
            .with_api_base(base_url)
            .with_api_key("test-key");
        let service = Arc::new(OpenAIEmbeddingsService::with_config(cfg));
        let client = EmbeddingsClient::with_service("missing-embed", service.clone());

        let err = client
            .embed("first turn")
            .await
            .expect_err("model_not_found should return an error");
        assert!(err.to_string().contains("missing-embed"));
        assert!(!service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Endpoint must remain enabled for subsequent calls.
        assert!(client.embed("second turn").await.is_err());
        assert!(!service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn openai_service_does_not_circuit_break_on_http_400_with_status_like_substring() {
        let (base_url, hits) = spawn_mock_embeddings_server(
            "400 Bad Request",
            "text/plain",
            "Input exceeds 405 tokens",
        )
        .await;

        let cfg = OpenAIConfig::new()
            .with_api_base(base_url)
            .with_api_key("test-key");
        let service = Arc::new(OpenAIEmbeddingsService::with_config(cfg));
        let client = EmbeddingsClient::with_service("text-embedding-3-small", service.clone());

        let err = client
            .embed("too long input")
            .await
            .expect_err("HTTP 400 should return an error");
        assert!(err.to_string().contains("Input exceeds 405 tokens"));
        assert!(!service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Must NOT trip the circuit breaker despite "405" in the plain-text body.
        assert!(client.embed("retry").await.is_err());
        assert!(!service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn openai_service_does_not_circuit_break_on_transient_500() {
        let (base_url, hits) = spawn_mock_embeddings_server(
            "500 Internal Server Error",
            "text/plain",
            "upstream temporarily unavailable",
        )
        .await;

        let cfg = OpenAIConfig::new()
            .with_api_base(base_url)
            .with_api_key("test-key");
        let service = Arc::new(
            OpenAIEmbeddingsService::with_config(cfg)
                .with_retry_base_delay(Duration::from_millis(1)),
        );
        let client = EmbeddingsClient::with_service("text-embedding-3-small", service.clone());

        assert!(client.embed("first").await.is_err());
        assert!(!service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), MAX_TRANSIENT_ATTEMPTS);

        assert!(client.embed("second").await.is_err());
        assert!(!service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), MAX_TRANSIENT_ATTEMPTS * 2);
    }

    #[tokio::test]
    async fn openai_service_retries_transient_500_and_succeeds_on_second_attempt() {
        const RESPONSES: &[(&str, &str, &str)] = &[
            (
                "500 Internal Server Error",
                "text/plain",
                "temporary upstream outage",
            ),
            (
                "200 OK",
                "application/json",
                r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.25,0.5,0.75]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":2,"total_tokens":2}}"#,
            ),
        ];

        let (base_url, hits) = spawn_mock_embeddings_sequence(RESPONSES).await;
        let cfg = OpenAIConfig::new()
            .with_api_base(base_url)
            .with_api_key("test-key");
        let service = Arc::new(
            OpenAIEmbeddingsService::with_config(cfg)
                .with_retry_base_delay(Duration::from_millis(1)),
        );
        let client = EmbeddingsClient::with_service("text-embedding-3-small", service.clone());

        let embedding = client
            .embed("retry me")
            .await
            .expect("second attempt after transient 500 should succeed");
        assert_eq!(embedding, vec![0.25, 0.5, 0.75]);
        assert!(!service.is_unsupported());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn parse_retry_after_caps_huge_floats_without_panicking() {
        for raw in ["18446744073709551616", "1e300", "999999.5"] {
            let mut headers = reqwest_openai::header::HeaderMap::new();
            headers.insert("retry-after", raw.parse().unwrap());
            assert_eq!(parse_retry_after(&headers), Some(MAX_RETRY_AFTER_DELAY));
        }

        let mut headers = reqwest_openai::header::HeaderMap::new();
        headers.insert("retry-after", "1.5".parse().unwrap());
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_millis(1500))
        );
    }
}
