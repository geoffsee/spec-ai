//! Per-invocation model usage records stored in the project database.

use super::Persistence;
use super::sessions::now_ms;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Why a model was called. Stored as text so new purposes need no migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsagePurpose {
    Main,
    Streaming,
    Evaluator,
    Summarizer,
    Compact,
    Fast,
    Code,
    AutoApproval,
    Delegated,
    Review,
    A2a,
    Acp,
}

impl UsagePurpose {
    pub fn as_str(&self) -> &'static str {
        match self {
            UsagePurpose::Main => "main",
            UsagePurpose::Streaming => "streaming",
            UsagePurpose::Evaluator => "evaluator",
            UsagePurpose::Summarizer => "summarizer",
            UsagePurpose::Compact => "compact",
            UsagePurpose::Fast => "fast",
            UsagePurpose::Code => "code",
            UsagePurpose::AutoApproval => "auto_approval",
            UsagePurpose::Delegated => "delegated",
            UsagePurpose::Review => "review",
            UsagePurpose::A2a => "a2a",
            UsagePurpose::Acp => "acp",
        }
    }
}

/// One model invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub session_id: String,
    pub run_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub purpose: String,
    pub prompt_tokens: i64,
    #[serde(default)]
    pub cached_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    /// Token counts were estimated from text sizes, not reported by the provider.
    pub estimated: bool,
    /// Goal whose controller caused this call.
    #[serde(default)]
    pub goal_id: Option<String>,
    pub created_at_ms: i64,
}

/// Rough token count for text whose usage the provider did not report.
pub fn estimate_tokens(bytes: usize) -> i64 {
    bytes.div_ceil(4) as i64
}

/// Usage totals for one provider/model pair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotal {
    pub provider: String,
    pub model: String,
    pub calls: i64,
    pub prompt_tokens: i64,
    #[serde(default)]
    pub cached_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    /// Calls whose counts are estimates.
    pub estimated_calls: i64,
    /// Tokens contributed by estimated calls.
    pub estimated_tokens: i64,
}

const TOTALS_SQL: &str =
    "SELECT provider, model, COUNT(*), SUM(prompt_tokens), SUM(COALESCE(cached_tokens, 0)),
        SUM(completion_tokens), SUM(total_tokens), SUM(CASE WHEN estimated THEN 1 ELSE 0 END),
        SUM(CASE WHEN estimated THEN total_tokens ELSE 0 END)
     FROM model_usage";

fn read_total(row: &duckdb::Row<'_>) -> duckdb::Result<UsageTotal> {
    Ok(UsageTotal {
        provider: row.get(0)?,
        model: row.get(1)?,
        calls: row.get(2)?,
        prompt_tokens: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
        cached_tokens: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
        completion_tokens: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
        total_tokens: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
        estimated_calls: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
        estimated_tokens: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
    })
}

fn query_totals(conn: &duckdb::Connection, session_id: Option<&str>) -> Result<Vec<UsageTotal>> {
    let group = " GROUP BY provider, model ORDER BY provider, model";
    let totals = match session_id {
        Some(id) => {
            let mut stmt = conn.prepare(&format!("{TOTALS_SQL} WHERE session_id = ?{group}"))?;
            stmt.query_map([id], read_total)?
                .collect::<duckdb::Result<Vec<_>>>()?
        },
        None => {
            let mut stmt = conn.prepare(&format!("{TOTALS_SQL}{group}"))?;
            stmt.query_map([], read_total)?
                .collect::<duckdb::Result<Vec<_>>>()?
        },
    };
    Ok(totals)
}

impl Persistence {
    pub fn record_usage(&self, record: &UsageRecord) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO model_usage (session_id, run_id, provider, model, purpose,
                    prompt_tokens, cached_tokens, completion_tokens, total_tokens, estimated,
                    goal_id, created_at_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                duckdb::params![
                    record.session_id,
                    record.run_id,
                    record.provider,
                    record.model,
                    record.purpose,
                    record.prompt_tokens,
                    record.cached_tokens,
                    record.completion_tokens,
                    record.total_tokens,
                    record.estimated,
                    record
                        .goal_id
                        .clone()
                        .or_else(|| self.goal_tag().map(str::to_string)),
                    record.created_at_ms,
                ],
            )
            .context("recording model usage")?;
            Ok(())
        })
    }

    /// Totals grouped by provider and model, for one session or the whole project.
    pub fn usage_totals(&self, session_id: Option<&str>) -> Result<Vec<UsageTotal>> {
        self.with_conn(|conn| query_totals(conn, session_id))
    }

    /// Every usage record of a session, oldest first.
    pub fn list_usage(&self, session_id: &str) -> Result<Vec<UsageRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, run_id, provider, model, purpose, prompt_tokens,
                    COALESCE(cached_tokens, 0), completion_tokens, total_tokens, estimated,
                    goal_id, created_at_ms
                 FROM model_usage WHERE session_id = ? ORDER BY id",
            )?;
            let rows = stmt.query_map([session_id], |row| {
                Ok(UsageRecord {
                    session_id: row.get(0)?,
                    run_id: row.get(1)?,
                    provider: row.get(2)?,
                    model: row.get(3)?,
                    purpose: row.get(4)?,
                    prompt_tokens: row.get(5)?,
                    cached_tokens: row.get(6)?,
                    completion_tokens: row.get(7)?,
                    total_tokens: row.get(8)?,
                    estimated: row.get(9)?,
                    goal_id: row.get(10)?,
                    created_at_ms: row.get(11)?,
                })
            })?;
            rows.collect::<duckdb::Result<Vec<_>>>()
                .context("listing model usage")
        })
    }
}

impl UsageRecord {
    pub fn new(
        session_id: impl Into<String>,
        run_id: Option<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        purpose: UsagePurpose,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            run_id,
            provider: provider.into(),
            model: model.into(),
            purpose: purpose.as_str().to_string(),
            prompt_tokens: 0,
            cached_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            estimated: false,
            goal_id: None,
            created_at_ms: now_ms(),
        }
    }

    /// Attribute this call to a goal's shared budget ledger.
    pub fn for_goal(mut self, goal_id: impl Into<String>) -> Self {
        self.goal_id = Some(goal_id.into());
        self
    }

    pub fn with_tokens(mut self, prompt: i64, completion: i64, total: i64) -> Self {
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self.total_tokens = total;
        self
    }

    pub fn with_cached_tokens(mut self, cached: i64) -> Self {
        self.cached_tokens = cached;
        self
    }

    pub fn estimated_from(mut self, prompt_bytes: usize, completion_bytes: usize) -> Self {
        let prompt = estimate_tokens(prompt_bytes);
        let completion = estimate_tokens(completion_bytes);
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self.total_tokens = prompt + completion;
        self.estimated = true;
        self
    }
}

/// Read usage totals from another project's database without taking ownership.
///
/// Fails when another process holds the database or it predates usage records.
pub fn usage_totals_in_file(db_path: &Path) -> Result<Vec<UsageTotal>> {
    let config = duckdb::Config::default().access_mode(duckdb::AccessMode::ReadOnly)?;
    let conn = duckdb::Connection::open_with_flags(db_path, config)
        .with_context(|| format!("opening {} read-only", db_path.display()))?;
    query_totals(&conn, None)
}

/// Add `other` into `totals`, merging rows with the same provider and model.
pub fn merge_totals(totals: &mut Vec<UsageTotal>, other: Vec<UsageTotal>) {
    for row in other {
        match totals
            .iter_mut()
            .find(|t| t.provider == row.provider && t.model == row.model)
        {
            Some(t) => {
                t.calls += row.calls;
                t.prompt_tokens += row.prompt_tokens;
                t.cached_tokens += row.cached_tokens;
                t.completion_tokens += row.completion_tokens;
                t.total_tokens += row.total_tokens;
                t.estimated_calls += row.estimated_calls;
                t.estimated_tokens += row.estimated_tokens;
            },
            None => totals.push(row),
        }
    }
    totals.sort_by(|a, b| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_group_by_model_and_mark_estimates() {
        let p = Persistence::new(":memory:").unwrap();
        let base = |model: &str| UsageRecord::new("s1", None, "mock", model, UsagePurpose::Main);
        p.record_usage(&base("a").with_tokens(10, 5, 15)).unwrap();
        p.record_usage(&base("a").estimated_from(40, 8)).unwrap();
        p.record_usage(&base("b").with_tokens(1, 1, 2)).unwrap();
        p.record_usage(
            &UsageRecord::new("s2", None, "mock", "a", UsagePurpose::Code).with_tokens(3, 3, 6),
        )
        .unwrap();

        let session = p.usage_totals(Some("s1")).unwrap();
        assert_eq!(session.len(), 2);
        let a = &session[0];
        assert_eq!((a.model.as_str(), a.calls), ("a", 2));
        assert_eq!(a.total_tokens, 15 + 12);
        assert_eq!((a.estimated_calls, a.estimated_tokens), (1, 12));
        let project = p.usage_totals(None).unwrap();
        assert_eq!(project.iter().map(|t| t.calls).sum::<i64>(), 4);
        assert_eq!(p.list_usage("s1").unwrap().len(), 3);
    }

    #[test]
    fn usage_persists_across_reopen_and_reads_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.duckdb");
        {
            let p = Persistence::new(&path).unwrap();
            p.record_usage(
                &UsageRecord::new("s", Some("r".into()), "mock", "m", UsagePurpose::Streaming)
                    .with_tokens(20, 3, 23)
                    .with_cached_tokens(12),
            )
            .unwrap();
            p.checkpoint().unwrap();
        }
        let reopened = Persistence::new(&path).unwrap();
        let total = &reopened.usage_totals(Some("s")).unwrap()[0];
        assert_eq!(total.total_tokens, 23);
        assert_eq!(total.cached_tokens, 12);
        assert_eq!(reopened.list_usage("s").unwrap()[0].cached_tokens, 12);
        drop(reopened);
        let totals = usage_totals_in_file(&path).unwrap();
        assert_eq!(totals[0].calls, 1);
        assert_eq!(totals[0].cached_tokens, 12);
        let mut merged = totals.clone();
        merge_totals(&mut merged, totals);
        assert_eq!(merged[0].calls, 2);
        assert_eq!(merged[0].cached_tokens, 24);
    }
}
