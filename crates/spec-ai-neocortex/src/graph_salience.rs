//! Knowledge Graph salience reranker built on `tinymind::head::DenseHead`.
//!
//! Scores candidate repository files / graph hubs using a 10-feature lexical,
//! semantic, structural, and git-history vector initialized with frozen weights
//! calibrated via 5-fold repo-grouped cross-validation across 53 repositories.
//!
//! Online adaptation via [`GraphSalienceHead::train`] is strictly opt-in behind
//! `CortexConfig::graph_salience_enabled` (default `false`).

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tinymind::head::{DenseHead, SoftmaxCrossEntropyLoss};

/// Fixed 10-feature vector for Stage-2 `[Repo Graph]` salience reranking:
/// `[bm25_z, blink_glob_z, blink_chunk_z, rrf_local, exact_path_hit,
///   basename_hit, touch_norm, recency_decay, path_depth, test_mismatch]`
pub const SALIENCE_DIM: usize = 10;

/// Binary salience classes: `0 = ignored`, `1 = useful`.
pub const SALIENCE_CLASSES: usize = 2;

/// Default `test_mismatch` weight (`0.0`: no test-file penalty so coding agents
/// can freely edit tests).
pub const DEFAULT_TEST_MISMATCH_WEIGHT: f32 = 0.0;

/// Full-feature 53-repo calibrated `test_mismatch` weight (`-1.2185`).
pub const CALIBRATED_TEST_MISMATCH_WEIGHT: f32 = -1.2185;

/// Frozen 53-repo-calibrated mean 5-fold CV weights with `test_mismatch = 0.0`
/// (default for coding agents).
pub const CALIBRATED_WEIGHTS_NO_TEST_PENALTY: [f32; SALIENCE_DIM] = [
    1.0977,  // 0: bm25_z
    0.1939,  // 1: blink_glob_z
    -0.0647, // 2: blink_chunk_z
    1.5963,  // 3: rrf_local
    1.2060,  // 4: exact_path_hit
    1.6959,  // 5: basename_hit
    1.6136,  // 6: touch_norm
    0.9109,  // 7: recency_decay
    0.9224,  // 8: path_depth
    0.0,     // 9: test_mismatch
];

/// Frozen 53-repo-calibrated mean 5-fold CV weights with the full `test_mismatch`
/// penalty (`-1.2185`).
pub const CALIBRATED_WEIGHTS_FULL: [f32; SALIENCE_DIM] = [
    1.0621,  // 0: bm25_z
    0.1625,  // 1: blink_glob_z
    -0.0069, // 2: blink_chunk_z
    1.6347,  // 3: rrf_local
    1.1607,  // 4: exact_path_hit
    1.6445,  // 5: basename_hit
    1.5785,  // 6: touch_norm
    0.8987,  // 7: recency_decay
    1.0142,  // 8: path_depth
    -1.2185, // 9: test_mismatch
];

/// Serializable state of [`GraphSalienceHead`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphSalienceSnapshot {
    pub weights: Vec<Vec<f32>>,
    pub biases: Vec<f32>,
    pub updates: u64,
}

/// Compact allocation-free `tinymind` 10d salience reranker (`DenseHead<f32, 10, 2>`).
pub struct GraphSalienceHead {
    dense: DenseHead<f32, SALIENCE_DIM, SALIENCE_CLASSES>,
    learning_rate: f32,
    updates: u64,
}

impl Default for GraphSalienceHead {
    fn default() -> Self {
        Self::new(0.15)
    }
}

impl GraphSalienceHead {
    /// Create a salience head initialized with the frozen 53-repo-calibrated
    /// default weights (`test_mismatch = 0.0`).
    pub fn new(learning_rate: f32) -> Self {
        Self::with_test_mismatch_weight(learning_rate, DEFAULT_TEST_MISMATCH_WEIGHT)
    }

    /// Create a salience head with a configurable `test_mismatch` weight:
    /// - `0.0` (or non-finite): uses [`CALIBRATED_WEIGHTS_NO_TEST_PENALTY`]
    /// - `-1.2185` (or any finite non-zero value): uses [`CALIBRATED_WEIGHTS_FULL`]
    ///   with index 9 set to the requested weight (clamped to `[-4.0, 4.0]`).
    pub fn with_test_mismatch_weight(learning_rate: f32, test_mismatch_weight: f32) -> Self {
        let mut dense = DenseHead::<f32, SALIENCE_DIM, SALIENCE_CLASSES>::new();
        let positive_weights = if !test_mismatch_weight.is_finite() || test_mismatch_weight == 0.0 {
            CALIBRATED_WEIGHTS_NO_TEST_PENALTY
        } else {
            let mut weights = CALIBRATED_WEIGHTS_FULL;
            weights[9] = test_mismatch_weight.clamp(-4.0, 4.0);
            weights
        };
        let negative_weights = positive_weights.map(|v| -0.5 * v);
        dense.load_weights(&[negative_weights, positive_weights], &[0.0, 0.0]);
        Self {
            dense,
            learning_rate,
            updates: 0,
        }
    }

    /// Return the active class-1 ("useful") weight vector.
    pub fn positive_weights(&self) -> &[f32; SALIENCE_DIM] {
        &self.dense.weights[1]
    }

    /// Number of online self-supervised updates applied.
    pub fn updates(&self) -> u64 {
        self.updates
    }

    /// Predict `P(useful)` in `[0.0, 1.0]` for a candidate file or graph hub.
    ///
    /// With symmetric `[negative_weights, positive_weights]` rows (`-0.5 * w` and
    /// `w`), `probs[1] = 1 / (1 + exp(-1.5 * (w · x)))` is strictly monotonic in
    /// `w · x`.
    pub fn score(&self, features: &[f32; SALIENCE_DIM]) -> f32 {
        let clean = sanitize_features(features);
        let logits = self.dense.forward(&clean);
        let probs = SoftmaxCrossEntropyLoss::probabilities(&logits);
        if probs[1].is_finite() {
            probs[1].clamp(0.0, 1.0)
        } else {
            0.5
        }
    }

    /// Apply an opt-in self-supervised online update (`useful = true` when a
    /// recalled file/symbol was touched in `tool_log`, `false` when recalled and
    /// ignored). Callers must gate this behind `CortexConfig::graph_salience_enabled`.
    pub fn train(&mut self, features: &[f32; SALIENCE_DIM], useful: bool) {
        let clean = sanitize_features(features);
        let target = usize::from(useful);
        let lr = self.learning_rate.clamp(1e-4, 1.0);
        // Light L2 decay bounds weight magnitude across turns.
        let scale = 1.0 - lr * 0.005;
        for w in self.dense.weights.iter_mut().flatten() {
            *w *= scale;
        }
        self.dense.train_class(&clean, target, lr, None);
        self.updates = self.updates.saturating_add(1);
    }

    /// Capture serializable snapshot for persistence.
    pub fn snapshot(&self) -> GraphSalienceSnapshot {
        GraphSalienceSnapshot {
            weights: self.dense.weights.iter().map(|r| r.to_vec()).collect(),
            biases: self.dense.biases.to_vec(),
            updates: self.updates,
        }
    }

    /// Restore from a previously saved snapshot.
    ///
    /// Rejects legacy (e.g. 12d) or malformed snapshots with a descriptive error
    /// without mutating the current weights.
    pub fn restore(&mut self, snap: GraphSalienceSnapshot) -> Result<()> {
        ensure!(
            snap.weights.len() == SALIENCE_CLASSES,
            "incompatible graph salience snapshot class count: expected {}, got {}",
            SALIENCE_CLASSES,
            snap.weights.len()
        );
        ensure!(
            snap.biases.len() == SALIENCE_CLASSES,
            "incompatible graph salience snapshot bias count: expected {}, got {}",
            SALIENCE_CLASSES,
            snap.biases.len()
        );
        for (class_idx, row) in snap.weights.iter().enumerate() {
            ensure!(
                row.len() == SALIENCE_DIM,
                "incompatible graph salience snapshot dimension in row {}: expected {}, got {}",
                class_idx,
                SALIENCE_DIM,
                row.len()
            );
            if !row.iter().all(|v| v.is_finite()) {
                bail!("graph salience snapshot row {class_idx} contains non-finite weights");
            }
        }
        if !snap.biases.iter().all(|v| v.is_finite()) {
            bail!("graph salience snapshot contains non-finite biases");
        }

        let mut w_arr = [[0.0f32; SALIENCE_DIM]; SALIENCE_CLASSES];
        let mut b_arr = [0.0f32; SALIENCE_CLASSES];
        for c in 0..SALIENCE_CLASSES {
            w_arr[c].copy_from_slice(&snap.weights[c]);
            b_arr[c] = snap.biases[c];
        }
        self.dense.load_weights(&w_arr, &b_arr);
        self.updates = snap.updates;
        Ok(())
    }
}

fn sanitize_features(features: &[f32; SALIENCE_DIM]) -> [f32; SALIENCE_DIM] {
    let mut clean = [0.0f32; SALIENCE_DIM];
    for (dst, &v) in clean.iter_mut().zip(features.iter()) {
        *dst = if v.is_finite() {
            v.clamp(-6.0, 6.0)
        } else {
            0.0
        };
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_default_weights_rank_high_signal_file_above_noise_and_learn_online() {
        let mut head = GraphSalienceHead::default();
        assert_eq!(head.positive_weights(), &CALIBRATED_WEIGHTS_NO_TEST_PENALTY);

        // [bm25_z, blink_glob_z, blink_chunk_z, rrf_local, exact_path_hit,
        //  basename_hit, touch_norm, recency_decay, path_depth, test_mismatch]
        let strong_file = [2.5, 1.8, 1.5, 0.95, 1.0, 1.0, 0.6, 0.9, 0.375, 0.0];
        let weak_file = [-1.0, -0.8, -0.5, 0.20, 0.0, 0.0, 0.0, 0.0, 0.125, 0.0];

        let s_strong = head.score(&strong_file);
        let s_weak = head.score(&weak_file);
        assert!(
            s_strong > s_weak,
            "expected strong ({s_strong}) > weak ({s_weak})"
        );
        assert!((0.0..=1.0).contains(&s_strong));
        assert!((0.0..=1.0).contains(&s_weak));

        for _ in 0..8 {
            head.train(&strong_file, true);
            head.train(&weak_file, false);
        }
        assert!(head.score(&strong_file) > 0.85);
        assert!(head.score(&weak_file) < 0.35);
        assert_eq!(head.updates(), 16);

        let snap = head.snapshot();
        let mut restored = GraphSalienceHead::default();
        restored.restore(snap).expect("10d snapshot should restore");
        assert_eq!(restored.score(&strong_file), head.score(&strong_file));
        assert_eq!(restored.updates(), 16);
    }

    #[test]
    fn configurable_test_mismatch_weight_toggles_test_file_penalty() {
        let default_head = GraphSalienceHead::default();
        let penalized_head =
            GraphSalienceHead::with_test_mismatch_weight(0.15, CALIBRATED_TEST_MISMATCH_WEIGHT);

        assert_eq!(
            default_head.positive_weights(),
            &CALIBRATED_WEIGHTS_NO_TEST_PENALTY
        );
        assert_eq!(penalized_head.positive_weights(), &CALIBRATED_WEIGHTS_FULL);

        let src_file = [1.0, 0.5, 0.4, 0.8, 0.0, 0.0, 0.2, 0.3, 0.25, 0.0];
        let test_file = [1.0, 0.5, 0.4, 0.8, 0.0, 0.0, 0.2, 0.3, 0.25, 1.0];

        // Default (test_mismatch = 0.0): identical features except test_mismatch produce equal scores.
        assert!(
            (default_head.score(&src_file) - default_head.score(&test_file)).abs() < 1e-6,
            "default head should not penalize test files"
        );

        // Calibrated full (-1.2185): test_mismatch = 1.0 lowers score relative to source file.
        assert!(
            penalized_head.score(&src_file) > penalized_head.score(&test_file),
            "penalized head should rank source file above mismatched test file"
        );
    }

    #[test]
    fn restore_rejects_legacy_12d_snapshot_without_mutating_state() {
        let mut head = GraphSalienceHead::default();
        let baseline_weights = *head.positive_weights();
        let legacy_12d = GraphSalienceSnapshot {
            weights: vec![vec![0.1; 12], vec![0.2; 12]],
            biases: vec![0.0, 0.0],
            updates: 42,
        };

        let err = head
            .restore(legacy_12d)
            .expect_err("legacy 12d snapshot must be rejected");
        assert!(
            err.to_string().contains("expected 10, got 12"),
            "unexpected error: {err}"
        );
        assert_eq!(head.positive_weights(), &baseline_weights);
        assert_eq!(head.updates(), 0);
    }

    #[test]
    fn score_clamps_non_finite_features_to_zero() {
        let head = GraphSalienceHead::default();
        let dirty = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
        ];
        let zeros = [0.0; SALIENCE_DIM];
        assert_eq!(head.score(&dirty), head.score(&zeros));
    }
}
