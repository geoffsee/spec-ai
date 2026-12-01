//! Persistence port for job records and sequenced events.
//!
//! The parent implements this against its own database. The supervisor
//! never launches work whose admission or `Starting` entry was not
//! acknowledged by [`JobJournal::record`].

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;

use crate::contract::{JobEvent, JobId, JobRecord};

/// A journal write or read failed.
#[derive(Debug, Clone, Error)]
#[error("{0}")]
pub struct JournalError(pub String);

/// Durable store for job snapshots and their event log.
pub trait JobJournal: Send + Sync {
    /// Atomically stores `record` as the latest snapshot and appends
    /// `event`. Appending an event whose `(job_id, seq)` already exists is
    /// a no-op, so replays are idempotent.
    fn record(&self, record: &JobRecord, event: &JobEvent) -> Result<(), JournalError>;

    /// Commits an entire graph's admissions atomically, or stores none.
    fn record_batch(&self, entries: &[(JobRecord, JobEvent)]) -> Result<(), JournalError>;

    /// Stores a snapshot without an event (activity and usage refreshes).
    fn snapshot(&self, record: &JobRecord) -> Result<(), JournalError>;

    /// All records that are not terminal, from any session.
    fn load_nonterminal(&self) -> Result<Vec<JobRecord>, JournalError>;

    /// Records owned by `session_id`.
    fn load_session(&self, session_id: &str) -> Result<Vec<JobRecord>, JournalError>;

    /// Events for `job_id` with `seq > after_seq`, in order.
    fn events(&self, job_id: &JobId, after_seq: u64) -> Result<Vec<JobEvent>, JournalError>;
}

/// In-memory journal for tests and journal-less embedding. Can be switched
/// into a failing mode to exercise fail-closed behaviour.
#[derive(Debug, Default)]
pub struct MemoryJournal {
    records: Mutex<BTreeMap<JobId, JobRecord>>,
    events: Mutex<BTreeMap<(JobId, u64), JobEvent>>,
    failing: AtomicBool,
}

impl MemoryJournal {
    /// An empty journal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes every subsequent write fail (or succeed again).
    pub fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    /// Number of stored events.
    pub fn event_count(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    fn check(&self) -> Result<(), JournalError> {
        if self.failing.load(Ordering::SeqCst) {
            Err(JournalError("journal unavailable".into()))
        } else {
            Ok(())
        }
    }
}

impl JobJournal for MemoryJournal {
    fn record_batch(&self, entries: &[(JobRecord, JobEvent)]) -> Result<(), JournalError> {
        self.check()?;
        let mut events = self.events.lock().unwrap();
        let mut records = self.records.lock().unwrap();
        for (record, event) in entries {
            events
                .entry((event.job_id.clone(), event.seq))
                .or_insert_with(|| event.clone());
            records.insert(record.id.clone(), record.clone());
        }
        Ok(())
    }
    fn record(&self, record: &JobRecord, event: &JobEvent) -> Result<(), JournalError> {
        self.check()?;
        self.events
            .lock()
            .unwrap()
            .entry((event.job_id.clone(), event.seq))
            .or_insert_with(|| event.clone());
        self.records
            .lock()
            .unwrap()
            .insert(record.id.clone(), record.clone());
        Ok(())
    }

    fn snapshot(&self, record: &JobRecord) -> Result<(), JournalError> {
        self.check()?;
        self.records
            .lock()
            .unwrap()
            .insert(record.id.clone(), record.clone());
        Ok(())
    }

    fn load_nonterminal(&self) -> Result<Vec<JobRecord>, JournalError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .values()
            .filter(|r| !r.is_terminal())
            .cloned()
            .collect())
    }

    fn load_session(&self, session_id: &str) -> Result<Vec<JobRecord>, JournalError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.owner.session_id == session_id)
            .cloned()
            .collect())
    }

    fn events(&self, job_id: &JobId, after_seq: u64) -> Result<Vec<JobEvent>, JournalError> {
        Ok(self
            .events
            .lock()
            .unwrap()
            .range((job_id.clone(), after_seq + 1)..=(job_id.clone(), u64::MAX))
            .map(|(_, e)| e.clone())
            .collect())
    }
}
