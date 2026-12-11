//! DuckDB implementation of PolicyRepository.

use crate::persistence::models::PolicyEntry;
use crate::persistence::repositories::policy::PolicyRepository;
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;

impl FromRow for PolicyEntry {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let value_text: String = row.get(1)?;
        let updated_at: String = row.get(2)?;
        Ok(Self {
            key: row.get(0)?,
            value: serde_json::from_str(&value_text).unwrap_or(serde_json::Value::Null),
            updated_at: updated_at.parse().unwrap_or_else(|_| chrono::Utc::now()),
        })
    }
}

pub struct DuckDBPolicyRepository {
    executor: QueryExecutor,
}

impl DuckDBPolicyRepository {
    pub fn new(executor: QueryExecutor) -> Self {
        Self { executor }
    }
}

#[async_trait]
impl PolicyRepository for DuckDBPolicyRepository {
    async fn policy_upsert(&self, key: &str, value: &JsonValue) -> Result<()> {
        let conn = self.executor.connection();
        let conn_guard = conn.lock().expect("database connection mutex poisoned");
        conn_guard.execute_batch("BEGIN TRANSACTION;")?;
        {
            let mut del = conn_guard.prepare("DELETE FROM policy_cache WHERE key = ?")?;
            del.execute(duckdb::params![key])?;
            let mut ins = conn_guard.prepare("INSERT INTO policy_cache (key, value, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP)")?;
            ins.execute(duckdb::params![key, value.to_string()])?;
        }
        conn_guard.execute_batch("COMMIT;")?;
        Ok(())
    }

    async fn policy_get(&self, key: &str) -> Result<Option<PolicyEntry>> {
        self.executor.query_row_optional_row(
            "SELECT key, value, CAST(updated_at AS TEXT) as updated_at FROM policy_cache WHERE key = ?",
            duckdb::params![key],
        )
    }
}
