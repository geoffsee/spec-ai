//! Cortex observer: the narrow interface an agent uses to run the cortex
//! alongside another reasoning engine.
//!
//! The observer takes an input vector (normally a text embedding), runs the
//! network for one observation window, and reports [`CortexSignals`]. Callers
//! feed outcomes back with [`CortexObserver::train_route`] (supervised label)
//! and [`CortexObserver::reward`] (scalar reinforcement).

use crate::config::DiscreteMemoryConfig;
use crate::config::{BiophysicalConfig, NeocortexConfig, NeuronType};
use crate::core::{Neocortex, NeocortexSnapshot};
use crate::decoder::OnlineDecoder;
use crate::discrete_memory::{DiscreteMemorySnapshot, DiscreteSequenceMemory, SDR};
use crate::encoding::{SparseProjection, drive_to_sdr_indices};
use crate::graph_salience::{GraphSalienceHead, GraphSalienceSnapshot};
use crate::route_head::{
    ROUTE_CLASSES, ROUTE_DIM, RouteHeadConfig, RouteHeadKind, RouteHeadSnapshot, TinymindRouteHead,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::time::Instant;

/// Snapshot format version written by [`CortexObserver::save`].
pub const OBSERVER_SNAPSHOT_VERSION: u32 = 2;

/// Zstandard frame magic bytes (little-endian `0xFD2FB528`).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Zstandard compression level used for observer snapshots.
const SNAPSHOT_ZSTD_LEVEL: i32 = 3;

/// Columns in the observer's discrete sequence memory (novelty estimation).
const NOVELTY_COLUMNS: usize = 512;

/// Active bits per novelty SDR.
const NOVELTY_ACTIVE_BITS: usize = 20;

/// Dimension of the fixed-size projected signature stored in the familiarity trace.
const FAMILIARITY_DIM: usize = 256;

/// Maximum number of distinct recent patterns retained in the familiarity trace.
const FAMILIARITY_CAPACITY: usize = 512;

/// Cosine similarity floor below which a projected pattern is treated as novel.
/// Absorbs random-projection noise between orthogonal inputs even at full capacity.
const FAMILIARITY_SIMILARITY_FLOOR: f32 = 0.25;

/// Similarity threshold above which an incoming pattern refreshes an existing
/// trace entry instead of occupying a new slot.
const FAMILIARITY_DEDUP_THRESHOLD: f32 = 0.999;

/// Weight of HTM temporal sequence anomaly relative to static pattern familiarity.
/// Keeps exact repeats low on the first repetition while still rewarding learned
/// temporal transitions.
const SEQUENCE_NOVELTY_WEIGHT: f32 = 0.15;

/// Norm of the excitatory window-count vector seen by the readout.
const FEATURE_NORM: f32 = 8.0;

/// Signals produced by one observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CortexSignals {
    /// False when the network was too silent to trust; callers must then
    /// ignore every other field.
    pub healthy: bool,
    /// Readout probabilities over routes, indexed like the labels passed to
    /// [`CortexObserver::train_route`]. Sums to 1.
    pub route_probs: Vec<f32>,
    /// 0 means a familiar input pattern, 1 means never seen before.
    pub novelty: f32,
    /// Mean population firing rate over the observation window.
    pub population_rate_hz: f32,
    /// Fraction of neurons that spiked at least once during the window.
    pub active_fraction: f32,
    /// Wall-clock time spent in [`CortexObserver::observe`].
    pub latency_ms: f32,
}

impl CortexSignals {
    /// Signals for an observation that produced no usable activity.
    pub fn unhealthy(num_routes: usize) -> Self {
        let n = num_routes.max(1);
        Self {
            healthy: false,
            route_probs: vec![1.0 / n as f32; n],
            novelty: 0.0,
            population_rate_hz: 0.0,
            active_fraction: 0.0,
            latency_ms: 0.0,
        }
    }

    /// Index of the most probable route, or `None` when unhealthy.
    pub fn top_route(&self) -> Option<usize> {
        if !self.healthy {
            return None;
        }
        self.route_probs
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
    }
}

/// Observer configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ObserverConfig {
    /// Number of routes the readout distinguishes.
    pub num_routes: usize,
    /// Simulation steps per observation.
    pub steps_per_observation: usize,
    /// Seed for all randomness (projection, initial weights, network).
    pub seed: u64,
    /// Minimum active fraction for an observation to count as healthy.
    pub healthy_min_active_fraction: f32,
    /// Learning rate for supervised route training.
    pub route_learning_rate: f32,
    /// Fraction of L4 excitatory cells driven by one input.
    pub input_sparsity: f32,
    /// Peak feedforward drive amplitude (nS) for the strongest L4 winner.
    pub drive_ns: f32,
    /// Probability of the somatic L2/3→L5 feedforward projection. Without it
    /// L5 cannot reach threshold, so the route readout would see nothing.
    pub deep_feedforward_probability: f32,
    /// Peak apical (context) drive amplitude (nS) for L2/3 and L5. Apical
    /// input alone stays subthreshold; it biases which deep cells the
    /// feedforward cascade recruits.
    pub context_drive_ns: f32,
    /// Number of L4 excitatory projection units (at least one).
    pub l4_excitatory: usize,
    /// Online routing head selection and hyperparameters.
    /// Defaults to `SnnLinear` for backwards compatibility.
    #[serde(default)]
    pub route_head: RouteHeadConfig,
}

impl Default for ObserverConfig {
    fn default() -> Self {
        Self {
            num_routes: 2,
            steps_per_observation: 100,
            seed: 42,
            healthy_min_active_fraction: 0.02,
            route_learning_rate: 0.005,
            input_sparsity: 0.3,
            drive_ns: 16.0,
            deep_feedforward_probability: 0.5,
            context_drive_ns: 6.0,
            l4_excitatory: 128,
            route_head: RouteHeadConfig::default(),
        }
    }
}

impl ObserverConfig {
    /// Biophysical configuration of the observer's network.
    fn biophysical(&self) -> BiophysicalConfig {
        BiophysicalConfig {
            seed: self.seed,
            num_classes: self.num_routes.max(1),
            p_l23_l5_soma: self.deep_feedforward_probability,
            l4_excitatory: self.l4_excitatory.max(1),
            ..Default::default()
        }
    }

    /// Discrete sequence memory configuration used for novelty.
    fn discrete(&self) -> DiscreteMemoryConfig {
        DiscreteMemoryConfig {
            sdr_dimensions: NOVELTY_COLUMNS,
            num_columns: NOVELTY_COLUMNS,
            active_bits: NOVELTY_ACTIVE_BITS,
            global_inhibition: NOVELTY_ACTIVE_BITS,
            activation_threshold: NOVELTY_ACTIVE_BITS.min(12),
            cells_per_column: 8,
            ..Default::default()
        }
    }
}

/// Persisted observer state.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ObserverSnapshot {
    version: u32,
    config: ObserverConfig,
    network: NeocortexSnapshot,
    discrete: DiscreteMemorySnapshot,
    readout_weights: Vec<Vec<f32>>,
    readout_bias: Vec<f32>,
    dopamine: f32,
    observations: u64,
    #[serde(default)]
    familiarity_trace: VecDeque<Vec<f32>>,
    #[serde(default)]
    route_head_state: Option<RouteHeadSnapshot>,
    #[serde(default)]
    graph_salience_state: Option<GraphSalienceSnapshot>,
}

/// Runs the cortex for observation and learning.
pub struct CortexObserver {
    config: ObserverConfig,
    network: Neocortex,
    discrete: DiscreteSequenceMemory,
    projection: SparseProjection,
    context_projection: SparseProjection,
    familiarity_projection: SparseProjection,
    familiarity_trace: VecDeque<Vec<f32>>,
    readout: OnlineDecoder,
    route_head: TinymindRouteHead,
    graph_salience: GraphSalienceHead,
    feature_indices: Vec<usize>,
    last_features: Vec<f32>,
    last_route_features: Option<[f32; ROUTE_DIM]>,
    observations: u64,
}

impl CortexObserver {
    /// Create an observer with a fresh network.
    pub fn new(config: ObserverConfig) -> Result<Self> {
        let biophysical = config.biophysical();
        let neocortex_config = NeocortexConfig {
            biophysical: biophysical.clone(),
            steps_per_agent_step: config.steps_per_observation.max(1),
            learning_enabled: true,
            telemetry_enabled: false,
            ..Default::default()
        };
        let mut network = Neocortex::new(biophysical, neocortex_config)?;
        network.build_column();

        let feature_indices: Vec<usize> = network
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| n.params.neuron_type == NeuronType::Excitatory)
            .map(|(i, _)| i)
            .collect();

        let projection = SparseProjection::with_params(
            network.config.l4_excitatory,
            config.seed,
            config.input_sparsity,
            config.drive_ns,
        );
        let context_units = network.config.l23_excitatory + network.config.l5_excitatory;
        let context_projection = SparseProjection::with_params(
            context_units,
            config.seed ^ 0xFB_0001,
            config.input_sparsity,
            config.context_drive_ns,
        );
        let familiarity_projection =
            SparseProjection::new(FAMILIARITY_DIM, config.seed ^ 0xFA_0001);
        let readout = OnlineDecoder::with_seed(
            config.num_routes.max(1),
            feature_indices.clone(),
            config.route_learning_rate,
            0.0,
            config.seed ^ 0x8EAD_0001,
        );
        let discrete = DiscreteSequenceMemory::new(config.discrete(), config.seed)?;
        let route_head = TinymindRouteHead::new(config.route_head.clone(), config.seed);
        let graph_salience = GraphSalienceHead::default();
        let features = vec![0.0; feature_indices.len()];

        Ok(Self {
            config,
            network,
            discrete,
            projection,
            context_projection,
            familiarity_projection,
            familiarity_trace: VecDeque::new(),
            readout,
            route_head,
            graph_salience,
            feature_indices,
            last_features: features,
            last_route_features: None,
            observations: 0,
        })
    }

    /// Observer configuration.
    pub fn config(&self) -> &ObserverConfig {
        &self.config
    }

    /// The underlying laminar network.
    pub fn network(&self) -> &Neocortex {
        &self.network
    }

    /// Current synaptic weights, in network order (introspection and tests).
    pub fn synapse_weights(&self) -> Vec<f32> {
        self.network
            .synapses
            .iter()
            .map(|s| s.state.weight)
            .collect()
    }

    /// Normalized spike counts over all excitatory layers for the most recent
    /// observation, in network order. These are network activity, not input
    /// projection values.
    pub fn last_features(&self) -> &[f32] {
        &self.last_features
    }

    /// Run one observation window driven by `input`. Synchronous and
    /// CPU-bound; async callers should use a blocking thread.
    pub fn observe(&mut self, input: &[f32]) -> CortexSignals {
        use tracing::field::Empty;
        // The input embedding is never attached: only bounded numeric signals.
        let span = tracing::info_span!(
            "neocortex.observer.observe",
            healthy = Empty,
            novelty = Empty,
            population_rate_hz = Empty,
            active_fraction = Empty,
            latency_ms = Empty,
        );
        let _entered = span.enter();
        let signals = self.observe_window(input);
        // Only traces here: the caller owns cortex metrics at completion, so a
        // sidecar observation finishing after its timeout cannot double count.
        span.record("healthy", signals.healthy);
        span.record("novelty", f64::from(signals.novelty));
        span.record("population_rate_hz", f64::from(signals.population_rate_hz));
        span.record("active_fraction", f64::from(signals.active_fraction));
        span.record("latency_ms", f64::from(signals.latency_ms));
        signals
    }

    fn observe_window(&mut self, input: &[f32]) -> CortexSignals {
        let started = Instant::now();
        let drive = self.projection.encode(input);

        // Reset per-neuron activity and use a reproducible window RNG stream.
        // Synaptic and glial state intentionally persist, so activity may
        // drift across observations even without supervised route updates.
        self.network.reset_dynamics();
        self.network
            .set_rng_seed(self.config.seed ^ self.observations.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        self.observations += 1;

        let routes = self.config.num_routes.max(1);
        if drive.iter().all(|&v| v <= 0.0) {
            self.last_features.fill(0.0);
            self.last_route_features = None;
            let mut signals = CortexSignals::unhealthy(routes);
            signals.latency_ms = started.elapsed().as_secs_f32() * 1000.0;
            return signals;
        }

        let steps = self.config.steps_per_observation.max(1);
        self.network.set_sustained_ff_drive(&drive);
        if self.config.context_drive_ns > 0.0 {
            let context = self.context_projection.encode(input);
            self.network.set_sustained_fb_drive(&context);
        }
        let mut spiked: HashSet<usize> = HashSet::new();
        let mut total_spikes = 0usize;
        for _ in 0..steps {
            let result = self.network.step();
            total_spikes += result.spike_count;
            spiked.extend(result.spiked_neurons);
        }
        self.network.clear_sustained_drive();

        let neurons = self.network.neuron_count().max(1);
        let window_s = steps as f32 * self.network.config.dt_ms / 1000.0;
        let population_rate_hz = if window_s > 0.0 {
            total_spikes as f32 / neurons as f32 / window_s
        } else {
            0.0
        };
        let active_fraction = spiked.len() as f32 / neurons as f32;
        let healthy = active_fraction >= self.config.healthy_min_active_fraction;

        let novelty = self.observe_novelty(input, &drive);

        let features = Self::normalize_features(
            self.feature_indices
                .iter()
                // reset_dynamics clears counts at the start of each window.
                // Count every spike, not only the final decayed rate trace.
                .map(|&i| self.network.neurons[i].state.spike_count as f32)
                .collect(),
        );
        let route_features =
            self.route_head
                .encode_features(input, novelty, population_rate_hz, active_fraction);
        let route_probs = if healthy {
            if self.config.route_head.kind != RouteHeadKind::SnnLinear && routes == ROUTE_CLASSES {
                self.route_head.predict_proba(&route_features).to_vec()
            } else {
                self.readout.predict_proba(&features)
            }
        } else {
            vec![1.0 / routes as f32; routes]
        };
        self.last_features = features;
        self.last_route_features = Some(route_features);

        CortexSignals {
            healthy,
            route_probs,
            novelty,
            population_rate_hz,
            active_fraction,
            latency_ms: started.elapsed().as_secs_f32() * 1000.0,
        }
    }

    /// Scale window counts to a fixed norm, keeping their direction.
    fn normalize_features(mut features: Vec<f32>) -> Vec<f32> {
        let norm = features.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 0.0 {
            let scale = FEATURE_NORM / norm;
            for f in &mut features {
                *f *= scale;
            }
        }
        features
    }

    /// Estimate novelty by combining HTM temporal sequence anomaly with static
    /// pattern familiarity against the recent projected-input trace.
    ///
    /// HTM temporal memory predicts *transitions* (`A -> B`), so an exact repeat
    /// (`X -> A -> A`) or non-consecutive repeat (`A -> B -> A`) has never seen
    /// that transition before and scores `sequence_anomaly = 1.0`. Blending with
    /// a bounded cosine-similarity familiarity trace ensures exact repeats and
    /// close paraphrases score reliably lower than unseen orthogonal inputs
    /// while still rewarding learned sequences.
    fn observe_novelty(&mut self, input: &[f32], drive: &[f32]) -> f32 {
        let dimensions = self.discrete.config().sdr_dimensions;
        let bits = drive_to_sdr_indices(drive, dimensions, self.discrete.config().active_bits);
        let sequence_anomaly = if bits.is_empty() {
            1.0
        } else {
            let sdr = SDR::new(bits, dimensions);
            self.discrete.tick(&sdr).anomaly_score.clamp(0.0, 1.0)
        };
        let familiarity_novelty = self.observe_familiarity(input);
        (SEQUENCE_NOVELTY_WEIGHT * sequence_anomaly
            + (1.0 - SEQUENCE_NOVELTY_WEIGHT) * familiarity_novelty)
            .clamp(0.0, 1.0)
    }

    /// Score `input` against the recent familiarity trace (0 = exact repeat,
    /// 1 = unseen/orthogonal) and record its normalized signature afterward.
    fn observe_familiarity(&mut self, input: &[f32]) -> f32 {
        let mut sig = self.familiarity_projection.project(input);
        let norm = sig.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm <= 0.0 || !norm.is_finite() {
            return 1.0;
        }
        for v in &mut sig {
            *v /= norm;
        }

        let mut best_idx: Option<usize> = None;
        let mut max_sim = f32::NEG_INFINITY;
        for (idx, prev) in self.familiarity_trace.iter().enumerate() {
            if prev.len() != sig.len() {
                continue;
            }
            let sim: f32 = sig.iter().zip(prev).map(|(a, b)| a * b).sum();
            if sim > max_sim {
                max_sim = sim;
                best_idx = Some(idx);
            }
        }

        let familiarity = if best_idx.is_some() {
            ((max_sim - FAMILIARITY_SIMILARITY_FLOOR) / (1.0 - FAMILIARITY_SIMILARITY_FLOOR))
                .clamp(0.0, 1.0)
        } else {
            0.0
        };

        if let Some(idx) = best_idx
            && max_sim >= FAMILIARITY_DEDUP_THRESHOLD
        {
            if let Some(entry) = self.familiarity_trace.remove(idx) {
                self.familiarity_trace.push_back(entry);
            }
        } else {
            if self.familiarity_trace.len() >= FAMILIARITY_CAPACITY {
                self.familiarity_trace.pop_front();
            }
            self.familiarity_trace.push_back(sig);
        }

        1.0 - familiarity
    }

    /// Supervised label for the most recent observation.
    pub fn train_route(&mut self, route: usize) {
        let _span = tracing::info_span!("neocortex.observer.train_route", route).entered();
        let routes = self.config.num_routes.max(1);
        if route >= routes || self.last_features.is_empty() {
            return;
        }
        if self.config.route_head.kind != RouteHeadKind::SnnLinear && routes == ROUTE_CLASSES {
            if let Some(ref route_features) = self.last_route_features {
                self.route_head.train(route_features, route);
            }
        } else {
            let features = self.last_features.clone();
            self.readout.update(&features, route);
        }
    }

    /// Lightweight per-step routing prediction directly on the `tinymind` head
    /// without running a full SNN tick. Returns `([P(fast), P(main)], [fast_count, main_count])`.
    pub fn predict_route_for_embedding(
        &self,
        input: &[f32],
        novelty: f32,
        population_rate_hz: f32,
        active_fraction: f32,
    ) -> ([f32; ROUTE_CLASSES], [u32; ROUTE_CLASSES]) {
        if self.config.route_head.kind == RouteHeadKind::SnnLinear
            || self.config.num_routes != ROUTE_CLASSES
        {
            return ([0.5, 0.5], [0, 0]);
        }
        let features =
            self.route_head
                .encode_features(input, novelty, population_rate_hz, active_fraction);
        (
            self.route_head.predict_proba(&features),
            self.route_head.class_counts(),
        )
    }

    /// Lightweight per-step supervised online update directly on the `tinymind` head.
    pub fn train_route_for_embedding(
        &mut self,
        input: &[f32],
        novelty: f32,
        population_rate_hz: f32,
        active_fraction: f32,
        route: usize,
    ) {
        if self.config.route_head.kind == RouteHeadKind::SnnLinear
            || self.config.num_routes != ROUTE_CLASSES
            || route >= ROUTE_CLASSES
        {
            return;
        }
        let features =
            self.route_head
                .encode_features(input, novelty, population_rate_hz, active_fraction);
        self.route_head.train(&features, route);
    }

    /// Scalar reinforcement in `[-1, 1]` for the most recent observation.
    pub fn reward(&mut self, reward: f32) {
        let _span =
            tracing::info_span!("neocortex.observer.reward", reward = f64::from(reward)).entered();
        self.network.apply_reward(reward);
    }

    /// Snapshot of the persisted online Knowledge Graph salience head.
    pub fn graph_salience_snapshot(&self) -> GraphSalienceSnapshot {
        self.graph_salience.snapshot()
    }

    /// Replace the persisted Knowledge Graph salience head state.
    pub fn restore_graph_salience(&mut self, snap: GraphSalienceSnapshot) {
        self.graph_salience.restore(snap);
    }

    fn snapshot(&self) -> ObserverSnapshot {
        ObserverSnapshot {
            version: OBSERVER_SNAPSHOT_VERSION,
            config: self.config.clone(),
            network: self.network.snapshot(),
            discrete: self.discrete.snapshot(),
            readout_weights: self.readout.weights().to_vec(),
            readout_bias: self.readout.bias().to_vec(),
            dopamine: self.network.dopamine,
            observations: self.observations,
            familiarity_trace: self.familiarity_trace.clone(),
            route_head_state: (self.config.route_head.kind != RouteHeadKind::SnnLinear)
                .then(|| self.route_head.snapshot()),
            graph_salience_state: (self.graph_salience.updates() > 0)
                .then(|| self.graph_salience.snapshot()),
        }
    }

    /// Persist learned state to `path` as an atomically-replaced zstd-compressed snapshot.
    pub fn save(&self, path: &Path) -> Result<()> {
        let snapshot = self.snapshot();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cortex_snapshot");
        let tmp_path = parent.join(format!(
            ".{file_name}.tmp.{}.{:016x}",
            std::process::id(),
            fastrand::u64(..)
        ));

        let write_result = (|| -> Result<()> {
            let file = std::fs::File::create(&tmp_path)?;
            let buf_writer = std::io::BufWriter::new(file);
            let mut encoder = zstd::stream::Encoder::new(buf_writer, SNAPSHOT_ZSTD_LEVEL)?;
            serde_json::to_writer(&mut encoder, &snapshot)?;
            let mut buf_writer = encoder.finish()?;
            std::io::Write::flush(&mut buf_writer)?;
            buf_writer.get_ref().sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        Ok(())
    }

    /// Restore an observer saved with [`CortexObserver::save`] or a legacy
    /// uncompressed JSON snapshot.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        let snapshot: ObserverSnapshot = if bytes.starts_with(&ZSTD_MAGIC) {
            let decoder = zstd::stream::Decoder::new(bytes.as_slice())?;
            serde_json::from_reader(decoder)?
        } else {
            serde_json::from_slice(&bytes)?
        };
        anyhow::ensure!(
            snapshot.version == OBSERVER_SNAPSHOT_VERSION,
            "unsupported observer snapshot version {}",
            snapshot.version
        );
        let mut observer = Self::new(snapshot.config)?;
        observer.network.restore(snapshot.network)?;
        observer.network.set_dopamine(snapshot.dopamine);
        observer.discrete.restore(snapshot.discrete);
        observer
            .readout
            .set_weights(snapshot.readout_weights, snapshot.readout_bias);
        observer.observations = snapshot.observations;
        let mut trace = snapshot.familiarity_trace;
        while trace.len() > FAMILIARITY_CAPACITY {
            trace.pop_front();
        }
        observer.familiarity_trace = trace;
        if let Some(route_head_state) = snapshot.route_head_state {
            observer.route_head.restore(route_head_state);
        }
        if let Some(graph_salience_state) = snapshot.graph_salience_state {
            observer.graph_salience.restore(graph_salience_state);
        }
        Ok(observer)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Layer;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Default)]
    struct CapturedSpan {
        name: &'static str,
        fields: BTreeMap<String, String>,
    }

    impl tracing::field::Visit for CapturedSpan {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.fields
                .insert(field.name().into(), format!("{value:?}"));
        }
    }

    #[derive(Clone, Default)]
    struct SpanCapture(Arc<Mutex<Vec<CapturedSpan>>>);

    impl Subscriber for SpanCapture {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let mut span = CapturedSpan {
                name: attrs.metadata().name(),
                ..Default::default()
            };
            attrs.record(&mut span);
            let mut spans = self.0.lock().unwrap();
            spans.push(span);
            Id::from_u64(spans.len() as u64)
        }

        fn record(&self, id: &Id, values: &Record<'_>) {
            values.record(&mut self.0.lock().unwrap()[id.into_u64() as usize - 1]);
        }

        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, _: &Event<'_>) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    #[test]
    fn test_observe_span_reports_signals_without_input() {
        let capture = SpanCapture::default();
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let signals = tracing::subscriber::with_default(capture.clone(), || {
            [
                observer.observe(&vector(3, 384)),
                observer.observe(&vec![0.0; 384]),
            ]
        });
        assert!(signals[0].healthy);
        assert!(!signals[1].healthy);
        let spans = capture.0.lock().unwrap();
        assert_eq!(spans.len(), 2);
        for (span, signals) in spans.iter().zip(signals) {
            assert_eq!(span.name, "neocortex.observer.observe");
            assert_eq!(
                span.fields.len(),
                5,
                "only safe signal fields: {:?}",
                span.fields
            );
            assert_eq!(span.fields["healthy"], signals.healthy.to_string());
            for (field, expected) in [
                ("novelty", signals.novelty),
                ("population_rate_hz", signals.population_rate_hz),
                ("active_fraction", signals.active_fraction),
                ("latency_ms", signals.latency_ms),
            ] {
                let value: f64 = span.fields[field].parse().unwrap();
                assert!(value.is_finite());
                assert!((value - f64::from(expected)).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn test_learning_feedback_emits_numeric_spans() {
        let capture = SpanCapture::default();
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        observer.observe(&vector(4, 384));
        tracing::subscriber::with_default(capture.clone(), || {
            observer.train_route(1);
            observer.reward(0.5);
        });
        let spans = capture.0.lock().unwrap();
        let names: Vec<_> = spans.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "neocortex.observer.train_route",
                "neocortex.observer.reward"
            ]
        );
        assert_eq!(spans[0].fields.len(), 1, "{:?}", spans[0].fields);
        assert_eq!(spans[0].fields["route"], "1");
        assert_eq!(spans[1].fields.len(), 1, "{:?}", spans[1].fields);
        assert_eq!(spans[1].fields["reward"].parse::<f64>().unwrap(), 0.5);
    }

    fn vector(seed: u64, dim: usize) -> Vec<f32> {
        let mut rng = fastrand::Rng::with_seed(seed);
        (0..dim).map(|_| rng.f32() * 2.0 - 1.0).collect()
    }

    /// Class samples: a shared prototype plus per-sample noise.
    fn class_sample(prototype: &[f32], seed: u64, noise: f32) -> Vec<f32> {
        let mut rng = fastrand::Rng::with_seed(seed);
        prototype
            .iter()
            .map(|v| v + noise * (rng.f32() * 2.0 - 1.0))
            .collect()
    }

    #[test]
    fn test_observe_zero_input_is_unhealthy() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let signals = observer.observe(&vec![0.0; 384]);
        assert!(!signals.healthy);
        assert_eq!(signals.top_route(), None);
        assert_eq!(signals.active_fraction, 0.0);
        assert_eq!(signals.population_rate_hz, 0.0);
    }

    #[test]
    fn test_observe_real_input_is_healthy_and_active() {
        let config = ObserverConfig::default();
        let min_active = config.healthy_min_active_fraction;
        let mut observer = CortexObserver::new(config).unwrap();
        let signals = observer.observe(&vector(3, 384));
        assert!(signals.healthy, "signals: {signals:?}");
        assert!(
            signals.population_rate_hz > 0.0,
            "rate {}",
            signals.population_rate_hz
        );
        assert!(
            signals.active_fraction >= min_active,
            "active fraction {}",
            signals.active_fraction
        );
        assert!(signals.latency_ms > 0.0);
        let sum: f32 = signals.route_probs.iter().sum();
        assert!((sum - 1.0).abs() < 1e-4);
        assert!((0.0..=1.0).contains(&signals.novelty));
    }

    #[test]
    fn test_observe_is_deterministic_and_input_dependent() {
        let a = CortexObserver::new(ObserverConfig::default())
            .unwrap()
            .observe(&vector(5, 384));
        let b = CortexObserver::new(ObserverConfig::default())
            .unwrap()
            .observe(&vector(5, 384));
        assert_eq!(a.active_fraction, b.active_fraction);
        assert_eq!(a.route_probs, b.route_probs);

        let c = CortexObserver::new(ObserverConfig::default())
            .unwrap()
            .observe(&vector(6, 384));
        assert_ne!(a.active_fraction, c.active_fraction);
    }

    #[test]
    fn test_observe_accepts_any_input_dimension() {
        for dim in [8usize, 64, 384, 1536] {
            let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
            let signals = observer.observe(&vector(dim as u64, dim));
            assert!(signals.healthy, "dim {dim}: {signals:?}");
        }
    }

    #[test]
    fn test_novelty_drops_for_repeats_and_rises_for_new_input() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let familiar = vector(21, 384);
        let mut last = 1.0;
        for _ in 0..8 {
            last = observer.observe(&familiar).novelty;
        }
        let novel = observer.observe(&vector(22, 384)).novelty;
        assert!(last < 0.5, "repeat novelty stayed high: {last}");
        assert!(
            novel > last,
            "novel input not more novel: {novel} vs {last}"
        );
    }

    #[test]
    fn test_train_route_separates_two_patterns() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let a = vector(31, 384);
        let b = vector(32, 384);
        // The smaller SGD step trades quick confidence for generalization.
        for _ in 0..12 {
            observer.observe(&a);
            observer.train_route(0);
            observer.observe(&b);
            observer.train_route(1);
        }
        let pa = observer.observe(&a).route_probs;
        let pb = observer.observe(&b).route_probs;
        assert!(pa[0] > 0.7, "class 0 probs {pa:?}");
        assert!(pb[1] > 0.7, "class 1 probs {pb:?}");
    }

    #[test]
    fn test_route_learning_generalizes_to_held_out_samples() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let proto_a = vector(41, 384);
        let proto_b = vector(42, 384);
        let noise = 0.25;

        for epoch in 0..4u64 {
            for i in 0..10u64 {
                let sample_a = class_sample(&proto_a, 1000 + i, noise);
                observer.observe(&sample_a);
                observer.train_route(0);
                let sample_b = class_sample(&proto_b, 2000 + i, noise);
                observer.observe(&sample_b);
                observer.train_route(1);
            }
            let _ = epoch;
        }

        let mut correct = 0;
        let mut total = 0;
        for i in 0..10u64 {
            let held_a = class_sample(&proto_a, 5000 + i, noise);
            if observer.observe(&held_a).top_route() == Some(0) {
                correct += 1;
            }
            total += 1;
            let held_b = class_sample(&proto_b, 6000 + i, noise);
            if observer.observe(&held_b).top_route() == Some(1) {
                correct += 1;
            }
            total += 1;
        }
        let accuracy = correct as f32 / total as f32;
        assert!(accuracy > 0.8, "held-out accuracy {accuracy}");
    }

    #[test]
    fn test_reward_changes_synaptic_weights() {
        fn weights_after(reward: Option<f32>) -> Vec<f32> {
            let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
            let input = vector(51, 384);
            observer.observe(&input);
            if let Some(r) = reward {
                observer.reward(r);
            }
            observer.observe(&input);
            observer.synapse_weights()
        }
        let plain = weights_after(None);
        let rewarded = weights_after(Some(1.0));
        let changed = plain
            .iter()
            .zip(&rewarded)
            .filter(|(a, b)| (*a - *b).abs() > 1e-6)
            .count();
        assert!(changed > 0, "reward left every weight untouched");
    }

    #[test]
    fn test_save_load_round_trip_reproduces_signals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observer.json");

        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let a = vector(61, 384);
        let b = vector(62, 384);
        for _ in 0..4 {
            observer.observe(&a);
            observer.train_route(0);
            observer.observe(&b);
            observer.train_route(1);
        }
        observer.save(&path).unwrap();

        let probe = vector(63, 384);
        let expected = observer.observe(&probe);

        let mut restored = CortexObserver::load(&path).unwrap();
        let actual = restored.observe(&probe);

        assert_eq!(expected.healthy, actual.healthy);
        assert_eq!(expected.route_probs, actual.route_probs);
        assert_eq!(expected.active_fraction, actual.active_fraction);
        assert_eq!(expected.population_rate_hz, actual.population_rate_hz);
        assert_eq!(expected.novelty, actual.novelty);
    }

    #[test]
    fn test_load_rejects_other_snapshot_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observer.zst");
        let observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        observer.save(&path).unwrap();
        let raw_bytes = zstd::decode_all(std::fs::File::open(&path).unwrap()).unwrap();
        let raw = String::from_utf8(raw_bytes).unwrap();
        let bumped = raw.replacen(
            &format!("\"version\":{OBSERVER_SNAPSHOT_VERSION}"),
            "\"version\":999",
            1,
        );
        assert_ne!(raw, bumped, "snapshot does not record its version");

        // Reject legacy uncompressed wrong-version snapshot.
        std::fs::write(&path, &bumped).unwrap();
        assert!(CortexObserver::load(&path).is_err());

        // Reject zstd-compressed wrong-version snapshot.
        let compressed = zstd::encode_all(bumped.as_bytes(), SNAPSHOT_ZSTD_LEVEL).unwrap();
        std::fs::write(&path, compressed).unwrap();
        assert!(CortexObserver::load(&path).is_err());
    }

    #[test]
    fn test_save_load_preserves_full_observer_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observer.cortex.zst");

        let config = ObserverConfig {
            num_routes: 3,
            seed: 99,
            ..Default::default()
        };
        let mut observer = CortexObserver::new(config.clone()).unwrap();
        let a = vector(71, 384);
        let b = vector(72, 384);
        for _ in 0..3 {
            observer.observe(&a);
            observer.train_route(0);
            observer.reward(0.75);
            observer.observe(&b);
            observer.train_route(2);
            observer.reward(-0.25);
        }

        observer.save(&path).unwrap();

        // Atomic rename should leave no sibling temp files behind.
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["observer.cortex.zst"]);

        let restored = CortexObserver::load(&path).unwrap();
        assert_eq!(restored.config(), &config);
        assert_eq!(restored.observations, observer.observations);
        assert_eq!(restored.readout.weights(), observer.readout.weights());
        assert_eq!(restored.readout.bias(), observer.readout.bias());
        assert_eq!(restored.network.dopamine, observer.network.dopamine);
        assert_eq!(restored.synapse_weights(), observer.synapse_weights());
    }

    #[test]
    fn test_load_legacy_uncompressed_json_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("default.cortex.json");

        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let a = vector(81, 384);
        observer.observe(&a);
        observer.train_route(1);
        observer.reward(0.4);

        let raw_json = serde_json::to_string(&observer.snapshot()).unwrap();
        assert!(!raw_json.as_bytes().starts_with(&ZSTD_MAGIC));
        std::fs::write(&legacy_path, &raw_json).unwrap();

        let mut restored = CortexObserver::load(&legacy_path).unwrap();
        assert_eq!(restored.config(), observer.config());
        assert_eq!(restored.observations, observer.observations);
        assert_eq!(restored.readout.weights(), observer.readout.weights());
        assert_eq!(restored.readout.bias(), observer.readout.bias());
        assert_eq!(restored.network.dopamine, observer.network.dopamine);

        let probe = vector(82, 384);
        let expected = observer.observe(&probe);
        let actual = restored.observe(&probe);
        assert_eq!(expected.healthy, actual.healthy);
        assert_eq!(expected.route_probs, actual.route_probs);
        assert_eq!(expected.active_fraction, actual.active_fraction);
        assert_eq!(expected.population_rate_hz, actual.population_rate_hz);
        assert_eq!(expected.novelty, actual.novelty);
    }

    #[test]
    fn test_compressed_snapshot_is_at_least_5x_smaller_than_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("default.cortex.zst");

        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        for i in 0..4u64 {
            observer.observe(&vector(200 + i, 384));
            observer.train_route((i % 2) as usize);
            observer.reward(0.5);
        }

        let uncompressed_len = serde_json::to_vec(&observer.snapshot()).unwrap().len();
        observer.save(&path).unwrap();
        let compressed_bytes = std::fs::read(&path).unwrap();
        let compressed_len = compressed_bytes.len();

        assert!(
            compressed_bytes.starts_with(&ZSTD_MAGIC),
            "saved snapshot must start with zstd magic bytes"
        );
        let ratio = uncompressed_len as f64 / compressed_len as f64;
        assert!(
            ratio >= 5.0,
            "expected >= 5x compression ratio, got {ratio:.2}x ({uncompressed_len} -> {compressed_len} bytes)"
        );
    }

    #[test]
    fn test_observe_latency_budget() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let mut samples = Vec::new();
        for i in 0..40u64 {
            let signals = observer.observe(&vector(100 + i, 384));
            samples.push(signals.latency_ms);
        }
        samples.sort_by(f32::total_cmp);
        let p50 = samples[samples.len() / 2];
        let p95 = samples[(samples.len() as f32 * 0.95) as usize - 1];
        println!(
            "observe latency: p50={p50:.2}ms p95={p95:.2}ms max={:.2}ms",
            samples.last().unwrap()
        );
        if cfg!(not(debug_assertions)) {
            // Agents wait at most 15 ms (CortexConfig::timeout_ms) for signals.
            assert!(p95 <= 10.0, "p95 latency {p95} ms");
        }
    }

    #[test]
    fn test_readout_uses_full_window_counts_from_every_excitatory_layer() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        observer.observe(&vector(91, 384));
        let counts: Vec<f32> = observer
            .network()
            .neurons
            .iter()
            .filter(|n| n.params.neuron_type == NeuronType::Excitatory)
            .map(|n| n.state.spike_count as f32)
            .collect();
        assert_eq!(
            observer.last_features(),
            CortexObserver::normalize_features(counts)
        );
        assert_eq!(observer.last_features().len(), 128 + 128 + 64);
        for layer in [Layer::L4, Layer::L23, Layer::L5] {
            assert!(
                observer
                    .network()
                    .neurons
                    .iter()
                    .any(|n| n.params.layer == layer
                        && n.params.neuron_type == NeuronType::Excitatory
                        && n.state.spike_count > 0),
                "no excitatory activity in {layer:?}"
            );
        }
        observer.observe(&vec![0.0; 384]);
        assert!(observer.last_features().iter().all(|&v| v == 0.0));
        assert!(
            observer
                .network()
                .neurons
                .iter()
                .all(|n| n.state.spike_count == 0)
        );
    }

    #[test]
    fn test_observer_config_defaults_new_projection_population() {
        let config: ObserverConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config, ObserverConfig::default());
        let smaller = ObserverConfig {
            l4_excitatory: 64,
            ..config
        };
        let observer = CortexObserver::new(smaller).unwrap();
        assert_eq!(observer.last_features().len(), 64 + 128 + 64);
    }

    /// Construct a unit vector with an exact cosine similarity `target_cos` to `base`.
    fn paraphrase_with_cosine(base: &[f32], noise_seed: u64, target_cos: f32) -> Vec<f32> {
        let norm_base = base.iter().map(|v| v * v).sum::<f32>().sqrt();
        let u: Vec<f32> = base.iter().map(|v| v / norm_base).collect();
        let raw = vector(noise_seed, base.len());
        let dot: f32 = raw.iter().zip(&u).map(|(a, b)| a * b).sum();
        let mut ortho: Vec<f32> = raw.iter().zip(&u).map(|(r, ui)| r - dot * ui).collect();
        let norm_ortho = ortho.iter().map(|v| v * v).sum::<f32>().sqrt();
        for v in &mut ortho {
            *v /= norm_ortho;
        }
        let sin = (1.0 - target_cos * target_cos).max(0.0).sqrt();
        u.iter()
            .zip(&ortho)
            .map(|(ui, oi)| target_cos * ui + sin * oi)
            .collect()
    }

    #[test]
    fn test_novel_orthogonal_inputs_report_high_novelty() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        // Construct pairwise-orthogonal unit basis blocks in 384 dims.
        for i in 0..8usize {
            let mut input = vec![0.0f32; 384];
            for slot in &mut input[i * 48..(i + 1) * 48] {
                *slot = 1.0;
            }
            let signals = observer.observe(&input);
            assert!(signals.healthy, "orthogonal input {i} unhealthy");
            assert!(
                signals.novelty > 0.7,
                "orthogonal input {i} novelty too low: {}",
                signals.novelty
            );
        }
    }

    #[test]
    fn test_exact_consecutive_and_non_consecutive_repeats_report_low_novelty() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let prompt_a = vector(201, 384);
        let prompt_b = vector(202, 384);
        let prompt_c = vector(203, 384);

        // Turn 1 (A), Turn 2 (B): both unseen.
        let turn1 = observer.observe(&prompt_a).novelty;
        let turn2 = observer.observe(&prompt_b).novelty;
        assert!(turn1 > 0.7, "first observation novelty {turn1}");
        assert!(turn2 > 0.7, "second distinct observation novelty {turn2}");

        // Turn 3: exact consecutive repeat of Turn 2 (the v1.3.0 regression scenario).
        let consecutive_repeat = observer.observe(&prompt_b).novelty;
        assert!(
            consecutive_repeat < 0.3,
            "consecutive repeat novelty stayed high: {consecutive_repeat}"
        );

        // Turn 4: novel prompt C.
        let turn4 = observer.observe(&prompt_c).novelty;
        assert!(turn4 > 0.7, "novel prompt C novelty {turn4}");

        // Turn 5: non-consecutive exact repeat of Turn 1 (A).
        let non_consecutive_repeat = observer.observe(&prompt_a).novelty;
        assert!(
            non_consecutive_repeat < 0.3,
            "non-consecutive repeat novelty stayed high: {non_consecutive_repeat}"
        );
    }

    #[test]
    fn test_close_paraphrases_score_lower_than_novel_inputs() {
        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let anchor = vector(301, 384);
        let para_95 = paraphrase_with_cosine(&anchor, 302, 0.95);
        let para_88 = paraphrase_with_cosine(&anchor, 303, 0.88);
        let novel = vector(304, 384);

        let initial = observer.observe(&anchor).novelty;
        assert!(initial > 0.7, "anchor initial novelty {initial}");

        let exact = observer.observe(&anchor).novelty;
        let novel_score = observer.observe(&novel).novelty;

        // Evaluate paraphrases on fresh clones of the post-anchor state so
        // earlier paraphrases do not bias later ones.
        let mut obs_95 = CortexObserver::new(ObserverConfig::default()).unwrap();
        obs_95.observe(&anchor);
        let score_95 = obs_95.observe(&para_95).novelty;

        let mut obs_88 = CortexObserver::new(ObserverConfig::default()).unwrap();
        obs_88.observe(&anchor);
        let score_88 = obs_88.observe(&para_88).novelty;

        assert!(exact < 0.3, "exact repeat novelty {exact}");
        assert!(novel_score > 0.7, "novel input novelty {novel_score}");
        assert!(
            exact < score_95 && score_95 < novel_score,
            "expected exact ({exact}) < para_95 ({score_95}) < novel ({novel_score})"
        );
        assert!(
            score_95 < score_88 && score_88 < novel_score,
            "expected para_95 ({score_95}) < para_88 ({score_88}) < novel ({novel_score})"
        );
    }

    #[test]
    fn test_snapshot_preserves_familiarity_and_loads_legacy_v2() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("familiarity.json");

        let seen = vector(401, 384);
        let unseen = vector(402, 384);

        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let first = observer.observe(&seen).novelty;
        assert!(first > 0.7, "initial novelty {first}");
        observer.save(&path).unwrap();

        // Reloading must remember `seen` as familiar and `unseen` as novel.
        let mut restored = CortexObserver::load(&path).unwrap();
        let repeat_after_load = restored.observe(&seen).novelty;
        let novel_after_load = restored.observe(&unseen).novelty;
        assert!(
            repeat_after_load < 0.3,
            "repeat after load lost familiarity: {repeat_after_load}"
        );
        assert!(
            novel_after_load > 0.7,
            "novel after load scored too low: {novel_after_load}"
        );

        // Legacy v2 snapshot without `familiarity_trace` must still load cleanly.
        let mut value: serde_json::Value = serde_json::to_value(observer.snapshot()).unwrap();
        let removed = value.as_object_mut().unwrap().remove("familiarity_trace");
        assert!(
            removed.is_some(),
            "snapshot should include familiarity_trace"
        );
        let legacy_path = dir.path().join("legacy_v2.json");
        std::fs::write(&legacy_path, serde_json::to_string(&value).unwrap()).unwrap();
        let mut legacy = CortexObserver::load(&legacy_path).unwrap();
        assert!(legacy.observe(&unseen).healthy);
    }

    #[test]
    fn tinymind_route_heads_persist_and_restore_bit_identically() {
        for kind in [
            RouteHeadKind::TinymindDense,
            RouteHeadKind::TinymindPrototype,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("tinymind.cortex.zst");
            let mut observer = CortexObserver::new(ObserverConfig {
                seed: 42,
                route_head: RouteHeadConfig {
                    kind,
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();

            let mut fast = vec![0.0f32; 64];
            let mut main = vec![0.0f32; 64];
            for i in 0..32 {
                fast[i] = 1.0;
                main[32 + i] = 1.0;
            }
            for _ in 0..4 {
                observer.observe(&fast);
                observer.train_route(0);
                observer.observe(&main);
                observer.train_route(1);
            }
            observer.save(&path).unwrap();

            let mut restored = CortexObserver::load(&path).unwrap();
            let expected_fast = observer.observe(&fast);
            let actual_fast = restored.observe(&fast);
            assert_eq!(expected_fast.route_probs, actual_fast.route_probs);
            assert!(
                actual_fast.route_probs[0] > 0.6,
                "kind={kind:?} expected fast prob > 0.6, got {:?}",
                actual_fast.route_probs
            );

            let expected_main = observer.observe(&main);
            let actual_main = restored.observe(&main);
            assert_eq!(expected_main.route_probs, actual_main.route_probs);
            assert!(
                actual_main.route_probs[1] > 0.6,
                "kind={kind:?} expected main prob > 0.6, got {:?}",
                actual_main.route_probs
            );

            // A zero-drive observation must invalidate cached route features so a
            // subsequent train_route call does not mis-label the prior observation.
            observer.observe(&fast);
            let before = serde_json::to_value(observer.route_head.snapshot()).unwrap();
            let zero_sig = observer.observe(&vec![0.0f32; 64]);
            assert!(!zero_sig.healthy);
            observer.train_route(1);
            let after = serde_json::to_value(observer.route_head.snapshot()).unwrap();
            assert_eq!(
                before, after,
                "kind={kind:?} zero-drive train_route mutated prior pattern weights"
            );
        }
    }

    #[test]
    fn graph_salience_persists_and_restores_across_cortex_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("salience.cortex.zst");

        let mut observer = CortexObserver::new(ObserverConfig::default()).unwrap();
        let mut head = GraphSalienceHead::default();
        let file_hub = [0.9, 1.0, 0.9, 0.9, 0.5, 1.0, 0.0, 0.0, 0.0, 1.0, 0.5, 1.0];
        let noise_node = [0.1, 0.3, 0.2, 0.1, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 1.0];
        for _ in 0..6 {
            head.train(&file_hub, true);
            head.train(&noise_node, false);
        }
        let expected_score = head.score(&file_hub);
        observer.restore_graph_salience(head.snapshot());
        observer.save(&path).unwrap();

        let restored = CortexObserver::load(&path).unwrap();
        let mut restored_head = GraphSalienceHead::default();
        restored_head.restore(restored.graph_salience_snapshot());
        assert_eq!(restored_head.updates(), 12);
        assert_eq!(restored_head.score(&file_hub), expected_score);

        // Legacy v2 snapshot without `graph_salience_state` must still load cleanly.
        let mut value: serde_json::Value = serde_json::to_value(observer.snapshot()).unwrap();
        assert!(
            value
                .as_object_mut()
                .unwrap()
                .remove("graph_salience_state")
                .is_some()
        );
        let legacy_path = dir.path().join("legacy_salience.json");
        std::fs::write(&legacy_path, serde_json::to_string(&value).unwrap()).unwrap();
        let legacy = CortexObserver::load(&legacy_path).unwrap();
        assert_eq!(legacy.graph_salience_snapshot().updates, 0);
    }
}
