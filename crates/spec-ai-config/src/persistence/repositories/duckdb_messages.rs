//! DuckDB implementation of MessageRepository.

use crate::persistence::models::{Message, MessageRole};
use crate::persistence::repositories::messages::MessageRepository;
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;

impl FromRow for Message {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let role: String = row.get(2)?;
        let created_at: String = row.get(4)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            role: MessageRole::from_str(&role),
            content: row.get(3)?,
            created_at: created_at.parse().unwrap_or_else(|_| chrono::Utc::now()),
        })
    }
}

pub struct DuckDBMessageRepository {
    executor: QueryExecutor,
}

impl DuckDBMessageRepository {
    pub fn new(executor: QueryExecutor) -> Self {
        Self { executor }
    }
}

#[async_trait]
impl MessageRepository for DuckDBMessageRepository {
    async fn insert_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
    ) -> Result<i64> {
        let id: i64 = self.executor.query_row(
            "INSERT INTO messages (session_id, role, content) VALUES (?, ?, ?) RETURNING id",
            duckdb::params![session_id, role.as_str(), content],
            |row| row.get(0).map_err(anyhow::Error::from),
        )?;
        Ok(id)
    }

    async fn list_messages(&self, session_id: &str, limit: i64) -> Result<Vec<Message>> {
        let mut messages = self.executor.query_all_row(
            "SELECT id, session_id, role, content, CAST(created_at AS TEXT) as created_at
             FROM messages WHERE session_id = ? ORDER BY id DESC LIMIT ?",
            duckdb::params![session_id, limit],
        )?;
        messages.reverse();
        Ok(messages)
    }

    async fn get_message(&self, message_id: i64) -> Result<Option<Message>> {
        self.executor.query_row_optional_row(
            "SELECT id, session_id, role, content, CAST(created_at AS TEXT) as created_at
             FROM messages WHERE id = ?",
            duckdb::params![message_id],
        )
    }

    async fn prune_messages(&self, session_id: &str, keep_latest: i64) -> Result<u64> {
        let changed = self.executor.execute(
            "DELETE FROM messages WHERE session_id = ? AND id NOT IN (
                SELECT id FROM messages WHERE session_id = ? ORDER BY id DESC LIMIT ?
            )",
            duckdb::params![session_id, session_id, keep_latest],
        )?;
        Ok(changed as u64)
    }
}
