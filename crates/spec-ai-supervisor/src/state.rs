//! Job lifecycle state machine.
//!
//! ```text
//! [*] -> Queued -> Starting -> Running -> Succeeded
//!                  Starting -> Failed     Running -> Failed
//! Queued|Starting|Running -> Cancelling -> Cancelled | TimedOut
//! [*] -> Rejected                 (admission failure)
//! Queued -> Skipped               (a dependency was not satisfied)
//! any nonterminal -> Interrupted  (supervision lost / stale after restart)
//! ```
//!
//! Terminal states are immutable. Approval waiting is activity metadata, not
//! a state.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::contract::{JobEvent, JobEventKind, JobRecord, ReasonCode};

/// Lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Admitted; waiting for dependencies or capacity.
    Queued,
    /// Launch requested; the process or worker handshake is pending.
    Starting,
    /// Running.
    Running,
    /// Finished successfully.
    Succeeded,
    /// Finished unsuccessfully.
    Failed,
    /// Cleanup in progress after a cancel or deadline.
    Cancelling,
    /// Cancelled and cleaned up.
    Cancelled,
    /// Stopped because its wall-clock limit was reached.
    TimedOut,
    /// Refused at admission.
    Rejected,
    /// Supervision was lost or a previous process left it nonterminal.
    Interrupted,
    /// Never launched because a dependency was not satisfied.
    Skipped,
}

impl JobState {
    /// Whether the state is terminal.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            JobState::Succeeded
                | JobState::Failed
                | JobState::Cancelled
                | JobState::TimedOut
                | JobState::Rejected
                | JobState::Interrupted
                | JobState::Skipped
        )
    }

    /// Whether the job holds (or is about to hold) live processes.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            JobState::Starting | JobState::Running | JobState::Cancelling
        )
    }

    /// Whether `self -> to` is a legal transition.
    pub fn can_transition_to(&self, to: JobState) -> bool {
        use JobState::*;
        match (self, to) {
            (Queued, Starting | Cancelling | Skipped | Interrupted) => true,
            (Starting, Running | Failed | Cancelling | Interrupted) => true,
            (Running, Succeeded | Failed | Cancelling | Interrupted) => true,
            (Cancelling, Cancelled | TimedOut | Interrupted) => true,
            _ => false,
        }
    }

    /// Stable label.
    pub fn as_str(&self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Starting => "starting",
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Cancelling => "cancelling",
            JobState::Cancelled => "cancelled",
            JobState::TimedOut => "timed_out",
            JobState::Rejected => "rejected",
            JobState::Interrupted => "interrupted",
            JobState::Skipped => "skipped",
        }
    }
}

impl std::fmt::Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An illegal transition or a mutation of a terminal record.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransitionError {
    /// The record is terminal and immutable.
    #[error("job is already terminal ({0})")]
    Terminal(JobState),
    /// The transition is not part of the state machine.
    #[error("illegal transition {from} -> {to}")]
    Illegal {
        /// Current state.
        from: JobState,
        /// Requested state.
        to: JobState,
    },
}

impl JobRecord {
    /// Applies a lifecycle transition and returns the event to journal.
    pub fn transition(
        &mut self,
        to: JobState,
        reason: ReasonCode,
        message: Option<String>,
        now_ms: u64,
    ) -> Result<JobEvent, TransitionError> {
        if self.state.is_terminal() {
            return Err(TransitionError::Terminal(self.state));
        }
        if !self.state.can_transition_to(to) {
            return Err(TransitionError::Illegal {
                from: self.state,
                to,
            });
        }
        let from = self.state;
        self.state = to;
        self.reason = reason;
        self.message = message.clone();
        if to == JobState::Starting && self.started_at_ms.is_none() {
            self.started_at_ms = Some(now_ms);
        }
        if to.is_terminal() {
            self.finished_at_ms = Some(now_ms);
        }
        Ok(self.bump(
            JobEventKind::StateChanged {
                from,
                to,
                reason,
                message,
            },
            now_ms,
        ))
    }

    /// Records a non-lifecycle event. Terminal records accept nothing.
    pub fn annotate(
        &mut self,
        kind: JobEventKind,
        now_ms: u64,
    ) -> Result<JobEvent, TransitionError> {
        if self.state.is_terminal() {
            return Err(TransitionError::Terminal(self.state));
        }
        if let JobEventKind::ResultRecorded { result } = &kind {
            self.result = Some(result.clone());
        }
        Ok(self.bump(kind, now_ms))
    }

    fn bump(&mut self, kind: JobEventKind, now_ms: u64) -> JobEvent {
        self.revision += 1;
        self.updated_at_ms = now_ms;
        JobEvent {
            job_id: self.id.clone(),
            seq: self.revision,
            at_ms: now_ms,
            kind,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::*;

    pub(crate) fn record(state: JobState) -> JobRecord {
        JobRecord {
            id: JobId::new("job_test"),
            owner: Owner {
                session_id: "s".into(),
                run_id: None,
                parent_job: None,
            },
            kind: JobKind::Process,
            label: None,
            state,
            revision: 1,
            reason: ReasonCode::Admitted,
            message: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            depends_on: vec![],
            required: true,
            limits: JobLimits::default(),
            activity: Activity::default(),
            usage: JobUsage::default(),
            exit: None,
            result: None,
            cleanup_complete: false,
            invocation_key: None,
            working_root: None,
            payload_digest: String::new(),
        }
    }

    #[test]
    fn test_happy_path_bumps_revision_monotonically() {
        let mut r = record(JobState::Queued);
        let a = r
            .transition(JobState::Starting, ReasonCode::Launching, None, 1)
            .unwrap();
        let b = r
            .transition(JobState::Running, ReasonCode::Started, None, 2)
            .unwrap();
        let c = r
            .transition(JobState::Succeeded, ReasonCode::Completed, None, 3)
            .unwrap();
        assert_eq!((a.seq, b.seq, c.seq), (2, 3, 4));
        assert_eq!(r.revision, 4);
        assert_eq!(r.started_at_ms, Some(1));
        assert_eq!(r.finished_at_ms, Some(3));
    }

    #[test]
    fn test_terminal_states_are_immutable() {
        for state in [
            JobState::Succeeded,
            JobState::Failed,
            JobState::Cancelled,
            JobState::TimedOut,
            JobState::Rejected,
            JobState::Interrupted,
            JobState::Skipped,
        ] {
            let mut r = record(state);
            for to in [JobState::Running, JobState::Cancelling, JobState::Cancelled] {
                assert_eq!(
                    r.transition(to, ReasonCode::CancelRequested, None, 9),
                    Err(TransitionError::Terminal(state))
                );
            }
            assert!(
                r.annotate(
                    JobEventKind::Transcript {
                        entry: serde_json::json!({})
                    },
                    9
                )
                .is_err()
            );
            assert_eq!(r.revision, 1);
        }
    }

    #[test]
    fn test_illegal_transitions_are_rejected() {
        let mut r = record(JobState::Queued);
        assert!(matches!(
            r.transition(JobState::Succeeded, ReasonCode::Completed, None, 1),
            Err(TransitionError::Illegal { .. })
        ));
        let mut r = record(JobState::Running);
        assert!(matches!(
            r.transition(JobState::Skipped, ReasonCode::DependencyFailed, None, 1),
            Err(TransitionError::Illegal { .. })
        ));
        let mut r = record(JobState::Cancelling);
        assert!(matches!(
            r.transition(JobState::Succeeded, ReasonCode::Completed, None, 1),
            Err(TransitionError::Illegal { .. })
        ));
    }

    #[test]
    fn test_completion_after_cancelling_cannot_succeed() {
        // Guardian ordering: once Cancelling, only cancellation outcomes remain.
        let mut r = record(JobState::Running);
        r.transition(JobState::Cancelling, ReasonCode::CancelRequested, None, 1)
            .unwrap();
        assert!(
            r.transition(JobState::Succeeded, ReasonCode::Completed, None, 2)
                .is_err()
        );
        r.transition(JobState::Cancelled, ReasonCode::CancelRequested, None, 3)
            .unwrap();
        assert_eq!(r.state, JobState::Cancelled);
    }
}
