use crate::embeddings::{EmbeddingsService, l2_normalize};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use ndarray::Array2;
use ort::{session::Session, value::TensorRef};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokenizers::Tokenizer;
use tokio::sync::OnceCell;

/// Default ONNX filename candidates tried in order when `onnx_file` is not specified.
pub const DEFAULT_ONNX_CANDIDATES: [&str; 4] = [
    "onnx/model_quantized.onnx",
    "onnx/model_int8.onnx",
    "onnx/model.onnx",
    "model.onnx",
];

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
    has_sentence_embedding_output: bool,
}

impl LoadedOrtModel {
    fn load_from_files(tokenizer_path: &Path, onnx_path: &Path) -> Result<Self> {
        ensure_ort_initialized()?;

        let tokenizer = Tokenizer::from_file(tokenizer_path).map_err(|err| {
            anyhow!(
                "Failed to load ORT tokenizer from {}: {}",
                tokenizer_path.display(),
                err
            )
        })?;

        let session = Session::builder()
            .context("Failed to create ONNX Runtime session builder")?
            .commit_from_file(onnx_path)
            .with_context(|| format!("Failed to load ONNX model from {}", onnx_path.display()))?;

        let has_token_type_ids = session
            .inputs
            .iter()
            .any(|input| input.name == "token_type_ids");
        let has_sentence_embedding_output = session
            .outputs
            .iter()
            .any(|output| output.name == "sentence_embedding");

        Ok(Self {
            tokenizer,
            session: Mutex::new(session),
            has_token_type_ids,
            has_sentence_embedding_output,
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

        let output_value = if self.has_sentence_embedding_output {
            &outputs["sentence_embedding"]
        } else if outputs.contains_key("last_hidden_state") {
            &outputs["last_hidden_state"]
        } else {
            &outputs[0]
        };

        let array = output_value
            .try_extract_array::<f32>()
            .context("Failed to extract f32 tensor from ONNX embeddings output")?;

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
                // [batch, seq_len, dim] hidden states -> attention-masked mean pooling + L2 norm
                let out_seq_len = shape[1].min(seq_len);
                let dim = shape[2];
                let mut results = Vec::with_capacity(batch_size);
                for b in 0..batch_size {
                    results.push(mean_pool_row(&array, &attention_mask, b, out_seq_len, dim));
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
    let (tokenizer_path, onnx_path) = if local_path.is_dir() {
        let tokenizer_path = local_path.join("tokenizer.json");
        let onnx_path = resolve_local_onnx_file(local_path, onnx_file)?;
        (tokenizer_path, onnx_path)
    } else {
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
        let tokenizer_path = repo.get("tokenizer.json").with_context(|| {
            format!(
                "Failed to download tokenizer.json for ORT model '{}'",
                model
            )
        })?;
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
                    "Failed to download ONNX file for '{}' (tried {}): {}",
                    model,
                    DEFAULT_ONNX_CANDIDATES.join(", "),
                    last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "unknown error".to_string())
                )
            })?
        };
        (tokenizer_path, onnx_path)
    };

    LoadedOrtModel::load_from_files(&tokenizer_path, &onnx_path)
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
}
