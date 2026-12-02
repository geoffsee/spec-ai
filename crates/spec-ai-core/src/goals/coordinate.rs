//! Coordinated goals: a validated task graph, bounded parallel execution and
//! serial merges.
//!
//! The model proposes tasks as JSON; this module turns that into a directed
//! acyclic graph (cycles are rejected, not repaired), runs independent tasks
//! through a dispatcher with bounded concurrency and one shared token ledger,
//! and merges each task's staged changes one at a time. A merge only lands when
//! the file on disk still matches the baseline the task started from; otherwise
//! it is reported as a conflict and nothing is overwritten.

use super::ledger::GoalLedger;
use crate::files::{FileScope, FileService, WriteRequest, content_hash};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

/// One planned task of a coordinated goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: String,
    /// Configured agent that should run the task.
    #[serde(default)]
    pub agent: Option<String>,
    pub instruction: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Command the verification step runs for this task.
    #[serde(default)]
    pub validate: Option<String>,
}

/// A validated task dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskGraph {
    pub tasks: Vec<TaskSpec>,
}

impl TaskGraph {
    /// Validate model-produced tasks: ids are unique and non-empty, every
    /// dependency names a known task, and the graph has no cycles.
    pub fn new(tasks: Vec<TaskSpec>) -> Result<Self> {
        if tasks.is_empty() {
            bail!("the task plan contains no tasks");
        }
        let mut seen = HashSet::new();
        for task in &tasks {
            if task.id.trim().is_empty() {
                bail!("a task has an empty id");
            }
            if task.instruction.trim().is_empty() {
                bail!("task {:?} has no instruction", task.id);
            }
            if !seen.insert(task.id.as_str()) {
                bail!("task id {:?} is used more than once", task.id);
            }
        }
        for task in &tasks {
            for dep in &task.depends_on {
                if dep == &task.id {
                    bail!("task {:?} depends on itself", task.id);
                }
                if !seen.contains(dep.as_str()) {
                    bail!("task {:?} depends on unknown task {dep:?}", task.id);
                }
            }
        }
        let graph = Self { tasks };
        graph.waves()?;
        Ok(graph)
    }

    /// Parse a model response that should contain a task plan as JSON.
    pub fn parse(text: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Plan {
            #[serde(alias = "plan")]
            tasks: Vec<TaskSpec>,
        }
        let json = extract_json(text).context("the task plan is not JSON")?;
        let plan: Plan = serde_json::from_str(&json)
            .with_context(|| format!("the task plan is not a valid plan object: {json}"))?;
        Self::new(plan.tasks)
    }

    pub fn get(&self, id: &str) -> Option<&TaskSpec> {
        self.tasks.iter().find(|task| task.id == id)
    }

    /// Tasks grouped into dependency levels; tasks in the same level are
    /// independent of each other. Fails when the graph contains a cycle.
    pub fn waves(&self) -> Result<Vec<Vec<String>>> {
        let mut indegree: BTreeMap<&str, usize> = self
            .tasks
            .iter()
            .map(|task| (task.id.as_str(), task.depends_on.len()))
            .collect();
        let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
        for task in &self.tasks {
            for dep in &task.depends_on {
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(task.id.as_str());
            }
        }
        let mut waves = Vec::new();
        let mut ready: Vec<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut settled = 0usize;
        while !ready.is_empty() {
            ready.sort_unstable();
            let mut next = Vec::new();
            for id in &ready {
                settled += 1;
                indegree.remove(id);
                release_dependents(&mut indegree, dependents.get(id), &mut next);
            }
            waves.push(ready.iter().map(|id| id.to_string()).collect());
            ready = next;
        }
        if settled != self.tasks.len() {
            let mut stuck: Vec<&str> = indegree.keys().copied().collect();
            stuck.sort_unstable();
            bail!(
                "the task plan has a dependency cycle involving: {}",
                stuck.join(", ")
            );
        }
        Ok(waves)
    }

    /// Every task that transitively depends on `id`.
    pub fn dependents_of(&self, id: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut queue = VecDeque::from([id.to_string()]);
        let mut seen: HashSet<String> = HashSet::from([id.to_string()]);
        while let Some(current) = queue.pop_front() {
            for task in &self.tasks {
                if task.depends_on.iter().any(|dep| dep == &current) && seen.insert(task.id.clone())
                {
                    found.push(task.id.clone());
                    queue.push_back(task.id.clone());
                }
            }
        }
        found
    }
}

/// The first balanced JSON object inside a model response.
pub fn extract_json(text: &str) -> Option<String> {
    let start = text.find('{')?;
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in bytes.iter().enumerate().skip(start) {
        match byte {
            b'"' if !escaped => in_string = !in_string,
            b'\\' if in_string => {
                escaped = !escaped;
                continue;
            },
            b'{' if !in_string => depth += 1,
            b'}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(text[start..=offset].to_string());
                }
            },
            _ => {},
        }
        escaped = false;
    }
    None
}

/// A file change a task produced in its own workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedChange {
    /// Path relative to the project root.
    pub path: String,
    /// Hash of the content the task started from; `None` for a new file.
    pub baseline_hash: Option<String>,
    /// New content; `None` means the task deleted the file.
    pub content: Option<Vec<u8>>,
}

/// What a dispatched task reported back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOutcome {
    pub success: bool,
    pub summary: String,
    /// Tokens the task consumed, as reported or estimated.
    pub tokens: u64,
    pub estimated: bool,
    pub changes: Vec<StagedChange>,
}

/// Runs one task, typically as a supervised job with its own workspace.
#[async_trait]
pub trait TaskRunner: Send + Sync {
    /// `allowance` is the share of the goal budget reserved for this task.
    async fn run(&self, task: &TaskSpec, allowance: u64) -> Result<TaskOutcome>;
}

/// Outcome of merging one staged change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeResult {
    Applied(PathBuf),
    /// The file changed since the task read it; nothing was written.
    Conflict {
        path: String,
        reason: String,
    },
}

/// Lands staged changes in the project, one change at a time.
#[async_trait]
pub trait ChangeMerger: Send + Sync {
    async fn merge(&self, task_id: &str, change: &StagedChange) -> Result<MergeResult>;
}

/// Merges through [`FileService`], so merges are checkpointed like any other
/// agent edit and stay inside the project root.
pub struct FileMerger {
    service: FileService,
    scope: FileScope,
}

impl FileMerger {
    pub fn new(service: FileService, scope: FileScope) -> Self {
        Self { service, scope }
    }
}

#[async_trait]
impl ChangeMerger for FileMerger {
    async fn merge(&self, _task_id: &str, change: &StagedChange) -> Result<MergeResult> {
        let root = self.service.root_for(&self.scope)?;
        // Staged paths are relative to the task workspace, which mirrors the
        // project root, not to the process's working directory.
        let joined = root.join(&change.path);
        let target = crate::files::resolve_write_target(&joined.to_string_lossy(), &root)?;
        let current = match std::fs::read(&target) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", target.display()));
            },
        };
        let current_hash = current.as_deref().map(content_hash);
        if current_hash != change.baseline_hash {
            let reason = match (&change.baseline_hash, &current_hash) {
                (Some(_), None) => "the file no longer exists".to_string(),
                (None, Some(_)) => "the file was created by someone else".to_string(),
                _ => "the file changed after the task read it".to_string(),
            };
            return Ok(MergeResult::Conflict {
                path: change.path.clone(),
                reason,
            });
        }
        let Some(content) = change.content.as_deref() else {
            return Ok(MergeResult::Conflict {
                path: change.path.clone(),
                reason: "deletions are not merged automatically".to_string(),
            });
        };
        // The write path refuses to replace a file this session has not read.
        if let Some(bytes) = &current {
            self.service
                .record_full_read(&self.scope, &target, bytes.as_slice());
        }
        let target_path = target.to_string_lossy();
        let outcome = self
            .service
            .write(
                &self.scope,
                WriteRequest {
                    path: &target_path,
                    bytes: content,
                    append: false,
                    create_dirs: true,
                },
            )
            .await?;
        Ok(MergeResult::Applied(outcome.path))
    }
}

/// State of one task after a coordinated run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Done,
    Failed(String),
    /// Not run, or not merged, because something it depends on did not hold.
    Blocked(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskReport {
    pub id: String,
    pub state: TaskState,
    pub summary: String,
    pub merged: Vec<String>,
}

/// Result of running a whole task graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphRun {
    pub reports: Vec<TaskReport>,
    /// Set when the goal must pause; the string is the pause reason.
    pub pause_reason: Option<String>,
    pub conflicts: Vec<String>,
    /// Peak number of tasks that were in flight at the same time.
    pub peak_parallelism: usize,
}

impl GraphRun {
    pub fn report(&self, id: &str) -> Option<&TaskReport> {
        self.reports.iter().find(|report| report.id == id)
    }
}

/// Progress callbacks, used to keep checklist statuses and notes current.
pub enum TaskEvent<'a> {
    Started(&'a str),
    Finished(&'a str, &'a TaskState),
    Merged(&'a str, &'a str),
    Conflict(&'a str, &'a str),
}

type PendingTask<'g> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = (
                    &'g TaskSpec,
                    super::ledger::Reservation,
                    Result<TaskOutcome>,
                ),
            > + Send
            + 'g,
    >,
>;

/// Run a validated graph: independent tasks in parallel up to `concurrency`,
/// each dispatch reserved from `ledger`, each result merged serially.
///
/// Tasks in `completed` finished in an earlier run (before a pause or restart)
/// and are reported as done without being dispatched again.
/// Decrements each dependent's remaining-dependency count, queueing the ones
/// that become ready.
fn release_dependents<'t>(
    indegree: &mut BTreeMap<&'t str, usize>,
    dependents: Option<&Vec<&'t str>>,
    next: &mut Vec<&'t str>,
) {
    for dependent in dependents.into_iter().flatten() {
        let Some(degree) = indegree.get_mut(*dependent) else {
            continue;
        };
        *degree -= 1;
        if *degree == 0 {
            next.push(*dependent);
        }
    }
}

/// Merges a task's changes in order, stopping at the first conflict or error
/// so nothing after it lands on top of a file the task did not expect.
async fn merge_changes(
    task_id: &str,
    changes: &[StagedChange],
    merger: &dyn ChangeMerger,
    observer: &mut (impl FnMut(TaskEvent<'_>) + Send),
) -> (Vec<String>, Option<String>) {
    let mut merged = Vec::new();
    for change in changes {
        let text = match merger.merge(task_id, change).await {
            Ok(MergeResult::Applied(path)) => {
                let label = path.display().to_string();
                observer(TaskEvent::Merged(task_id, &label));
                merged.push(label);
                continue;
            },
            Ok(MergeResult::Conflict { path, reason }) => {
                let text = format!("{path}: {reason}");
                observer(TaskEvent::Conflict(task_id, &text));
                text
            },
            Err(error) => format!("{}: {error:#}", change.path),
        };
        return (merged, Some(text));
    }
    (merged, None)
}

#[allow(clippy::too_many_arguments)]
pub async fn run_graph<'g>(
    graph: &'g TaskGraph,
    completed: &HashSet<String>,
    runner: &'g dyn TaskRunner,
    merger: &dyn ChangeMerger,
    ledger: &GoalLedger,
    concurrency: usize,
    per_task_tokens: u64,
    mut observer: impl FnMut(TaskEvent<'_>) + Send,
) -> Result<GraphRun> {
    let concurrency = concurrency.max(1);
    let waves = graph.waves()?;
    let mut run = GraphRun::default();
    let mut blocked: HashMap<String, String> = HashMap::new();
    let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    for wave in waves {
        for id in wave.iter().filter(|id| completed.contains(*id)) {
            run.reports.push(TaskReport {
                id: id.clone(),
                state: TaskState::Done,
                summary: "completed in an earlier run".to_string(),
                merged: Vec::new(),
            });
        }
        let runnable: Vec<&TaskSpec> = wave
            .iter()
            .filter(|id| !blocked.contains_key(*id) && !completed.contains(*id))
            .filter_map(|id| graph.get(id))
            .collect();
        for id in wave
            .iter()
            .filter(|id| blocked.contains_key(*id) && !completed.contains(*id))
        {
            let reason = blocked.get(id).cloned().unwrap_or_default();
            run.reports.push(TaskReport {
                id: id.clone(),
                state: TaskState::Blocked(reason),
                summary: String::new(),
                merged: Vec::new(),
            });
        }
        if runnable.is_empty() {
            continue;
        }

        let mut dispatched = Vec::new();
        for task in runnable {
            match ledger.reserve(per_task_tokens) {
                Ok(reservation) => dispatched.push((task, reservation)),
                Err(_) => {
                    let reason = "budget exhausted".to_string();
                    blocked.insert(task.id.clone(), reason.clone());
                    run.reports.push(TaskReport {
                        id: task.id.clone(),
                        state: TaskState::Blocked(reason.clone()),
                        summary: String::new(),
                        merged: Vec::new(),
                    });
                    for dependent in graph.dependents_of(&task.id) {
                        blocked.entry(dependent).or_insert(reason.clone());
                    }
                    run.pause_reason.get_or_insert(reason);
                },
            }
        }

        // Boxing each dispatch as an explicitly `Send` future keeps the whole
        // run spawnable; a lazily mapped stream trips rust-lang/rust#100013.
        let pending: Vec<PendingTask<'g>> = dispatched
            .into_iter()
            .map(|(task, reservation)| {
                let in_flight = in_flight.clone();
                let peak = peak.clone();
                Box::pin(async move {
                    use std::sync::atomic::Ordering;
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    let outcome = runner.run(task, reservation.tokens()).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    (task, reservation, outcome)
                }) as PendingTask<'g>
            })
            .collect();
        let mut results = futures::stream::iter(pending).buffer_unordered(concurrency);

        while let Some((task, reservation, outcome)) = results.next().await {
            observer(TaskEvent::Started(&task.id));
            let (state, summary, merged) = match outcome {
                Err(error) => {
                    ledger.settle(reservation, 0, false);
                    (
                        TaskState::Failed(format!("{error:#}")),
                        format!("{error:#}"),
                        Vec::new(),
                    )
                },
                Ok(outcome) if !outcome.success => {
                    ledger.settle(reservation, outcome.tokens, outcome.estimated);
                    (
                        TaskState::Failed(outcome.summary.clone()),
                        outcome.summary,
                        Vec::new(),
                    )
                },
                Ok(outcome) => {
                    ledger.settle(reservation, outcome.tokens, outcome.estimated);
                    let (merged, conflict) =
                        merge_changes(&task.id, &outcome.changes, merger, &mut observer).await;
                    run.conflicts.extend(conflict.clone());
                    match conflict {
                        Some(text) => (
                            TaskState::Blocked(format!("merge conflict ({text})")),
                            outcome.summary,
                            merged,
                        ),
                        None => (TaskState::Done, outcome.summary, merged),
                    }
                },
            };
            observer(TaskEvent::Finished(&task.id, &state));
            if let TaskState::Failed(reason) | TaskState::Blocked(reason) = &state {
                let message = format!("task {} did not complete: {reason}", task.id);
                for dependent in graph.dependents_of(&task.id) {
                    blocked
                        .entry(dependent)
                        .or_insert_with(|| format!("depends on task {}", task.id));
                }
                run.pause_reason.get_or_insert(message);
            }
            run.reports.push(TaskReport {
                id: task.id.clone(),
                state,
                summary,
                merged,
            });
        }
    }

    run.peak_parallelism = peak.load(std::sync::atomic::Ordering::SeqCst);
    run.reports.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn task(id: &str, deps: &[&str]) -> TaskSpec {
        TaskSpec {
            id: id.into(),
            agent: None,
            instruction: format!("do {id}"),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            validate: None,
        }
    }

    struct ScriptedRunner {
        failures: HashSet<String>,
        changes: Mutex<HashMap<String, Vec<StagedChange>>>,
        tokens: u64,
        delay_ms: u64,
        started: AtomicUsize,
    }

    impl ScriptedRunner {
        fn new(failures: &[&str], tokens: u64) -> Self {
            Self {
                failures: failures.iter().map(|f| f.to_string()).collect(),
                changes: Mutex::new(HashMap::new()),
                tokens,
                delay_ms: 0,
                started: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl TaskRunner for ScriptedRunner {
        async fn run(&self, task: &TaskSpec, _allowance: u64) -> Result<TaskOutcome> {
            self.started.fetch_add(1, Ordering::SeqCst);
            if self.delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            }
            let changes = self
                .changes
                .lock()
                .unwrap()
                .get(&task.id)
                .cloned()
                .unwrap_or_default();
            Ok(TaskOutcome {
                success: !self.failures.contains(&task.id),
                summary: format!("{} finished", task.id),
                tokens: self.tokens,
                estimated: false,
                changes,
            })
        }
    }

    #[derive(Default)]
    struct RecordingMerger {
        conflicts: HashSet<String>,
        applied: Mutex<Vec<String>>,
        concurrent: AtomicUsize,
        peak: AtomicUsize,
    }

    #[async_trait]
    impl ChangeMerger for RecordingMerger {
        async fn merge(&self, _task_id: &str, change: &StagedChange) -> Result<MergeResult> {
            let now = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::task::yield_now().await;
            self.concurrent.fetch_sub(1, Ordering::SeqCst);
            if self.conflicts.contains(&change.path) {
                return Ok(MergeResult::Conflict {
                    path: change.path.clone(),
                    reason: "the file changed after the task read it".into(),
                });
            }
            self.applied.lock().unwrap().push(change.path.clone());
            Ok(MergeResult::Applied(PathBuf::from(&change.path)))
        }
    }

    #[test]
    fn cycles_are_rejected() {
        let error = TaskGraph::new(vec![
            task("a", &["c"]),
            task("b", &["a"]),
            task("c", &["b"]),
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("cycle"), "{error}");
        let direct = TaskGraph::new(vec![task("a", &["a"])])
            .unwrap_err()
            .to_string();
        assert!(direct.contains("depends on itself"), "{direct}");
        let unknown = TaskGraph::new(vec![task("a", &["ghost"])])
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("unknown task"), "{unknown}");
        let duplicate = TaskGraph::new(vec![task("a", &[]), task("a", &[])])
            .unwrap_err()
            .to_string();
        assert!(duplicate.contains("more than once"), "{duplicate}");
    }

    #[test]
    fn plan_json_is_parsed_from_a_model_response() {
        let graph = TaskGraph::parse(
            r#"Here is the plan:
            {"tasks":[
              {"id":"api","instruction":"write the handler","agent":"backend"},
              {"id":"ui","instruction":"call it","depends_on":["api"],"validate":"cargo test"}
            ]}
            Ready when you are."#,
        )
        .unwrap();
        assert_eq!(graph.tasks.len(), 2);
        assert_eq!(graph.get("api").unwrap().agent.as_deref(), Some("backend"));
        assert_eq!(graph.waves().unwrap(), vec![vec!["api"], vec!["ui"]]);
        assert!(TaskGraph::parse("no json here").is_err());
    }

    #[tokio::test]
    async fn independent_tasks_run_in_parallel_and_merges_stay_serial() -> Result<()> {
        let mut runner = ScriptedRunner::new(&[], 10);
        runner.delay_ms = 25;
        runner.changes.lock().unwrap().extend([
            (
                "a".to_string(),
                vec![StagedChange {
                    path: "a.txt".into(),
                    baseline_hash: None,
                    content: Some(b"a".to_vec()),
                }],
            ),
            (
                "b".to_string(),
                vec![StagedChange {
                    path: "b.txt".into(),
                    baseline_hash: None,
                    content: Some(b"b".to_vec()),
                }],
            ),
        ]);
        let merger = RecordingMerger::default();
        let graph = TaskGraph::new(vec![task("a", &[]), task("b", &[]), task("c", &["a", "b"])])?;
        let ledger = GoalLedger::new(1_000);
        let run = run_graph(
            &graph,
            &HashSet::new(),
            &runner,
            &merger,
            &ledger,
            2,
            100,
            |_| {},
        )
        .await?;
        assert_eq!(run.pause_reason, None);
        assert_eq!(run.peak_parallelism, 2, "both wave-one tasks ran together");
        assert_eq!(merger.peak.load(Ordering::SeqCst), 1, "merges are serial");
        assert_eq!(merger.applied.lock().unwrap().len(), 2);
        assert!(matches!(run.report("c").unwrap().state, TaskState::Done));
        Ok(())
    }

    #[tokio::test]
    async fn concurrency_limit_is_respected() -> Result<()> {
        let mut runner = ScriptedRunner::new(&[], 1);
        runner.delay_ms = 20;
        let merger = RecordingMerger::default();
        let graph = TaskGraph::new(vec![task("a", &[]), task("b", &[]), task("c", &[])])?;
        let ledger = GoalLedger::new(1_000);
        let run = run_graph(
            &graph,
            &HashSet::new(),
            &runner,
            &merger,
            &ledger,
            2,
            10,
            |_| {},
        )
        .await?;
        assert_eq!(run.peak_parallelism, 2);
        assert_eq!(run.reports.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn dependency_failure_blocks_dependents_and_pauses() -> Result<()> {
        let runner = ScriptedRunner::new(&["api"], 5);
        let merger = RecordingMerger::default();
        let graph = TaskGraph::new(vec![
            task("api", &[]),
            task("ui", &["api"]),
            task("docs", &["ui"]),
            task("unrelated", &[]),
        ])?;
        let ledger = GoalLedger::new(1_000);
        let run = run_graph(
            &graph,
            &HashSet::new(),
            &runner,
            &merger,
            &ledger,
            3,
            10,
            |_| {},
        )
        .await?;
        assert!(matches!(
            run.report("api").unwrap().state,
            TaskState::Failed(_)
        ));
        for blocked in ["ui", "docs"] {
            assert!(
                matches!(run.report(blocked).unwrap().state, TaskState::Blocked(_)),
                "{blocked} should be blocked"
            );
        }
        assert!(matches!(
            run.report("unrelated").unwrap().state,
            TaskState::Done
        ));
        assert!(run.pause_reason.unwrap().contains("api"));
        Ok(())
    }

    #[tokio::test]
    async fn merge_conflict_blocks_the_task_without_overwriting() -> Result<()> {
        let runner = ScriptedRunner::new(&[], 5);
        runner.changes.lock().unwrap().insert(
            "a".to_string(),
            vec![StagedChange {
                path: "shared.txt".into(),
                baseline_hash: Some("stale".into()),
                content: Some(b"new".to_vec()),
            }],
        );
        let mut merger = RecordingMerger::default();
        merger.conflicts.insert("shared.txt".to_string());
        let graph = TaskGraph::new(vec![task("a", &[]), task("b", &["a"])])?;
        let ledger = GoalLedger::new(1_000);
        let run = run_graph(
            &graph,
            &HashSet::new(),
            &runner,
            &merger,
            &ledger,
            2,
            10,
            |_| {},
        )
        .await?;
        assert!(merger.applied.lock().unwrap().is_empty(), "nothing written");
        assert_eq!(run.conflicts.len(), 1);
        assert!(matches!(
            run.report("a").unwrap().state,
            TaskState::Blocked(_)
        ));
        assert!(matches!(
            run.report("b").unwrap().state,
            TaskState::Blocked(_)
        ));
        assert!(run.pause_reason.unwrap().contains("merge conflict"));
        Ok(())
    }

    #[tokio::test]
    async fn one_budget_covers_every_parallel_task() -> Result<()> {
        let runner = ScriptedRunner::new(&[], 40);
        let merger = RecordingMerger::default();
        let graph = TaskGraph::new(vec![task("a", &[]), task("b", &[]), task("c", &[])])?;
        let ledger = GoalLedger::new(60);
        let run = run_graph(
            &graph,
            &HashSet::new(),
            &runner,
            &merger,
            &ledger,
            3,
            30,
            |_| {},
        )
        .await?;
        // Two reservations of 30 use the whole 60-token allowance, so the third
        // task never dispatches and the goal has to pause.
        assert_eq!(runner.started.load(Ordering::SeqCst), 2);
        assert_eq!(run.pause_reason.as_deref(), Some("budget exhausted"));
        assert_eq!(
            ledger.snapshot().consumed,
            80,
            "actual use is reported honestly"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tasks_finished_before_an_interruption_are_not_run_again() -> Result<()> {
        let runner = ScriptedRunner::new(&[], 5);
        let merger = RecordingMerger::default();
        let graph = TaskGraph::new(vec![task("a", &[]), task("b", &["a"])])?;
        let ledger = GoalLedger::new(1_000);
        let completed: HashSet<String> = ["a".to_string()].into();
        let run = run_graph(&graph, &completed, &runner, &merger, &ledger, 2, 10, |_| {}).await?;
        assert_eq!(
            runner.started.load(Ordering::SeqCst),
            1,
            "only b dispatched"
        );
        assert!(matches!(run.report("a").unwrap().state, TaskState::Done));
        assert!(matches!(run.report("b").unwrap().state, TaskState::Done));
        Ok(())
    }

    #[tokio::test]
    async fn file_merger_detects_conflicts_and_applies_clean_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        std::fs::write(root.join("clean.txt"), b"original")?;
        std::fs::write(root.join("raced.txt"), b"changed by someone else")?;
        let service = FileService::new(Some(root.clone()), None);
        let scope = FileScope {
            session_id: Some("s1".into()),
            run_id: Some("r1".into()),
            root: Some(root.clone()),
        };
        let merger = FileMerger::new(service, scope);

        let clean = StagedChange {
            path: "clean.txt".into(),
            baseline_hash: Some(content_hash(b"original")),
            content: Some(b"merged".to_vec()),
        };
        assert!(matches!(
            merger.merge("a", &clean).await?,
            MergeResult::Applied(_)
        ));
        assert_eq!(std::fs::read(root.join("clean.txt"))?, b"merged");

        let raced = StagedChange {
            path: "raced.txt".into(),
            baseline_hash: Some(content_hash(b"original")),
            content: Some(b"merged".to_vec()),
        };
        let result = merger.merge("a", &raced).await?;
        assert!(matches!(result, MergeResult::Conflict { .. }), "{result:?}");
        assert_eq!(
            std::fs::read(root.join("raced.txt"))?,
            b"changed by someone else",
            "a conflict never overwrites"
        );
        Ok(())
    }
}
