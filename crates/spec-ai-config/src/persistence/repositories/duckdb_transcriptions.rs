//! DuckDB implementation of TranscriptionRepository.

use crate::persistence::repositories::transcriptions::{
    TranscriptionRecord, TranscriptionRepository,
};
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

impl FromRow for TranscriptionRecord {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let timestamp: String = row.get(3)?;
        Ok(Self {
            id: row.get(0)?,
            chunk_id: row.get(1)?,
            text: row.get(2)?,
            timestamp: timestamp.parse().unwrap_or_else(|_| Utc::now()),
        })
    }
}

pub struct DuckDBTranscriptionRepository {
    executor: QueryExecutor,
}

impl DuckDBTranscriptionRepository {
    pub fn new(executor: QueryExecutor) -> Self {
        Self { executor }
    }
}

#[async_trait]
impl TranscriptionRepository for DuckDBTranscriptionRepository {
    async fn insert_transcription(
        &self,
        session_id: &str,
        chunk_id: i64,
        text: &str,
        timestamp: DateTime<Utc>,
    ) -> Result<i64> {
        let id: i64 = self.executor.query_row(
            "INSERT INTO transcriptions (session_id, chunk_id, text, timestamp, embedding_id) VALUES (?, ?, ?, ?, NULL) RETURNING id",
            duckdb::params![session_id, chunk_id, text, timestamp.to_rfc3339()],
            |row| row.get(0).map_err(anyhow::Error::from),
        )?;
        Ok(id)
    }

    async fn update_transcription_embedding(
        &self,
        transcription_id: i64,
        embedding_id: i64,
    ) -> Result<()> {
        self.executor.execute(
            "UPDATE transcriptions SET embedding_id = ? WHERE id = ?",
            duckdb::params![embedding_id, transcription_id],
        )?;
        Ok(())
    }

    async fn list_transcriptions(
        &self,
        session_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<TranscriptionRecord>> {
        let sql = if let Some(lim) = limit {
            format!(
                "SELECT id, chunk_id, text, CAST(timestamp AS TEXT) FROM transcriptions WHERE session_id = ? ORDER BY chunk_id ASC LIMIT {}",
                lim
            )
        } else {
            "SELECT id, chunk_id, text, CAST(timestamp AS TEXT) FROM transcriptions WHERE session_id = ? ORDER BY chunk_id ASC".to_string()
        };
        self.executor
            .query_all_row(&sql, duckdb::params![session_id])
    }

    async fn get_full_transcription(&self, session_id: &str) -> Result<String> {
        let transcriptions = self.list_transcriptions(session_id, None).await?;
        Ok(transcriptions
            .into_iter()
            .map(|r| r.text)
            .collect::<Vec<_>>()
            .join(" "))
    }

    async fn delete_transcriptions(&self, session_id: &str) -> Result<()> {
        self.executor.execute(
            "DELETE FROM transcriptions WHERE session_id = ?",
            duckdb::params![session_id],
        )?;
        Ok(())
    }

    async fn get_transcription_by_embedding(&self, embedding_id: i64) -> Result<Option<String>> {
        self.executor.query_row_optional(
            "SELECT text FROM transcriptions WHERE embedding_id = ? LIMIT 1",
            duckdb::params![embedding_id],
            |row| row.get(0).map_err(anyhow::Error::from),
        )
    }
}
