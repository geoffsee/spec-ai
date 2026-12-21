//! Memory vector repository trait and DuckDB implementation.

use crate::persistence::models::MemoryVector;
use anyhow::Result;
use async_trait::async_trait;

/// Trait for memory vector persistence operations.
#[async_trait]
pub trait MemoryRepository: Send + Sync {
    /// Insert a memory vector tagged with an optional embedding model identifier and return its ID.
    async fn insert_memory_vector(
        &self,
        session_id: &str,
        message_id: Option<i64>,
        embedding: &[f32],
        embedding_model: Option<&str>,
    ) -> Result<i64>;

    /// Recall top-k memory vectors by cosine similarity to query embedding.
    /// When `embedding_model` is `Some(model)`, only vectors stored for `model` are eligible.
    async fn recall_top_k(
        &self,
        session_id: &str,
        query_embedding: &[f32],
        k: usize,
        embedding_model: Option<&str>,
    ) -> Result<Vec<(MemoryVector, f32)>>;

    /// List known session IDs ordered by most recent activity.
    async fn list_sessions(&self) -> Result<Vec<String>>;
}
