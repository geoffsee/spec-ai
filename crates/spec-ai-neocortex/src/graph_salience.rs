//! Online Knowledge Graph node salience reranker built on `tinymind::head::DenseHead`.
//!
//! Scores candidate graph neighbors (`File`, `Symbol`, `Fact`, `Goal`) using a
//! compact 12-feature structural + semantic vector and adapts online from
//! self-supervised turn outcomes (whether the agent actually touched or
//! referenced the recalled hub in `tool_log`).

use serde::{Deserialize, Serialize};
use tinymind::head::{DenseHead, SoftmaxCrossEntropyLoss};

/// Fixed 12-feature structural + semantic vector for graph neighbor salience:
/// `[semantic_sim, hop_depth_inv, edge_weight, recency_decay, touch_count_norm,
///   is_file, is_symbol, is_fact, is_goal, is_cross_session, cortex_novelty, bias_unit]`
pub const SALIENCE_DIM: usize = 12;

/// Binary salience classes: `0 = ignored`, `1 = useful`.
pub const SALIENCE_CLASSES: usize = 2;

/// Serializable state of [`GraphSalienceHead`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphSalienceSnapshot {
    pub weights: Vec<Vec<f32>>,
    pub biases: Vec<f32>,
    pub updates: u64,
}

/// Compact allocation-free `tinymind` online salience reranker (`~104` bytes).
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
    /// Create a salience head initialized with sensible structural priors so
    /// cold-start ranking already favors close, high-weight `File`/`Symbol` hubs
    /// before online self-supervised feedback refines the weights.
    pub fn new(learning_rate: f32) -> Self {
        let mut dense = DenseHead::<f32, SALIENCE_DIM, SALIENCE_CLASSES>::new();
        // Class 1 ("useful") positive prior on similarity, proximity, edge weight,
        // recency, touch count, File/Symbol/Fact types, and cross-session recall.
        let useful_prior: [f32; SALIENCE_DIM] = [
            0.80, // semantic_sim
            0.50, // hop_depth_inv
            0.40, // edge_weight
            0.30, // recency_decay
            0.35, // touch_count_norm
            0.45, // is_file
            0.35, // is_symbol
            0.25, // is_fact
            0.15, // is_goal
            0.20, // is_cross_session
            0.10, // cortex_novelty
            0.00, // bias_unit
        ];
        let ignored_prior = useful_prior.map(|v| -v * 0.5);
        dense.load_weights(&[ignored_prior, useful_prior], &[0.0, 0.0]);
        Self {
            dense,
            learning_rate,
            updates: 0,
        }
    }

    /// Number of online self-supervised updates applied.
    pub fn updates(&self) -> u64 {
        self.updates
    }

    /// Predict `P(useful)` in `[0.0, 1.0]` for a candidate graph neighbor.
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

    /// Apply a self-supervised online update (`useful = true` when the recalled
    /// file/symbol was touched in `tool_log`, `false` when recalled & ignored).
    pub fn train(&mut self, features: &[f32; SALIENCE_DIM], useful: bool) {
        let clean = sanitize_features(features);
        let target = usize::from(useful);
        let lr = self.learning_rate.clamp(1e-4, 1.0);
        // Light L2 regularization prevents weights from exploding over long sessions.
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
    pub fn restore(&mut self, snap: GraphSalienceSnapshot) {
        if snap.weights.len() == SALIENCE_CLASSES
            && snap.biases.len() == SALIENCE_CLASSES
            && snap.weights.iter().all(|r| r.len() == SALIENCE_DIM)
        {
            let mut w_arr = [[0.0f32; SALIENCE_DIM]; SALIENCE_CLASSES];
            let mut b_arr = [0.0f32; SALIENCE_CLASSES];
            for c in 0..SALIENCE_CLASSES {
                w_arr[c].copy_from_slice(&snap.weights[c]);
                b_arr[c] = snap.biases[c];
            }
            self.dense.load_weights(&w_arr, &b_arr);
            self.updates = snap.updates;
        }
    }
}

fn sanitize_features(features: &[f32; SALIENCE_DIM]) -> [f32; SALIENCE_DIM] {
    let mut clean = [0.0f32; SALIENCE_DIM];
    for (dst, &v) in clean.iter_mut().zip(features.iter()) {
        *dst = if v.is_finite() {
            v.clamp(-4.0, 4.0)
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
    fn salience_head_priors_prefer_relevant_file_hubs_and_learns_online() {
        let mut head = GraphSalienceHead::default();
        let file_hub = [0.9, 1.0, 0.9, 0.9, 0.5, 1.0, 0.0, 0.0, 0.0, 1.0, 0.5, 1.0];
        let noise_node = [0.05, 0.33, 0.2, 0.1, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 1.0];

        assert!(head.score(&file_hub) > head.score(&noise_node));

        for _ in 0..8 {
            head.train(&file_hub, true);
            head.train(&noise_node, false);
        }
        assert!(head.score(&file_hub) > 0.85);
        assert!(head.score(&noise_node) < 0.35);
        assert_eq!(head.updates(), 16);

        let snap = head.snapshot();
        let mut restored = GraphSalienceHead::default();
        restored.restore(snap);
        assert_eq!(restored.score(&file_hub), head.score(&file_hub));
        assert_eq!(restored.updates(), 16);
    }
}
