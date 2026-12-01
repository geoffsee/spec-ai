//! Tool log repository trait and DuckDB implementation.

use crate::persistence::models::ToolLog;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value as JsonValue;

/// Trait for tool log persistence operations.
#[async_trait]
pub trait ToolLogRepository: Send + Sync {
    /// Log a tool execution and return its ID.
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
    ) -> Result<i64>;
}
