//! Admission, idempotency, ownership, and scheduling.
//!
//! The table is the parent's authoritative in-memory view. It is mutated
//! only under the backend's lock, so admission and capacity reservation are
//! atomic with respect to concurrent submissions.

use std::collections::{HashMap, HashSet};
use thiserror::Error;

use crate::contract::*;
use crate::graph::{EdgeStatus, GraphError, edge_status};
use crate::state::{JobState, TransitionError};

/// Admission limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionConfig {
    /// Jobs that may be live (starting, running, cancelling) at once.
    pub max_active: usize,
    /// Additional jobs that may wait in the queue.
    pub max_queued: usize,
    /// Dependency edges per job.
    pub max_dependencies: usize,
    /// Nodes per graph submission.
    pub max_graph_nodes: usize,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            max_active: 4,
            max_queued: 32,
            max_dependencies: 16,
            max_graph_nodes: 32,
        }
    }
}

/// Errors returned to callers of the supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SupervisorError {
    /// No job with this id is visible to the caller.
    #[error("job {0} not found")]
    NotFound(JobId),
    /// The invocation key was reused with a different payload.
    #[error("invocation key '{0}' was already used for a different job submission")]
    IdempotencyConflict(String),
    /// A dependency edge is invalid.
    #[error("invalid dependency: {0}")]
    InvalidDependency(String),
    /// The graph submission is invalid.
    #[error("invalid job graph: {0}")]
    Graph(#[from] GraphError),
    /// The submission is malformed.
    #[error("invalid submission: {0}")]
    Invalid(String),
    /// Agents may only be spawned by the parent agent.
    #[error("only the parent agent can spawn agents (supervision is flat)")]
    FlatSupervision,
    /// The supervisor cannot accept work.
    #[error("job supervision unavailable: {0}")]
    Unavailable(String),
    /// The journal rejected a required entry; admission is closed.
    #[error("job journal unavailable: {0}")]
    Persistence(String),
    /// A state-machine violation.
    #[error(transparent)]
    Transition(#[from] TransitionError),
}

/// Outcome of an admission attempt.
#[derive(Debug, Clone)]
pub enum Admission {
    /// An identical submission with the same key already exists.
    Existing(JobRecord),
    /// Admitted as `Queued`.
    Admitted(JobRecord, JobEvent),
    /// Recorded as `Rejected`.
    Rejected(JobRecord, JobEvent),
}

/// A state change produced by scheduling.
#[derive(Debug, Clone)]
pub struct Scheduled {
    /// Event to journal.
    pub event: JobEvent,
    /// Whether the job must now be launched.
    pub launch: bool,
}

/// The parent's job table.
#[derive(Debug, Default)]
pub struct JobTable {
    config: AdmissionConfig,
    jobs: HashMap<JobId, JobRecord>,
    payloads: HashMap<JobId, JobPayload>,
    order: Vec<JobId>,
    keys: HashMap<(String, String), (String, JobId)>,
    children: HashMap<JobId, Vec<JobId>>,
}

impl JobTable {
    /// An empty table.
    pub fn new(config: AdmissionConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// Admission limits.
    pub fn config(&self) -> AdmissionConfig {
        self.config
    }

    /// Working root captured on an already-admitted keyed submission, if any.
    pub fn existing_working_root(&self, session_id: &str, key: &str) -> Option<&std::path::Path> {
        let (_, id) = self.keys.get(&(session_id.to_string(), key.to_string()))?;
        self.jobs.get(id)?.working_root.as_deref()
    }

    /// Returns the existing job for an identical keyed submission, fails on a
    /// conflicting reuse, or returns `None` for a fresh key.
    pub fn check_key(&self, sub: &JobSubmission) -> Result<Option<JobRecord>, SupervisorError> {
        let Some(key) = &sub.invocation_key else {
            return Ok(None);
        };
        let effective_root = sub
            .working_root
            .as_deref()
            .or_else(|| self.existing_working_root(&sub.owner.session_id, key));
        let digest = sub.payload_digest_with_root(effective_root);
        self.check_key_with(&sub.owner.session_id, key, &digest)
    }

    /// Like [`check_key`](Self::check_key) with an explicit digest (graph
    /// nodes are compared by their graph-local definition, not by the job
    /// ids their edges resolved to).
    pub fn check_key_with(
        &self,
        session_id: &str,
        key: &str,
        digest: &str,
    ) -> Result<Option<JobRecord>, SupervisorError> {
        match self.keys.get(&(session_id.to_string(), key.to_string())) {
            Some((stored, id)) if stored == digest => Ok(self.jobs.get(id).cloned()),
            Some(_) => Err(SupervisorError::IdempotencyConflict(key.to_string())),
            None => Ok(None),
        }
    }

    /// Validates ownership, flat supervision, and dependency edges.
    /// `pending` names jobs admitted earlier in the same graph submission.
    pub fn validate(
        &self,
        sub: &JobSubmission,
        pending: &HashSet<JobId>,
    ) -> Result<(), SupervisorError> {
        if sub.owner.session_id.trim().is_empty() {
            return Err(SupervisorError::Invalid("owner session is required".into()));
        }
        if let Some(parent) = &sub.owner.parent_job {
            if sub.payload.kind() == JobKind::Agent {
                return Err(SupervisorError::FlatSupervision);
            }
            let parent_record = self
                .jobs
                .get(parent)
                .filter(|r| r.owner.session_id == sub.owner.session_id)
                .ok_or_else(|| SupervisorError::NotFound(parent.clone()))?;
            if parent_record.kind != JobKind::Agent || parent_record.is_terminal() {
                return Err(SupervisorError::Invalid(
                    "commands may only be attached to a live agent job".into(),
                ));
            }
        }
        if sub.depends_on.len() > self.config.max_dependencies {
            return Err(SupervisorError::InvalidDependency(format!(
                "{} dependencies exceed the limit of {}",
                sub.depends_on.len(),
                self.config.max_dependencies
            )));
        }
        let mut seen = HashSet::new();
        for dep in &sub.depends_on {
            if !seen.insert(dep.job_id.clone()) {
                return Err(SupervisorError::InvalidDependency(format!(
                    "duplicate dependency on {}",
                    dep.job_id
                )));
            }
            if pending.contains(&dep.job_id) {
                continue;
            }
            let visible = self
                .jobs
                .get(&dep.job_id)
                .is_some_and(|r| r.owner.session_id == sub.owner.session_id);
            if !visible {
                return Err(SupervisorError::InvalidDependency(format!(
                    "job {} does not exist in this session",
                    dep.job_id
                )));
            }
        }
        match &sub.payload {
            JobPayload::Agent(task) => {
                if task.task.trim().is_empty() {
                    return Err(SupervisorError::Invalid("agent task is empty".into()));
                }
                if task.profile.trim().is_empty() {
                    return Err(SupervisorError::Invalid("agent profile is required".into()));
                }
            },
            JobPayload::Process(task) => {
                if task.program.trim().is_empty() {
                    return Err(SupervisorError::Invalid("program is empty".into()));
                }
            },
        }
        Ok(())
    }

    /// Nonterminal jobs (capacity in use).
    pub fn nonterminal_count(&self) -> usize {
        self.jobs.values().filter(|r| !r.is_terminal()).count()
    }

    /// Live jobs.
    pub fn active_count(&self) -> usize {
        self.jobs.values().filter(|r| r.state.is_active()).count()
    }

    /// Remaining admission capacity.
    pub fn free_capacity(&self) -> usize {
        (self.config.max_active + self.config.max_queued).saturating_sub(self.nonterminal_count())
    }

    /// Admits a validated submission. Callers must have called
    /// [`check_key`](Self::check_key) and [`validate`](Self::validate) under
    /// the same lock.
    pub fn admit(&mut self, sub: JobSubmission, now_ms: u64) -> Admission {
        let digest = sub.payload_digest();
        self.admit_with_digest(sub, digest, now_ms)
    }

    /// Admits with an explicit idempotency digest.
    pub fn admit_with_digest(
        &mut self,
        sub: JobSubmission,
        digest: String,
        now_ms: u64,
    ) -> Admission {
        if self.free_capacity() == 0 {
            let message = format!(
                "{} jobs are already admitted (limit {})",
                self.nonterminal_count(),
                self.config.max_active + self.config.max_queued
            );
            return self.reject_with_digest(
                sub,
                digest,
                ReasonCode::CapacityExceeded,
                Some(message),
                now_ms,
            );
        }
        let reason = if sub.depends_on.is_empty() {
            ReasonCode::Admitted
        } else {
            ReasonCode::WaitingOnDependencies
        };
        let (record, event) = self.insert(sub, digest, JobState::Queued, reason, None, now_ms);
        Admission::Admitted(record, event)
    }

    /// Records a submission as `Rejected`.
    pub fn reject(
        &mut self,
        sub: JobSubmission,
        reason: ReasonCode,
        message: Option<String>,
        now_ms: u64,
    ) -> Admission {
        let digest = sub.payload_digest();
        self.reject_with_digest(sub, digest, reason, message, now_ms)
    }

    fn reject_with_digest(
        &mut self,
        sub: JobSubmission,
        digest: String,
        reason: ReasonCode,
        message: Option<String>,
        now_ms: u64,
    ) -> Admission {
        let (mut record, event) =
            self.insert(sub, digest, JobState::Rejected, reason, message, now_ms);
        record.finished_at_ms = Some(now_ms);
        record.cleanup_complete = true;
        if let Some(stored) = self.jobs.get_mut(&record.id) {
            stored.finished_at_ms = Some(now_ms);
            stored.cleanup_complete = true;
        }
        Admission::Rejected(record, event)
    }

    fn insert(
        &mut self,
        sub: JobSubmission,
        digest: String,
        state: JobState,
        reason: ReasonCode,
        message: Option<String>,
        now_ms: u64,
    ) -> (JobRecord, JobEvent) {
        let id = JobId::generate();
        let record = JobRecord {
            id: id.clone(),
            owner: sub.owner.clone(),
            kind: sub.payload.kind(),
            label: sub.label.clone(),
            state,
            revision: 1,
            reason,
            message,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            started_at_ms: None,
            finished_at_ms: None,
            depends_on: sub.depends_on.clone(),
            required: sub.required,
            limits: sub.limits.clone(),
            activity: Activity::default(),
            usage: JobUsage::default(),
            exit: None,
            result: None,
            cleanup_complete: false,
            invocation_key: sub.invocation_key.clone(),
            working_root: sub.working_root.clone(),
            payload_digest: digest.clone(),
        };
        let event = JobEvent {
            job_id: id.clone(),
            seq: 1,
            at_ms: now_ms,
            kind: JobEventKind::Submitted {
                state,
                reason,
                payload: sub.payload.clone(),
            },
        };
        if let Some(key) = &sub.invocation_key {
            self.keys.insert(
                (sub.owner.session_id.clone(), key.clone()),
                (digest, id.clone()),
            );
        }
        if let Some(parent) = &sub.owner.parent_job {
            self.children
                .entry(parent.clone())
                .or_default()
                .push(id.clone());
        }
        self.payloads.insert(id.clone(), sub.payload);
        self.order.push(id.clone());
        self.jobs.insert(id, record.clone());
        (record, event)
    }

    /// Removes a job whose admission could not be journaled.
    pub fn rollback(&mut self, id: &JobId) {
        if let Some(record) = self.jobs.remove(id) {
            if let Some(key) = &record.invocation_key {
                self.keys
                    .remove(&(record.owner.session_id.clone(), key.clone()));
            }
            if let Some(parent) = &record.owner.parent_job {
                if let Some(list) = self.children.get_mut(parent) {
                    list.retain(|c| c != id);
                }
            }
        }
        self.payloads.remove(id);
        self.order.retain(|o| o != id);
    }

    /// Restores a record loaded from the journal (for example an interrupted
    /// job from a previous process). It keeps its key reservation.
    pub fn restore(&mut self, record: JobRecord) {
        if let Some(key) = &record.invocation_key {
            self.keys.insert(
                (record.owner.session_id.clone(), key.clone()),
                (record.payload_digest.clone(), record.id.clone()),
            );
        }
        self.order.push(record.id.clone());
        self.jobs.insert(record.id.clone(), record);
    }

    /// The record, if visible to `session_id`. Other sessions' jobs are
    /// reported as not found so their existence is not disclosed.
    pub fn get(&self, session_id: &str, id: &JobId) -> Result<&JobRecord, SupervisorError> {
        self.jobs
            .get(id)
            .filter(|r| r.owner.session_id == session_id)
            .ok_or_else(|| SupervisorError::NotFound(id.clone()))
    }

    /// The record regardless of owner (supervisor-internal).
    pub fn get_internal(&self, id: &JobId) -> Option<&JobRecord> {
        self.jobs.get(id)
    }

    /// Mutable record (supervisor-internal).
    pub fn get_internal_mut(&mut self, id: &JobId) -> Option<&mut JobRecord> {
        self.jobs.get_mut(id)
    }

    /// The submitted payload (supervisor-internal).
    pub fn payload(&self, id: &JobId) -> Option<&JobPayload> {
        self.payloads.get(id)
    }

    /// Jobs owned by `session_id`, in creation order.
    pub fn list(&self, session_id: &str) -> Vec<JobRecord> {
        self.order
            .iter()
            .filter_map(|id| self.jobs.get(id))
            .filter(|r| r.owner.session_id == session_id)
            .cloned()
            .collect()
    }

    /// Every record (supervisor-internal).
    pub fn all(&self) -> impl Iterator<Item = &JobRecord> {
        self.order.iter().filter_map(|id| self.jobs.get(id))
    }

    /// Commands started on behalf of an agent job.
    pub fn children_of(&self, id: &JobId) -> Vec<JobId> {
        self.children.get(id).cloned().unwrap_or_default()
    }

    /// Applies a transition.
    pub fn transition(
        &mut self,
        id: &JobId,
        to: JobState,
        reason: ReasonCode,
        message: Option<String>,
        now_ms: u64,
    ) -> Result<JobEvent, SupervisorError> {
        let record = self
            .jobs
            .get_mut(id)
            .ok_or_else(|| SupervisorError::NotFound(id.clone()))?;
        Ok(record.transition(to, reason, message, now_ms)?)
    }

    /// Records a non-lifecycle event.
    pub fn annotate(
        &mut self,
        id: &JobId,
        kind: JobEventKind,
        now_ms: u64,
    ) -> Result<JobEvent, SupervisorError> {
        let record = self
            .jobs
            .get_mut(id)
            .ok_or_else(|| SupervisorError::NotFound(id.clone()))?;
        Ok(record.annotate(kind, now_ms)?)
    }

    fn dependency_status(&self, record: &JobRecord) -> (bool, Option<(JobId, JobState)>) {
        let mut blocked = false;
        for dep in &record.depends_on {
            let Some(dep_record) = self.jobs.get(&dep.job_id) else {
                return (blocked, Some((dep.job_id.clone(), JobState::Interrupted)));
            };
            match edge_status(dep.condition, dep_record) {
                EdgeStatus::Satisfied => {},
                EdgeStatus::Pending => blocked = true,
                EdgeStatus::Unsatisfiable => {
                    return (blocked, Some((dep.job_id.clone(), dep_record.state)));
                },
            }
        }
        (blocked, None)
    }

    fn skip_dependent(
        &mut self,
        id: &JobId,
        (dep_id, dep_state): (JobId, JobState),
        now_ms: u64,
    ) -> Option<JobEvent> {
        let message = format!("dependency {dep_id} ended {dep_state}");
        let event = self
            .transition(
                id,
                JobState::Skipped,
                ReasonCode::DependencyFailed,
                Some(message),
                now_ms,
            )
            .ok()?;
        if let Some(r) = self.jobs.get_mut(id) {
            r.cleanup_complete = true;
        }
        Some(event)
    }

    /// Advances the dependency network: skips queued jobs whose dependencies
    /// can no longer be satisfied (cascading), and moves ready jobs to
    /// `Starting` while live capacity remains.
    pub fn schedule(&mut self, now_ms: u64) -> Vec<Scheduled> {
        let mut out = Vec::new();
        loop {
            let mut skipped_any = false;
            let queued: Vec<JobId> = self
                .order
                .iter()
                .filter(|id| {
                    self.jobs
                        .get(*id)
                        .is_some_and(|r| r.state == JobState::Queued)
                })
                .cloned()
                .collect();
            for id in queued {
                let Some(record) = self.jobs.get(&id) else {
                    continue;
                };
                let (blocked, failed) = self.dependency_status(record);
                if let Some(dependency) = failed {
                    let event = self.skip_dependent(&id, dependency, now_ms);
                    skipped_any |= event.is_some();
                    out.extend(event.map(|event| Scheduled {
                        event,
                        launch: false,
                    }));
                    continue;
                }
                if blocked || self.active_count() >= self.config.max_active {
                    continue;
                }
                if let Ok(event) =
                    self.transition(&id, JobState::Starting, ReasonCode::Launching, None, now_ms)
                {
                    out.push(Scheduled {
                        event,
                        launch: true,
                    });
                }
            }
            if !skipped_any {
                break;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(session: &str) -> Owner {
        Owner {
            session_id: session.into(),
            run_id: Some("run".into()),
            parent_job: None,
        }
    }

    fn proc_sub(session: &str, program: &str) -> JobSubmission {
        JobSubmission::new(
            owner(session),
            JobPayload::Process(ProcessTask {
                program: program.into(),
                args: vec![],
                shell: false,
                cwd: None,
                env: Default::default(),
            }),
        )
    }

    fn agent_sub(session: &str) -> JobSubmission {
        JobSubmission::new(
            owner(session),
            JobPayload::Agent(AgentTask {
                profile: "coder".into(),
                task: "do it".into(),
                context: vec![],
                inputs: vec![],
                tools: vec![],
                allow_shell: false,
            }),
        )
    }

    fn admit(table: &mut JobTable, sub: JobSubmission) -> JobRecord {
        table.validate(&sub, &HashSet::new()).unwrap();
        assert!(table.check_key(&sub).unwrap().is_none());
        match table.admit(sub, 1) {
            Admission::Admitted(r, _) => r,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn test_idempotent_resubmission_returns_same_job() {
        let mut t = JobTable::new(AdmissionConfig::default());
        let mut sub = proc_sub("s1", "true");
        sub.invocation_key = Some("run:call-1".into());
        let first = admit(&mut t, sub.clone());
        let again = t.check_key(&sub).unwrap().unwrap();
        assert_eq!(again.id, first.id);

        let mut changed = sub.clone();
        changed.payload = proc_sub("s1", "false").payload;
        assert_eq!(
            t.check_key(&changed),
            Err(SupervisorError::IdempotencyConflict("run:call-1".into()))
        );
        // The same key in another session is independent.
        let mut other = sub;
        other.owner.session_id = "s2".into();
        assert!(t.check_key(&other).unwrap().is_none());
    }

    #[test]
    fn test_idempotent_resubmission_checks_working_root() {
        let mut t = JobTable::new(AdmissionConfig::default());
        let mut sub = proc_sub("s1", "true");
        sub.invocation_key = Some("run:root-check".into());
        sub.working_root = Some("/workspace/sub-a".into());
        let first = admit(&mut t, sub.clone());

        // Identical explicit root replays cleanly.
        assert_eq!(t.check_key(&sub).unwrap().unwrap().id, first.id);

        // Retry omitting working_root retains the original captured root.
        let mut omitted_root = sub.clone();
        omitted_root.working_root = None;
        assert_eq!(t.check_key(&omitted_root).unwrap().unwrap().id, first.id);

        // Conflicting explicit working_root fails with IdempotencyConflict.
        let mut other_root = sub;
        other_root.working_root = Some("/workspace/sub-b".into());
        assert_eq!(
            t.check_key(&other_root),
            Err(SupervisorError::IdempotencyConflict(
                "run:root-check".into()
            ))
        );
    }

    #[test]
    fn test_ownership_is_enforced_on_lookup() {
        let mut t = JobTable::new(AdmissionConfig::default());
        let r = admit(&mut t, proc_sub("s1", "true"));
        assert!(t.get("s1", &r.id).is_ok());
        assert_eq!(
            t.get("s2", &r.id),
            Err(SupervisorError::NotFound(r.id.clone()))
        );
        assert!(t.list("s2").is_empty());
    }

    #[test]
    fn test_capacity_limits_reject_with_record() {
        let mut t = JobTable::new(AdmissionConfig {
            max_active: 1,
            max_queued: 1,
            ..AdmissionConfig::default()
        });
        admit(&mut t, proc_sub("s", "a"));
        admit(&mut t, proc_sub("s", "b"));
        match t.admit(proc_sub("s", "c"), 2) {
            Admission::Rejected(r, _) => {
                assert_eq!(r.state, JobState::Rejected);
                assert_eq!(r.reason, ReasonCode::CapacityExceeded);
            },
            other => panic!("unexpected {other:?}"),
        }
        // Only one may be live at once.
        let launched: Vec<_> = t.schedule(3).into_iter().filter(|s| s.launch).collect();
        assert_eq!(launched.len(), 1);
    }

    #[test]
    fn test_dependencies_must_exist_in_same_session() {
        let mut t = JobTable::new(AdmissionConfig::default());
        let a = admit(&mut t, proc_sub("s1", "a"));
        let mut b = proc_sub("s2", "b");
        b.depends_on = vec![Dependency::succeeded(a.id.clone())];
        assert!(matches!(
            t.validate(&b, &HashSet::new()),
            Err(SupervisorError::InvalidDependency(_))
        ));
        let mut dup = proc_sub("s1", "b");
        dup.depends_on = vec![
            Dependency::succeeded(a.id.clone()),
            Dependency::succeeded(a.id.clone()),
        ];
        assert!(t.validate(&dup, &HashSet::new()).is_err());
    }

    #[test]
    fn test_flat_supervision_rejects_agent_with_parent_job() {
        let mut t = JobTable::new(AdmissionConfig::default());
        let parent = admit(&mut t, agent_sub("s"));
        let mut child_agent = agent_sub("s");
        child_agent.owner.parent_job = Some(parent.id.clone());
        assert_eq!(
            t.validate(&child_agent, &HashSet::new()),
            Err(SupervisorError::FlatSupervision)
        );
        let mut command = proc_sub("s", "ls");
        command.owner.parent_job = Some(parent.id.clone());
        assert!(t.validate(&command, &HashSet::new()).is_ok());
    }

    #[test]
    fn test_dependency_network_launches_in_order_and_skips_on_failure() {
        let mut t = JobTable::new(AdmissionConfig::default());
        let a = admit(&mut t, proc_sub("s", "a"));
        let mut b = proc_sub("s", "b");
        b.depends_on = vec![Dependency::succeeded(a.id.clone())];
        let b = admit(&mut t, b);
        let mut c = proc_sub("s", "c");
        c.depends_on = vec![Dependency::succeeded(b.id.clone())];
        let c = admit(&mut t, c);
        let mut d = proc_sub("s", "d");
        d.depends_on = vec![Dependency {
            job_id: a.id.clone(),
            condition: DependencyCondition::Completed,
        }];
        let d = admit(&mut t, d);

        let first: Vec<JobId> = t
            .schedule(2)
            .into_iter()
            .filter(|s| s.launch)
            .map(|s| s.event.job_id)
            .collect();
        assert_eq!(first, vec![a.id.clone()]);

        t.transition(&a.id, JobState::Running, ReasonCode::Started, None, 3)
            .unwrap();
        t.transition(&a.id, JobState::Failed, ReasonCode::NonZeroExit, None, 4)
            .unwrap();
        let next = t.schedule(5);
        // b is skipped, which cascades to c; d only needed completion.
        let skipped: Vec<JobId> = next
            .iter()
            .filter(|s| !s.launch)
            .map(|s| s.event.job_id.clone())
            .collect();
        assert_eq!(skipped, vec![b.id.clone(), c.id.clone()]);
        let launched: Vec<JobId> = next
            .iter()
            .filter(|s| s.launch)
            .map(|s| s.event.job_id.clone())
            .collect();
        assert_eq!(launched, vec![d.id.clone()]);
        assert_eq!(
            t.get("s", &c.id).unwrap().reason,
            ReasonCode::DependencyFailed
        );
    }

    #[test]
    fn test_rollback_releases_key_and_capacity() {
        let mut t = JobTable::new(AdmissionConfig {
            max_active: 1,
            max_queued: 0,
            ..AdmissionConfig::default()
        });
        let mut sub = proc_sub("s", "a");
        sub.invocation_key = Some("k".into());
        let r = admit(&mut t, sub.clone());
        t.rollback(&r.id);
        assert_eq!(t.free_capacity(), 1);
        assert!(t.check_key(&sub).unwrap().is_none());
    }
}
