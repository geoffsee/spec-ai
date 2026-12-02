//! Context compaction boundaries and session forks.
//!
//! Compaction never deletes messages. Each compaction stores a summary of the
//! messages before `first_kept_message_id`; the active context of a session is
//! its latest summary followed by the messages from that boundary on.

use super::sessions::{SessionRecord, now_ms, validate_session_id};
use super::{Message, Persistence};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Large enough to list every stored message of a session.
pub const ALL_MESSAGES: i64 = 1_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub id: i64,
    pub session_id: String,
    pub summary: String,
    pub last_summarized_message_id: i64,
    /// First message kept verbatim; `None` when every message was summarized.
    pub first_kept_message_id: Option<i64>,
    /// Extra instructions the user gave to `/compact`.
    pub instructions: Option<String>,
    /// JSON describing what the summary carried forward (instruction files, goals).
    pub provenance: Option<String>,
    pub created_at_ms: i64,
}

impl CompactionRecord {
    pub fn new(session_id: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            id: 0,
            session_id: session_id.into(),
            summary: summary.into(),
            last_summarized_message_id: 0,
            first_kept_message_id: None,
            instructions: None,
            provenance: None,
            created_at_ms: now_ms(),
        }
    }

    /// Whether `message` belongs to the active context after this compaction.
    pub fn keeps(&self, message: &Message) -> bool {
        match self.first_kept_message_id {
            Some(first) => message.id >= first,
            None => message.id > self.last_summarized_message_id,
        }
    }
}

const SELECT_COMPACTIONS: &str = "SELECT id, session_id, summary, last_summarized_message_id,
        first_kept_message_id, instructions, provenance, created_at_ms
     FROM context_compactions";

fn read_compaction(row: &duckdb::Row<'_>) -> duckdb::Result<CompactionRecord> {
    Ok(CompactionRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        summary: row.get(2)?,
        last_summarized_message_id: row.get(3)?,
        first_kept_message_id: row.get(4)?,
        instructions: row.get(5)?,
        provenance: row.get(6)?,
        created_at_ms: row.get(7)?,
    })
}

fn insert_compaction_on(conn: &duckdb::Connection, record: &CompactionRecord) -> Result<i64> {
    conn.query_row(
        "INSERT INTO context_compactions (session_id, summary, last_summarized_message_id,
            first_kept_message_id, instructions, provenance, created_at_ms)
         VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
        duckdb::params![
            record.session_id,
            record.summary,
            record.last_summarized_message_id,
            record.first_kept_message_id,
            record.instructions,
            record.provenance,
            record.created_at_ms,
        ],
        |row| row.get(0),
    )
    .context("recording context compaction")
}

impl Persistence {
    pub fn insert_compaction(&self, record: &CompactionRecord) -> Result<i64> {
        self.with_conn(|conn| insert_compaction_on(conn, record))
    }

    pub fn latest_compaction(&self, session_id: &str) -> Result<Option<CompactionRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{SELECT_COMPACTIONS} WHERE session_id = ? ORDER BY id DESC LIMIT 1"
            ))?;
            let mut rows = stmt.query([session_id])?;
            match rows.next()? {
                Some(row) => Ok(Some(read_compaction(row)?)),
                None => Ok(None),
            }
        })
    }

    pub fn list_compactions(&self, session_id: &str) -> Result<Vec<CompactionRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{SELECT_COMPACTIONS} WHERE session_id = ? ORDER BY id"
            ))?;
            let rows = stmt.query_map([session_id], read_compaction)?;
            rows.collect::<duckdb::Result<Vec<_>>>()
                .context("listing compactions")
        })
    }

    /// Messages of the active context (after the latest compaction), at most
    /// `limit` of the most recent, oldest first, plus that compaction.
    pub fn active_context(
        &self,
        session_id: &str,
        limit: i64,
    ) -> Result<(Option<CompactionRecord>, Vec<Message>)> {
        let Some(compaction) = self.latest_compaction(session_id)? else {
            return Ok((None, self.list_messages(session_id, limit)?));
        };
        let mut kept: Vec<Message> = self
            .list_messages(session_id, ALL_MESSAGES)?
            .into_iter()
            .filter(|m| compaction.keeps(m))
            .collect();
        let excess = kept.len().saturating_sub(limit.max(0) as usize);
        kept.drain(..excess);
        Ok((Some(compaction), kept))
    }

    /// Create `fork` as an independent copy of `parent`'s conversation.
    ///
    /// Messages up to the parent's latest message are copied with new IDs, and
    /// the latest compaction is carried over with its boundary remapped. Jobs,
    /// file checkpoints, read tracking, embeddings, and graph data are not copied.
    pub fn fork_session(&self, parent_id: &str, fork: &SessionRecord) -> Result<SessionRecord> {
        validate_session_id(&fork.session_id)?;
        let compaction = self.latest_compaction(parent_id)?;
        let parent = self
            .get_session(parent_id)?
            .with_context(|| format!("session '{parent_id}' not found"))?;
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let ids: Vec<i64> = {
                let mut stmt =
                    tx.prepare("SELECT id FROM messages WHERE session_id = ? ORDER BY id")?;
                stmt.query_map([parent_id], |row| row.get(0))?
                    .collect::<duckdb::Result<_>>()?
            };
            let branch = ids.last().copied();
            tx.execute(
                "INSERT INTO sessions (session_id, title, agent, parent_session_id,
                    branch_message_id, created_at_ms, updated_at_ms, last_exit_at_ms, effort)
                 VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?)",
                duckdb::params![
                    fork.session_id,
                    fork.title,
                    fork.agent.as_ref().or(parent.agent.as_ref()),
                    parent_id,
                    branch,
                    fork.created_at_ms,
                    fork.updated_at_ms,
                    fork.effort.as_ref().or(parent.effort.as_ref()),
                ],
            )
            .context("creating fork session record")?;
            let mut mapped = std::collections::HashMap::new();
            for id in &ids {
                let new_id: i64 = tx.query_row(
                    "INSERT INTO messages (session_id, role, content, created_at)
                     SELECT ?, role, content, created_at FROM messages WHERE id = ? RETURNING id",
                    duckdb::params![fork.session_id, id],
                    |row| row.get(0),
                )?;
                mapped.insert(*id, new_id);
            }
            tx.execute(
                "INSERT INTO tool_log (session_id, agent, run_id, tool_name, arguments, result, success, error, created_at)
                 SELECT ?, agent, run_id, tool_name, arguments, result, success, error, created_at
                 FROM tool_log WHERE session_id = ?",
                duckdb::params![fork.session_id, parent_id],
            )?;
            if let Some(c) = compaction {
                let remap = |old: i64| {
                    ids.iter()
                        .rfind(|id| **id <= old)
                        .and_then(|id| mapped.get(id).copied())
                        .unwrap_or(0)
                };
                let first_kept = c.first_kept_message_id.and_then(|old| {
                    ids.iter()
                        .find(|id| **id >= old)
                        .and_then(|id| mapped.get(id).copied())
                });
                insert_compaction_on(
                    &tx,
                    &CompactionRecord {
                        session_id: fork.session_id.clone(),
                        last_summarized_message_id: remap(c.last_summarized_message_id),
                        first_kept_message_id: first_kept,
                        ..c
                    },
                )?;
            }
            tx.commit().context("committing fork")?;
            anyhow::Ok(())
        })?;
        self.get_session(&fork.session_id)?
            .context("fork session missing after insert")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::MessageRole;

    #[test]
    fn active_context_honors_latest_compaction_without_deleting() {
        let p = Persistence::new(":memory:").unwrap();
        p.ensure_session("s", None).unwrap();
        let ids: Vec<i64> = (0..6)
            .map(|i| {
                let role = if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                };
                p.insert_message("s", role, &format!("m{i}")).unwrap()
            })
            .collect();
        let mut c = CompactionRecord::new("s", "summary");
        c.last_summarized_message_id = ids[3];
        c.first_kept_message_id = Some(ids[4]);
        p.insert_compaction(&c).unwrap();
        let (latest, kept) = p.active_context("s", 200).unwrap();
        assert_eq!(latest.unwrap().summary, "summary");
        assert_eq!(
            kept.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            ["m4", "m5"]
        );
        assert_eq!(p.list_messages("s", ALL_MESSAGES).unwrap().len(), 6);
        assert_eq!(p.active_context("s", 1).unwrap().1[0].content, "m5");
    }

    #[test]
    fn forks_are_independent_copies() {
        let p = Persistence::new(":memory:").unwrap();
        p.ensure_session("parent", Some("a")).unwrap();
        p.set_session_effort("parent", Some("high")).unwrap();
        let first = p.insert_message("parent", MessageRole::User, "hi").unwrap();
        let second = p
            .insert_message("parent", MessageRole::Assistant, "hello")
            .unwrap();
        let mut c = CompactionRecord::new("parent", "sum");
        c.last_summarized_message_id = first;
        c.first_kept_message_id = Some(second);
        p.insert_compaction(&c).unwrap();

        let fork = p
            .fork_session("parent", &SessionRecord::new("child", None))
            .unwrap();
        assert_eq!(fork.parent_session_id.as_deref(), Some("parent"));
        assert_eq!(fork.branch_message_id, Some(second));
        assert_eq!(fork.effort.as_deref(), Some("high"));
        assert_eq!(fork.message_count, 2);
        let (fc, kept) = p.active_context("child", 200).unwrap();
        assert_eq!(fc.unwrap().summary, "sum");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].content, "hello");
        assert_ne!(kept[0].id, second);

        p.insert_message("child", MessageRole::User, "only in fork")
            .unwrap();
        p.insert_message("parent", MessageRole::User, "only in parent")
            .unwrap();
        let parent: Vec<_> = p.list_messages("parent", ALL_MESSAGES).unwrap();
        let child: Vec<_> = p.list_messages("child", ALL_MESSAGES).unwrap();
        assert!(parent.iter().all(|m| m.content != "only in fork"));
        assert!(child.iter().all(|m| m.content != "only in parent"));
        assert_eq!(p.list_compactions("parent").unwrap().len(), 1);
    }
}
