//! Undo checkpoints for edits made by the built-in file tools.
//!
//! Each agent run that changes files gets one checkpoint. For every file it
//! touches, the checkpoint keeps the content before the run's first change
//! and the content after its last change, so the run can be reverted and the
//! revert can detect edits made after it.

use super::Persistence;
use super::sessions::now_ms;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// One file touched by a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCheckpointEntry {
    pub path: String,
    pub tool: String,
    /// Hash of the content before the checkpoint; `None` when the file did not exist.
    pub before_hash: Option<String>,
    pub before_content: Option<Vec<u8>>,
    pub after_hash: String,
    pub after_content: Option<Vec<u8>>,
}

impl FileCheckpointEntry {
    pub fn created(&self) -> bool {
        self.before_hash.is_none()
    }
}

/// Edits recorded for one agent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCheckpoint {
    pub checkpoint_id: String,
    pub session_id: String,
    pub run_id: String,
    /// Position of the checkpoint within its session, starting at 1.
    pub seq: i64,
    pub created_at_ms: i64,
    pub undone_at_ms: Option<i64>,
    pub entries: Vec<FileCheckpointEntry>,
}

/// A single file change to fold into a run's checkpoint.
#[derive(Debug, Clone)]
pub struct FileChange<'a> {
    pub session_id: &'a str,
    pub run_id: &'a str,
    pub path: &'a str,
    pub tool: &'a str,
    /// Hash and content before this change; `None` when the file was created.
    pub before: Option<(&'a str, &'a [u8])>,
    pub after_hash: &'a str,
    pub after_content: &'a [u8],
}

impl Persistence {
    /// Record a file change in the checkpoint for `change.run_id`.
    ///
    /// The first change to a path in a run fixes its "before" state; later
    /// changes in the same run only move its "after" state forward.
    pub fn record_file_change(&self, change: &FileChange<'_>) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let checkpoint_id = change.run_id.to_string();
            let exists: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM file_checkpoints WHERE checkpoint_id = ?",
                [&checkpoint_id],
                |row| row.get(0),
            )?;
            if !exists {
                let seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(seq), 0) + 1 FROM file_checkpoints WHERE session_id = ?",
                    [change.session_id],
                    |row| row.get(0),
                )?;
                tx.execute(
                    "INSERT INTO file_checkpoints (checkpoint_id, session_id, run_id, seq, created_at_ms)
                     VALUES (?, ?, ?, ?, ?)",
                    duckdb::params![checkpoint_id, change.session_id, change.run_id, seq, now_ms()],
                )
                .context("creating file checkpoint")?;
            }
            let entry_exists: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM file_checkpoint_entries WHERE checkpoint_id = ? AND path = ?",
                duckdb::params![checkpoint_id, change.path],
                |row| row.get(0),
            )?;
            if entry_exists {
                tx.execute(
                    "UPDATE file_checkpoint_entries SET after_hash = ?, after_content = ?, updated_at_ms = ?
                     WHERE checkpoint_id = ? AND path = ?",
                    duckdb::params![
                        change.after_hash,
                        change.after_content,
                        now_ms(),
                        checkpoint_id,
                        change.path
                    ],
                )
                .context("updating file checkpoint entry")?;
            } else {
                let entry_seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(entry_seq), 0) + 1 FROM file_checkpoint_entries WHERE checkpoint_id = ?",
                    [&checkpoint_id],
                    |row| row.get(0),
                )?;
                tx.execute(
                    "INSERT INTO file_checkpoint_entries (checkpoint_id, entry_seq, path, tool,
                        before_hash, before_content, after_hash, after_content, updated_at_ms)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    duckdb::params![
                        checkpoint_id,
                        entry_seq,
                        change.path,
                        change.tool,
                        change.before.map(|(hash, _)| hash),
                        change.before.map(|(_, content)| content),
                        change.after_hash,
                        change.after_content,
                        now_ms()
                    ],
                )
                .context("recording file checkpoint entry")?;
            }
            tx.commit().context("committing file checkpoint")?;
            Ok(())
        })
    }

    /// Checkpoints of a session in creation order, with their entries.
    pub fn list_file_checkpoints(&self, session_id: &str) -> Result<Vec<FileCheckpoint>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT checkpoint_id, session_id, run_id, seq, created_at_ms, undone_at_ms
                 FROM file_checkpoints WHERE session_id = ? ORDER BY seq",
            )?;
            let mut checkpoints = stmt
                .query_map([session_id], |row| {
                    Ok(FileCheckpoint {
                        checkpoint_id: row.get(0)?,
                        session_id: row.get(1)?,
                        run_id: row.get(2)?,
                        seq: row.get(3)?,
                        created_at_ms: row.get(4)?,
                        undone_at_ms: row.get(5)?,
                        entries: Vec::new(),
                    })
                })?
                .collect::<duckdb::Result<Vec<_>>>()
                .context("listing file checkpoints")?;
            let mut stmt = conn.prepare(
                "SELECT path, tool, before_hash, before_content, after_hash, after_content
                 FROM file_checkpoint_entries WHERE checkpoint_id = ? ORDER BY entry_seq",
            )?;
            for checkpoint in &mut checkpoints {
                checkpoint.entries = stmt
                    .query_map([&checkpoint.checkpoint_id], |row| {
                        Ok(FileCheckpointEntry {
                            path: row.get(0)?,
                            tool: row.get(1)?,
                            before_hash: row.get(2)?,
                            before_content: row.get(3)?,
                            after_hash: row.get(4)?,
                            after_content: row.get(5)?,
                        })
                    })?
                    .collect::<duckdb::Result<Vec<_>>>()
                    .context("listing file checkpoint entries")?;
            }
            Ok(checkpoints)
        })
    }

    /// Mark a checkpoint as reverted so the next undo moves to an earlier one.
    pub fn mark_file_checkpoint_undone(&self, checkpoint_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_checkpoints SET undone_at_ms = ? WHERE checkpoint_id = ?",
                duckdb::params![now_ms(), checkpoint_id],
            )
            .context("marking file checkpoint undone")?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change<'a>(
        run: &'a str,
        path: &'a str,
        before: Option<(&'a str, &'a [u8])>,
        after: &'a str,
    ) -> FileChange<'a> {
        FileChange {
            session_id: "s1",
            run_id: run,
            path,
            tool: "file_write",
            before,
            after_hash: after,
            after_content: after.as_bytes(),
        }
    }

    #[test]
    fn checkpoints_group_changes_per_run_and_keep_first_before_state() {
        let dir = tempfile::tempdir().unwrap();
        let p = Persistence::new(dir.path().join("cp.duckdb")).unwrap();
        p.record_file_change(&change("r1", "/a", Some(("h0", b"v0")), "h1"))
            .unwrap();
        p.record_file_change(&change("r1", "/a", Some(("h1", b"v1")), "h2"))
            .unwrap();
        p.record_file_change(&change("r1", "/b", None, "hb"))
            .unwrap();
        p.record_file_change(&change("r2", "/a", Some(("h2", b"v2")), "h3"))
            .unwrap();

        let cps = p.list_file_checkpoints("s1").unwrap();
        assert_eq!(cps.len(), 2);
        assert_eq!((cps[0].seq, cps[1].seq), (1, 2));
        let a = &cps[0].entries[0];
        assert_eq!(a.before_hash.as_deref(), Some("h0"));
        assert_eq!(a.before_content.as_deref(), Some(&b"v0"[..]));
        assert_eq!(a.after_hash, "h2");
        assert!(cps[0].entries[1].created());

        p.mark_file_checkpoint_undone("r2").unwrap();
        let cps = p.list_file_checkpoints("s1").unwrap();
        assert!(cps[1].undone_at_ms.is_some());
        assert!(p.list_file_checkpoints("other").unwrap().is_empty());
    }
}
