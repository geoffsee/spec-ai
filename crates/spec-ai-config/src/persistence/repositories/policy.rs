//! Policy cache repository trait and DuckDB implementation.

use crate::persistence::models::PolicyEntry;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;

/// Trait for policy cache persistence operations.
#[async_trait]
pub trait PolicyRepository: Send + Sync {
    /// Upsert a policy entry (delete then insert atomically).
    async fn policy_upsert(&self, key: &str, value: &JsonValue) -> Result<()>;

    /// Get a policy entry by key.
    async fn policy_get(&self, key: &str) -> Result<Option<PolicyEntry>>;
}
