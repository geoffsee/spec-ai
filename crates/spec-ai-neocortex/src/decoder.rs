//! Online Decoder - Readout from L5 Population Activity
//!
//! Implements the decoder from neocortex.ts: online delta-rule readout
//! from L5 excitatory population rates to label scores.

use crate::config::{BiophysicalConfig, Layer, NeuronType};
use crate::core::Neocortex;
use serde::{Deserialize, Serialize};

/// Online linear decoder with delta rule learning
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnlineDecoder {
    /// Weights: [num_classes x num_L5_excitatory]
    weights: Vec<Vec<f32>>,
    /// Bias: [num_classes]
    bias: Vec<f32>,
    /// Learning rate
    learning_rate: f32,
    /// Weight decay (L2 regularization)
    weight_decay: f32,
    /// Number of L5 excitatory neurons
    num_features: usize,
    /// Number of output classes
    num_classes: usize,
    /// Feature indices (global neuron indices of L5 excitatory)
    feature_indices: Vec<usize>,
}

impl OnlineDecoder {
    /// Create new decoder
    pub fn new(
        num_classes: usize,
        feature_indices: Vec<usize>,
        learning_rate: f32,
        weight_decay: f32,
    ) -> Self {
        let num_features = feature_indices.len();
        Self {
            weights: vec![vec![0.01; num_features]; num_classes],
            bias: vec![0.0; num_classes],
            learning_rate,
            weight_decay,
            num_features,
            num_classes,
            feature_indices,
        }
    }

    /// Create a decoder with small seeded random weights. Identical initial
    /// weights would make every class score equal no matter what the
    /// population does, so a trainable readout must start asymmetric.
    pub fn with_seed(
        num_classes: usize,
        feature_indices: Vec<usize>,
        learning_rate: f32,
        weight_decay: f32,
        seed: u64,
    ) -> Self {
        let mut decoder = Self::new(num_classes, feature_indices, learning_rate, weight_decay);
        let mut rng = fastrand::Rng::with_seed(seed);
        for class in &mut decoder.weights {
            for w in class.iter_mut() {
                *w = (rng.f32() - 0.5) * 0.02;
            }
        }
        decoder
    }

    /// Create from Neocortex config
    pub fn from_config(
        config: &BiophysicalConfig,
        neocortex_config: &crate::config::NeocortexConfig,
    ) -> Self {
        let l5_exc_indices: Vec<usize> = (0..config.total_neurons())
            .filter(|&i| {
                // We'd need access to neurons to check layer/type
                // For now, compute from config
                let mut idx = 0;
                for layer in [Layer::L4, Layer::L23, Layer::L5] {
                    let (exc, inh) = match layer {
                        Layer::L4 => (config.l4_excitatory, config.l4_inhibitory),
                        Layer::L23 => (config.l23_excitatory, config.l23_inhibitory),
                        Layer::L5 => (config.l5_excitatory, config.l5_inhibitory),
                    };
                    if layer == Layer::L5 {
                        return (idx..idx + exc).contains(&i);
                    }
                    idx += exc + inh;
                }
                false
            })
            .collect();

        Self::new(
            neocortex_config.biophysical.num_classes,
            l5_exc_indices,
            neocortex_config.biophysical.decoder_lr,
            neocortex_config.biophysical.decoder_weight_decay,
        )
    }

    /// Get L5 excitatory neuron rates as feature vector
    pub fn extract_features(&self, neocortex: &Neocortex) -> Vec<f32> {
        self.feature_indices
            .iter()
            .map(|&idx| {
                if idx < neocortex.neurons.len() {
                    neocortex.neurons[idx].firing_rate()
                } else {
                    0.0
                }
            })
            .collect()
    }

    /// Forward pass: compute class logits
    pub fn forward(&self, features: &[f32]) -> Vec<f32> {
        let mut logits = vec![0.0; self.num_classes];
        for c in 0..self.num_classes {
            let mut sum = self.bias[c];
            for (i, &feat) in features.iter().enumerate() {
                if i < self.weights[c].len() {
                    sum += self.weights[c][i] * feat;
                }
            }
            logits[c] = sum;
        }
        logits
    }

    /// Softmax probabilities
    pub fn predict_proba(&self, features: &[f32]) -> Vec<f32> {
        let logits = self.forward(features);
        let max_logit = logits.iter().fold(f32::NEG_INFINITY, |a, &b| a.max(b));
        let exps: Vec<f32> = logits.iter().map(|&x| (x - max_logit).exp()).collect();
        let sum_exps: f32 = exps.iter().sum();
        exps.iter().map(|&x| x / sum_exps).collect()
    }

    /// Predict class label
    pub fn predict(&self, features: &[f32]) -> usize {
        let probs = self.predict_proba(features);
        probs
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    /// Delta rule update: w += lr * (target - output) * input
    pub fn update(&mut self, features: &[f32], target_label: usize) {
        if target_label >= self.num_classes {
            return;
        }

        let probs = self.predict_proba(features);
        let target_one_hot: Vec<f32> = (0..self.num_classes)
            .map(|c| if c == target_label { 1.0 } else { 0.0 })
            .collect();

        for c in 0..self.num_classes {
            let error = target_one_hot[c] - probs[c];
            self.bias[c] += self.learning_rate * error;
            for i in 0..self.num_features {
                self.weights[c][i] += self.learning_rate * error * features[i];
                // Weight decay
                self.weights[c][i] *= 1.0 - self.weight_decay;
            }
        }
    }

    /// Update with target probability distribution (soft labels)
    pub fn update_soft(&mut self, features: &[f32], target_probs: &[f32]) {
        if target_probs.len() != self.num_classes {
            return;
        }

        let probs = self.predict_proba(features);

        for c in 0..self.num_classes {
            let error = target_probs[c] - probs[c];
            self.bias[c] += self.learning_rate * error;
            for i in 0..self.num_features {
                self.weights[c][i] += self.learning_rate * error * features[i];
                self.weights[c][i] *= 1.0 - self.weight_decay;
            }
        }
    }

    /// Get weights for inspection
    pub fn weights(&self) -> &[Vec<f32>] {
        &self.weights
    }

    /// Get bias
    pub fn bias(&self) -> &[f32] {
        &self.bias
    }

    /// Set weights (for loading from snapshot)
    pub fn set_weights(&mut self, weights: Vec<Vec<f32>>, bias: Vec<f32>) {
        self.weights = weights;
        self.bias = bias;
    }

    /// Get feature importance for a class (weight magnitudes)
    pub fn feature_importance(&self, class: usize) -> Vec<f32> {
        if class >= self.num_classes {
            return vec![];
        }
        self.weights[class].iter().map(|w| w.abs()).collect()
    }

    /// Normalize weights (useful for visualization)
    pub fn normalize_weights(&mut self) {
        for c in 0..self.num_classes {
            let max_w = self.weights[c].iter().fold(0.0f32, |a, &b| a.max(b.abs()));
            if max_w > 0.0 {
                for w in &mut self.weights[c] {
                    *w /= max_w;
                }
            }
        }
    }
}

/// Decoder training protocol for supervised learning
pub struct DecoderTrainer {
    decoder: OnlineDecoder,
    /// Training history
    history: Vec<TrainingRecord>,
    /// Validation accuracy
    validation_accuracy: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainingRecord {
    pub step: u64,
    pub loss: f32,
    pub accuracy: f32,
    pub target_label: usize,
    pub predicted_label: usize,
}

impl DecoderTrainer {
    pub fn new(decoder: OnlineDecoder) -> Self {
        Self {
            decoder,
            history: Vec::new(),
            validation_accuracy: 0.0,
        }
    }

    /// Train on single sample
    pub fn train_step(&mut self, neocortex: &Neocortex, target_label: usize) -> TrainingRecord {
        let features = self.decoder.extract_features(neocortex);
        let predicted = self.decoder.predict(&features);
        let probs = self.decoder.predict_proba(&features);
        let loss = -probs[target_label].ln().max(1e-10); // Cross-entropy
        let accuracy = if predicted == target_label { 1.0 } else { 0.0 };

        self.decoder.update(&features, target_label);

        let record = TrainingRecord {
            step: neocortex.step,
            loss,
            accuracy,
            target_label,
            predicted_label: predicted,
        };
        self.history.push(record.clone());
        record
    }

    /// Train on batch
    pub fn train_batch(&mut self, neocortex: &Neocortex, labels: &[usize]) -> Vec<TrainingRecord> {
        labels
            .iter()
            .map(|&label| self.train_step(neocortex, label))
            .collect()
    }

    /// Evaluate on test set
    pub fn evaluate(&self, neocortex: &Neocortex, labels: &[usize]) -> f32 {
        let mut correct = 0;
        for &label in labels {
            let features = self.decoder.extract_features(neocortex);
            let predicted = self.decoder.predict(&features);
            if predicted == label {
                correct += 1;
            }
        }
        correct as f32 / labels.len() as f32
    }

    /// Get training history
    pub fn history(&self) -> &[TrainingRecord] {
        &self.history
    }
}

/// Confusion matrix for decoder evaluation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfusionMatrix {
    matrix: Vec<Vec<usize>>,
    num_classes: usize,
}

impl ConfusionMatrix {
    pub fn new(num_classes: usize) -> Self {
        Self {
            matrix: vec![vec![0; num_classes]; num_classes],
            num_classes,
        }
    }

    pub fn add(&mut self, true_label: usize, pred_label: usize) {
        if true_label < self.num_classes && pred_label < self.num_classes {
            self.matrix[true_label][pred_label] += 1;
        }
    }

    pub fn accuracy(&self) -> f32 {
        let total: usize = self.matrix.iter().flatten().sum();
        if total == 0 {
            return 0.0;
        }
        let correct: usize = (0..self.num_classes).map(|i| self.matrix[i][i]).sum();
        correct as f32 / total as f32
    }

    pub fn per_class_accuracy(&self) -> Vec<f32> {
        (0..self.num_classes)
            .map(|i| {
                let total: usize = self.matrix[i].iter().sum();
                if total == 0 {
                    0.0
                } else {
                    self.matrix[i][i] as f32 / total as f32
                }
            })
            .collect()
    }

    pub fn matrix(&self) -> &[Vec<usize>] {
        &self.matrix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};
    use crate::core::Neocortex;

    #[test]
    fn test_decoder_creation() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let decoder = OnlineDecoder::from_config(&config, &neocortex_config);
        assert_eq!(decoder.num_classes, 2);
        assert_eq!(decoder.num_features, config.l5_excitatory);
    }

    #[test]
    fn test_decoder_forward() {
        let feature_indices = vec![0, 1, 2];
        let decoder = OnlineDecoder::new(3, feature_indices, 0.01, 0.0001);
        let features = vec![1.0, 2.0, 3.0];
        let logits = decoder.forward(&features);
        assert_eq!(logits.len(), 3);
    }

    #[test]
    fn test_decoder_predict() {
        let feature_indices = vec![0, 1, 2];
        let mut decoder = OnlineDecoder::new(3, feature_indices, 0.01, 0.0001);

        // Set weights to strongly prefer class 1
        decoder.weights[1] = vec![10.0, 10.0, 10.0];
        decoder.bias[1] = 10.0;

        let features = vec![1.0, 1.0, 1.0];
        let pred = decoder.predict(&features);
        assert_eq!(pred, 1);
    }

    #[test]
    fn test_decoder_update() {
        let feature_indices = vec![0, 1, 2];
        let mut decoder = OnlineDecoder::new(3, feature_indices, 0.1, 0.0);

        let features = vec![1.0, 0.0, 0.0];
        // Train on class 2
        decoder.update(&features, 2);

        // After update, class 2 should have higher probability
        let probs = decoder.predict_proba(&features);
        assert!(probs[2] > probs[0]);
        assert!(probs[2] > probs[1]);
    }

    #[test]
    fn test_decoder_trainer() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config.clone()).unwrap();

        let decoder = OnlineDecoder::from_config(&neocortex.config, &neocortex_config);
        let mut trainer = DecoderTrainer::new(decoder);

        let record = trainer.train_step(&neocortex, 1);
        assert_eq!(record.target_label, 1);
        assert!(trainer.history.len() == 1);
    }

    #[test]
    fn test_confusion_matrix() {
        let mut cm = ConfusionMatrix::new(3);
        cm.add(0, 0);
        cm.add(0, 1);
        cm.add(1, 1);
        cm.add(2, 2);

        assert_eq!(cm.accuracy(), 0.75);
        let per_class = cm.per_class_accuracy();
        assert!((per_class[0] - 0.5).abs() < 1e-6);
        assert!((per_class[1] - 1.0).abs() < 1e-6);
        assert!((per_class[2] - 1.0).abs() < 1e-6);
    }
}
