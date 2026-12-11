//! Message repository trait and DuckDB implementation.

use crate::persistence::models::{Message, MessageRole};
use anyhow::Result;
use async_trait::async_trait;

/// Trait for message persistence operations.
#[async_trait]
pub trait MessageRepository: Send + Sync {
    /// Insert a new message and return its ID.
    async fn insert_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
    ) -> Result<i64>;

    /// List messages for a session, most recent first, up to `limit`.
    async fn list_messages(&self, session_id: &str, limit: i64) -> Result<Vec<Message>>;

    /// Get a single message by ID.
    async fn get_message(&self, message_id: i64) -> Result<Option<Message>>;

    /// Prune messages for a session, keeping only the most recent `keep_latest`.
    async fn prune_messages(&self, session_id: &str, keep_latest: i64) -> Result<u64>;
}
