//! Discrete→Continuous Coupling
//!
//! Implements the predictive coupling that transforms discrete memory
//! predictions into continuous apical feedback for the laminar microcircuit.

use crate::{BiophysicalConfig, CouplingConfig};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Coupling state maintaining apical feedback dynamics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouplingState {
    /// Configuration (public for telemetry access)
    pub config: CouplingConfig,

    /// Delay buffer for apical feedback
    delay_buffer: Vec<Vec<f32>>,

    /// Current context confidence (0-1)
    context_confidence: f32,

    /// Current anomaly/surprise signal
    anomaly: f32,

    /// Current reward signal (external environment)
    reward: f32,

    /// Surprise signal (from discrete anomaly, separate from reward)
    surprise: f32,

    /// Current step within delay window
    step_in_delay: usize,

    /// Current apical drive vector
    current_apical: Vec<f32>,

    /// Previous apical drive for smoothing
    previous_apical: Vec<f32>,
}

impl CouplingState {
    /// Create new coupling state
    pub fn new(target_neuron_count: usize, config: CouplingConfig) -> Result<Self> {
        let mut cfg = config;
        cfg.target_neuron_count = target_neuron_count;
        cfg.validate()?;

        let delay = cfg.apical_feedback_delay;
        let delay_buffer = vec![vec![0.0; target_neuron_count]; delay];

        Ok(Self {
            config: cfg,
            delay_buffer,
            context_confidence: 1.0,
            anomaly: 0.0,
            reward: 0.0,
            surprise: 0.0,
            step_in_delay: 0,
            current_apical: vec![0.0; target_neuron_count],
            previous_apical: vec![0.0; target_neuron_count],
        })
    }

    /// Update coupling from discrete memory predictive context
    pub fn update_from_discrete(&mut self, context: &crate::discrete_memory::PredictiveContext) {
        self.context_confidence = context.confidence.max(0.0).min(1.0);
        self.anomaly = context.anomaly_score.max(0.0).min(1.0);

        // Compute target apical drive per neuron
        let base = self.config.apical_baseline;
        let context_drive = self.config.context_to_apical_gain * self.context_confidence;
        let anomaly_drive = self.config.anomaly_to_apical_gain * self.anomaly;
        let reward_drive = self.config.reward_gain * self.reward.max(0.0);
        let surprise_drive = self.config.surprise_gain * self.surprise.max(0.0);

        let target_per_neuron =
            (base + context_drive + anomaly_drive + reward_drive + surprise_drive)
                .min(self.config.max_apical_drive);

        // Update delay buffer (shift and push new)
        self.delay_buffer.rotate_left(1);
        let last_idx = self.delay_buffer.len() - 1;
        self.delay_buffer[last_idx].fill(target_per_neuron);
    }

    /// Step coupling dynamics (called each sim step)
    pub fn step(&mut self) -> Vec<f32> {
        // Get delayed apical drive
        self.current_apical = self.delay_buffer[0].clone();

        // Smooth transition (optional: could add low-pass filter here)
        for i in 0..self.current_apical.len() {
            self.current_apical[i] = 0.9 * self.current_apical[i] + 0.1 * self.previous_apical[i];
            self.previous_apical[i] = self.current_apical[i];
        }

        self.step_in_delay = (self.step_in_delay + 1) % self.config.apical_feedback_delay;

        self.current_apical.clone()
    }

    /// Get current apical drive
    pub fn current_apical_drive(&self) -> &[f32] {
        &self.current_apical
    }

    /// Set external reward (environment signal)
    pub fn set_reward(&mut self, reward: f32) {
        self.reward = reward.max(0.0).min(1.0);
    }

    /// Set surprise signal (from discrete anomaly)
    pub fn set_surprise(&mut self, surprise: f32) {
        self.surprise = surprise.max(0.0).min(1.0);
    }

    /// Get current reward
    pub fn reward(&self) -> f32 {
        self.reward
    }

    /// Get current surprise
    pub fn surprise(&self) -> f32 {
        self.surprise
    }

    /// Get current anomaly
    pub fn anomaly(&self) -> f32 {
        self.anomaly
    }

    /// Get context confidence
    pub fn context_confidence(&self) -> f32 {
        self.context_confidence
    }

    /// Compute dopamine from reward (NOT surprise)
    pub fn dopamine(&self, surprise_to_dopamine: bool) -> f32 {
        if surprise_to_dopamine {
            // ABLATION MODE: conflate surprise with reward (for comparison only)
            (self.reward + self.surprise).max(0.0).min(1.0)
        } else {
            // NORMAL MODE: only reward drives dopamine
            self.reward
        }
    }

    /// Create snapshot
    pub fn snapshot(&self) -> CouplingSnapshot {
        CouplingSnapshot {
            config: self.config.clone(),
            delay_buffer: self.delay_buffer.clone(),
            context_confidence: self.context_confidence,
            anomaly: self.anomaly,
            reward: self.reward,
            surprise: self.surprise,
            step_in_delay: self.step_in_delay,
            current_apical: self.current_apical.clone(),
            previous_apical: self.previous_apical.clone(),
        }
    }

    /// Restore from snapshot
    pub fn restore(&mut self, snapshot: CouplingSnapshot) {
        self.config = snapshot.config;
        self.delay_buffer = snapshot.delay_buffer;
        self.context_confidence = snapshot.context_confidence;
        self.anomaly = snapshot.anomaly;
        self.reward = snapshot.reward;
        self.surprise = snapshot.surprise;
        self.step_in_delay = snapshot.step_in_delay;
        self.current_apical = snapshot.current_apical;
        self.previous_apical = snapshot.previous_apical;
    }
}

/// Snapshot for coupling state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouplingSnapshot {
    pub config: CouplingConfig,
    pub delay_buffer: Vec<Vec<f32>>,
    pub context_confidence: f32,
    pub anomaly: f32,
    pub reward: f32,
    pub surprise: f32,
    pub step_in_delay: usize,
    pub current_apical: Vec<f32>,
    pub previous_apical: Vec<f32>,
}

impl CouplingSnapshot {
    pub fn target_neuron_count(&self) -> usize {
        self.config.target_neuron_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discrete_memory::PredictiveContext;
    use crate::discrete_memory::SDR;

    #[test]
    fn test_coupling_creation() {
        let config = CouplingConfig::default();
        let coupling = CouplingState::new(192, config).unwrap();
        assert_eq!(coupling.current_apical.len(), 192);
        assert_eq!(coupling.delay_buffer.len(), 5); // default delay
    }

    #[test]
    fn test_coupling_update_from_discrete() {
        let config = CouplingConfig {
            target_neuron_count: 100,
            ..Default::default()
        };
        let mut coupling = CouplingState::new(100, config).unwrap();

        // High confidence context
        let context = PredictiveContext {
            active_columns: SDR::new(vec![0, 1, 2], 2048),
            predictive_columns: SDR::new(vec![0, 1, 2], 2048),
            confidence: 0.9,
            anomaly_score: 0.1,
            predicted_label: 1,
            predicted_confidence: 0.8,
        };
        coupling.update_from_discrete(&context);
        assert!((coupling.context_confidence() - 0.9).abs() < 0.001);
        assert!((coupling.anomaly() - 0.1).abs() < 0.001);
    }

    #[test]
    fn test_coupling_step() {
        let config = CouplingConfig {
            target_neuron_count: 10,
            apical_feedback_delay: 3,
            ..Default::default()
        };
        let mut coupling = CouplingState::new(10, config).unwrap();

        // Update with some context
        let context = PredictiveContext {
            active_columns: SDR::empty(2048),
            predictive_columns: SDR::empty(2048),
            confidence: 0.8,
            anomaly_score: 0.0,
            predicted_label: 0,
            predicted_confidence: 0.7,
        };
        coupling.update_from_discrete(&context);

        // Step through delay
        for _ in 0..5 {
            let drive = coupling.step();
            assert_eq!(drive.len(), 10);
        }
    }

    #[test]
    fn test_reward_vs_surprise() {
        let config = CouplingConfig {
            target_neuron_count: 10,
            reward_gain: 0.5,
            surprise_gain: 0.5,
            ..Default::default()
        };
        let mut coupling = CouplingState::new(10, config).unwrap();

        coupling.set_reward(0.5);
        coupling.set_surprise(0.5);

        // Normal mode: only reward
        assert_eq!(coupling.dopamine(false), 0.5);

        // Ablation mode: reward + surprise
        assert_eq!(coupling.dopamine(true), 1.0);
    }

    #[test]
    fn test_coupling_snapshot() {
        let config = CouplingConfig::default();
        let coupling = CouplingState::new(100, config).unwrap();

        let snap = coupling.snapshot();
        assert_eq!(snap.config.target_neuron_count, 100);
        assert_eq!(snap.delay_buffer.len(), 5);

        let mut coupling2 = CouplingState::new(100, CouplingConfig::default()).unwrap();
        coupling2.restore(snap);
        assert_eq!(coupling2.config.target_neuron_count, 100);
    }
}
