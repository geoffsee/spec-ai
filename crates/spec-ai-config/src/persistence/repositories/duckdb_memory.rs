//! DuckDB implementation of MemoryRepository.

use crate::persistence::models::{MemoryVector, Message};
use crate::persistence::repositories::memory::MemoryRepository;
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;

impl FromRow for MemoryVector {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let embedding_text: String = row.get(3)?;
        let embedding_model: Option<String> = row.get(4)?;
        let created_at: String = row.get(5)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            message_id: row.get(2)?,
            embedding: serde_json::from_str(&embedding_text).unwrap_or_default(),
            embedding_model,
            created_at: created_at.parse().unwrap_or_else(|_| chrono::Utc::now()),
        })
    }
}

pub struct DuckDBMemoryRepository {
    executor: QueryExecutor,
}

impl DuckDBMemoryRepository {
    pub fn new(executor: QueryExecutor) -> Self {
        Self { executor }
    }
}

#[async_trait]
impl MemoryRepository for DuckDBMemoryRepository {
    async fn insert_memory_vector(
        &self,
        session_id: &str,
        message_id: Option<i64>,
        embedding: &[f32],
        embedding_model: Option<&str>,
    ) -> Result<i64> {
        let embedding_json = serde_json::to_string(embedding)?;
        let id: i64 = self.executor.query_row(
            "INSERT INTO memory_vectors (session_id, message_id, embedding, embedding_model) VALUES (?, ?, ?, ?) RETURNING id",
            duckdb::params![session_id, message_id, embedding_json, embedding_model],
            |row| row.get(0).map_err(anyhow::Error::from),
        )?;
        Ok(id)
    }

    async fn recall_top_k(
        &self,
        session_id: &str,
        query_embedding: &[f32],
        k: usize,
        embedding_model: Option<&str>,
    ) -> Result<Vec<(MemoryVector, f32)>> {
        let all_vectors: Vec<MemoryVector> = match embedding_model {
            Some(model) => self.executor.query_all_row(
                "SELECT id, session_id, message_id, embedding, embedding_model, CAST(created_at AS TEXT) as created_at
                 FROM memory_vectors WHERE session_id = ? AND embedding_model = ?",
                duckdb::params![session_id, model],
            )?,
            None => self.executor.query_all_row(
                "SELECT id, session_id, message_id, embedding, embedding_model, CAST(created_at AS TEXT) as created_at
                 FROM memory_vectors WHERE session_id = ?",
                duckdb::params![session_id],
            )?,
        };

        let mut scored: Vec<(MemoryVector, f32)> = Vec::new();
        for vector in all_vectors {
            let score = cosine_similarity(query_embedding, &vector.embedding);
            scored.push((vector, score));
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(k);
        Ok(scored)
    }

    async fn list_messages_missing_embedding_for_model(
        &self,
        session_id: &str,
        embedding_model: &str,
        limit: usize,
    ) -> Result<Vec<Message>> {
        if limit == 0 || embedding_model.trim().is_empty() {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.executor.query_all_row(
            "SELECT m.id, m.session_id, m.role, m.content, CAST(m.created_at AS TEXT) as created_at
             FROM messages m
             WHERE m.session_id = ?
               AND LENGTH(TRIM(m.content, ' ' || CHR(9) || CHR(10) || CHR(13))) > 0
               AND NOT EXISTS (
                   SELECT 1
                   FROM memory_vectors mv
                   WHERE mv.session_id = m.session_id
                     AND mv.message_id = m.id
                     AND mv.embedding_model = ?
               )
             ORDER BY m.id DESC
             LIMIT ?",
            duckdb::params![session_id, embedding_model, limit],
        )
    }

    async fn list_sessions(&self) -> Result<Vec<String>> {
        self.executor.query_all(
            "SELECT session_id FROM messages GROUP BY session_id ORDER BY MAX(created_at) DESC",
            [],
            |row| row.get(0).map_err(Into::into),
        )
    }
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

// Need to implement FromRow for (String, String) for list_sessions
impl FromRow for (String, String) {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        Ok((row.get(0)?, row.get(1)?))
    }
}
