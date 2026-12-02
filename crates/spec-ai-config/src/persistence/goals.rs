//! Standing goals stored in the project database.
//!
//! A goal is a durable controller record: the objective, its state machine
//! position, the planned checklist, the shared token budget and what has been
//! consumed, plus the evaluator notes and validation evidence that justify
//! completion. Goals are never deleted; `/goal clear` marks them cleared so the
//! audit trail survives.

use super::Persistence;
use super::sessions::now_ms;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Position in the goal state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalState {
    /// Deciding what the checklist is; no work has been dispatched yet.
    Planning,
    /// Working through the checklist.
    Running,
    /// Checking a finished step against its validation evidence.
    Verifying,
    /// Stopped; only an explicit resume starts work again.
    Paused,
    /// Verified complete.
    Completed,
    /// Removed from active goal mode, kept for audit.
    Cleared,
}

impl GoalState {
    pub fn as_str(self) -> &'static str {
        match self {
            GoalState::Planning => "planning",
            GoalState::Running => "running",
            GoalState::Verifying => "verifying",
            GoalState::Paused => "paused",
            GoalState::Completed => "completed",
            GoalState::Cleared => "cleared",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "planning" => GoalState::Planning,
            "running" => GoalState::Running,
            "verifying" => GoalState::Verifying,
            "paused" => GoalState::Paused,
            "completed" => GoalState::Completed,
            "cleared" => GoalState::Cleared,
            _ => return None,
        })
    }

    /// Whether the goal still occupies the session's single active goal slot.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            GoalState::Planning | GoalState::Running | GoalState::Verifying | GoalState::Paused
        )
    }

    /// Whether the controller may dispatch work in this state.
    pub fn is_working(self) -> bool {
        matches!(
            self,
            GoalState::Planning | GoalState::Running | GoalState::Verifying
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, GoalState::Completed | GoalState::Cleared)
    }

    /// The approved transitions. Everything else is a programming error and is
    /// rejected before anything is persisted.
    pub fn can_transition_to(self, next: GoalState) -> bool {
        use GoalState::*;
        match (self, next) {
            (a, b) if a == b => true,
            (Planning, Running | Paused) => true,
            (Running, Verifying | Paused) => true,
            (Verifying, Running | Completed | Paused) => true,
            (Paused, Running | Cleared) => true,
            (Completed, Cleared) => true,
            _ => false,
        }
    }
}

/// Whether the goal drives one agent or a coordinated task graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalMode {
    Goal,
    Coordinate,
}

impl GoalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GoalMode::Goal => "goal",
            GoalMode::Coordinate => "coordinate",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "goal" => GoalMode::Goal,
            "coordinate" => GoalMode::Coordinate,
            _ => return None,
        })
    }
}

/// Status of one checklist item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Pending,
    Active,
    Done,
    /// A dependency failed or a merge conflicted; needs user attention.
    Blocked,
    Failed,
}

impl ItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemStatus::Pending => "pending",
            ItemStatus::Active => "active",
            ItemStatus::Done => "done",
            ItemStatus::Blocked => "blocked",
            ItemStatus::Failed => "failed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "pending" => ItemStatus::Pending,
            "active" => ItemStatus::Active,
            "done" => ItemStatus::Done,
            "blocked" => ItemStatus::Blocked,
            "failed" => ItemStatus::Failed,
            _ => return None,
        })
    }

    pub fn symbol(self) -> &'static str {
        match self {
            ItemStatus::Pending => "[ ]",
            ItemStatus::Active => "[~]",
            ItemStatus::Done => "[x]",
            ItemStatus::Blocked => "[!]",
            ItemStatus::Failed => "[f]",
        }
    }
}

/// What produced a piece of validation evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Test,
    Review,
    Script,
    PageInspection,
    Other,
}

impl EvidenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EvidenceKind::Test => "test",
            EvidenceKind::Review => "review",
            EvidenceKind::Script => "script",
            EvidenceKind::PageInspection => "page-inspection",
            EvidenceKind::Other => "other",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "test" => EvidenceKind::Test,
            "review" => EvidenceKind::Review,
            "script" => EvidenceKind::Script,
            "page-inspection" => EvidenceKind::PageInspection,
            "other" => EvidenceKind::Other,
            _ => return None,
        })
    }
}

/// One row of the `goals` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalRecord {
    pub goal_id: String,
    pub session_id: String,
    pub objective: String,
    pub mode: GoalMode,
    pub state: GoalState,
    pub pause_reason: Option<String>,
    pub budget_total_tokens: i64,
    pub consumed_tokens: i64,
    /// Part of `consumed_tokens` that the provider did not report and that was
    /// estimated from text sizes.
    pub estimated_tokens: i64,
    pub concurrency: Option<i64>,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    /// Accumulated time the controller spent working, excluding pauses.
    pub active_ms: i64,
    pub updated_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

impl GoalRecord {
    pub fn new(
        session_id: impl Into<String>,
        objective: impl Into<String>,
        mode: GoalMode,
        budget_total_tokens: i64,
    ) -> Self {
        let now = now_ms();
        Self {
            goal_id: uuid::Uuid::now_v7().to_string(),
            session_id: session_id.into(),
            objective: objective.into(),
            mode,
            state: GoalState::Planning,
            pause_reason: None,
            budget_total_tokens,
            consumed_tokens: 0,
            estimated_tokens: 0,
            concurrency: None,
            created_at_ms: now,
            started_at_ms: None,
            active_ms: now_ms() - now,
            updated_at_ms: now,
            finished_at_ms: None,
        }
    }

    pub fn remaining_tokens(&self) -> i64 {
        (self.budget_total_tokens - self.consumed_tokens).max(0)
    }
}

/// One checklist item of a goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub position: i64,
    pub title: String,
    pub status: ItemStatus,
    /// Configured agent that owns the item in coordinated goals.
    pub agent: Option<String>,
    /// Comma-separated task ids this item waits for (coordinated goals).
    pub depends_on: Option<String>,
    /// Command the verification step runs through policy-checked tools.
    pub validate_command: Option<String>,
    pub note: Option<String>,
    pub updated_at_ms: i64,
}

impl ChecklistItem {
    pub fn new(position: i64, title: impl Into<String>) -> Self {
        Self {
            position,
            title: title.into(),
            status: ItemStatus::Pending,
            agent: None,
            depends_on: None,
            validate_command: None,
            note: None,
            updated_at_ms: now_ms(),
        }
    }
}

/// A controller or evaluator note attached to a goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalNote {
    pub id: i64,
    pub goal_id: String,
    pub kind: String,
    pub text: String,
    pub created_at_ms: i64,
}

/// Evidence recorded from a real tool result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalEvidence {
    pub id: i64,
    pub goal_id: String,
    pub item_position: Option<i64>,
    pub kind: EvidenceKind,
    pub command: Option<String>,
    pub outcome: String,
    pub excerpt: Option<String>,
    pub created_at_ms: i64,
}

/// Evidence about to be stored; `id` is assigned by the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvidence {
    pub item_position: Option<i64>,
    pub kind: EvidenceKind,
    pub command: Option<String>,
    pub outcome: String,
    pub excerpt: Option<String>,
}

const SELECT_GOALS: &str = "SELECT goal_id, session_id, objective, mode, state, pause_reason,
        budget_total_tokens, consumed_tokens, estimated_tokens, concurrency, created_at_ms,
        started_at_ms, active_ms, updated_at_ms, finished_at_ms
     FROM goals";

fn read_goal(row: &duckdb::Row<'_>) -> duckdb::Result<GoalRecord> {
    let mode: String = row.get(3)?;
    let state: String = row.get(4)?;
    Ok(GoalRecord {
        goal_id: row.get(0)?,
        session_id: row.get(1)?,
        objective: row.get(2)?,
        mode: GoalMode::parse(&mode).unwrap_or(GoalMode::Goal),
        state: GoalState::parse(&state).unwrap_or(GoalState::Paused),
        pause_reason: row.get(5)?,
        budget_total_tokens: row.get(6)?,
        consumed_tokens: row.get(7)?,
        estimated_tokens: row.get(8)?,
        concurrency: row.get(9)?,
        created_at_ms: row.get(10)?,
        started_at_ms: row.get(11)?,
        active_ms: row.get(12)?,
        updated_at_ms: row.get(13)?,
        finished_at_ms: row.get(14)?,
    })
}

fn read_item(row: &duckdb::Row<'_>) -> duckdb::Result<ChecklistItem> {
    let status: String = row.get(2)?;
    Ok(ChecklistItem {
        position: row.get(0)?,
        title: row.get(1)?,
        status: ItemStatus::parse(&status).unwrap_or(ItemStatus::Pending),
        agent: row.get(3)?,
        depends_on: row.get(4)?,
        validate_command: row.get(5)?,
        note: row.get(6)?,
        updated_at_ms: row.get(7)?,
    })
}

impl Persistence {
    /// Store a new goal row.
    pub fn create_goal(&self, record: &GoalRecord) -> Result<GoalRecord> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO goals (goal_id, session_id, objective, mode, state, pause_reason,
                    budget_total_tokens, consumed_tokens, estimated_tokens, concurrency,
                    created_at_ms, started_at_ms, active_ms, updated_at_ms, finished_at_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                duckdb::params![
                    record.goal_id,
                    record.session_id,
                    record.objective,
                    record.mode.as_str(),
                    record.state.as_str(),
                    record.pause_reason,
                    record.budget_total_tokens,
                    record.consumed_tokens,
                    record.estimated_tokens,
                    record.concurrency,
                    record.created_at_ms,
                    record.started_at_ms,
                    record.active_ms,
                    record.updated_at_ms,
                    record.finished_at_ms,
                ],
            )
            .context("creating goal record")?;
            anyhow::Ok(())
        })?;
        self.get_goal(&record.goal_id)?
            .context("goal record missing after insert")
    }

    pub fn get_goal(&self, goal_id: &str) -> Result<Option<GoalRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("{SELECT_GOALS} WHERE goal_id = ?"))?;
            let mut rows = stmt.query([goal_id])?;
            match rows.next()? {
                Some(row) => Ok(Some(read_goal(row)?)),
                None => Ok(None),
            }
        })
    }

    /// The goal occupying this session's active slot, if any.
    pub fn active_goal(&self, session_id: &str) -> Result<Option<GoalRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{SELECT_GOALS} WHERE session_id = ? AND state IN ('planning','running','verifying','paused')
                 ORDER BY created_at_ms DESC LIMIT 1"
            ))?;
            let mut rows = stmt.query([session_id])?;
            match rows.next()? {
                Some(row) => Ok(Some(read_goal(row)?)),
                None => Ok(None),
            }
        })
    }

    /// Every goal of a session, newest first, including cleared ones.
    pub fn list_goals(&self, session_id: &str) -> Result<Vec<GoalRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{SELECT_GOALS} WHERE session_id = ? ORDER BY created_at_ms DESC"
            ))?;
            let rows = stmt.query_map([session_id], read_goal)?;
            rows.collect::<duckdb::Result<Vec<_>>>()
                .context("listing goals")
        })
    }

    /// Move a goal to `next`, rejecting transitions the state machine forbids.
    pub fn set_goal_state(
        &self,
        goal_id: &str,
        next: GoalState,
        pause_reason: Option<&str>,
    ) -> Result<GoalRecord> {
        let current = self
            .get_goal(goal_id)?
            .with_context(|| format!("goal {goal_id} not found"))?;
        if !current.state.can_transition_to(next) {
            bail!(
                "goal {goal_id} cannot move from {} to {}",
                current.state.as_str(),
                next.as_str()
            );
        }
        let now = now_ms();
        let started = current.started_at_ms.or(match next {
            GoalState::Running => Some(now),
            _ => None,
        });
        let finished = if next.is_terminal() {
            Some(now)
        } else {
            current.finished_at_ms.filter(|_| next.is_terminal())
        };
        let reason = match next {
            GoalState::Paused => pause_reason.map(str::to_string).or(current.pause_reason),
            _ => None,
        };
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE goals SET state = ?, pause_reason = ?, started_at_ms = ?,
                    finished_at_ms = ?, updated_at_ms = ? WHERE goal_id = ?",
                duckdb::params![next.as_str(), reason, started, finished, now, goal_id],
            )
            .context("updating goal state")?;
            anyhow::Ok(())
        })?;
        self.get_goal(goal_id)?
            .context("goal record missing after update")
    }

    /// Add consumed tokens to the goal ledger. `estimated` counts the part the
    /// provider did not report.
    pub fn add_goal_usage(&self, goal_id: &str, total: i64, estimated: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE goals SET consumed_tokens = consumed_tokens + ?,
                    estimated_tokens = estimated_tokens + ?, updated_at_ms = ?
                 WHERE goal_id = ?",
                duckdb::params![total, estimated, now_ms(), goal_id],
            )
            .context("recording goal usage")?;
            anyhow::Ok(())
        })
    }

    /// Raise the budget total without resetting consumption.
    pub fn set_goal_budget(&self, goal_id: &str, total: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE goals SET budget_total_tokens = ?, updated_at_ms = ? WHERE goal_id = ?",
                duckdb::params![total, now_ms(), goal_id],
            )
            .context("updating goal budget")?;
            anyhow::Ok(())
        })
    }

    /// Add working time, measured only while the controller was dispatching.
    pub fn add_goal_active_ms(&self, goal_id: &str, elapsed_ms: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE goals SET active_ms = active_ms + ?, updated_at_ms = ? WHERE goal_id = ?",
                duckdb::params![elapsed_ms.max(0), now_ms(), goal_id],
            )
            .context("recording goal active time")?;
            anyhow::Ok(())
        })
    }

    pub fn set_goal_concurrency(&self, goal_id: &str, concurrency: Option<i64>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE goals SET concurrency = ?, updated_at_ms = ? WHERE goal_id = ?",
                duckdb::params![concurrency, now_ms(), goal_id],
            )
            .context("updating goal concurrency")?;
            anyhow::Ok(())
        })
    }

    /// Replace the checklist of a goal, keeping positions as given.
    pub fn replace_checklist(&self, goal_id: &str, items: &[ChecklistItem]) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM goal_checklist WHERE goal_id = ?", [goal_id])
                .context("clearing checklist")?;
            for item in items {
                conn.execute(
                    "INSERT INTO goal_checklist (goal_id, position, title, status, agent,
                        depends_on, validate_command, note, updated_at_ms)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    duckdb::params![
                        goal_id,
                        item.position,
                        item.title,
                        item.status.as_str(),
                        item.agent,
                        item.depends_on,
                        item.validate_command,
                        item.note,
                        now_ms(),
                    ],
                )
                .context("inserting checklist item")?;
            }
            anyhow::Ok(())
        })
    }

    pub fn checklist(&self, goal_id: &str) -> Result<Vec<ChecklistItem>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT position, title, status, agent, depends_on, validate_command, note,
                    updated_at_ms FROM goal_checklist WHERE goal_id = ? ORDER BY position",
            )?;
            let rows = stmt.query_map([goal_id], read_item)?;
            rows.collect::<duckdb::Result<Vec<_>>>()
                .context("listing checklist")
        })
    }

    pub fn set_item_status(
        &self,
        goal_id: &str,
        position: i64,
        status: ItemStatus,
        note: Option<&str>,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE goal_checklist SET status = ?, note = COALESCE(?, note),
                    updated_at_ms = ? WHERE goal_id = ? AND position = ?",
                duckdb::params![status.as_str(), note, now_ms(), goal_id, position],
            )
            .context("updating checklist item")?;
            anyhow::Ok(())
        })
    }

    pub fn add_goal_note(&self, goal_id: &str, kind: &str, text: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO goal_notes (goal_id, kind, text, created_at_ms) VALUES (?, ?, ?, ?)",
                duckdb::params![goal_id, kind, text, now_ms()],
            )
            .context("recording goal note")?;
            anyhow::Ok(())
        })
    }

    /// Notes of a goal, newest last, limited to the most recent `limit`.
    pub fn goal_notes(&self, goal_id: &str, limit: i64) -> Result<Vec<GoalNote>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, goal_id, kind, text, created_at_ms FROM goal_notes
                 WHERE goal_id = ? ORDER BY id DESC LIMIT ?",
            )?;
            let rows = stmt.query_map(duckdb::params![goal_id, limit], |row| {
                Ok(GoalNote {
                    id: row.get(0)?,
                    goal_id: row.get(1)?,
                    kind: row.get(2)?,
                    text: row.get(3)?,
                    created_at_ms: row.get(4)?,
                })
            })?;
            let mut notes = rows
                .collect::<duckdb::Result<Vec<_>>>()
                .context("listing goal notes")?;
            notes.reverse();
            Ok(notes)
        })
    }

    pub fn add_goal_evidence(&self, goal_id: &str, evidence: &NewEvidence) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO goal_evidence (goal_id, item_position, kind, command, outcome,
                    excerpt, created_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?)",
                duckdb::params![
                    goal_id,
                    evidence.item_position,
                    evidence.kind.as_str(),
                    evidence.command,
                    evidence.outcome,
                    evidence.excerpt,
                    now_ms(),
                ],
            )
            .context("recording goal evidence")?;
            anyhow::Ok(())
        })
    }

    pub fn goal_evidence(&self, goal_id: &str) -> Result<Vec<GoalEvidence>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, goal_id, item_position, kind, command, outcome, excerpt, created_at_ms
                 FROM goal_evidence WHERE goal_id = ? ORDER BY id",
            )?;
            let rows = stmt.query_map([goal_id], |row| {
                let kind: String = row.get(3)?;
                Ok(GoalEvidence {
                    id: row.get(0)?,
                    goal_id: row.get(1)?,
                    item_position: row.get(2)?,
                    kind: EvidenceKind::parse(&kind).unwrap_or(EvidenceKind::Other),
                    command: row.get(4)?,
                    outcome: row.get(5)?,
                    excerpt: row.get(6)?,
                    created_at_ms: row.get(7)?,
                })
            })?;
            rows.collect::<duckdb::Result<Vec<_>>>()
                .context("listing goal evidence")
        })
    }

    /// Tokens attributed to a goal by the usage ledger, independent of the
    /// controller's own accounting.
    pub fn goal_usage_tokens(&self, goal_id: &str) -> Result<i64> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT COALESCE(SUM(total_tokens), 0) FROM model_usage WHERE goal_id = ?",
            )?;
            let mut rows = stmt.query([goal_id])?;
            match rows.next()? {
                Some(row) => Ok(row.get::<_, i64>(0)?),
                None => Ok(0),
            }
        })
    }

    /// Pause goals left mid-flight by a process that exited. Called when a
    /// session is opened or resumed: work is never relaunched automatically.
    pub fn pause_interrupted_goals(&self, session_id: &str, reason: &str) -> Result<usize> {
        self.with_conn(|conn| {
            let changed = conn
                .execute(
                    "UPDATE goals SET state = 'paused', pause_reason = ?, updated_at_ms = ?
                 WHERE session_id = ? AND state IN ('planning','running','verifying')",
                    duckdb::params![reason, now_ms(), session_id],
                )
                .context("pausing interrupted goals")?;
            anyhow::Ok(changed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Persistence {
        Persistence::new(":memory:").unwrap()
    }

    #[test]
    fn state_machine_allows_only_approved_transitions() {
        use GoalState::*;
        assert!(Planning.can_transition_to(Running));
        assert!(Running.can_transition_to(Verifying));
        assert!(Verifying.can_transition_to(Running));
        assert!(Verifying.can_transition_to(Completed));
        assert!(Running.can_transition_to(Paused));
        assert!(Paused.can_transition_to(Running));
        assert!(Completed.can_transition_to(Cleared));
        assert!(Paused.can_transition_to(Cleared));
        // Completion never happens straight out of planning, and a paused goal
        // never jumps into verification without resuming first.
        assert!(!Planning.can_transition_to(Completed));
        assert!(!Running.can_transition_to(Completed));
        assert!(!Planning.can_transition_to(Cleared));
        assert!(!Running.can_transition_to(Cleared));
        assert!(!Verifying.can_transition_to(Cleared));
        assert!(!Paused.can_transition_to(Verifying));
        assert!(!Completed.can_transition_to(Running));
        assert!(!Cleared.can_transition_to(Running));
    }

    #[test]
    fn active_goal_is_one_per_session_and_clear_keeps_history() -> Result<()> {
        let db = store();
        let first = db.create_goal(&GoalRecord::new("s1", "first", GoalMode::Goal, 1_000))?;
        assert_eq!(db.active_goal("s1")?.unwrap().goal_id, first.goal_id);
        db.set_goal_state(&first.goal_id, GoalState::Paused, Some("clear"))?;
        db.set_goal_state(&first.goal_id, GoalState::Cleared, None)?;
        assert!(db.active_goal("s1")?.is_none());
        let second = db.create_goal(&GoalRecord::new("s1", "second", GoalMode::Goal, 500))?;
        assert_eq!(db.active_goal("s1")?.unwrap().goal_id, second.goal_id);
        let all = db.list_goals("s1")?;
        assert_eq!(all.len(), 2, "cleared goals stay in the audit history");
        assert_eq!(
            all.iter()
                .find(|g| g.goal_id == first.goal_id)
                .unwrap()
                .state,
            GoalState::Cleared
        );
        Ok(())
    }

    #[test]
    fn budget_and_usage_accumulate_without_reset() -> Result<()> {
        let db = store();
        let goal = db.create_goal(&GoalRecord::new("s1", "obj", GoalMode::Goal, 2_000))?;
        db.add_goal_usage(&goal.goal_id, 1_200, 400)?;
        db.add_goal_usage(&goal.goal_id, 800, 0)?;
        let stored = db.get_goal(&goal.goal_id)?.unwrap();
        assert_eq!(stored.consumed_tokens, 2_000);
        assert_eq!(stored.estimated_tokens, 400);
        assert_eq!(stored.remaining_tokens(), 0);
        db.set_goal_budget(&goal.goal_id, 3_000)?;
        let raised = db.get_goal(&goal.goal_id)?.unwrap();
        assert_eq!(raised.consumed_tokens, 2_000, "consumption is not reset");
        assert_eq!(raised.remaining_tokens(), 1_000);
        Ok(())
    }

    #[test]
    fn checklist_evidence_and_notes_round_trip() -> Result<()> {
        let db = store();
        let goal = db.create_goal(&GoalRecord::new("s1", "obj", GoalMode::Goal, 100))?;
        let mut items = vec![
            ChecklistItem::new(0, "write the test"),
            ChecklistItem::new(1, "make it pass"),
        ];
        items[1].validate_command = Some("cargo test".into());
        db.replace_checklist(&goal.goal_id, &items)?;
        db.set_item_status(&goal.goal_id, 0, ItemStatus::Done, Some("verified"))?;
        let stored = db.checklist(&goal.goal_id)?;
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].status, ItemStatus::Done);
        assert_eq!(stored[0].note.as_deref(), Some("verified"));
        assert_eq!(stored[1].validate_command.as_deref(), Some("cargo test"));

        db.add_goal_evidence(
            &goal.goal_id,
            &NewEvidence {
                item_position: Some(1),
                kind: EvidenceKind::Test,
                command: Some("shell cargo test".into()),
                outcome: "success".into(),
                excerpt: Some("test result: ok".into()),
            },
        )?;
        let evidence = db.goal_evidence(&goal.goal_id)?;
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].kind, EvidenceKind::Test);

        for i in 0..5 {
            db.add_goal_note(&goal.goal_id, "evaluator", &format!("note {i}"))?;
        }
        let notes = db.goal_notes(&goal.goal_id, 3)?;
        assert_eq!(notes.len(), 3);
        assert_eq!(notes.last().unwrap().text, "note 4");
        Ok(())
    }

    #[test]
    fn interrupted_goals_are_paused_on_resume() -> Result<()> {
        let db = store();
        let running = db.create_goal(&GoalRecord::new("s1", "a", GoalMode::Goal, 10))?;
        db.set_goal_state(&running.goal_id, GoalState::Running, None)?;
        let done = db.create_goal(&GoalRecord::new("s2", "b", GoalMode::Goal, 10))?;
        db.set_goal_state(&done.goal_id, GoalState::Running, None)?;
        db.set_goal_state(&done.goal_id, GoalState::Verifying, None)?;
        db.set_goal_state(&done.goal_id, GoalState::Completed, None)?;

        let paused = db.pause_interrupted_goals("s1", "the previous process exited")?;
        assert_eq!(paused, 1);
        let stored = db.get_goal(&running.goal_id)?.unwrap();
        assert_eq!(stored.state, GoalState::Paused);
        assert_eq!(
            stored.pause_reason.as_deref(),
            Some("the previous process exited")
        );
        assert_eq!(
            db.get_goal(&done.goal_id)?.unwrap().state,
            GoalState::Completed,
            "finished goals are untouched"
        );
        Ok(())
    }
}
