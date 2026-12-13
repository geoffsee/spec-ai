//! Agent-side cortex policy and bounded blocking execution.
use crate::config::agent::{CortexConfig, CortexMode, CortexOutcomeWeights};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use spec_ai_neocortex::{CortexObserver, CortexSignals};
use spec_ai_otel::KeyValue;
use spec_ai_otel::instrument::{record_counter, record_histogram};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::oneshot;

/// Observable facts about a turn, not a model's subjective quality score.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnOutcome {
    /// Successful tools.
    pub tool_successes: usize,
    /// Failed tools.
    pub tool_errors: usize,
    /// A safety limit stopped the run.
    pub safety_stop: bool,
    /// A provider failed.
    pub provider_error: bool,
    /// The fast answer passed the configured threshold.
    pub fast_accepted: bool,
    /// The fast answer required main-model escalation.
    pub fast_escalated: bool,
    /// A later user message corrected this turn.
    pub correction: bool,
}

/// Score outcome facts with configurable weights; label 0 means fast, 1 main.
pub fn score_outcome(
    outcome: &TurnOutcome,
    weights: &CortexOutcomeWeights,
) -> (f32, Option<usize>) {
    let reward = outcome.tool_successes as f32 * weights.tool_success
        + outcome.tool_errors as f32 * weights.tool_error
        + f32::from(outcome.safety_stop) * weights.safety_stop
        + f32::from(outcome.provider_error) * weights.provider_error
        + f32::from(outcome.fast_accepted) * weights.fast_accepted
        + f32::from(outcome.fast_escalated) * weights.fast_escalated
        + f32::from(outcome.correction) * weights.correction;
    let route = if outcome.fast_escalated || outcome.correction {
        Some(1)
    } else if outcome.fast_accepted && !outcome.provider_error && !outcome.safety_stop {
        Some(0)
    } else {
        None
    };
    (
        if reward.is_finite() {
            reward.clamp(-1.0, 1.0)
        } else {
            0.0
        },
        route,
    )
}

/// Per-turn observation, exposed separately from the unchanged LLM output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CortexTurnRecord {
    /// Observer policy.
    pub mode: CortexMode,
    /// Observed signals, unhealthy when missing or late.
    pub signals: CortexSignals,
    /// Facts used for scoring.
    pub outcome: TurnOutcome,
    /// Bounded reward.
    pub reward: f32,
    /// Supervised route target, if known.
    pub route_label: Option<usize>,
    /// Route actually chosen (fast, main, or auto_tool).
    pub chosen_route: String,
}

/// Narrow backend seam for testing without a live cortical network.
pub trait CortexBackend: Send {
    /// Run one observation.
    fn observe(&mut self, input: &[f32]) -> CortexSignals;
    /// Reinforce the most recent observation.
    fn reward(&mut self, reward: f32);
    /// Train a supervised route label.
    fn train_route(&mut self, route: usize);
    /// Save a snapshot.
    fn save(&self, path: &Path) -> Result<()>;
    /// Snapshot of persisted Knowledge Graph salience weights, if supported.
    fn graph_salience_snapshot(&self) -> Option<spec_ai_neocortex::GraphSalienceSnapshot> {
        None
    }
    /// Restore persisted Knowledge Graph salience weights, if supported.
    fn restore_graph_salience(&mut self, _snap: spec_ai_neocortex::GraphSalienceSnapshot) {}
    /// Lightweight per-step routing prediction directly on the routing head.
    fn predict_step_route(
        &self,
        _input: &[f32],
        _novelty: f32,
        _population_rate_hz: f32,
        _active_fraction: f32,
    ) -> ([f32; 2], [u32; 2]) {
        ([0.5, 0.5], [0, 0])
    }
    /// Lightweight per-step supervised routing update directly on the routing head.
    fn train_step_route(
        &mut self,
        _input: &[f32],
        _novelty: f32,
        _population_rate_hz: f32,
        _active_fraction: f32,
        _route: usize,
    ) {
    }
}
impl CortexBackend for CortexObserver {
    fn observe(&mut self, input: &[f32]) -> CortexSignals {
        self.observe(input)
    }
    fn reward(&mut self, reward: f32) {
        self.reward(reward);
    }
    fn train_route(&mut self, route: usize) {
        self.train_route(route);
    }
    fn save(&self, path: &Path) -> Result<()> {
        self.save(path)
    }
    fn graph_salience_snapshot(&self) -> Option<spec_ai_neocortex::GraphSalienceSnapshot> {
        Some(self.graph_salience_snapshot())
    }
    fn restore_graph_salience(&mut self, snap: spec_ai_neocortex::GraphSalienceSnapshot) {
        self.restore_graph_salience(snap);
    }
    fn predict_step_route(
        &self,
        input: &[f32],
        novelty: f32,
        population_rate_hz: f32,
        active_fraction: f32,
    ) -> ([f32; 2], [u32; 2]) {
        self.predict_route_for_embedding(input, novelty, population_rate_hz, active_fraction)
    }
    fn train_step_route(
        &mut self,
        input: &[f32],
        novelty: f32,
        population_rate_hz: f32,
        active_fraction: f32,
        route: usize,
    ) {
        self.train_route_for_embedding(input, novelty, population_rate_hz, active_fraction, route);
    }
}

/// Whether a turn should wait for this turn's signals before recall and routing.
/// Only advise mode with an enabled signal consumer is worth the latency.
pub fn waits_for_signals(mode: CortexMode, config: &CortexConfig) -> bool {
    mode == CortexMode::Advise && (config.route_with_cortex || config.recall_with_novelty)
}

/// Healthy, confident signals can replace the complexity heuristic when
/// `route_with_cortex` is enabled.
pub fn advised_route(
    mode: CortexMode,
    config: &CortexConfig,
    signals: &CortexSignals,
) -> Option<bool> {
    if mode != CortexMode::Advise
        || !config.route_with_cortex
        || !signals.healthy
        || signals.route_probs.len() != 2
    {
        return None;
    }
    if signals
        .route_probs
        .iter()
        .any(|p| !p.is_finite() || !(0.0..=1.0).contains(p))
    {
        return None;
    }
    let route = signals.top_route()?;
    (signals.route_probs[route] >= config.route_confidence).then_some(route == 0)
}

/// Expand recall only for healthy high-novelty advise observations when
/// `recall_with_novelty` is enabled.
pub fn recall_limits(
    mode: CortexMode,
    config: &CortexConfig,
    signals: &CortexSignals,
    k: usize,
    depth: usize,
) -> (usize, usize) {
    if mode == CortexMode::Advise
        && config.recall_with_novelty
        && signals.healthy
        && signals.novelty.is_finite()
        && signals.novelty >= config.novelty_high
    {
        (
            k.saturating_mul(2).min(config.recall_cap).max(k),
            depth.saturating_add(1),
        )
    } else {
        (k, depth)
    }
}

/// Deliberately conservative correction/repetition heuristic.
pub fn is_correction(input: &str, previous: Option<&str>) -> bool {
    let input = input.trim().to_ascii_lowercase();
    !input.is_empty()
        && (previous.is_some_and(|p| p.trim().eq_ignore_ascii_case(&input))
            || [
                "no,",
                "that's wrong",
                "that is wrong",
                "you misunderstood",
                "try again",
                "not what i asked",
            ]
            .iter()
            .any(|prefix| input.starts_with(prefix)))
}

/// Sidecar state. At most one observation and one feedback job can be pending.
pub struct CortexSidecar {
    backend: Arc<Mutex<Box<dyn CortexBackend>>>,
    busy: Arc<AtomicBool>,
    pending: Option<oneshot::Receiver<CortexSignals>>,
    active: bool,
    observed: Option<oneshot::Receiver<()>>,
    feedback_done: Option<oneshot::Receiver<()>>,
    /// Effective policy.
    pub mode: CortexMode,
    /// Policy configuration.
    pub config: CortexConfig,
    /// Signals of the current turn, never reused from a preceding turn.
    pub last_signals: CortexSignals,
    /// Last completed turn's telemetry.
    pub last_record: Option<CortexTurnRecord>,
    previous_input: Option<String>,
    correction_pending: bool,
    previous_observed: bool,
    snapshot: Option<PathBuf>,
    pending_salience: Option<spec_ai_neocortex::GraphSalienceSnapshot>,
    turns: usize,
    tool_loop_calls: usize,
    turn_span: tracing::Span,
}

/// Per-call routing decision for the tool loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolLoopRouteDecision {
    /// Whether to dispatch this LLM call to the fast model.
    pub use_fast: bool,
    /// Predicted `[P(fast), P(main)]` probabilities.
    pub probs: [f32; 2],
    /// Whether the decision came from cold-start exploration (before both classes were seen).
    pub cold_start_probe: bool,
}

impl CortexSidecar {
    /// Build or restore an observer. Invalid snapshots fall back to fresh state.
    pub fn new(mode: CortexMode, config: CortexConfig, name: &str) -> Result<Self> {
        let safe_name: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let snapshot = config
            .snapshot_dir
            .as_ref()
            .map(|dir| dir.join(format!("{safe_name}.cortex.zst")));
        let legacy_snapshot = config
            .snapshot_dir
            .as_ref()
            .map(|dir| dir.join(format!("{safe_name}.cortex.json")));
        let load_path = snapshot
            .as_ref()
            .filter(|p| p.exists())
            .or_else(|| legacy_snapshot.as_ref().filter(|p| p.exists()));
        let observer = if let Some(path) = load_path {
            match CortexObserver::load(path) {
                Ok(observer) if observer.config() == &config.observer => observer,
                result => {
                    tracing::warn!(path = %path.display(), error = ?result.err(), "Cortex snapshot invalid or configuration mismatch; starting fresh");
                    CortexObserver::new(config.observer.clone())?
                },
            }
        } else {
            CortexObserver::new(config.observer.clone())?
        };
        let mut sidecar = Self::with_backend(mode, config, Box::new(observer));
        sidecar.snapshot = snapshot;
        Ok(sidecar)
    }

    /// Construct with a testable backend.
    pub fn with_backend(
        mode: CortexMode,
        config: CortexConfig,
        backend: Box<dyn CortexBackend>,
    ) -> Self {
        Self {
            last_signals: CortexSignals::unhealthy(config.observer.num_routes),
            backend: Arc::new(Mutex::new(backend)),
            busy: Arc::new(AtomicBool::new(false)),
            pending: None,
            active: false,
            observed: None,
            feedback_done: None,
            mode,
            config,
            last_record: None,
            previous_input: None,
            correction_pending: false,
            previous_observed: false,
            snapshot: None,
            pending_salience: None,
            turns: 0,
            tool_loop_calls: 0,
            turn_span: tracing::Span::none(),
        }
    }

    /// Decide whether the next tool-loop LLM call should use the fast model (`0`)
    /// or the main model (`1`). Returns `None` when cortex routing is disabled.
    pub fn decide_tool_loop_route(
        &mut self,
        step_embedding: &[f32],
    ) -> Option<ToolLoopRouteDecision> {
        if self.mode != CortexMode::Advise || !self.config.route_with_cortex {
            return None;
        }
        self.tool_loop_calls = self.tool_loop_calls.saturating_add(1);
        let (probs, counts) = self
            .backend
            .lock()
            .ok()
            .map(|b| {
                b.predict_step_route(
                    step_embedding,
                    self.last_signals.novelty,
                    self.last_signals.population_rate_hz,
                    self.last_signals.active_fraction,
                )
            })
            .unwrap_or(([0.5, 0.5], [0, 0]));

        let has_both = counts[0] > 0 && counts[1] > 0;
        if !has_both {
            // If fast has succeeded >= 8 consecutive times with zero failures,
            // exit 1-in-4 probing and use fast until a failure teaches the main boundary.
            if counts[0] >= 8 && counts[1] == 0 {
                return Some(ToolLoopRouteDecision {
                    use_fast: true,
                    probs,
                    cold_start_probe: false,
                });
            }
            // Cold-start exploration: send every 4th call to fast so the router
            // observes both outcomes before switching to learned routing.
            let use_fast = self.tool_loop_calls % 4 == 0;
            return Some(ToolLoopRouteDecision {
                use_fast,
                probs,
                cold_start_probe: true,
            });
        }

        let threshold = self.config.route_confidence.clamp(0.5, 0.99);
        let use_fast = probs[0].is_finite() && probs[0] >= threshold;
        Some(ToolLoopRouteDecision {
            use_fast,
            probs,
            cold_start_probe: false,
        })
    }

    /// Apply immediate online supervised feedback (`0 = fast`, `1 = main`) for
    /// a tool-loop step embedding.
    pub fn train_tool_loop_route(&mut self, step_embedding: &[f32], route: usize) {
        if self.mode != CortexMode::Advise || !self.config.route_with_cortex {
            return;
        }
        if let Ok(mut b) = self.backend.lock() {
            b.train_step_route(
                step_embedding,
                self.last_signals.novelty,
                self.last_signals.population_rate_hz,
                self.last_signals.active_fraction,
                route,
            );
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.active
    }

    /// Start observation on the blocking pool; busy observers skip rather than queue.
    pub fn begin(&mut self, input: &str, embedding: Option<Vec<f32>>) {
        self.turn_span = tracing::Span::current();
        self.turn_span.record("cortex.mode", mode_name(self.mode));
        self.last_signals = CortexSignals::unhealthy(self.config.observer.num_routes);
        let correction =
            self.previous_observed && is_correction(input, self.previous_input.as_deref());
        self.correction_pending |= correction;
        if correction {
            if let Some(record) = self.last_record.as_mut() {
                record.outcome.correction = true;
                (record.reward, record.route_label) =
                    score_outcome(&record.outcome, &self.config.outcome_weights);
                tracing::info!(target: "agent_cortex", correction = true, reward = record.reward, "Late cortex outcome correction");
            }
        }
        self.previous_input = Some(input.to_owned());
        self.pending = None;
        self.active = false;
        let Some(embedding) = embedding.filter(|e| !e.is_empty()) else {
            record_counter(
                "cortex.observe.skipped",
                1,
                &[
                    KeyValue::new("mode", mode_name(self.mode)),
                    KeyValue::new("reason", "missing_embedding"),
                ],
            );
            return;
        };
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            record_counter(
                "cortex.observe.skipped",
                1,
                &[
                    KeyValue::new("mode", mode_name(self.mode)),
                    KeyValue::new("reason", "busy"),
                ],
            );
            return;
        }
        let correction = std::mem::take(&mut self.correction_pending);
        let correction_reward = self.config.outcome_weights.correction.clamp(-1.0, 1.0);
        let backend = self.backend.clone();
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        self.active = true;
        let (done_tx, done_rx) = oneshot::channel();
        self.observed = Some(done_rx);
        let span = tracing::info_span!(
            "cortex.observe",
            "cortex.mode" = mode_name(self.mode),
            "cortex.healthy" = tracing::field::Empty,
            "cortex.novelty" = tracing::field::Empty,
            "cortex.population_rate_hz" = tracing::field::Empty,
            "cortex.active_fraction" = tracing::field::Empty,
            "cortex.latency_ms" = tracing::field::Empty,
        );
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let mode = mode_name(self.mode);
        tokio::task::spawn_blocking(move || {
            let signals = tracing::dispatcher::with_default(&dispatch, || {
                span.in_scope(|| {
                    observe_backend(
                        &backend,
                        &embedding,
                        correction,
                        correction_reward,
                        &span,
                        mode,
                    )
                })
            });
            drop(span);
            if let Some(signals) = signals {
                let _ = tx.send(signals);
            }
            let _ = done_tx.send(());
        });
    }

    /// Wait only in advise mode; observe mode never delays the LLM turn.
    pub async fn collect(&mut self, wait: bool) {
        if let Some(mut rx) = self.pending.take() {
            if wait {
                match tokio::time::timeout(Duration::from_millis(self.config.timeout_ms), &mut rx)
                    .await
                {
                    Ok(Ok(signals)) => self.last_signals = signals,
                    Ok(Err(_)) => record_counter(
                        "cortex.observe.unavailable",
                        1,
                        &[KeyValue::new("mode", mode_name(self.mode))],
                    ),
                    Err(_) => record_counter(
                        "cortex.observe.timeout",
                        1,
                        &[KeyValue::new("mode", mode_name(self.mode))],
                    ),
                }
            } else {
                match rx.try_recv() {
                    Ok(signals) => self.last_signals = signals,
                    Err(oneshot::error::TryRecvError::Empty) => self.pending = Some(rx),
                    Err(oneshot::error::TryRecvError::Closed) => record_counter(
                        "cortex.observe.unavailable",
                        1,
                        &[KeyValue::new("mode", mode_name(self.mode))],
                    ),
                }
            }
        }
    }

    /// Finish all LLM paths with telemetry and off-thread learning.
    pub async fn finish(&mut self, outcome: TurnOutcome, chosen_route: &str) {
        self.collect(false).await;
        let (reward, route_label) = score_outcome(&outcome, &self.config.outcome_weights);
        self.turn_span
            .record("cortex.healthy", self.last_signals.healthy);
        self.turn_span.record("cortex.reward", reward);
        self.turn_span
            .record("cortex.chosen_route", bounded_route(chosen_route));
        self.turn_span
            .record("cortex.novelty", self.last_signals.novelty);
        self.turn_span.record(
            "cortex.population_rate_hz",
            self.last_signals.population_rate_hz,
        );
        self.turn_span
            .record("cortex.active_fraction", self.last_signals.active_fraction);
        self.turn_span
            .record("cortex.latency_ms", self.last_signals.latency_ms);
        record_histogram(
            "cortex.reward",
            f64::from(reward),
            &[KeyValue::new("mode", mode_name(self.mode))],
        );
        record_counter(
            "cortex.route",
            1,
            &[
                KeyValue::new("mode", mode_name(self.mode)),
                KeyValue::new("route", bounded_route(chosen_route)),
            ],
        );
        let record = CortexTurnRecord {
            mode: self.mode,
            signals: self.last_signals.clone(),
            outcome,
            reward,
            route_label,
            chosen_route: chosen_route.to_owned(),
        };
        tracing::info!(target: "agent_cortex", parent: &self.turn_span, mode = ?record.mode, healthy = record.signals.healthy,
            novelty = record.signals.novelty, route_probs = ?record.signals.route_probs,
            population_rate_hz = record.signals.population_rate_hz,
            active_fraction = record.signals.active_fraction, latency_ms = record.signals.latency_ms,
            reward, route_label = ?route_label, chosen_route, outcome = ?record.outcome,
            "Cortex turn observation");
        self.last_record = Some(record);
        self.previous_observed = self.active;
        self.turns += 1;
        if !std::mem::take(&mut self.active) {
            self.turn_span = tracing::Span::none();
            return;
        }
        let backend = self.backend.clone();
        let busy = self.busy.clone();
        let snapshot = self.snapshot.clone().filter(|_| {
            self.config.save_every_turns > 0
                && self.turns.is_multiple_of(self.config.save_every_turns)
        });
        let salience = self.pending_salience.take();
        let observed = self.observed.take();
        let (done_tx, done_rx) = oneshot::channel();
        self.feedback_done = Some(done_rx);
        let span = tracing::info_span!(
            parent: &self.turn_span,
            "cortex.feedback",
            "cortex.mode" = mode_name(self.mode),
            "cortex.reward" = reward,
            "cortex.route_label" = ?route_label,
        );
        self.turn_span = tracing::Span::none();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        tokio::task::spawn_blocking(move || {
            if let Some(done) = observed {
                let _ = done.blocking_recv();
            }
            tracing::dispatcher::with_default(&dispatch, || {
                span.in_scope(|| apply_feedback(&backend, reward, route_label, salience, snapshot))
            });
            drop(span);
            busy.store(false, Ordering::Release);
            let _ = done_tx.send(());
        });
    }

    /// Read persisted Knowledge Graph salience state from the loaded backend.
    pub fn graph_salience_snapshot(&self) -> Option<spec_ai_neocortex::GraphSalienceSnapshot> {
        self.backend
            .lock()
            .ok()
            .and_then(|backend| backend.graph_salience_snapshot())
    }

    /// Stage the latest Knowledge Graph salience state to be flushed on the next
    /// feedback or snapshot save without blocking the async turn.
    pub fn set_graph_salience(&mut self, snap: Option<spec_ai_neocortex::GraphSalienceSnapshot>) {
        if snap.is_some() {
            self.pending_salience = snap;
        }
    }

    /// Persist state off-thread, waiting for any outstanding observation/feedback.
    pub async fn save_snapshot(&mut self) {
        if let Some(path) = self.snapshot.clone() {
            let backend = self.backend.clone();
            let done = self.feedback_done.take();
            let salience = self.pending_salience.take();
            let _ = tokio::task::spawn_blocking(move || {
                save_backend_with_salience(&backend, done, salience, &path);
            })
            .await;
        }
    }
}

fn mode_name(mode: CortexMode) -> &'static str {
    match mode {
        CortexMode::Off => "off",
        CortexMode::Observe => "observe",
        CortexMode::Advise => "advise",
        CortexMode::Standalone => "standalone",
    }
}

fn bounded_route(route: &str) -> &'static str {
    match route {
        "fast" => "fast",
        "main" => "main",
        "auto_tool" => "auto_tool",
        _ => "other",
    }
}

fn save_backend_with_salience(
    backend: &Mutex<Box<dyn CortexBackend>>,
    done: Option<oneshot::Receiver<()>>,
    salience: Option<spec_ai_neocortex::GraphSalienceSnapshot>,
    path: &Path,
) {
    if let Some(done) = done {
        let _ = done.blocking_recv();
    }
    let Ok(mut backend) = backend.lock() else {
        return;
    };
    if let Some(snap) = salience {
        backend.restore_graph_salience(snap);
    }
    save_backend(&**backend, path);
}

fn save_backend(backend: &dyn CortexBackend, path: &Path) {
    let result = (|| -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        backend.save(path)
    })();
    if let Err(error) = result {
        tracing::warn!(%error, path = %path.display(), "Cortex snapshot save failed");
    }
}

fn observe_backend(
    backend: &Mutex<Box<dyn CortexBackend>>,
    embedding: &[f32],
    correction: bool,
    correction_reward: f32,
    span: &tracing::Span,
    mode: &'static str,
) -> Option<CortexSignals> {
    // Poisoned observers are treated as unavailable by the receiver.
    let mut backend = backend.lock().ok()?;
    if correction {
        backend.reward(correction_reward);
        backend.train_route(1);
    }
    let started = std::time::Instant::now();
    let signals = backend.observe(embedding);
    let attrs = [
        KeyValue::new("mode", mode),
        KeyValue::new(
            "outcome",
            if signals.healthy {
                "healthy"
            } else {
                "unhealthy"
            },
        ),
    ];
    record_counter("cortex.observe", 1, &attrs);
    record_histogram(
        "cortex.observe.duration",
        started.elapsed().as_secs_f64() * 1000.0,
        &attrs,
    );
    if signals.healthy {
        record_histogram(
            "cortex.novelty",
            f64::from(signals.novelty),
            &[KeyValue::new("mode", mode)],
        );
    }
    span.record("cortex.healthy", signals.healthy);
    span.record("cortex.novelty", signals.novelty);
    span.record("cortex.population_rate_hz", signals.population_rate_hz);
    span.record("cortex.active_fraction", signals.active_fraction);
    span.record("cortex.latency_ms", signals.latency_ms);
    Some(signals)
}

fn apply_feedback(
    backend: &Mutex<Box<dyn CortexBackend>>,
    reward: f32,
    route_label: Option<usize>,
    salience: Option<spec_ai_neocortex::GraphSalienceSnapshot>,
    snapshot: Option<PathBuf>,
) {
    let Ok(mut backend) = backend.lock() else {
        return;
    };
    backend.reward(reward);
    if let Some(route) = route_label {
        backend.train_route(route);
    }
    if let Some(snap) = salience {
        backend.restore_graph_salience(snap);
    }
    if let Some(path) = snapshot {
        save_backend(&**backend, &path);
    }
}
impl Drop for CortexSidecar {
    fn drop(&mut self) {
        let Some(path) = self.snapshot.clone() else {
            return;
        };
        let backend = self.backend.clone();
        let done = self.feedback_done.take().or_else(|| self.observed.take());
        let salience = self.pending_salience.take();
        // Drop must not block a Tokio executor. Runtime shutdown drains the blocking pool.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || {
                save_backend_with_salience(&backend, done, salience, &path);
            });
        } else if let Ok(backend) = backend.try_lock() {
            save_backend(&**backend, &path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingBackend {
        delay: Duration,
        events: Arc<Mutex<Vec<String>>>,
    }
    impl CortexBackend for RecordingBackend {
        fn observe(&mut self, _: &[f32]) -> CortexSignals {
            std::thread::sleep(self.delay);
            self.events.lock().unwrap().push("observe".into());
            let mut signals = CortexSignals::unhealthy(2);
            signals.healthy = true;
            signals.route_probs = vec![0.9, 0.1];
            signals
        }
        fn reward(&mut self, reward: f32) {
            self.events.lock().unwrap().push(format!("reward:{reward}"));
        }
        fn train_route(&mut self, route: usize) {
            self.events.lock().unwrap().push(format!("route:{route}"));
        }
        fn save(&self, path: &Path) -> Result<()> {
            std::fs::write(path, serde_json::to_vec(&*self.events.lock().unwrap())?)?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn slow_cortex_times_out_without_queueing_or_feedback_reordering() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let config = CortexConfig {
            timeout_ms: 2,
            ..Default::default()
        };
        let mut sidecar = CortexSidecar::with_backend(
            CortexMode::Advise,
            config,
            Box::new(RecordingBackend {
                delay: Duration::from_millis(100),
                events: events.clone(),
            }),
        );
        sidecar.begin("first", Some(vec![1.0]));
        let start = std::time::Instant::now();
        sidecar.collect(true).await;
        assert!(!sidecar.last_signals.healthy);
        assert!(start.elapsed() < Duration::from_millis(80));
        sidecar
            .finish(
                TurnOutcome {
                    fast_accepted: true,
                    ..Default::default()
                },
                "fast",
            )
            .await;
        // Pending observations are skipped, never queued behind the slow worker.
        sidecar.begin("second", Some(vec![2.0]));
        assert!(!sidecar.active);
        let done = sidecar.feedback_done.take().unwrap();
        done.await.unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec!["observe", "reward:0.3", "route:0"]
        );
    }

    #[tokio::test]
    async fn snapshot_fake_roundtrip_waits_for_feedback_and_correction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.cortex.json");
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut sidecar = CortexSidecar::with_backend(
            CortexMode::Advise,
            CortexConfig {
                timeout_ms: 100,
                ..Default::default()
            },
            Box::new(RecordingBackend {
                delay: Duration::ZERO,
                events: events.clone(),
            }),
        );
        sidecar.snapshot = Some(path.clone());
        sidecar.begin("first", Some(vec![1.0]));
        sidecar.collect(true).await;
        sidecar
            .finish(
                TurnOutcome {
                    fast_accepted: true,
                    ..Default::default()
                },
                "fast",
            )
            .await;
        sidecar.save_snapshot().await;
        let saved: Vec<String> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, vec!["observe", "reward:0.3", "route:0"]);
        sidecar.begin("No, that's wrong", Some(vec![1.0]));
        sidecar.collect(true).await;
        assert!(sidecar.last_record.as_ref().unwrap().outcome.correction);
        sidecar.finish(TurnOutcome::default(), "main").await;
        sidecar.save_snapshot().await;
        let saved: Vec<String> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(&saved[3..6], &["reward:-0.5", "route:1", "observe"]);
    }

    #[tokio::test]
    async fn snapshot_real_roundtrip_and_invalid_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let config = CortexConfig {
            snapshot_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let mut sidecar =
            CortexSidecar::new(CortexMode::Observe, config.clone(), "profile").unwrap();
        sidecar.save_snapshot().await;
        let path = dir.path().join("profile.cortex.zst");
        assert!(path.exists());
        assert!(CortexSidecar::new(CortexMode::Observe, config.clone(), "profile").is_ok());
        std::fs::write(&path, "invalid snapshot").unwrap();
        assert!(CortexSidecar::new(CortexMode::Observe, config.clone(), "profile").is_ok());
        let mut changed = config;
        changed.observer.seed += 1;
        assert!(CortexSidecar::new(CortexMode::Observe, changed, "profile").is_ok());
    }

    #[tokio::test]
    async fn snapshot_migrates_from_legacy_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("profile.cortex.json");
        let zst_path = dir.path().join("profile.cortex.zst");

        let config = CortexConfig {
            snapshot_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        // Save a valid snapshot at the legacy `.cortex.json` path to verify
        // fallback loading and migration to `.cortex.zst` on the next save.
        let observer = CortexObserver::new(config.observer.clone()).unwrap();
        observer.save(&legacy_path).unwrap();
        assert!(legacy_path.exists());
        assert!(!zst_path.exists());

        let mut sidecar =
            CortexSidecar::new(CortexMode::Observe, config.clone(), "profile").unwrap();
        sidecar.save_snapshot().await;
        assert!(zst_path.exists());
    }
    use crate::config::agent::{CortexConfig, CortexMode, CortexOutcomeWeights};
    use spec_ai_neocortex::CortexSignals;

    #[test]
    fn outcome_scores_clamp_and_label_routes() {
        let weights = CortexOutcomeWeights::default();
        assert_eq!(
            score_outcome(
                &TurnOutcome {
                    fast_accepted: true,
                    ..Default::default()
                },
                &weights
            ),
            (0.3, Some(0))
        );
        assert_eq!(
            score_outcome(
                &TurnOutcome {
                    fast_escalated: true,
                    ..Default::default()
                },
                &weights
            ),
            (-0.2, Some(1))
        );
        assert_eq!(
            score_outcome(
                &TurnOutcome {
                    tool_errors: 99,
                    ..Default::default()
                },
                &weights
            )
            .0,
            -1.0
        );
        assert_eq!(
            score_outcome(
                &TurnOutcome {
                    tool_successes: 99,
                    ..Default::default()
                },
                &weights
            )
            .0,
            1.0
        );
        assert!(
            score_outcome(
                &TurnOutcome {
                    safety_stop: true,
                    provider_error: true,
                    correction: true,
                    ..Default::default()
                },
                &weights
            )
            .0 < 0.0
        );
    }

    #[test]
    fn advise_waits_only_when_a_signal_consumer_is_enabled() {
        let mut config = CortexConfig::default();
        // Default config enables novelty-gated recall, so advise waits for signals.
        assert!(waits_for_signals(CortexMode::Advise, &config));
        assert!(!waits_for_signals(CortexMode::Observe, &config));
        config.recall_with_novelty = false;
        assert!(!waits_for_signals(CortexMode::Advise, &config));
        config.route_with_cortex = true;
        assert!(waits_for_signals(CortexMode::Advise, &config));
    }

    #[test]
    fn default_advise_keeps_heuristic_routing() {
        let mut signals = CortexSignals::unhealthy(2);
        signals.healthy = true;
        signals.route_probs = vec![0.99, 0.01];
        assert_eq!(
            advised_route(CortexMode::Advise, &CortexConfig::default(), &signals),
            None
        );
        signals.novelty = 0.99;
        assert_eq!(
            recall_limits(
                CortexMode::Advise,
                &CortexConfig::default(),
                &signals,
                10,
                3
            ),
            (20, 4)
        );
    }

    #[test]
    fn healthy_advise_routes_and_expands_recall() {
        let config = CortexConfig {
            route_with_cortex: true,
            recall_with_novelty: true,
            ..Default::default()
        };
        let mut signals = CortexSignals::unhealthy(2);
        signals.healthy = true;
        signals.route_probs = vec![0.95, 0.05];
        signals.novelty = 0.9;
        assert_eq!(
            advised_route(CortexMode::Advise, &config, &signals),
            Some(true)
        );
        assert_eq!(advised_route(CortexMode::Observe, &config, &signals), None);
        assert_eq!(
            recall_limits(CortexMode::Advise, &config, &signals, 30, 3),
            (40, 4)
        );
        signals.healthy = false;
        assert_eq!(advised_route(CortexMode::Advise, &config, &signals), None);
        assert_eq!(
            recall_limits(CortexMode::Advise, &config, &signals, 10, 3),
            (10, 3)
        );
        signals.healthy = true;
        signals.novelty = 0.1;
        signals.route_probs = vec![0.5, 0.5];
        assert_eq!(advised_route(CortexMode::Advise, &config, &signals), None);
        assert_eq!(
            recall_limits(CortexMode::Advise, &config, &signals, 10, 3),
            (10, 3)
        );
    }

    #[test]
    fn corrections_are_conservative() {
        assert!(is_correction("No, that's wrong", Some("question")));
        assert!(is_correction("question", Some("question")));
        assert!(!is_correction("Thanks, now explain more", Some("question")));
    }

    #[test]
    fn tool_loop_router_explores_every_fourth_call_then_routes_by_confidence() {
        let mut config = CortexConfig {
            route_with_cortex: false,
            route_confidence: 0.65,
            ..Default::default()
        };
        let observer = CortexObserver::new(config.observer.clone()).unwrap();
        let mut disabled =
            CortexSidecar::with_backend(CortexMode::Advise, config.clone(), Box::new(observer));
        assert_eq!(disabled.decide_tool_loop_route(&[1.0, 0.0, 0.0, 0.0]), None);

        config.route_with_cortex = true;
        let observer = CortexObserver::new(config.observer.clone()).unwrap();
        let mut sidecar =
            CortexSidecar::with_backend(CortexMode::Advise, config, Box::new(observer));
        let fast_emb = vec![1.0, 0.0, 0.0, 0.0];
        let main_emb = vec![0.0, 1.0, 0.0, 0.0];

        // Cold start: calls 1..3 go to main, call 4 probes fast.
        for call in 1..=4 {
            let d = sidecar.decide_tool_loop_route(&fast_emb).unwrap();
            assert!(d.cold_start_probe, "call {call} should be cold_start_probe");
            assert_eq!(d.use_fast, call == 4, "call {call} fast decision mismatch");
        }

        // After 8 consecutive fast successes with zero failures, exit probing and route fast.
        for _ in 0..8 {
            sidecar.train_tool_loop_route(&fast_emb, 0);
        }
        let d_unopposed = sidecar.decide_tool_loop_route(&fast_emb).unwrap();
        assert!(!d_unopposed.cold_start_probe);
        assert!(
            d_unopposed.use_fast,
            "8 fast successes with 0 failures should route fast"
        );

        // Once a main failure is observed, both classes are active and PrototypeHead discriminates.
        sidecar.train_tool_loop_route(&main_emb, 1);

        let d_fast = sidecar.decide_tool_loop_route(&fast_emb).unwrap();
        assert!(!d_fast.cold_start_probe);
        assert!(
            d_fast.use_fast,
            "expected fast_emb to route fast, probs={:?}",
            d_fast.probs
        );

        let d_main = sidecar.decide_tool_loop_route(&main_emb).unwrap();
        assert!(!d_main.cold_start_probe);
        assert!(
            !d_main.use_fast,
            "expected main_emb to route main, probs={:?}",
            d_main.probs
        );
    }
}
