//! DuckDB implementation of ToolLogRepository.

use crate::persistence::models::ToolLog;
use crate::persistence::repositories::tool_log::ToolLogRepository;
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor, QueryExecutorExt};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;

impl FromRow for ToolLog {
    fn from_row(row: &duckdb::Row) -> Result<Self> {
        let arguments: String = row.get(4)?;
        let result: String = row.get(5)?;
        let created_at_str: String = row.get(8)?;
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            agent: row.get(2)?,
            run_id: row.get(3)?,
            tool_name: row.get(4)?,
            arguments: serde_json::from_str(&arguments).unwrap_or(serde_json::Value::Null),
            result: serde_json::from_str(&result).unwrap_or(serde_json::Value::Null),
            success: row.get(6)?,
            error: row.get(7)?,
            created_at: created_at_str
                .parse()
                .unwrap_or_else(|_| chrono::Utc::now()),
        })
    }
}

pub struct DuckDBToolLogRepository {
    executor: QueryExecutor,
}

impl DuckDBToolLogRepository {
    pub fn new(executor: QueryExecutor) -> Self {
        Self { executor }
    }
}

#[async_trait]
impl ToolLogRepository for DuckDBToolLogRepository {
    async fn log_tool(
        &self,
        session_id: &str,
        agent: &str,
        run_id: &str,
        tool_name: &str,
        arguments: &JsonValue,
        result: &JsonValue,
        success: bool,
        error: Option<&str>,
    ) -> Result<i64> {
        let id: i64 = self.executor.query_row(
            "INSERT INTO tool_log (session_id, agent, run_id, tool_name, arguments, result, success, error) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            duckdb::params![
                session_id,
                agent,
                run_id,
                tool_name,
                arguments.to_string(),
                result.to_string(),
                success,
                error,
            ],
            |row| row.get(0).map_err(anyhow::Error::from),
        )?;
        Ok(id)
    }
}
