//! Parent-owned durable job journal. Workers never open this database.
use super::Persistence;
use spec_ai_supervisor::{JobEvent, JobId, JobJournal, JobRecord, JournalError};

fn error(e: impl std::fmt::Display) -> JournalError {
    JournalError(e.to_string())
}

fn snapshot(conn: &duckdb::Connection, record: &JobRecord) -> Result<(), JournalError> {
    let json = serde_json::to_string(record).map_err(error)?;
    conn.execute(
        "INSERT INTO supervised_jobs VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (job_id) DO UPDATE SET
         terminal = excluded.terminal, revision = excluded.revision, snapshot = excluded.snapshot
         WHERE supervised_jobs.revision <= excluded.revision",
        duckdb::params![
            record.id.to_string(),
            record.owner.session_id,
            record.is_terminal(),
            record.revision,
            json
        ],
    )
    .map_err(error)?;
    Ok(())
}

impl JobJournal for Persistence {
    fn record(&self, record: &JobRecord, event: &JobEvent) -> Result<(), JournalError> {
        self.record_batch(&[(record.clone(), event.clone())])
    }

    fn record_batch(&self, entries: &[(JobRecord, JobEvent)]) -> Result<(), JournalError> {
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(error)?;
            for (record, event) in entries {
                snapshot(&tx, record)?;
                let json = serde_json::to_string(event).map_err(error)?;
                tx.execute(
                    "INSERT INTO supervised_job_events VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
                    duckdb::params![event.job_id.to_string(), event.seq, json],
                )
                .map_err(error)?;
            }
            tx.commit().map_err(error)
        })
    }

    fn snapshot(&self, record: &JobRecord) -> Result<(), JournalError> {
        self.with_conn(|conn| snapshot(conn, record))
    }

    fn load_nonterminal(&self) -> Result<Vec<JobRecord>, JournalError> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT snapshot FROM supervised_jobs WHERE NOT terminal ORDER BY job_id")
                .map_err(error)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(error)?;
            rows.map(|r| serde_json::from_str(&r.map_err(error)?).map_err(error))
                .collect()
        })
    }

    fn load_session(&self, session_id: &str) -> Result<Vec<JobRecord>, JournalError> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT snapshot FROM supervised_jobs WHERE session_id = ? ORDER BY job_id",
                )
                .map_err(error)?;
            let rows = stmt
                .query_map([session_id], |row| row.get::<_, String>(0))
                .map_err(error)?;
            rows.map(|r| serde_json::from_str(&r.map_err(error)?).map_err(error))
                .collect()
        })
    }

    fn events(&self, job_id: &JobId, after_seq: u64) -> Result<Vec<JobEvent>, JournalError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT event FROM supervised_job_events WHERE job_id = ? AND seq > ? ORDER BY seq").map_err(error)?;
            let rows = stmt.query_map(duckdb::params![job_id.to_string(), after_seq], |row| row.get::<_, String>(0)).map_err(error)?;
            rows.map(|r| serde_json::from_str(&r.map_err(error)?).map_err(error)).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spec_ai_supervisor::table::{Admission, JobTable};
    use spec_ai_supervisor::{JobPayload, JobSubmission, Owner, ProcessTask};

    #[test]
    fn journal_persists_snapshots_and_idempotent_events() {
        let p = Persistence::new(":memory:").unwrap();
        let mut table = JobTable::default();
        let sub = JobSubmission::new(
            Owner {
                session_id: "s".into(),
                run_id: None,
                parent_job: None,
            },
            JobPayload::Process(ProcessTask {
                program: "true".into(),
                args: vec![],
                shell: false,
                cwd: None,
                env: Default::default(),
            }),
        );
        let Admission::Admitted(record, event) = table.admit(sub, 1) else {
            panic!("not admitted")
        };
        p.record(&record, &event).unwrap();
        p.record(&record, &event).unwrap();
        assert_eq!(p.events(&record.id, 0).unwrap(), vec![event]);
        assert_eq!(p.load_nonterminal().unwrap(), vec![record.clone()]);
        assert_eq!(p.load_session("s").unwrap(), vec![record]);
        assert!(p.load_session("other").unwrap().is_empty());
    }
}
