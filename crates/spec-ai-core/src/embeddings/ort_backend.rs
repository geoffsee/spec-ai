use crate::embeddings::{EmbeddingsService, l2_normalize};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use ndarray::Array2;
use ort::{session::Session, value::TensorRef};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokenizers::{Tokenizer, TruncationParams};
use tokio::sync::OnceCell;
use tracing::debug;

/// Default ONNX filename candidates tried in order when `onnx_file` is not specified.
pub const DEFAULT_ONNX_CANDIDATES: [&str; 4] = [
    "onnx/model_quantized.onnx",
    "onnx/model_int8.onnx",
    "onnx/model.onnx",
    "model.onnx",
];

const DEFAULT_MAX_TOKEN_LENGTH: usize = 512;
const MAX_REASONABLE_TOKEN_LENGTH: usize = 8192;
const HF_INFO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolingStrategy {
    Mean,
    Cls,
}

#[derive(Debug, serde::Deserialize)]
struct PoolingConfigJson {
    #[serde(default)]
    pooling_mode_cls_token: bool,
    #[serde(default)]
    pooling_mode_mean_tokens: bool,
}

fn parse_pooling_strategy(json_str: &str) -> Result<PoolingStrategy> {
    let cfg: PoolingConfigJson =
        serde_json::from_str(json_str).context("Failed to parse 1_Pooling/config.json")?;
    if cfg.pooling_mode_cls_token && !cfg.pooling_mode_mean_tokens {
        Ok(PoolingStrategy::Cls)
    } else {
        Ok(PoolingStrategy::Mean)
    }
}

fn load_pooling_strategy(path: Option<&Path>) -> PoolingStrategy {
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|contents| parse_pooling_strategy(&contents).ok())
        .unwrap_or(PoolingStrategy::Mean)
}

fn extract_clamped_length(value: &serde_json::Value, key: &str) -> Option<usize> {
    let field = value.get(key)?;
    let raw = if let Some(u) = field.as_u64() {
        if u == 0 {
            return None;
        }
        usize::try_from(u).unwrap_or(MAX_REASONABLE_TOKEN_LENGTH)
    } else {
        let f = field.as_f64()?;
        if !f.is_finite() || f < 1.0 {
            return None;
        }
        if f >= MAX_REASONABLE_TOKEN_LENGTH as f64 {
            MAX_REASONABLE_TOKEN_LENGTH
        } else {
            f as usize
        }
    };
    Some(raw.min(MAX_REASONABLE_TOKEN_LENGTH))
}

fn read_json_length(path: Option<&Path>, key: &str) -> Option<usize> {
    let contents = std::fs::read_to_string(path?).ok()?;
    let value: serde_json::Value = serde_json::from_str(&contents).ok()?;
    extract_clamped_length(&value, key)
}

fn resolve_max_token_length(
    config_path: Option<&Path>,
    tokenizer_config_path: Option<&Path>,
) -> usize {
    let config_max = read_json_length(config_path, "max_position_embeddings");
    let tokenizer_max = read_json_length(tokenizer_config_path, "model_max_length");
    match (config_max, tokenizer_max) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => DEFAULT_MAX_TOKEN_LENGTH,
    }
}

static ORT_INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();

fn ensure_ort_initialized() -> Result<()> {
    let res = ORT_INIT.get_or_init(|| {
        ort::init()
            .with_name("spec-ai-embeddings")
            .commit()
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    res.clone()
        .map_err(|e| anyhow!("Failed to initialize ONNX Runtime: {}", e))
}

struct LoadedOrtModel {
    tokenizer: Tokenizer,
    session: Mutex<Session>,
    has_token_type_ids: bool,
    pooling: PoolingStrategy,
}

impl LoadedOrtModel {
    fn load_from_files(
        tokenizer_path: &Path,
        onnx_path: &Path,
        config_path: Option<&Path>,
        tokenizer_config_path: Option<&Path>,
        pooling_config_path: Option<&Path>,
    ) -> Result<Self> {
        ensure_ort_initialized()?;

        let mut tokenizer = Tokenizer::from_file(tokenizer_path).map_err(|err| {
            anyhow!(
                "Failed to load ORT tokenizer from {}: {}",
                tokenizer_path.display(),
                err
            )
        })?;

        let max_length = resolve_max_token_length(config_path, tokenizer_config_path);
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length,
                ..Default::default()
            }))
            .map_err(|err| anyhow!("Failed to configure ORT tokenizer truncation: {}", err))?;

        let pooling = load_pooling_strategy(pooling_config_path);

        let session = Session::builder()
            .context("Failed to create ONNX Runtime session builder")?
            .commit_from_file(onnx_path)
            .with_context(|| format!("Failed to load ONNX model from {}", onnx_path.display()))?;

        let has_token_type_ids = session
            .inputs
            .iter()
            .any(|input| input.name == "token_type_ids");

        Ok(Self {
            tokenizer,
            session: Mutex::new(session),
            has_token_type_ids,
            pooling,
        })
    }

    fn embed_batch(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut encodings = Vec::with_capacity(inputs.len());
        let mut max_len = 0usize;
        for input in inputs {
            let enc = self
                .tokenizer
                .encode(input.as_str(), true)
                .map_err(|err| anyhow!("ORT tokenization failed: {}", err))?;
            max_len = max_len.max(enc.len());
            encodings.push(enc);
        }

        let batch_size = encodings.len();
        let seq_len = max_len.max(1);

        let mut input_ids = Array2::<i64>::zeros((batch_size, seq_len));
        let mut attention_mask = Array2::<i64>::zeros((batch_size, seq_len));
        let mut token_type_ids = Array2::<i64>::zeros((batch_size, seq_len));

        for (b, enc) in encodings.iter().enumerate() {
            let ids = enc.get_ids();
            let mask = enc.get_attention_mask();
            let type_ids = enc.get_type_ids();
            for t in 0..ids.len() {
                input_ids[[b, t]] = i64::from(ids[t]);
                attention_mask[[b, t]] = i64::from(mask.get(t).copied().unwrap_or(1));
                token_type_ids[[b, t]] = i64::from(type_ids.get(t).copied().unwrap_or(0));
            }
        }

        let mut session = self
            .session
            .lock()
            .map_err(|_| anyhow!("ORT session mutex poisoned"))?;

        let outputs = if self.has_token_type_ids {
            session.run(ort::inputs![
                "input_ids" => TensorRef::from_array_view(&input_ids)?,
                "attention_mask" => TensorRef::from_array_view(&attention_mask)?,
                "token_type_ids" => TensorRef::from_array_view(&token_type_ids)?,
            ])?
        } else {
            session.run(ort::inputs![
                "input_ids" => TensorRef::from_array_view(&input_ids)?,
                "attention_mask" => TensorRef::from_array_view(&attention_mask)?,
            ])?
        };

        if outputs.len() == 0 {
            return Err(anyhow!("ONNX session returned no outputs"));
        }

        let array = if outputs.contains_key("sentence_embedding") {
            outputs["sentence_embedding"]
                .try_extract_array::<f32>()
                .context("Failed to extract f32 tensor from 'sentence_embedding' output")?
        } else if outputs.contains_key("last_hidden_state") {
            outputs["last_hidden_state"]
                .try_extract_array::<f32>()
                .context("Failed to extract f32 tensor from 'last_hidden_state' output")?
        } else if outputs.contains_key("token_embeddings") {
            outputs["token_embeddings"]
                .try_extract_array::<f32>()
                .context("Failed to extract f32 tensor from 'token_embeddings' output")?
        } else {
            let mut rank3 = None;
            for i in 0..outputs.len() {
                if let Ok(arr) = outputs[i].try_extract_array::<f32>()
                    && arr.ndim() == 3
                {
                    rank3 = Some(arr);
                    break;
                }
            }
            match rank3 {
                Some(arr) => arr,
                None => outputs[0]
                    .try_extract_array::<f32>()
                    .context("Failed to extract f32 tensor from ONNX embeddings output")?,
            }
        };

        let shape = array.shape();
        match shape.len() {
            2 => {
                // Direct [batch, dim] sentence embeddings
                let dim = shape[1];
                let mut results = Vec::with_capacity(batch_size);
                for b in 0..batch_size {
                    let mut vec = Vec::with_capacity(dim);
                    for d in 0..dim {
                        vec.push(array[[b, d]]);
                    }
                    l2_normalize(&mut vec);
                    results.push(vec);
                }
                Ok(results)
            },
            3 => {
                // [batch, seq_len, dim] hidden states -> CLS or attention-masked mean pooling + L2 norm
                let out_seq_len = shape[1].min(seq_len);
                let dim = shape[2];
                let mut results = Vec::with_capacity(batch_size);
                for b in 0..batch_size {
                    let vec = match self.pooling {
                        PoolingStrategy::Cls => cls_pool_row(&array, b, out_seq_len, dim),
                        PoolingStrategy::Mean => {
                            mean_pool_row(&array, &attention_mask, b, out_seq_len, dim)
                        },
                    };
                    results.push(vec);
                }
                Ok(results)
            },
            rank => Err(anyhow!(
                "Unexpected ONNX embeddings output rank {} (shape {:?}); expected 2D or 3D",
                rank,
                shape
            )),
        }
    }
}

fn cls_pool_row(
    hidden: &ndarray::ArrayViewD<'_, f32>,
    batch_idx: usize,
    seq_len: usize,
    dim: usize,
) -> Vec<f32> {
    if seq_len == 0 {
        return vec![0.0_f32; dim];
    }
    let mut pooled = Vec::with_capacity(dim);
    for d in 0..dim {
        pooled.push(hidden[[batch_idx, 0, d]]);
    }
    l2_normalize(&mut pooled);
    pooled
}

fn mean_pool_row(
    hidden: &ndarray::ArrayViewD<'_, f32>,
    attention_mask: &Array2<i64>,
    batch_idx: usize,
    seq_len: usize,
    dim: usize,
) -> Vec<f32> {
    let mut pooled = vec![0.0_f32; dim];
    let mut valid_tokens = 0usize;
    for t in 0..seq_len {
        if attention_mask[[batch_idx, t]] <= 0 {
            continue;
        }
        for (d, acc) in pooled.iter_mut().enumerate() {
            *acc += hidden[[batch_idx, t, d]];
        }
        valid_tokens += 1;
    }
    if valid_tokens > 0 {
        let denom = valid_tokens as f32;
        for v in &mut pooled {
            *v /= denom;
        }
        l2_normalize(&mut pooled);
    }
    pooled
}

/// Local ONNX Runtime embeddings service (`provider = "ort"`).
///
/// Supports loading `tokenizer.json` + an ONNX model from a local directory OR
/// lazily downloading them from Hugging Face into `cache_dir` on first use.
pub struct OrtEmbeddingsService {
    model: String,
    cache_dir: PathBuf,
    onnx_file: Option<String>,
    loaded: OnceCell<Arc<LoadedOrtModel>>,
}

impl OrtEmbeddingsService {
    /// Create a lazily-initialized ORT embeddings service.
    pub fn new(model: impl Into<String>, cache_dir: PathBuf, onnx_file: Option<String>) -> Self {
        Self {
            model: model.into(),
            cache_dir,
            onnx_file,
            loaded: OnceCell::new(),
        }
    }

    async fn get_or_load(&self) -> Result<Arc<LoadedOrtModel>> {
        let model = self.model.clone();
        let cache_dir = self.cache_dir.clone();
        let onnx_file = self.onnx_file.clone();
        self.loaded
            .get_or_try_init(|| async move {
                tokio::task::spawn_blocking(move || {
                    load_ort_model(&model, &cache_dir, onnx_file.as_deref())
                })
                .await
                .context("ORT embeddings loader task panicked")?
                .map(Arc::new)
            })
            .await
            .cloned()
    }
}

/// Derive the primary ONNX external-data sidecar path for a repository ONNX file
/// (e.g. `"onnx/model.onnx"` -> `"onnx/model.onnx_data"`).
fn derive_external_data_sidecar(onnx_repo_path: &str) -> String {
    format!("{onnx_repo_path}_data")
}

struct ResolvedModelFiles {
    tokenizer_path: PathBuf,
    onnx_path: PathBuf,
    config_path: Option<PathBuf>,
    tokenizer_config_path: Option<PathBuf>,
    pooling_config_path: Option<PathBuf>,
}

fn resolve_cached_hf_files(
    cache_repo: &hf_hub::CacheRepo,
    onnx_file: Option<&str>,
) -> Option<ResolvedModelFiles> {
    let tokenizer_path = cache_repo.get("tokenizer.json")?;
    let onnx_path = if let Some(explicit) = onnx_file {
        cache_repo.get(explicit)?
    } else {
        DEFAULT_ONNX_CANDIDATES
            .iter()
            .find_map(|candidate| cache_repo.get(candidate))?
    };
    Some(ResolvedModelFiles {
        tokenizer_path,
        onnx_path,
        config_path: cache_repo.get("config.json"),
        tokenizer_config_path: cache_repo.get("tokenizer_config.json"),
        pooling_config_path: cache_repo.get("1_Pooling/config.json"),
    })
}

fn fetch_repo_info_bounded(repo: &hf_hub::api::sync::ApiRepo) -> Option<hf_hub::api::RepoInfo> {
    let response = match repo.info_request().timeout(HF_INFO_TIMEOUT).call() {
        Ok(resp) => resp,
        Err(err) => {
            debug!(
                error = %err,
                "Failed to fetch Hugging Face repo metadata within timeout"
            );
            return None;
        },
    };
    match response.into_json::<hf_hub::api::RepoInfo>() {
        Ok(info) => Some(info),
        Err(err) => {
            debug!(
                error = %err,
                "Failed to parse Hugging Face repo metadata response"
            );
            None
        },
    }
}

fn is_onnx_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("onnx"))
}

/// Find companion external weight files in `repo_files` for `onnx_repo_path`.
///
/// Matches standard ONNX external-data conventions in the same directory:
/// - `<onnx_repo_path>_data` (e.g. `onnx/model.onnx_data`)
/// - `<onnx_repo_path>_data_<shard>` (e.g. `onnx/model.onnx_data_1`)
/// - `<onnx_repo_path>.data` / `<onnx_repo_path>.data_<shard>`
fn find_external_data_siblings(onnx_repo_path: &str, repo_files: &[String]) -> Vec<String> {
    let underscore_primary = derive_external_data_sidecar(onnx_repo_path);
    let underscore_shard_prefix = format!("{underscore_primary}_");
    let dot_primary = format!("{onnx_repo_path}.data");
    let dot_shard_prefix = format!("{dot_primary}_");

    let mut matches: Vec<String> = repo_files
        .iter()
        .filter(|file| {
            let f = file.as_str();
            f == underscore_primary
                || f.starts_with(&underscore_shard_prefix)
                || f == dot_primary
                || f.starts_with(&dot_shard_prefix)
        })
        .cloned()
        .collect();
    matches.sort();
    matches.dedup();
    matches
}

fn missing_onnx_repo_error(
    model: &str,
    explicit: Option<&str>,
    repo_files: &[String],
) -> anyhow::Error {
    let has_safetensors = repo_files.iter().any(|f| {
        Path::new(f)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("safetensors"))
    });
    let weights_note = if has_safetensors {
        " (found safetensors weights only)"
    } else {
        ""
    };
    let explicit_note = match explicit {
        Some(name) => format!(" (configured onnx_file: '{}')", name),
        None => String::new(),
    };
    anyhow!(
        "Hugging Face repository '{}' contains no .onnx model files{}{}. \
         The 'ort' embeddings provider requires an ONNX export; use an ONNX-converted \
         repository (for example under 'onnx-community/...') or export the model to ONNX \
         and configure `embeddings.onnx_file`.",
        model,
        weights_note,
        explicit_note
    )
}

fn select_repo_onnx_file(
    model: &str,
    explicit: Option<&str>,
    repo_files: &[String],
) -> Result<String> {
    let mut available_onnx: Vec<&str> = repo_files
        .iter()
        .map(String::as_str)
        .filter(|f| is_onnx_file(f))
        .collect();
    available_onnx.sort_unstable();

    if let Some(name) = explicit {
        if repo_files.iter().any(|f| f == name) {
            return Ok(name.to_string());
        }
        if available_onnx.is_empty() {
            return Err(missing_onnx_repo_error(model, Some(name), repo_files));
        }
        return Err(anyhow!(
            "Configured onnx_file '{}' not found in Hugging Face repository '{}'. \
             Available .onnx files: {}",
            name,
            model,
            available_onnx.join(", ")
        ));
    }

    for candidate in DEFAULT_ONNX_CANDIDATES {
        if repo_files.iter().any(|f| f == candidate) {
            return Ok(candidate.to_string());
        }
    }

    if available_onnx.is_empty() {
        return Err(missing_onnx_repo_error(model, None, repo_files));
    }

    Err(anyhow!(
        "No default ONNX model file found in Hugging Face repository '{}' (tried: {}). \
         Available .onnx files: {}. Set `embeddings.onnx_file` to select one.",
        model,
        DEFAULT_ONNX_CANDIDATES.join(", "),
        available_onnx.join(", ")
    ))
}

fn resolve_local_onnx_file(dir: &Path, explicit: Option<&str>) -> Result<PathBuf> {
    if let Some(name) = explicit {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
        return Err(anyhow!(
            "Configured onnx_file '{}' not found in {}",
            name,
            dir.display()
        ));
    }

    for candidate in DEFAULT_ONNX_CANDIDATES {
        let path = dir.join(candidate);
        if path.is_file() {
            return Ok(path);
        }
    }

    Err(anyhow!(
        "No ONNX model found in {} (tried: {})",
        dir.display(),
        DEFAULT_ONNX_CANDIDATES.join(", ")
    ))
}

fn load_ort_model(
    model: &str,
    cache_dir: &Path,
    onnx_file: Option<&str>,
) -> Result<LoadedOrtModel> {
    let local_path = Path::new(model);
    if local_path.is_dir() {
        let tokenizer_path = local_path.join("tokenizer.json");
        let onnx_path = resolve_local_onnx_file(local_path, onnx_file)?;
        let config_path = local_path.join("config.json");
        let tokenizer_config_path = local_path.join("tokenizer_config.json");
        let pooling_config_path = local_path.join("1_Pooling/config.json");
        return LoadedOrtModel::load_from_files(
            &tokenizer_path,
            &onnx_path,
            config_path.is_file().then_some(config_path.as_path()),
            tokenizer_config_path
                .is_file()
                .then_some(tokenizer_config_path.as_path()),
            pooling_config_path
                .is_file()
                .then_some(pooling_config_path.as_path()),
        );
    }

    // Fast path: load directly from the local hf-hub cache without any network calls.
    // If a pre-existing cache is missing external weight sidecars, loading will fail
    // and we fall through to the Hub path to fetch the complete immutable snapshot.
    let cache_repo = hf_hub::Cache::new(cache_dir.to_path_buf()).model(model.to_string());
    let mut cached_load_err = None;
    if let Some(cached) = resolve_cached_hf_files(&cache_repo, onnx_file) {
        match LoadedOrtModel::load_from_files(
            &cached.tokenizer_path,
            &cached.onnx_path,
            cached.config_path.as_deref(),
            cached.tokenizer_config_path.as_deref(),
            cached.pooling_config_path.as_deref(),
        ) {
            Ok(loaded) => return Ok(loaded),
            Err(err) => {
                debug!(
                    model = model,
                    onnx_path = %cached.onnx_path.display(),
                    error = %err,
                    "Cached ORT model failed to load; attempting Hub refresh"
                );
                cached_load_err = Some(err);
            },
        }
    }

    std::fs::create_dir_all(cache_dir).with_context(|| {
        format!(
            "Failed to create embeddings cache directory {}",
            cache_dir.display()
        )
    })?;
    let api = hf_hub::api::sync::ApiBuilder::new()
        .with_cache_dir(cache_dir.to_path_buf())
        .build()
        .context("Failed to initialize Hugging Face Hub API client")?;
    let repo = api.model(model.to_string());

    let files = if let Some(info) = fetch_repo_info_bounded(&repo) {
        let repo_files: Vec<String> = info.siblings.into_iter().map(|s| s.rfilename).collect();
        let selected = select_repo_onnx_file(model, onnx_file, &repo_files)?;

        // Pin all downloads (graph, external weight sidecars, tokenizer, configs) to the
        // same immutable commit SHA so sharded sidecars can never split across snapshots.
        let pinned_repo = api.repo(hf_hub::Repo::with_revision(
            model.to_string(),
            hf_hub::RepoType::Model,
            info.sha.clone(),
        ));
        let onnx_path = pinned_repo.get(&selected).with_context(|| {
            format!(
                "Failed to download ONNX file '{}' for ORT model '{}'",
                selected, model
            )
        })?;

        for sidecar in find_external_data_siblings(&selected, &repo_files) {
            debug!(
                model = model,
                onnx_file = %selected,
                sidecar = %sidecar,
                revision = %info.sha,
                "Downloading external ONNX weight sidecar"
            );
            pinned_repo.get(&sidecar).with_context(|| {
                format!(
                    "Failed to download external ONNX weight file '{}' for ORT model '{}'",
                    sidecar, model
                )
            })?;
        }

        let tokenizer_path = pinned_repo.get("tokenizer.json").with_context(|| {
            format!(
                "Failed to download tokenizer.json for ORT model '{}'",
                model
            )
        })?;
        let config_path = pinned_repo.get("config.json").ok();
        let tokenizer_config_path = pinned_repo.get("tokenizer_config.json").ok();
        let pooling_config_path = pinned_repo.get("1_Pooling/config.json").ok();

        // Point the default `main` cache ref at this complete snapshot so subsequent
        // loads hit the zero-network cache-first fast path.
        if let Err(err) = cache_repo.create_ref(&info.sha) {
            debug!(
                model = model,
                revision = %info.sha,
                error = %err,
                "Failed to update local hf-hub main ref for cached snapshot"
            );
        }

        ResolvedModelFiles {
            tokenizer_path,
            onnx_path,
            config_path,
            tokenizer_config_path,
            pooling_config_path,
        }
    } else if let Some(err) = cached_load_err {
        return Err(err);
    } else {
        // Metadata request failed on a cold cache; fall back to direct candidate downloads
        // without issuing speculative unbounded sidecar probes.
        let onnx_path = if let Some(explicit) = onnx_file {
            repo.get(explicit).with_context(|| {
                format!(
                    "Failed to download configured onnx_file '{}' for ORT model '{}'",
                    explicit, model
                )
            })?
        } else {
            let mut found = None;
            let mut last_err = None;
            for candidate in DEFAULT_ONNX_CANDIDATES {
                match repo.get(candidate) {
                    Ok(path) => {
                        found = Some(path);
                        break;
                    },
                    Err(err) => {
                        last_err = Some(err);
                    },
                }
            }
            found.ok_or_else(|| {
                anyhow!(
                    "Failed to download ONNX file for '{}' (tried {}): {}. \
                     If this repository only contains safetensors/PyTorch weights, use an \
                     ONNX export repository (e.g. 'onnx-community/...') or set \
                     `embeddings.onnx_file`.",
                    model,
                    DEFAULT_ONNX_CANDIDATES.join(", "),
                    last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "unknown error".to_string())
                )
            })?
        };
        let tokenizer_path = repo.get("tokenizer.json").with_context(|| {
            format!(
                "Failed to download tokenizer.json for ORT model '{}'",
                model
            )
        })?;
        let config_path = repo.get("config.json").ok();
        let tokenizer_config_path = repo.get("tokenizer_config.json").ok();
        let pooling_config_path = repo.get("1_Pooling/config.json").ok();
        ResolvedModelFiles {
            tokenizer_path,
            onnx_path,
            config_path,
            tokenizer_config_path,
            pooling_config_path,
        }
    };

    LoadedOrtModel::load_from_files(
        &files.tokenizer_path,
        &files.onnx_path,
        files.config_path.as_deref(),
        files.tokenizer_config_path.as_deref(),
        files.pooling_config_path.as_deref(),
    )
}

#[async_trait]
impl EmbeddingsService for OrtEmbeddingsService {
    async fn create_embeddings(&self, _model: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let loaded = self.get_or_load().await?;
        tokio::task::spawn_blocking(move || loaded.embed_batch(&inputs))
            .await
            .context("ORT embeddings task panicked")?
    }

    fn provider_name(&self) -> &str {
        "ort"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolve_local_onnx_prefers_explicit_override() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("onnx")).unwrap();
        std::fs::write(dir.path().join("onnx/model_quantized.onnx"), b"").unwrap();
        std::fs::write(dir.path().join("custom.onnx"), b"").unwrap();

        let resolved = resolve_local_onnx_file(dir.path(), Some("custom.onnx")).unwrap();
        assert_eq!(resolved, dir.path().join("custom.onnx"));
    }

    #[test]
    fn resolve_local_onnx_auto_detects_in_priority_order() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("model.onnx"), b"").unwrap();
        assert_eq!(
            resolve_local_onnx_file(dir.path(), None).unwrap(),
            dir.path().join("model.onnx")
        );

        std::fs::create_dir_all(dir.path().join("onnx")).unwrap();
        std::fs::write(dir.path().join("onnx/model.onnx"), b"").unwrap();
        assert_eq!(
            resolve_local_onnx_file(dir.path(), None).unwrap(),
            dir.path().join("onnx/model.onnx")
        );

        std::fs::write(dir.path().join("onnx/model_int8.onnx"), b"").unwrap();
        assert_eq!(
            resolve_local_onnx_file(dir.path(), None).unwrap(),
            dir.path().join("onnx/model_int8.onnx")
        );

        std::fs::write(dir.path().join("onnx/model_quantized.onnx"), b"").unwrap();
        assert_eq!(
            resolve_local_onnx_file(dir.path(), None).unwrap(),
            dir.path().join("onnx/model_quantized.onnx")
        );
    }

    #[test]
    fn resolve_local_onnx_errors_when_missing() {
        let dir = tempdir().unwrap();
        let err = resolve_local_onnx_file(dir.path(), None).unwrap_err();
        assert!(err.to_string().contains("onnx/model_quantized.onnx"));
    }

    #[test]
    fn parse_pooling_config_selects_cls_vs_mean() {
        let granite_cls = r#"{
            "pooling_mode_cls_token": true,
            "pooling_mode_mean_tokens": false
        }"#;
        assert_eq!(
            parse_pooling_strategy(granite_cls).unwrap(),
            PoolingStrategy::Cls
        );

        let mean_only = r#"{
            "pooling_mode_cls_token": false,
            "pooling_mode_mean_tokens": true
        }"#;
        assert_eq!(
            parse_pooling_strategy(mean_only).unwrap(),
            PoolingStrategy::Mean
        );

        let both_enabled = r#"{
            "pooling_mode_cls_token": true,
            "pooling_mode_mean_tokens": true
        }"#;
        assert_eq!(
            parse_pooling_strategy(both_enabled).unwrap(),
            PoolingStrategy::Mean
        );

        // Missing file defaults to Mean.
        assert_eq!(load_pooling_strategy(None), PoolingStrategy::Mean);

        let dir = tempdir().unwrap();
        let pooling_path = dir.path().join("config.json");
        std::fs::write(&pooling_path, granite_cls).unwrap();
        assert_eq!(
            load_pooling_strategy(Some(&pooling_path)),
            PoolingStrategy::Cls
        );
    }

    #[test]
    fn resolve_max_token_length_reads_config_and_caps_sentinels() {
        let dir = tempdir().unwrap();

        // Neither file present -> default 512.
        assert_eq!(resolve_max_token_length(None, None), 512);

        // config.json max_position_embeddings respected.
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, r#"{"max_position_embeddings": 1024}"#).unwrap();
        assert_eq!(resolve_max_token_length(Some(&config_path), None), 1024);

        // Huge sentinel in tokenizer_config.json (like 1e30) is capped to 8192,
        // and combined with config.json takes the smaller limit (1024).
        let tok_cfg_path = dir.path().join("tokenizer_config.json");
        std::fs::write(
            &tok_cfg_path,
            r#"{"model_max_length": 1000000000000000019884624838656}"#,
        )
        .unwrap();
        assert_eq!(resolve_max_token_length(None, Some(&tok_cfg_path)), 8192);
        assert_eq!(
            resolve_max_token_length(Some(&config_path), Some(&tok_cfg_path)),
            1024
        );

        // Smaller tokenizer_config.json limit (e.g. 512 vs RoBERTa 514) wins.
        std::fs::write(&config_path, r#"{"max_position_embeddings": 514}"#).unwrap();
        std::fs::write(&tok_cfg_path, r#"{"model_max_length": 512}"#).unwrap();
        assert_eq!(
            resolve_max_token_length(Some(&config_path), Some(&tok_cfg_path)),
            512
        );
    }

    #[test]
    fn cls_and_mean_pooling_produce_expected_normalized_vectors() {
        // Shape: [batch=1, seq=2, dim=2]
        // Token 0 (CLS): [3.0, 4.0] -> L2 norm = 5.0 -> [0.6, 0.8]
        // Token 1:       [3.0, 0.0]
        // Mean of both:  [3.0, 2.0] -> norm = sqrt(13)
        let hidden = ndarray::Array3::from_shape_vec((1, 2, 2), vec![3.0_f32, 4.0, 3.0, 0.0])
            .unwrap()
            .into_dyn();
        let mask = Array2::from_shape_vec((1, 2), vec![1_i64, 1]).unwrap();

        let cls = cls_pool_row(&hidden.view(), 0, 2, 2);
        assert!((cls[0] - 0.6).abs() < 1e-5, "cls={cls:?}");
        assert!((cls[1] - 0.8).abs() < 1e-5, "cls={cls:?}");

        let mean = mean_pool_row(&hidden.view(), &mask, 0, 2, 2);
        let norm = (9.0_f32 + 4.0).sqrt();
        assert!((mean[0] - 3.0 / norm).abs() < 1e-5, "mean={mean:?}");
        assert!((mean[1] - 2.0 / norm).abs() < 1e-5, "mean={mean:?}");
    }

    #[test]
    fn derive_external_data_sidecar_appends_data_suffix() {
        assert_eq!(
            derive_external_data_sidecar("onnx/model.onnx"),
            "onnx/model.onnx_data"
        );
        assert_eq!(
            derive_external_data_sidecar("model.onnx"),
            "model.onnx_data"
        );
        assert_eq!(
            derive_external_data_sidecar("onnx/model_fp16.onnx"),
            "onnx/model_fp16.onnx_data"
        );
    }

    #[test]
    fn find_external_data_siblings_matches_exact_and_sharded_sidecars_only() {
        let repo_files: Vec<String> = [
            "README.md",
            "config.json",
            "tokenizer.json",
            "onnx/model.onnx",
            "onnx/model.onnx_data",
            "onnx/model.onnx_data_2",
            "onnx/model.onnx_data_1",
            "onnx/model.onnx.data",
            "onnx/model_fp16.onnx",
            "onnx/model_fp16.onnx_data",
            "onnx/model_quantized.onnx",
            "model.onnx",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // Matches primary, sharded, and dot-data sidecars for onnx/model.onnx in sorted order,
        // without pulling in onnx/model_fp16.onnx_data.
        assert_eq!(
            find_external_data_siblings("onnx/model.onnx", &repo_files),
            vec![
                "onnx/model.onnx.data",
                "onnx/model.onnx_data",
                "onnx/model.onnx_data_1",
                "onnx/model.onnx_data_2",
            ]
        );

        // Single-file ONNX variant has no sidecars.
        assert!(find_external_data_siblings("onnx/model_quantized.onnx", &repo_files).is_empty());

        // Root model.onnx must not match nested onnx/model.onnx_data.
        assert!(find_external_data_siblings("model.onnx", &repo_files).is_empty());
    }

    #[test]
    fn select_repo_onnx_file_picks_default_priority_and_explicit_override() {
        let repo_files: Vec<String> = [
            "tokenizer.json",
            "onnx/model.onnx",
            "onnx/model.onnx_data",
            "onnx/model_int8.onnx",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        assert_eq!(
            select_repo_onnx_file("onnx-community/granite-test", None, &repo_files).unwrap(),
            "onnx/model_int8.onnx"
        );
        assert_eq!(
            select_repo_onnx_file(
                "onnx-community/granite-test",
                Some("onnx/model.onnx"),
                &repo_files
            )
            .unwrap(),
            "onnx/model.onnx"
        );
    }

    #[test]
    fn select_repo_onnx_file_reports_clear_error_for_safetensors_only_repo() {
        let safetensors_repo: Vec<String> = [
            "README.md",
            "config.json",
            "model.safetensors",
            "tokenizer.json",
            "1_Pooling/config.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let err = select_repo_onnx_file(
            "ibm-granite/granite-embedding-small-english-r2",
            None,
            &safetensors_repo,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no .onnx model files"), "msg={msg}");
        assert!(msg.contains("safetensors"), "msg={msg}");
        assert!(msg.contains("onnx-community"), "msg={msg}");
        assert!(msg.contains("embeddings.onnx_file"), "msg={msg}");

        // Explicit onnx_file against a safetensors-only repo also gives the diagnostic.
        let explicit_err = select_repo_onnx_file(
            "ibm-granite/granite-embedding-small-english-r2",
            Some("onnx/model.onnx"),
            &safetensors_repo,
        )
        .unwrap_err();
        let explicit_msg = explicit_err.to_string();
        assert!(
            explicit_msg.contains("no .onnx model files"),
            "explicit_msg={explicit_msg}"
        );
        assert!(
            explicit_msg.contains("onnx/model.onnx"),
            "explicit_msg={explicit_msg}"
        );
    }

    #[test]
    fn select_repo_onnx_file_lists_available_onnx_files_when_candidates_miss() {
        let custom_onnx_repo: Vec<String> = [
            "tokenizer.json",
            "onnx/encoder_fp16.onnx",
            "onnx/encoder_fp16.onnx_data",
            "custom/embedder.onnx",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let err =
            select_repo_onnx_file("org/custom-onnx-repo", None, &custom_onnx_repo).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("custom/embedder.onnx"), "msg={msg}");
        assert!(msg.contains("onnx/encoder_fp16.onnx"), "msg={msg}");
        assert!(!msg.contains("encoder_fp16.onnx_data"), "msg={msg}");
        assert!(msg.contains("embeddings.onnx_file"), "msg={msg}");

        let explicit_err = select_repo_onnx_file(
            "org/custom-onnx-repo",
            Some("onnx/missing.onnx"),
            &custom_onnx_repo,
        )
        .unwrap_err();
        let explicit_msg = explicit_err.to_string();
        assert!(
            explicit_msg.contains("onnx/missing.onnx"),
            "explicit_msg={explicit_msg}"
        );
        assert!(
            explicit_msg.contains("onnx/encoder_fp16.onnx"),
            "explicit_msg={explicit_msg}"
        );
    }

    #[test]
    fn resolve_cached_hf_files_finds_local_snapshot_without_network() {
        let dir = tempdir().unwrap();
        let cache_repo =
            hf_hub::Cache::new(dir.path().to_path_buf()).model("onnx-community/test-embed".into());
        let sha = "deadbeef1234567890";
        cache_repo.create_ref(sha).unwrap();

        let snapshot_dir = dir
            .path()
            .join("models--onnx-community--test-embed")
            .join("snapshots")
            .join(sha);
        std::fs::create_dir_all(snapshot_dir.join("onnx")).unwrap();
        std::fs::write(snapshot_dir.join("tokenizer.json"), b"{}").unwrap();
        std::fs::write(snapshot_dir.join("onnx/model.onnx"), b"").unwrap();
        std::fs::write(snapshot_dir.join("onnx/model.onnx_data"), b"").unwrap();
        std::fs::write(snapshot_dir.join("config.json"), b"{}").unwrap();

        let resolved = resolve_cached_hf_files(&cache_repo, None).expect("should hit local cache");
        assert_eq!(resolved.tokenizer_path, snapshot_dir.join("tokenizer.json"));
        assert_eq!(resolved.onnx_path, snapshot_dir.join("onnx/model.onnx"));
        assert_eq!(resolved.config_path, Some(snapshot_dir.join("config.json")));
        assert!(resolved.tokenizer_config_path.is_none());

        // Missing explicit onnx_file misses local cache.
        assert!(resolve_cached_hf_files(&cache_repo, Some("onnx/missing.onnx")).is_none());
    }
}
