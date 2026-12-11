//! Mesh message repository trait and DuckDB implementation.

use crate::persistence::models::MeshMessageRecord;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;

/// Trait for mesh message persistence operations.
#[async_trait]
pub trait MeshRepository: Send + Sync {
    /// Store a mesh message in the database and return its internal ID.
    async fn mesh_message_store(
        &self,
        message_id: &str,
        source_instance: &str,
        target_instance: Option<&str>,
        message_type: &str,
        payload: &JsonValue,
        status: &str,
    ) -> Result<i64>;

    /// Check if a message with this ID already exists (for duplicate detection).
    async fn mesh_message_exists(&self, message_id: &str) -> Result<bool>;

    /// Update message status (e.g., delivered, failed).
    async fn mesh_message_update_status(&self, message_id: i64, status: &str) -> Result<()>;

    /// Get pending messages for a target instance.
    async fn mesh_message_get_pending(
        &self,
        target_instance: &str,
    ) -> Result<Vec<MeshMessageRecord>>;

    /// Get message history for analytics.
    async fn mesh_message_get_history(
        &self,
        instance_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MeshMessageRecord>>;
}
