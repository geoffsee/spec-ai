//! Durable storage for A2A (Agent2Agent) tasks.
//!
//! This layer stores protocol objects as opaque JSON so it does not depend on
//! the protocol crate; `spec-ai-a2a` owns the wire types and their meaning.

use super::Persistence;
use super::sessions::now_ms;
use anyhow::{Context, Result};

/// One served task row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aTaskRow {
    pub task_id: String,
    pub context_id: String,
    pub owner: String,
    pub state: String,
    pub terminal: bool,
    pub snapshot: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Filters for listing one principal's tasks.
#[derive(Debug, Clone, Default)]
pub struct A2aTaskFilter {
    pub context_id: Option<String>,
    pub state: Option<String>,
    /// Only tasks updated at or after this time.
    pub updated_after_ms: Option<i64>,
}

/// One task created on a remote agent by this project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aRemoteTaskRow {
    pub remote: String,
    pub task_id: String,
    pub context_id: Option<String>,
    pub state: String,
    pub terminal: bool,
    pub summary: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

fn task_row(row: &duckdb::Row<'_>) -> duckdb::Result<A2aTaskRow> {
    Ok(A2aTaskRow {
        task_id: row.get(0)?,
        context_id: row.get(1)?,
        owner: row.get(2)?,
        state: row.get(3)?,
        terminal: row.get(4)?,
        snapshot: row.get(5)?,
        created_at_ms: row.get(6)?,
        updated_at_ms: row.get(7)?,
    })
}

const TASK_COLUMNS: &str =
    "task_id, context_id, owner, state, terminal, snapshot, created_at_ms, updated_at_ms";

fn remote_row(row: &duckdb::Row<'_>) -> duckdb::Result<A2aRemoteTaskRow> {
    Ok(A2aRemoteTaskRow {
        remote: row.get(0)?,
        task_id: row.get(1)?,
        context_id: row.get(2)?,
        state: row.get(3)?,
        terminal: row.get(4)?,
        summary: row.get(5)?,
        created_at_ms: row.get(6)?,
        updated_at_ms: row.get(7)?,
    })
}

const REMOTE_COLUMNS: &str =
    "remote, task_id, context_id, state, terminal, summary, created_at_ms, updated_at_ms";

impl Persistence {
    /// Insert or replace a served task snapshot. A terminal row is never
    /// changed again, so a late update cannot reopen a finished task.
    pub fn a2a_task_put(
        &self,
        task_id: &str,
        context_id: &str,
        owner: &str,
        state: &str,
        terminal: bool,
        snapshot: &str,
    ) -> Result<()> {
        let now = now_ms();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO a2a_tasks VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (task_id) DO UPDATE SET
                 state = excluded.state, terminal = excluded.terminal,
                 snapshot = excluded.snapshot, updated_at_ms = excluded.updated_at_ms
                 WHERE NOT a2a_tasks.terminal AND a2a_tasks.owner = excluded.owner",
                duckdb::params![
                    task_id, context_id, owner, state, terminal, snapshot, now, now
                ],
            )
            .context("storing A2A task")?;
            Ok(())
        })
    }

    pub fn a2a_task_get(&self, task_id: &str) -> Result<Option<A2aTaskRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {TASK_COLUMNS} FROM a2a_tasks WHERE task_id = ?"
            ))?;
            let mut rows = stmt.query_map([task_id], task_row)?;
            Ok(rows.next().transpose()?)
        })
    }

    /// A principal's tasks, most recently updated first.
    pub fn a2a_tasks_for_owner(
        &self,
        owner: &str,
        filter: &A2aTaskFilter,
    ) -> Result<Vec<A2aTaskRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {TASK_COLUMNS} FROM a2a_tasks
                 WHERE owner = ?
                   AND (? IS NULL OR context_id = ?)
                   AND (? IS NULL OR state = ?)
                   AND (? IS NULL OR updated_at_ms >= ?)
                 ORDER BY updated_at_ms DESC, task_id DESC"
            ))?;
            let rows = stmt.query_map(
                duckdb::params![
                    owner,
                    filter.context_id,
                    filter.context_id,
                    filter.state,
                    filter.state,
                    filter.updated_after_ms,
                    filter.updated_after_ms
                ],
                task_row,
            )?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    /// Owners that have used a context id, so one principal cannot join
    /// another principal's context.
    pub fn a2a_context_owners(&self, context_id: &str) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT DISTINCT owner FROM a2a_tasks WHERE context_id = ?")?;
            let rows = stmt.query_map([context_id], |row| row.get(0))?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    /// Tasks that were not finished, for restart reconciliation.
    pub fn a2a_nonterminal_tasks(&self) -> Result<Vec<A2aTaskRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {TASK_COLUMNS} FROM a2a_tasks WHERE NOT terminal ORDER BY task_id"
            ))?;
            let rows = stmt.query_map([], task_row)?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    pub fn a2a_event_append(&self, task_id: &str, seq: i64, event: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO a2a_task_events VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING",
                duckdb::params![task_id, seq, event, now_ms()],
            )
            .context("storing A2A task event")?;
            Ok(())
        })
    }

    pub fn a2a_events(&self, task_id: &str, after_seq: i64) -> Result<Vec<(i64, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT seq, event FROM a2a_task_events WHERE task_id = ? AND seq > ? ORDER BY seq",
            )?;
            let rows = stmt.query_map(duckdb::params![task_id, after_seq], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    /// Record that `owner` sent `message_id` for `task_id`. Returns the task
    /// recorded earlier when the message id was already accepted.
    pub fn a2a_claim_message(
        &self,
        owner: &str,
        message_id: &str,
        task_id: &str,
    ) -> Result<Option<String>> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let existing: Option<String> = {
                let mut stmt = tx.prepare(
                    "SELECT task_id FROM a2a_message_ids WHERE owner = ? AND message_id = ?",
                )?;
                let mut rows = stmt.query_map([owner, message_id], |row| row.get(0))?;
                rows.next().transpose()?
            };
            if existing.is_none() {
                tx.execute(
                    "INSERT INTO a2a_message_ids VALUES (?, ?, ?, ?)",
                    duckdb::params![owner, message_id, task_id, now_ms()],
                )?;
            }
            tx.commit()?;
            Ok(existing)
        })
    }

    pub fn a2a_push_config_put(
        &self,
        task_id: &str,
        config_id: &str,
        owner: &str,
        config: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO a2a_push_configs VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (task_id, config_id) DO UPDATE SET config = excluded.config",
                duckdb::params![task_id, config_id, owner, config, now_ms()],
            )
            .context("storing A2A push config")?;
            Ok(())
        })
    }

    /// Push configurations of a task as `(config_id, owner, json)`.
    pub fn a2a_push_configs(&self, task_id: &str) -> Result<Vec<(String, String, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT config_id, owner, config FROM a2a_push_configs
                 WHERE task_id = ? ORDER BY created_at_ms, config_id",
            )?;
            let rows =
                stmt.query_map([task_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }

    pub fn a2a_push_config_delete(&self, task_id: &str, config_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM a2a_push_configs WHERE task_id = ? AND config_id = ?",
                [task_id, config_id],
            )?;
            Ok(())
        })
    }

    pub fn a2a_remote_task_put(
        &self,
        remote: &str,
        task_id: &str,
        context_id: Option<&str>,
        state: &str,
        terminal: bool,
        summary: Option<&str>,
    ) -> Result<()> {
        let now = now_ms();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO a2a_remote_tasks VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (remote, task_id) DO UPDATE SET
                 context_id = COALESCE(excluded.context_id, a2a_remote_tasks.context_id),
                 state = excluded.state, terminal = excluded.terminal,
                 summary = COALESCE(excluded.summary, a2a_remote_tasks.summary),
                 updated_at_ms = excluded.updated_at_ms",
                duckdb::params![
                    remote, task_id, context_id, state, terminal, summary, now, now
                ],
            )
            .context("storing remote A2A task")?;
            Ok(())
        })
    }

    /// Remote tasks, newest first, optionally for one remote.
    pub fn a2a_remote_tasks(&self, remote: Option<&str>) -> Result<Vec<A2aRemoteTaskRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {REMOTE_COLUMNS} FROM a2a_remote_tasks
                 WHERE (? IS NULL OR remote = ?)
                 ORDER BY updated_at_ms DESC, task_id DESC"
            ))?;
            let rows = stmt.query_map(duckdb::params![remote, remote], remote_row)?;
            Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_tasks_are_never_reopened_and_owners_cannot_be_replaced() -> Result<()> {
        let p = Persistence::new(":memory:")?;
        p.a2a_task_put("t1", "c1", "alice", "TASK_STATE_WORKING", false, "{}")?;
        p.a2a_task_put(
            "t1",
            "c1",
            "mallory",
            "TASK_STATE_CANCELED",
            true,
            "{\"x\":1}",
        )?;
        let row = p.a2a_task_get("t1")?.unwrap();
        assert_eq!(row.owner, "alice");
        assert_eq!(
            row.state, "TASK_STATE_WORKING",
            "another owner cannot write"
        );
        p.a2a_task_put(
            "t1",
            "c1",
            "alice",
            "TASK_STATE_COMPLETED",
            true,
            "{\"done\":1}",
        )?;
        p.a2a_task_put("t1", "c1", "alice", "TASK_STATE_WORKING", false, "{}")?;
        let row = p.a2a_task_get("t1")?.unwrap();
        assert_eq!(row.state, "TASK_STATE_COMPLETED");
        assert!(row.terminal);
        assert!(p.a2a_nonterminal_tasks()?.is_empty());
        Ok(())
    }

    #[test]
    fn listing_is_scoped_to_the_owner_and_filters_apply() -> Result<()> {
        let p = Persistence::new(":memory:")?;
        p.a2a_task_put("a", "c1", "alice", "TASK_STATE_COMPLETED", true, "{}")?;
        p.a2a_task_put("b", "c2", "alice", "TASK_STATE_WORKING", false, "{}")?;
        p.a2a_task_put("z", "c1", "bob", "TASK_STATE_WORKING", false, "{}")?;
        let all = p.a2a_tasks_for_owner("alice", &A2aTaskFilter::default())?;
        assert_eq!(all.len(), 2);
        let filtered = p.a2a_tasks_for_owner(
            "alice",
            &A2aTaskFilter {
                context_id: Some("c1".into()),
                ..Default::default()
            },
        )?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].task_id, "a");
        let working = p.a2a_tasks_for_owner(
            "alice",
            &A2aTaskFilter {
                state: Some("TASK_STATE_WORKING".into()),
                ..Default::default()
            },
        )?;
        assert_eq!(working[0].task_id, "b");
        Ok(())
    }

    #[test]
    fn message_ids_are_claimed_once_per_owner() -> Result<()> {
        let p = Persistence::new(":memory:")?;
        assert_eq!(p.a2a_claim_message("alice", "m1", "t1")?, None);
        assert_eq!(p.a2a_claim_message("alice", "m1", "t2")?, Some("t1".into()));
        assert_eq!(p.a2a_claim_message("bob", "m1", "t3")?, None);
        Ok(())
    }

    #[test]
    fn events_push_configs_and_remote_tasks_round_trip() -> Result<()> {
        let p = Persistence::new(":memory:")?;
        p.a2a_event_append("t", 1, "one")?;
        p.a2a_event_append("t", 2, "two")?;
        p.a2a_event_append("t", 2, "dup")?;
        assert_eq!(
            p.a2a_events("t", 0)?,
            vec![(1, "one".into()), (2, "two".into())]
        );
        assert_eq!(p.a2a_events("t", 1)?.len(), 1);

        p.a2a_push_config_put("t", "p1", "alice", "{}")?;
        assert_eq!(p.a2a_push_configs("t")?.len(), 1);
        p.a2a_push_config_delete("t", "p1")?;
        p.a2a_push_config_delete("t", "p1")?;
        assert!(p.a2a_push_configs("t")?.is_empty());

        p.a2a_remote_task_put("r", "t9", Some("c"), "TASK_STATE_WORKING", false, None)?;
        p.a2a_remote_task_put("r", "t9", None, "TASK_STATE_COMPLETED", true, Some("ok"))?;
        let rows = p.a2a_remote_tasks(Some("r"))?;
        assert_eq!(rows[0].context_id.as_deref(), Some("c"));
        assert_eq!(rows[0].summary.as_deref(), Some("ok"));
        assert!(rows[0].terminal);
        assert!(p.a2a_remote_tasks(Some("other"))?.is_empty());
        Ok(())
    }
}
