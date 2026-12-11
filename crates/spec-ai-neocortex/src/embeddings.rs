use anyhow::Result;
use async_trait::async_trait;

/// Narrow embedding interface used by the cortex to encode text input.
///
/// The runtime only needs a single embedding for one input string, so the
/// trait stays deliberately small. Agent runtimes adapt their own embedding
/// client onto this interface.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Embed a single input string.
    async fn embed(&self, input: &str) -> Result<Vec<f32>>;
}
