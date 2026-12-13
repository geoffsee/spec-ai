//! Online routing heads built on `tinymind::head` (`DenseHead` and `PrototypeHead`).
//!
//! Keeps the frozen input embedding + SNN scalar telemetry (`novelty`,
//! `population_rate_hz`, `active_fraction`) in a fixed-size `[f32; ROUTE_DIM]`
//! buffer so head-only online adaptation runs with zero heap allocations and
//! negligible latency alongside the biophysical SNN observer.

use crate::encoding::SparseProjection;
use serde::{Deserialize, Serialize};
use tinymind::head::{DenseHead, PrototypeHead, SoftmaxCrossEntropyLoss};

/// Fixed embedding projection capacity for the routing head.
/// Inputs of length `<= 256` (e.g. 64d `potion-base-2M`, 256d FNV-1a vectors)
/// are copied & L2-normalized directly without distortion; wider embeddings
/// (e.g. 384d Granite R2) use a deterministic seeded sparse projection.
pub const ROUTE_EMBED_DIM: usize = 256;

/// Trailing scalar telemetry slots: `[novelty, pop_rate_norm, active_fraction, bias_unit]`.
pub const ROUTE_META_DIM: usize = 4;

/// Total fixed input dimension for `tinymind::head` classifiers.
pub const ROUTE_DIM: usize = ROUTE_EMBED_DIM + ROUTE_META_DIM;

/// Binary fast (`0`) vs. main (`1`) routing classes.
pub const ROUTE_CLASSES: usize = 2;

/// Selects which routing head computes `CortexSignals::route_probs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteHeadKind {
    /// Legacy linear readout over SNN L5 excitatory spike counts (`OnlineDecoder`).
    SnnLinear,
    /// `tinymind::head::DenseHead<f32, 260, 2>` with fused SGD + softmax cross-entropy.
    TinymindDense,
    /// `tinymind::head::PrototypeHead<f32, 260, 2>` (EMA nearest-class-mean centroids).
    #[default]
    TinymindPrototype,
}

/// Configuration for the observer's online routing head.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteHeadConfig {
    /// Which routing head implementation to use.
    pub kind: RouteHeadKind,
    /// SGD learning rate for `TinymindDense`.
    pub learning_rate: f32,
    /// L2 weight decay applied to `TinymindDense` weights on each update.
    pub weight_decay: f32,
    /// Per-class learning-rate multipliers `[fast_weight, main_weight]`.
    /// `[1.0, 1.0]` is pure unweighted cross-entropy.
    pub class_weights: [f32; ROUTE_CLASSES],
    /// Probability threshold on class 1 (`main_needed`) for binary prediction.
    pub main_threshold: f32,
    /// EMA cap (`set_maximum_count`) for `TinymindPrototype` drift tracking (`0` = unbounded).
    pub prototype_ema_cap: u16,
    /// Distance temperature for converting `TinymindPrototype` squared Euclidean
    /// distances into softmax probabilities (`-distance / temperature`).
    pub prototype_temperature: f32,
}

impl Default for RouteHeadConfig {
    fn default() -> Self {
        Self {
            kind: RouteHeadKind::TinymindPrototype,
            learning_rate: 0.3,
            weight_decay: 0.001,
            class_weights: [1.0, 1.0],
            main_threshold: 0.5,
            prototype_ema_cap: 64,
            prototype_temperature: 0.25,
        }
    }
}

/// Serializable state of a `tinymind` routing head persisted inside `ObserverSnapshot`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteHeadSnapshot {
    pub kind: RouteHeadKind,
    #[serde(default)]
    pub dense_weights: Option<Vec<Vec<f32>>>,
    #[serde(default)]
    pub dense_biases: Option<Vec<f32>>,
    #[serde(default)]
    pub prototypes: Option<Vec<Option<(Vec<f32>, u16)>>>,
}

/// Allocation-free `tinymind::head` routing classifier.
pub struct TinymindRouteHead {
    config: RouteHeadConfig,
    dense: Box<DenseHead<f32, ROUTE_DIM, ROUTE_CLASSES>>,
    dense_counts: [u32; ROUTE_CLASSES],
    prototype: Box<PrototypeHead<f32, ROUTE_DIM, ROUTE_CLASSES>>,
    overflow_projection: SparseProjection,
}

impl TinymindRouteHead {
    /// Create a fresh routing head seeded for deterministic overflow projection.
    pub fn new(config: RouteHeadConfig, seed: u64) -> Self {
        let mut prototype = Box::new(PrototypeHead::<f32, ROUTE_DIM, ROUTE_CLASSES>::new());
        if config.prototype_ema_cap > 0 {
            prototype.set_maximum_count(config.prototype_ema_cap);
        }
        Self {
            config,
            dense: Box::new(DenseHead::<f32, ROUTE_DIM, ROUTE_CLASSES>::new()),
            dense_counts: [0; ROUTE_CLASSES],
            prototype,
            overflow_projection: SparseProjection::new(ROUTE_EMBED_DIM, seed ^ 0x71A1_0001),
        }
    }

    /// Active head configuration.
    pub fn config(&self) -> &RouteHeadConfig {
        &self.config
    }

    /// Per-class observed training counts `[fast_count, main_count]`.
    pub fn class_counts(&self) -> [u32; ROUTE_CLASSES] {
        match self.config.kind {
            RouteHeadKind::TinymindPrototype => [
                u32::from(self.prototype.count(0)),
                u32::from(self.prototype.count(1)),
            ],
            RouteHeadKind::TinymindDense => self.dense_counts,
            RouteHeadKind::SnnLinear => [0, 0],
        }
    }

    /// Whether the active routing head has observed at least one training
    /// example for both classes (`0 = fast` and `1 = main`).
    pub fn has_both_classes(&self) -> bool {
        let counts = self.class_counts();
        counts[0] > 0 && counts[1] > 0
    }

    /// Encode a variable-length input embedding + SNN scalar telemetry into a
    /// fixed-size `[f32; ROUTE_DIM]` vector.
    pub fn encode_features(
        &self,
        input: &[f32],
        novelty: f32,
        population_rate_hz: f32,
        active_fraction: f32,
    ) -> [f32; ROUTE_DIM] {
        let mut out = [0.0f32; ROUTE_DIM];

        if input.len() <= ROUTE_EMBED_DIM {
            for (dst, &val) in out[..ROUTE_EMBED_DIM].iter_mut().zip(input.iter()) {
                *dst = if val.is_finite() { val } else { 0.0 };
            }
        } else {
            let projected = self.overflow_projection.project(input);
            for (dst, &val) in out[..ROUTE_EMBED_DIM].iter_mut().zip(projected.iter()) {
                *dst = if val.is_finite() { val } else { 0.0 };
            }
        }

        // L2-normalize the embedding slice in f64 so large finite f32 values
        // (e.g. 1e20) normalize cleanly without overflowing f32::MAX.
        let norm_sq: f64 = out[..ROUTE_EMBED_DIM]
            .iter()
            .map(|&v| {
                let d = f64::from(v);
                d * d
            })
            .sum();
        if norm_sq > 0.0 && norm_sq.is_finite() {
            let inv = norm_sq.sqrt().recip();
            for v in &mut out[..ROUTE_EMBED_DIM] {
                *v = (f64::from(*v) * inv) as f32;
            }
        }

        // Append bounded SNN scalar telemetry (scaled lightly so it informs
        // without drowning out the unit-norm embedding).
        let nov = if novelty.is_finite() {
            novelty.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let pop = if population_rate_hz.is_finite() {
            (population_rate_hz / 300.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let act = if active_fraction.is_finite() {
            active_fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        out[ROUTE_EMBED_DIM] = nov * 0.25;
        out[ROUTE_EMBED_DIM + 1] = pop * 0.25;
        out[ROUTE_EMBED_DIM + 2] = act * 0.25;
        out[ROUTE_EMBED_DIM + 3] = 0.25;

        out
    }

    /// Predict `[P(fast), P(main)]` probabilities for an encoded feature vector.
    pub fn predict_proba(&self, features: &[f32; ROUTE_DIM]) -> [f32; ROUTE_CLASSES] {
        match self.config.kind {
            RouteHeadKind::TinymindDense | RouteHeadKind::SnnLinear => {
                let logits = self.dense.forward(features);
                let probs = SoftmaxCrossEntropyLoss::probabilities(&logits);
                sanitize_probs(probs)
            },
            RouteHeadKind::TinymindPrototype => {
                if self.prototype.count(0) == 0 || self.prototype.count(1) == 0 {
                    return [0.5, 0.5];
                }
                let Some(d0) = self.prototype.distance(features, 0) else {
                    return [0.5, 0.5];
                };
                let Some(d1) = self.prototype.distance(features, 1) else {
                    return [0.5, 0.5];
                };
                let temp = self.config.prototype_temperature.max(1e-4);
                let logits = [-d0 / temp, -d1 / temp];
                let probs = SoftmaxCrossEntropyLoss::probabilities(&logits);
                sanitize_probs(probs)
            },
        }
    }

    /// Predict binary class (`0 = fast`, `1 = main`) using `config.main_threshold`.
    pub fn predict(&self, features: &[f32; ROUTE_DIM]) -> usize {
        let probs = self.predict_proba(features);
        usize::from(probs[1] >= self.config.main_threshold)
    }

    /// Supervised online update for `route` (`0 = fast`, `1 = main`).
    pub fn train(&mut self, features: &[f32; ROUTE_DIM], route: usize) {
        if route >= ROUTE_CLASSES {
            return;
        }
        match self.config.kind {
            RouteHeadKind::TinymindDense => self.train_dense(features, route),
            RouteHeadKind::TinymindPrototype => {
                self.prototype.learn(features, route);
            },
            RouteHeadKind::SnnLinear => {},
        }
    }

    fn train_dense(&mut self, features: &[f32; ROUTE_DIM], route: usize) {
        let weight = self.config.class_weights[route].max(0.0);
        let lr = (self.config.learning_rate * weight).max(0.0);
        if lr <= 0.0 || !lr.is_finite() {
            return;
        }
        let decay = self.config.weight_decay.clamp(0.0, 0.5);
        if decay > 0.0 {
            let scale = 1.0 - lr * decay;
            for w in self.dense.weights.iter_mut().flatten() {
                *w *= scale;
            }
        }
        self.dense.train_class(features, route, lr, None);
        self.dense_counts[route] = self.dense_counts[route].saturating_add(1);
    }

    /// Capture serializable state for `.cortex.zst` persistence.
    pub fn snapshot(&self) -> RouteHeadSnapshot {
        match self.config.kind {
            RouteHeadKind::TinymindDense => RouteHeadSnapshot {
                kind: RouteHeadKind::TinymindDense,
                dense_weights: Some(self.dense.weights.iter().map(|r| r.to_vec()).collect()),
                dense_biases: Some(self.dense.biases.to_vec()),
                prototypes: None,
            },
            RouteHeadKind::TinymindPrototype => {
                let protos = (0..ROUTE_CLASSES)
                    .map(|c| {
                        self.prototype
                            .prototype(c)
                            .map(|p| (p.to_vec(), self.prototype.count(c)))
                    })
                    .collect();
                RouteHeadSnapshot {
                    kind: RouteHeadKind::TinymindPrototype,
                    dense_weights: None,
                    dense_biases: None,
                    prototypes: Some(protos),
                }
            },
            RouteHeadKind::SnnLinear => RouteHeadSnapshot {
                kind: RouteHeadKind::SnnLinear,
                dense_weights: None,
                dense_biases: None,
                prototypes: None,
            },
        }
    }

    /// Restore state from a previously saved [`RouteHeadSnapshot`].
    pub fn restore(&mut self, snap: RouteHeadSnapshot) {
        if let (Some(weights), Some(biases)) = (snap.dense_weights, snap.dense_biases)
            && weights.len() == ROUTE_CLASSES
            && biases.len() == ROUTE_CLASSES
            && weights.iter().all(|row| row.len() == ROUTE_DIM)
        {
            let mut w_arr = [[0.0f32; ROUTE_DIM]; ROUTE_CLASSES];
            let mut b_arr = [0.0f32; ROUTE_CLASSES];
            for c in 0..ROUTE_CLASSES {
                w_arr[c].copy_from_slice(&weights[c]);
                b_arr[c] = biases[c];
            }
            self.dense.load_weights(&w_arr, &b_arr);
        }
        if let Some(protos) = snap.prototypes {
            self.prototype.clear();
            for (c, entry) in protos.into_iter().take(ROUTE_CLASSES).enumerate() {
                if let Some((vec, count)) = entry
                    && vec.len() == ROUTE_DIM
                    && count > 0
                {
                    let mut arr = [0.0f32; ROUTE_DIM];
                    arr.copy_from_slice(&vec);
                    self.prototype.set_prototype(c, &arr, count);
                }
            }
        }
    }
}

fn sanitize_probs(probs: [f32; ROUTE_CLASSES]) -> [f32; ROUTE_CLASSES] {
    if probs.iter().all(|p| p.is_finite() && *p >= 0.0) {
        let sum: f32 = probs.iter().sum();
        if sum > 0.0 && sum.is_finite() {
            return [probs[0] / sum, probs[1] / sum];
        }
    }
    [0.5, 0.5]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn separable_vectors() -> (Vec<f32>, Vec<f32>) {
        let mut fast = vec![0.0f32; 64];
        let mut main = vec![0.0f32; 64];
        for i in 0..32 {
            fast[i] = 1.0;
            main[32 + i] = 1.0;
        }
        (fast, main)
    }

    #[test]
    fn dense_head_learns_separable_routes_and_roundtrips_snapshot() {
        let cfg = RouteHeadConfig {
            kind: RouteHeadKind::TinymindDense,
            ..Default::default()
        };
        let mut head = TinymindRouteHead::new(cfg.clone(), 42);
        let (fast_raw, main_raw) = separable_vectors();
        let fast = head.encode_features(&fast_raw, 0.2, 180.0, 0.6);
        let main = head.encode_features(&main_raw, 0.9, 240.0, 0.7);

        for _ in 0..10 {
            head.train(&fast, 0);
            head.train(&main, 1);
        }

        let p_fast = head.predict_proba(&fast);
        let p_main = head.predict_proba(&main);
        assert!((p_fast[0] + p_fast[1] - 1.0).abs() < 1e-5);
        assert!(p_fast[0] > 0.7, "expected fast prob > 0.7, got {p_fast:?}");
        assert!(p_main[1] > 0.7, "expected main prob > 0.7, got {p_main:?}");
        assert_eq!(head.predict(&fast), 0);
        assert_eq!(head.predict(&main), 1);

        let snap = head.snapshot();
        let mut restored = TinymindRouteHead::new(cfg, 42);
        restored.restore(snap);
        assert_eq!(restored.predict_proba(&fast), p_fast);
        assert_eq!(restored.predict_proba(&main), p_main);
    }

    #[test]
    fn prototype_head_learns_one_shot_and_roundtrips_snapshot() {
        let cfg = RouteHeadConfig {
            kind: RouteHeadKind::TinymindPrototype,
            ..Default::default()
        };
        let mut head = TinymindRouteHead::new(cfg.clone(), 42);
        let (fast_raw, main_raw) = separable_vectors();
        let fast = head.encode_features(&fast_raw, 0.2, 180.0, 0.6);
        let main = head.encode_features(&main_raw, 0.9, 240.0, 0.7);

        // Before learning both classes, returns uniform [0.5, 0.5] without panicking.
        assert_eq!(head.predict_proba(&fast), [0.5, 0.5]);

        head.train(&fast, 0);
        assert_eq!(head.predict_proba(&fast), [0.5, 0.5]);

        head.train(&main, 1);
        let p_fast = head.predict_proba(&fast);
        let p_main = head.predict_proba(&main);
        assert!(p_fast[0] > 0.9, "expected fast prob > 0.9, got {p_fast:?}");
        assert!(p_main[1] > 0.9, "expected main prob > 0.9, got {p_main:?}");

        let snap = head.snapshot();
        let mut restored = TinymindRouteHead::new(cfg, 42);
        restored.restore(snap);
        assert_eq!(restored.predict_proba(&fast), p_fast);
        assert_eq!(restored.predict_proba(&main), p_main);
    }

    #[test]
    fn handles_wider_embeddings_and_non_finite_inputs_without_panicking() {
        let cfg = RouteHeadConfig {
            kind: RouteHeadKind::TinymindDense,
            ..Default::default()
        };
        let head = TinymindRouteHead::new(cfg, 7);
        let wide = vec![0.5f32; 384];
        let feats = head.encode_features(&wide, f32::NAN, f32::INFINITY, -1.0);
        assert!(feats.iter().all(|v| v.is_finite()));
        let probs = head.predict_proba(&feats);
        assert!((probs[0] + probs[1] - 1.0).abs() < 1e-5);

        // Large finite values must normalize to unit norm without overflowing f32.
        let huge = vec![1e20_f32; 64];
        let huge_feats = head.encode_features(&huge, 0.5, 150.0, 0.5);
        let emb_norm: f32 = huge_feats[..ROUTE_EMBED_DIM]
            .iter()
            .map(|v| v * v)
            .sum::<f32>()
            .sqrt();
        assert!((emb_norm - 1.0).abs() < 1e-5, "emb_norm={emb_norm}");
    }
}
