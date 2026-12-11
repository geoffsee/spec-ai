//! Transcription repository trait and DuckDB implementation.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

/// Transcription record for public API (different from internal `Transcription`).
#[derive(Debug, Clone)]
pub struct TranscriptionRecord {
    pub id: i64,
    pub chunk_id: i64,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

/// Trait for transcription persistence operations.
#[async_trait]
pub trait TranscriptionRepository: Send + Sync {
    /// Insert a transcription chunk and return its ID.
    async fn insert_transcription(
        &self,
        session_id: &str,
        chunk_id: i64,
        text: &str,
        timestamp: DateTime<Utc>,
    ) -> Result<i64>;

    /// Update the embedding ID for a transcription.
    async fn update_transcription_embedding(
        &self,
        transcription_id: i64,
        embedding_id: i64,
    ) -> Result<()>;

    /// List transcriptions for a session.
    async fn list_transcriptions(
        &self,
        session_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<TranscriptionRecord>>;

    /// Get the full transcription text for a session (concatenated).
    async fn get_full_transcription(&self, session_id: &str) -> Result<String>;

    /// Delete all transcriptions for a session.
    async fn delete_transcriptions(&self, session_id: &str) -> Result<()>;

    /// Get transcription text by embedding ID.
    async fn get_transcription_by_embedding(&self, embedding_id: i64) -> Result<Option<String>>;
}
