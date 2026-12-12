//! Explicit session records stored in the project database.
//!
//! A session exists as soon as it is created, before any message is written,
//! so empty sessions can be listed, resumed, and forked.

use super::Persistence;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Maximum accepted length for a session identifier.
pub const MAX_SESSION_ID_LEN: usize = 128;

/// One row of the project `sessions` table plus derived counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub parent_session_id: Option<String>,
    pub branch_message_id: Option<i64>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub last_exit_at_ms: Option<i64>,
    /// Messages stored for this session (derived, not persisted).
    #[serde(default)]
    pub message_count: i64,
}

impl SessionRecord {
    pub fn new(session_id: impl Into<String>, agent: Option<String>) -> Self {
        let now = now_ms();
        Self {
            session_id: session_id.into(),
            title: None,
            agent,
            parent_session_id: None,
            branch_message_id: None,
            effort: None,
            cwd: None,
            created_at_ms: now,
            updated_at_ms: now,
            last_exit_at_ms: None,
            message_count: 0,
        }
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Generate a new session identifier.
pub fn new_session_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Validate a session identifier supplied by a user or the command line.
///
/// IDs are restricted to a conservative character set so they can be embedded
/// in paths, shell commands, and SQL parameters without escaping surprises.
pub fn validate_session_id(id: &str) -> Result<()> {
    if id.is_empty() {
        anyhow::bail!("session ID cannot be empty");
    }
    if id.len() > MAX_SESSION_ID_LEN {
        anyhow::bail!("session ID is longer than {MAX_SESSION_ID_LEN} characters");
    }
    if let Some(bad) = id
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')))
    {
        anyhow::bail!(
            "session ID '{id}' contains unsupported character {bad:?}; use letters, digits, '-', '_', '.', or ':'"
        );
    }
    if id.starts_with('.') || id.starts_with('-') {
        anyhow::bail!("session ID cannot start with '.' or '-'");
    }
    Ok(())
}

fn read_record(row: &duckdb::Row<'_>) -> duckdb::Result<SessionRecord> {
    Ok(SessionRecord {
        session_id: row.get(0)?,
        title: row.get(1)?,
        agent: row.get(2)?,
        parent_session_id: row.get(3)?,
        branch_message_id: row.get(4)?,
        created_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
        last_exit_at_ms: row.get(7)?,
        message_count: row.get(8)?,
        effort: row.get(9)?,
        cwd: row.get(10)?,
    })
}

const SELECT_SESSIONS: &str = "SELECT s.session_id, s.title, s.agent, s.parent_session_id,
        s.branch_message_id, s.created_at_ms, s.updated_at_ms, s.last_exit_at_ms,
        (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.session_id) AS message_count, s.effort, s.cwd
     FROM sessions s";

impl Persistence {
    /// Create a session record if it does not exist yet. Returns the stored record.
    pub fn create_session(&self, record: &SessionRecord) -> Result<SessionRecord> {
        validate_session_id(&record.session_id)?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sessions (session_id, title, agent, parent_session_id,
                    branch_message_id, created_at_ms, updated_at_ms, last_exit_at_ms, effort, cwd)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (session_id) DO NOTHING",
                duckdb::params![
                    record.session_id,
                    record.title,
                    record.agent,
                    record.parent_session_id,
                    record.branch_message_id,
                    record.created_at_ms,
                    record.updated_at_ms,
                    record.last_exit_at_ms,
                    record.effort,
                    record.cwd,
                ],
            )
            .context("creating session record")?;
            anyhow::Ok(())
        })?;
        self.get_session(&record.session_id)?
            .context("session record missing after insert")
    }

    /// Ensure a session record exists, creating a minimal one when absent.
    pub fn ensure_session(&self, session_id: &str, agent: Option<&str>) -> Result<SessionRecord> {
        if let Some(existing) = self.get_session(session_id)? {
            return Ok(existing);
        }
        self.create_session(&SessionRecord::new(session_id, agent.map(str::to_string)))
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("{SELECT_SESSIONS} WHERE s.session_id = ?"))?;
            let mut rows = stmt.query([session_id])?;
            match rows.next()? {
                Some(row) => Ok(Some(read_record(row)?)),
                None => Ok(None),
            }
        })
    }

    /// All session records, most recently updated first.
    pub fn list_session_records(&self) -> Result<Vec<SessionRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{SELECT_SESSIONS} ORDER BY s.updated_at_ms DESC, s.session_id"
            ))?;
            let rows = stmt.query_map([], read_record)?;
            rows.collect::<duckdb::Result<Vec<_>>>()
                .context("listing sessions")
        })
    }

    /// Record activity on a session.
    pub fn touch_session(&self, session_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET updated_at_ms = ? WHERE session_id = ?",
                duckdb::params![now_ms(), session_id],
            )?;
            Ok(())
        })
    }

    /// Record that the process that owned this session exited cleanly.
    pub fn mark_session_exit(&self, session_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            let now = now_ms();
            conn.execute(
                "UPDATE sessions SET last_exit_at_ms = ?, updated_at_ms = GREATEST(updated_at_ms, ?) WHERE session_id = ?",
                duckdb::params![now, now, session_id],
            )?;
            Ok(())
        })
    }

    pub fn set_session_title(&self, session_id: &str, title: Option<&str>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET title = ?, updated_at_ms = ? WHERE session_id = ?",
                duckdb::params![title, now_ms(), session_id],
            )?;
            Ok(())
        })
    }

    pub fn set_session_effort(&self, session_id: &str, effort: Option<&str>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET effort = ?, updated_at_ms = ? WHERE session_id = ?",
                duckdb::params![effort, now_ms(), session_id],
            )?;
            Ok(())
        })
    }

    pub fn set_session_cwd(&self, session_id: &str, cwd: Option<&str>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sessions SET cwd = ?, updated_at_ms = ? WHERE session_id = ?",
                duckdb::params![cwd, now_ms(), session_id],
            )?;
            Ok(())
        })
    }

    /// Delete a provisional session record (used to roll back failed new-session setup).
    pub fn delete_session_record(&self, session_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM sessions WHERE session_id = ?", [session_id])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_session_ids() {
        assert!(validate_session_id(&new_session_id()).is_ok());
        assert!(validate_session_id("session-1700000000000").is_ok());
        assert!(validate_session_id("s2").is_ok());
        for bad in ["", "a b", "../x", "-rf", ".hidden", "x;rm", "é"] {
            assert!(validate_session_id(bad).is_err(), "{bad:?} accepted");
        }
        assert!(validate_session_id(&"a".repeat(MAX_SESSION_ID_LEN + 1)).is_err());
    }

    #[test]
    fn empty_sessions_are_listed_and_counted() {
        let p = Persistence::new(":memory:").unwrap();
        let created = p
            .create_session(&SessionRecord::new("empty", None))
            .unwrap();
        assert_eq!(created.message_count, 0);
        p.ensure_session("busy", Some("coder")).unwrap();
        p.insert_message("busy", crate::persistence::MessageRole::User, "hi")
            .unwrap();
        let listed = p.list_session_records().unwrap();
        assert_eq!(listed.len(), 2);
        let busy = listed.iter().find(|s| s.session_id == "busy").unwrap();
        assert_eq!(busy.message_count, 1);
        assert_eq!(busy.agent.as_deref(), Some("coder"));
        // Creating again is idempotent and keeps the original record.
        let again = p
            .create_session(&SessionRecord::new("empty", Some("x".into())))
            .unwrap();
        assert_eq!(again.agent, None);
        p.mark_session_exit("empty").unwrap();
        assert!(
            p.get_session("empty")
                .unwrap()
                .unwrap()
                .last_exit_at_ms
                .is_some()
        );
    }
}
