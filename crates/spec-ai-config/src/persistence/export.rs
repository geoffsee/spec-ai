//! A complete session snapshot without message reasoning columns.
use super::{Persistence, ToolLog};
use anyhow::Result;
use serde_json::{Value, json};

impl Persistence {
    pub fn list_tool_logs(&self, session: &str) -> Result<Vec<ToolLog>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id, session_id, agent, run_id, tool_name, arguments, result, success, error, epoch_ms(created_at) FROM tool_log WHERE session_id = ? ORDER BY id")?;
            let rows = stmt.query_map([session], |row| {
                let arguments: String = row.get(5)?;
                let result: String = row.get(6)?;
                Ok(ToolLog {
                    id: row.get(0)?, session_id: row.get(1)?, agent: row.get(2)?, run_id: row.get(3)?,
                    tool_name: row.get(4)?, arguments: serde_json::from_str(&arguments).unwrap_or(Value::String(arguments)),
                    result: serde_json::from_str(&result).unwrap_or(Value::String(result)),
                    success: row.get(7)?, error: row.get(8)?, created_at: chrono::DateTime::from_timestamp_millis(row.get(9)?).unwrap_or_default(),
                })
            })?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    pub fn session_snapshot(&self, session: &str) -> Result<Value> {
        Ok(json!({
            "session": self.get_session(session)?,
            "messages": self.list_messages(session, super::compactions::ALL_MESSAGES)?,
            "compactions": self.list_compactions(session)?,
            "tools": self.list_tool_logs(session)?,
            "usage": self.list_usage(session)?,
            "usage_totals": self.usage_totals(Some(session))?,
        }))
    }
}
