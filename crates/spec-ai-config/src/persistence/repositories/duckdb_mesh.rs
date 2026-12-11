//! DuckDB implementation of MeshRepository.

use crate::persistence::models::MeshMessageRecord;
use crate::persistence::repositories::mesh::MeshRepository;
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;

impl FromRow for MeshMessageRecord {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let id: i64 = row.get(0)?;
        let source_instance: String = row.get(1)?;
        let target_instance: Option<String> = row.get(2)?;
        let message_type: String = row.get(3)?;
        let payload_str: String = row.get(4)?;
        let payload: JsonValue = serde_json::from_str(&payload_str)?;
        let status: String = row.get(5)?;
        let created_at_str: String = row.get(6)?;
        let delivered_at_str: Option<String> = row.get(7)?;

        Ok(MeshMessageRecord {
            id,
            source_instance,
            target_instance,
            message_type,
            payload,
            status,
            created_at: created_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
            delivered_at: delivered_at_str.and_then(|s| s.parse().ok()),
        })
    }
}

pub struct DuckDBMeshRepository {
    executor: QueryExecutor,
}

impl DuckDBMeshRepository {
    pub fn new(executor: QueryExecutor) -> Self {
        Self { executor }
    }
}

#[async_trait]
impl MeshRepository for DuckDBMeshRepository {
    async fn mesh_message_store(
        &self,
        message_id: &str,
        source_instance: &str,
        target_instance: Option<&str>,
        message_type: &str,
        payload: &JsonValue,
        status: &str,
    ) -> Result<i64> {
        let payload_json = serde_json::to_string(payload)?;
        self.executor.execute(
            "INSERT INTO mesh_messages (message_id, source_instance, target_instance, message_type, payload, status) VALUES (?, ?, ?, ?, ?, ?)",
            duckdb::params![message_id, source_instance, target_instance, message_type, payload_json, status],
        )?;

        let id: i64 = self
            .executor
            .query_row("SELECT last_insert_rowid()", [], |row| {
                row.get(0).map_err(anyhow::Error::from)
            })?;
        Ok(id)
    }

    async fn mesh_message_exists(&self, message_id: &str) -> Result<bool> {
        let count: i64 = self.executor.query_row(
            "SELECT COUNT(*) FROM mesh_messages WHERE message_id = ?",
            duckdb::params![message_id],
            |row| row.get(0).map_err(anyhow::Error::from),
        )?;
        Ok(count > 0)
    }

    async fn mesh_message_update_status(&self, message_id: i64, status: &str) -> Result<()> {
        self.executor.execute(
            "UPDATE mesh_messages SET status = ?, delivered_at = CURRENT_TIMESTAMP WHERE id = ?",
            duckdb::params![status, message_id],
        )?;
        Ok(())
    }

    async fn mesh_message_get_pending(
        &self,
        target_instance: &str,
    ) -> Result<Vec<MeshMessageRecord>> {
        self.executor.query_all_row(
            "SELECT id, source_instance, target_instance, message_type, payload, status, CAST(created_at AS TEXT), CAST(delivered_at AS TEXT)
             FROM mesh_messages
             WHERE (target_instance = ? OR target_instance IS NULL) AND status = 'pending'
             ORDER BY created_at",
            duckdb::params![target_instance],
        )
    }

    async fn mesh_message_get_history(
        &self,
        instance_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MeshMessageRecord>> {
        let sql = if let Some(inst) = instance_id {
            format!(
                "SELECT id, source_instance, target_instance, message_type, payload, status, CAST(created_at AS TEXT), CAST(delivered_at AS TEXT)
                 FROM mesh_messages
                 WHERE source_instance = ? OR target_instance = ?
                 ORDER BY created_at DESC LIMIT {}",
                limit
            )
        } else {
            format!(
                "SELECT id, source_instance, target_instance, message_type, payload, status, CAST(created_at AS TEXT), CAST(delivered_at AS TEXT)
                 FROM mesh_messages
                 ORDER BY created_at DESC LIMIT {}",
                limit
            )
        };

        let rows = if let Some(inst) = instance_id {
            self.executor
                .query_all_row(&sql, duckdb::params![inst, inst])?
        } else {
            self.executor.query_all_row(&sql, [])?
        };
        Ok(rows)
    }
}
