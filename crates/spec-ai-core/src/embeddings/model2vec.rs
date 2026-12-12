use crate::embeddings::{EmbeddingsService, l2_normalize};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use half::{bf16, f16};
use safetensors::{Dtype, SafeTensors};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokenizers::Tokenizer;
use tokio::sync::OnceCell;

struct LoadedModel2Vec {
    tokenizer: Tokenizer,
    /// Flattened row-major embedding matrix of shape `[vocab_size, dim]`.
    weights: Vec<f32>,
    vocab_size: usize,
    dim: usize,
}

impl LoadedModel2Vec {
    fn load_from_files(tokenizer_path: &Path, safetensors_path: &Path) -> Result<Self> {
        let tokenizer = Tokenizer::from_file(tokenizer_path).map_err(|err| {
            anyhow!(
                "Failed to load Model2Vec tokenizer from {}: {}",
                tokenizer_path.display(),
                err
            )
        })?;

        let raw_bytes = std::fs::read(safetensors_path).with_context(|| {
            format!(
                "Failed to read Model2Vec weights from {}",
                safetensors_path.display()
            )
        })?;
        let tensors = SafeTensors::deserialize(&raw_bytes).with_context(|| {
            format!(
                "Failed to parse safetensors file {}",
                safetensors_path.display()
            )
        })?;

        let tensor = match tensors.tensor("embeddings") {
            Ok(t) => t,
            Err(_) => {
                let first_2d = tensors
                    .tensors()
                    .into_iter()
                    .find(|(_, t)| t.shape().len() == 2)
                    .map(|(_, t)| t);
                first_2d.ok_or_else(|| {
                    anyhow!(
                        "No 'embeddings' or 2D tensor found in {}",
                        safetensors_path.display()
                    )
                })?
            },
        };

        let shape = tensor.shape();
        if shape.len() != 2 {
            return Err(anyhow!(
                "Expected 2D embedding matrix [vocab_size, dim], got shape {:?}",
                shape
            ));
        }
        let vocab_size = shape[0];
        let dim = shape[1];
        if dim == 0 {
            return Err(anyhow!("Model2Vec embedding dimension must be non-zero"));
        }

        let weights = decode_tensor_f32(tensor.dtype(), tensor.data())?;
        if weights.len() != vocab_size * dim {
            return Err(anyhow!(
                "Model2Vec tensor element count mismatch: expected {}, got {}",
                vocab_size * dim,
                weights.len()
            ));
        }

        Ok(Self {
            tokenizer,
            weights,
            vocab_size,
            dim,
        })
    }

    fn embed_batch(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut results = Vec::with_capacity(inputs.len());
        for input in inputs {
            let encoding = self
                .tokenizer
                .encode(input.as_str(), false)
                .map_err(|err| anyhow!("Model2Vec tokenization failed: {}", err))?;

            let mut pooled = vec![0.0_f32; self.dim];
            let mut valid_tokens = 0usize;

            for &token_id in encoding.get_ids() {
                let idx = token_id as usize;
                if idx >= self.vocab_size {
                    continue;
                }
                let start = idx * self.dim;
                let row = &self.weights[start..start + self.dim];
                for (acc, &val) in pooled.iter_mut().zip(row.iter()) {
                    *acc += val;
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

            results.push(pooled);
        }
        Ok(results)
    }
}

fn decode_tensor_f32(dtype: Dtype, data: &[u8]) -> Result<Vec<f32>> {
    match dtype {
        Dtype::F32 => {
            if !data.len().is_multiple_of(4) {
                return Err(anyhow!("Invalid F32 tensor byte length: {}", data.len()));
            }
            Ok(data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&b| f32::from_le_bytes(b))
                .collect())
        },
        Dtype::F16 => {
            if !data.len().is_multiple_of(2) {
                return Err(anyhow!("Invalid F16 tensor byte length: {}", data.len()));
            }
            Ok(data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| f16::from_le_bytes(b).to_f32())
                .collect())
        },
        Dtype::BF16 => {
            if !data.len().is_multiple_of(2) {
                return Err(anyhow!("Invalid BF16 tensor byte length: {}", data.len()));
            }
            Ok(data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| bf16::from_le_bytes(b).to_f32())
                .collect())
        },
        other => Err(anyhow!(
            "Unsupported Model2Vec safetensors dtype {:?} (expected F32, F16, or BF16)",
            other
        )),
    }
}

/// Pure-Rust static token embedding service compatible with Model2Vec models
/// (such as `minishlab/potion-base-2M`).
///
/// Supports loading from a local directory containing `tokenizer.json` and
/// `model.safetensors`, or lazily downloading those files from Hugging Face
/// into `cache_dir` on first use.
pub struct Model2VecEmbeddingsService {
    model: String,
    cache_dir: PathBuf,
    loaded: OnceCell<Arc<LoadedModel2Vec>>,
}

impl Model2VecEmbeddingsService {
    /// Create a lazily-initialized Model2Vec embeddings service.
    pub fn new(model: impl Into<String>, cache_dir: PathBuf) -> Self {
        Self {
            model: model.into(),
            cache_dir,
            loaded: OnceCell::new(),
        }
    }

    async fn get_or_load(&self) -> Result<Arc<LoadedModel2Vec>> {
        let model = self.model.clone();
        let cache_dir = self.cache_dir.clone();
        self.loaded
            .get_or_try_init(|| async move {
                tokio::task::spawn_blocking(move || load_model2vec(&model, &cache_dir))
                    .await
                    .context("Model2Vec loader task panicked")?
                    .map(Arc::new)
            })
            .await
            .cloned()
    }
}

fn load_model2vec(model: &str, cache_dir: &Path) -> Result<LoadedModel2Vec> {
    let local_path = Path::new(model);
    let (tokenizer_path, safetensors_path) = if local_path.is_dir() {
        (
            local_path.join("tokenizer.json"),
            local_path.join("model.safetensors"),
        )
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
                "Failed to download tokenizer.json for Model2Vec model '{}'",
                model
            )
        })?;
        let safetensors_path = repo.get("model.safetensors").with_context(|| {
            format!(
                "Failed to download model.safetensors for Model2Vec model '{}'",
                model
            )
        })?;
        (tokenizer_path, safetensors_path)
    };

    LoadedModel2Vec::load_from_files(&tokenizer_path, &safetensors_path)
}

#[async_trait]
impl EmbeddingsService for Model2VecEmbeddingsService {
    async fn create_embeddings(&self, _model: &str, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let loaded = self.get_or_load().await?;
        tokio::task::spawn_blocking(move || loaded.embed_batch(&inputs))
            .await
            .context("Model2Vec embedding task panicked")?
    }

    fn provider_name(&self) -> &str {
        "model2vec"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::EmbeddingsClient;
    use safetensors::tensor::TensorView;
    use std::collections::HashMap;
    use tempfile::tempdir;

    fn write_synthetic_tokenizer(dir: &Path) {
        let tokenizer_json = serde_json::json!({
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [
                {
                    "id": 0,
                    "content": "[UNK]",
                    "single_word": false,
                    "lstrip": false,
                    "rstrip": false,
                    "normalized": false,
                    "special": true
                }
            ],
            "normalizer": {
                "type": "Lowercase"
            },
            "pre_tokenizer": {
                "type": "Whitespace"
            },
            "post_processor": null,
            "decoder": null,
            "model": {
                "type": "WordLevel",
                "vocab": {
                    "[UNK]": 0,
                    "alpha": 1,
                    "beta": 2,
                    "gamma": 3
                },
                "unk_token": "[UNK]"
            }
        });
        std::fs::write(
            dir.join("tokenizer.json"),
            serde_json::to_vec_pretty(&tokenizer_json).unwrap(),
        )
        .unwrap();
    }

    fn write_synthetic_safetensors(dir: &Path, dtype: Dtype, rows: &[[f32; 3]]) {
        let shape = vec![rows.len(), 3];
        let mut raw = Vec::new();
        for row in rows {
            for &v in row {
                match dtype {
                    Dtype::F32 => raw.extend_from_slice(&v.to_le_bytes()),
                    Dtype::F16 => raw.extend_from_slice(&f16::from_f32(v).to_le_bytes()),
                    Dtype::BF16 => raw.extend_from_slice(&bf16::from_f32(v).to_le_bytes()),
                    _ => unreachable!(),
                }
            }
        }
        let view = TensorView::new(dtype, shape, &raw).unwrap();
        let mut tensors = HashMap::new();
        tensors.insert("embeddings".to_string(), view);
        let serialized = safetensors::serialize(&tensors, None).unwrap();
        std::fs::write(dir.join("model.safetensors"), serialized).unwrap();
    }

    fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
    }

    #[tokio::test]
    async fn model2vec_f32_f16_bf16_mean_pool_and_l2_norm() {
        // Vocab:
        // 0: [UNK] -> [0, 0, 0]
        // 1: alpha -> [3, 0, 0]
        // 2: beta  -> [0, 4, 0]
        // 3: gamma -> [0, 0, 5]
        let weights = [
            [0.0, 0.0, 0.0],
            [3.0, 0.0, 0.0],
            [0.0, 4.0, 0.0],
            [0.0, 0.0, 5.0],
        ];

        for dtype in [Dtype::F32, Dtype::F16, Dtype::BF16] {
            let dir = tempdir().unwrap();
            write_synthetic_tokenizer(dir.path());
            write_synthetic_safetensors(dir.path(), dtype, &weights);

            let service =
                Model2VecEmbeddingsService::new(dir.path().to_string_lossy(), dir.path().into());
            let client =
                EmbeddingsClient::with_service(dir.path().to_string_lossy(), Arc::new(service));
            assert_eq!(client.provider_name(), "model2vec");

            // Mean of alpha [3,0,0] and beta [0,4,0] = [1.5, 2.0, 0.0], norm = 2.5 -> [0.6, 0.8, 0.0]
            let ab = client.embed("alpha beta").await.unwrap();
            assert_eq!(ab.len(), 3);
            assert!((ab[0] - 0.6).abs() < 1e-2, "dtype={dtype:?} ab={ab:?}");
            assert!((ab[1] - 0.8).abs() < 1e-2, "dtype={dtype:?} ab={ab:?}");
            assert!(ab[2].abs() < 1e-2, "dtype={dtype:?} ab={ab:?}");

            // Identical inputs -> cosine similarity 1.0
            let ab2 = client.embed("ALPHA BETA").await.unwrap();
            assert!(
                (cosine_similarity(&ab, &ab2) - 1.0).abs() < 1e-3,
                "dtype={dtype:?}"
            );

            // Orthogonal inputs -> cosine similarity 0.0
            let a = client.embed("alpha").await.unwrap();
            let g = client.embed("gamma").await.unwrap();
            assert!(cosine_similarity(&a, &g).abs() < 1e-3, "dtype={dtype:?}");
        }
    }

    #[tokio::test]
    async fn model2vec_handles_empty_and_unknown_inputs_safely() {
        let dir = tempdir().unwrap();
        write_synthetic_tokenizer(dir.path());
        write_synthetic_safetensors(
            dir.path(),
            Dtype::F32,
            &[
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                [0.0, 0.0, 1.0],
            ],
        );

        let service =
            Model2VecEmbeddingsService::new(dir.path().to_string_lossy(), dir.path().into());
        let batch = service
            .create_embeddings(
                "local",
                vec!["".to_string(), "   ".to_string(), "unknownword".to_string()],
            )
            .await
            .unwrap();

        assert_eq!(batch.len(), 3);
        for vec in &batch {
            assert_eq!(vec.len(), 3);
            assert!(vec.iter().all(|v| v.is_finite() && *v == 0.0));
        }
    }

    #[tokio::test]
    async fn embeddings_client_passes_unescaped_newlines_to_model2vec() {
        let dir = tempdir().unwrap();
        write_synthetic_tokenizer(dir.path());
        write_synthetic_safetensors(
            dir.path(),
            Dtype::F32,
            &[
                [0.0, 0.0, 0.0],
                [3.0, 0.0, 0.0],
                [0.0, 4.0, 0.0],
                [0.0, 0.0, 5.0],
            ],
        );

        let service =
            Model2VecEmbeddingsService::new(dir.path().to_string_lossy(), dir.path().into());
        let client =
            EmbeddingsClient::with_service(dir.path().to_string_lossy(), Arc::new(service));

        // If newlines were escaped into literal `\n`, whitespace pre-tokenization would see
        // a single unknown token `"alpha\\nbeta"` and return `[0.0, 0.0, 0.0]`.
        let vec = client.embed("alpha\nbeta").await.unwrap();
        assert_eq!(vec.len(), 3);
        assert!((vec[0] - 0.6).abs() < 1e-2, "vec={vec:?}");
        assert!((vec[1] - 0.8).abs() < 1e-2, "vec={vec:?}");
        assert!(vec[2].abs() < 1e-2, "vec={vec:?}");
    }
}
