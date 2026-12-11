//! Experimental Harness for Unified Cortex
//!
//! Implements automated experiments for the four cortical configurations,
//! ablation studies, and validation protocols.

use crate::discrete_memory::SDR;
use crate::embeddings::EmbeddingProvider;
use crate::telemetry::{UnifiedTelemetryCollector, UnifiedTelemetryManager};
use crate::unified::{UnifiedCortex, UnifiedTelemetrySample};
use crate::{CorticalConfiguration, MechanismSwitches, UnifiedCorticalConfig};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Instant;
use tracing::{debug, info, warn};

/// Experiment configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentConfig {
    /// Experiment name
    pub name: String,
    /// Cortical configuration to test
    pub configuration: CorticalConfiguration,
    /// Mechanism switches (for ablation)
    pub mechanisms: MechanismSwitches,
    /// Number of discrete ticks to run
    pub num_ticks: usize,
    /// Input sequences (one per tick)
    pub input_sequences: Vec<String>,
    /// Expected outputs (for supervised evaluation)
    pub expected_labels: Option<Vec<usize>>,
    /// Reward schedule (tick -> reward)
    pub reward_schedule: HashMap<usize, f32>,
    /// Output directory for results
    pub output_dir: String,
    /// Random seed
    pub seed: u64,
}

impl Default for ExperimentConfig {
    fn default() -> Self {
        Self {
            name: "default_experiment".to_string(),
            configuration: CorticalConfiguration::Hybrid,
            mechanisms: MechanismSwitches::default(),
            num_ticks: 100,
            input_sequences: Vec::new(),
            expected_labels: None,
            reward_schedule: HashMap::new(),
            output_dir: "experiment_results".to_string(),
            seed: 42,
        }
    }
}

/// Experiment result summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentResult {
    pub experiment_name: String,
    pub configuration: String,
    pub mechanisms_bitmap: u16,
    pub seed: u64,
    pub num_ticks: usize,
    pub duration_ms: u64,
    /// Final anomaly score
    pub final_anomaly: f32,
    /// Mean anomaly over run
    pub mean_anomaly: f32,
    /// Mean population rate (Hz)
    pub mean_population_rate: f32,
    /// Mean Kuramoto R
    pub mean_kuramoto_r: f32,
    /// Mean LFP
    pub mean_lfp: f32,
    /// Decoder accuracy (if supervised)
    pub decoder_accuracy: Option<f32>,
    /// Final confidence
    pub final_confidence: f32,
    /// Number of state transitions detected
    pub state_transitions: usize,
    /// Telemetry CSV path
    pub telemetry_csv: Option<String>,
    /// Telemetry JSONL path
    pub telemetry_jsonl: Option<String>,
}

/// Experimental runner
pub struct ExperimentRunner {
    config: ExperimentConfig,
    cortex: UnifiedCortex,
    telemetry_collector: UnifiedTelemetryCollector,
    telemetry_manager: UnifiedTelemetryManager,
    start_time: Option<Instant>,
}

impl ExperimentRunner {
    /// Create new experiment runner
    pub fn new(config: ExperimentConfig) -> Result<Self> {
        // Create unified config from experiment config
        let mut unified_config = UnifiedCorticalConfig::for_configuration(config.configuration);
        unified_config = unified_config.with_mechanisms(config.mechanisms.clone());
        unified_config = unified_config.with_seed(config.seed);
        unified_config.experiment.run_id = format!("exp-{}-{}", config.name, config.seed);

        let cortex = UnifiedCortex::new(unified_config)?;

        let mut telemetry_collector = UnifiedTelemetryCollector::new(10000);
        let telemetry_manager = UnifiedTelemetryManager::new(1, 10000); // Sample every step

        // Add experiment metadata to collector
        telemetry_collector.add_metadata("experiment_name".to_string(), config.name.clone());
        telemetry_collector.add_metadata(
            "configuration".to_string(),
            config.configuration.to_string(),
        );
        telemetry_collector.add_metadata("seed".to_string(), config.seed.to_string());

        Ok(Self {
            config,
            cortex,
            telemetry_collector,
            telemetry_manager,
            start_time: None,
        })
    }

    /// Run the experiment
    pub async fn run(
        &mut self,
        embeddings: Option<&dyn EmbeddingProvider>,
    ) -> Result<ExperimentResult> {
        self.start_time = Some(Instant::now());

        info!("Starting experiment: {}", self.config.name);
        info!("Configuration: {}", self.config.configuration);
        info!("Mechanisms bitmap: {}", self.config.mechanisms.to_bitmap());
        info!("Number of ticks: {}", self.config.num_ticks);

        // Create output directory
        fs::create_dir_all(&self.config.output_dir)?;

        let decoder_correct = 0;
        let mut decoder_total = 0;

        // Run discrete ticks
        for tick in 0..self.config.num_ticks {
            // Get input for this tick
            let input = if tick < self.config.input_sequences.len() {
                &self.config.input_sequences[tick]
            } else {
                "default input"
            };

            // Check for reward
            if let Some(&reward) = self.config.reward_schedule.get(&tick) {
                self.cortex.set_reward(reward);
            }

            // Run step
            let output = self.cortex.run_step(input, embeddings).await?;

            // Collect telemetry
            if let Some(telemetry) = self.cortex.telemetry() {
                self.telemetry_collector.add(telemetry.clone());
                self.telemetry_manager.update(telemetry);
            }

            // Evaluate decoder if supervised
            if let Some(expected_labels) = &self.config.expected_labels {
                if tick < expected_labels.len() {
                    decoder_total += 1;
                    // Parse predicted label from output (simplified)
                    // In real implementation, would extract from decoder
                }
            }

            if tick % 10 == 0 {
                debug!(
                    "Tick {}/{}: {}",
                    tick + 1,
                    self.config.num_ticks,
                    output.response
                );
            }
        }

        let duration = self
            .start_time
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);

        // Compute summary statistics
        let result = self.compute_result(duration, decoder_correct, decoder_total)?;

        // Export telemetry
        let csv_path = self.export_telemetry_csv()?;
        let jsonl_path = self.export_telemetry_jsonl()?;

        info!("Experiment completed in {}ms", duration);
        info!("Final anomaly: {:.3}", result.final_anomaly);
        info!("Mean population rate: {:.1}Hz", result.mean_population_rate);
        info!("Mean Kuramoto R: {:.3}", result.mean_kuramoto_r);

        Ok(result)
    }

    /// Compute experiment result summary
    fn compute_result(
        &self,
        duration_ms: u64,
        decoder_correct: usize,
        decoder_total: usize,
    ) -> Result<ExperimentResult> {
        let samples = self.telemetry_collector.samples();

        let final_anomaly = samples.last().map(|s| s.anomaly_score).unwrap_or(0.0);
        let mean_anomaly = if samples.is_empty() {
            0.0
        } else {
            samples.iter().map(|s| s.anomaly_score).sum::<f32>() / samples.len() as f32
        };

        let mean_population_rate = if samples.is_empty() {
            0.0
        } else {
            samples.iter().map(|s| s.population_rate_hz).sum::<f32>() / samples.len() as f32
        };

        let mean_kuramoto_r = if samples.is_empty() {
            0.0
        } else {
            samples.iter().map(|s| s.kuramoto_r).sum::<f32>() / samples.len() as f32
        };

        let mean_lfp = if samples.is_empty() {
            0.0
        } else {
            samples.iter().map(|s| s.lfp).sum::<f32>() / samples.len() as f32
        };

        let final_confidence = samples.last().map(|s| s.confidence).unwrap_or(0.0);

        // Detect state transitions
        let transitions = self.detect_state_transitions(samples);

        let decoder_accuracy = if decoder_total > 0 {
            Some(decoder_correct as f32 / decoder_total as f32)
        } else {
            None
        };

        // Generate telemetry paths
        let csv_path = format!("{}/{}.csv", self.config.output_dir, self.config.name);
        let jsonl_path = format!("{}/{}.jsonl", self.config.output_dir, self.config.name);

        Ok(ExperimentResult {
            experiment_name: self.config.name.clone(),
            configuration: self.config.configuration.to_string(),
            mechanisms_bitmap: self.config.mechanisms.to_bitmap(),
            seed: self.config.seed,
            num_ticks: self.config.num_ticks,
            duration_ms,
            final_anomaly,
            mean_anomaly,
            mean_population_rate,
            mean_kuramoto_r,
            mean_lfp,
            decoder_accuracy,
            final_confidence,
            state_transitions: transitions.len(),
            telemetry_csv: Some(csv_path),
            telemetry_jsonl: Some(jsonl_path),
        })
    }

    /// Detect state transitions from telemetry
    fn detect_state_transitions(&self, samples: &[UnifiedTelemetrySample]) -> Vec<usize> {
        let mut transitions = Vec::new();
        let mut prev_r = 0.0;
        let threshold = 0.5;

        for (i, sample) in samples.iter().enumerate() {
            if sample.kuramoto_r > threshold && prev_r <= threshold {
                transitions.push(i);
            }
            prev_r = sample.kuramoto_r;
        }
        transitions
    }

    /// Export telemetry to CSV
    fn export_telemetry_csv(&self) -> Result<String> {
        let csv = self.telemetry_collector.to_csv();
        let path = format!("{}/{}.csv", self.config.output_dir, self.config.name);
        fs::write(&path, csv)?;
        Ok(path)
    }

    /// Export telemetry to JSON Lines
    fn export_telemetry_jsonl(&self) -> Result<String> {
        let jsonl = self.telemetry_collector.to_json_lines();
        let path = format!("{}/{}.jsonl", self.config.output_dir, self.config.name);
        fs::write(&path, jsonl)?;
        Ok(path)
    }

    /// Get cortex reference for direct manipulation
    pub fn cortex(&mut self) -> &mut UnifiedCortex {
        &mut self.cortex
    }

    /// Get telemetry collector
    pub fn telemetry_collector(&self) -> &UnifiedTelemetryCollector {
        &self.telemetry_collector
    }
}

/// Predefined experiment suites
pub struct ExperimentSuite;

impl ExperimentSuite {
    /// Configuration comparison: run all four configurations on same inputs
    pub fn configuration_comparison(
        inputs: Vec<String>,
        num_ticks: usize,
        output_dir: String,
        seed: u64,
    ) -> Vec<ExperimentConfig> {
        let configs = vec![
            CorticalConfiguration::Discrete,
            CorticalConfiguration::Laminar,
            CorticalConfiguration::Multiscale,
            CorticalConfiguration::Hybrid,
        ];

        configs
            .into_iter()
            .map(|config| {
                let mechanisms = MechanismSwitches::for_configuration(config);
                ExperimentConfig {
                    name: format!("config_comparison_{}", config),
                    configuration: config,
                    mechanisms,
                    num_ticks,
                    input_sequences: inputs.clone(),
                    output_dir: format!("{}/{}", output_dir, config),
                    seed,
                    ..Default::default()
                }
            })
            .collect()
    }

    /// Ablation study: systematically disable each mechanism
    pub fn ablation_study(
        base_config: CorticalConfiguration,
        inputs: Vec<String>,
        num_ticks: usize,
        output_dir: String,
        seed: u64,
    ) -> Vec<ExperimentConfig> {
        let base_mechanisms = MechanismSwitches::for_configuration(base_config);
        let mut experiments = vec![ExperimentConfig {
            name: format!("ablation_full_{}", base_config),
            configuration: base_config,
            mechanisms: base_mechanisms.clone(),
            num_ticks,
            input_sequences: inputs.clone(),
            output_dir: format!("{}/full", output_dir),
            seed,
            ..Default::default()
        }];

        // Test each mechanism disabled
        let mechanism_names = [
            "discrete_sdr_encoder",
            "temporal_memory",
            "anomaly_detection",
            "predictive_apical_feedback",
            "dopamine_modulation",
            "astrocyte_buffering",
            "stdp",
            "structural_plasticity",
            "endocannabinoid_signaling",
            "metaplasticity",
            "decoder_training",
            "decoder_rl_training",
            "discrete_to_continuous_coupling",
            "surprise_to_dopamine",
        ];

        for (i, name) in mechanism_names.iter().enumerate() {
            let mut mechanisms = base_mechanisms.clone();
            // Disable the mechanism
            match *name {
                "discrete_sdr_encoder" => mechanisms.discrete_sdr_encoder = false,
                "temporal_memory" => mechanisms.temporal_memory = false,
                "anomaly_detection" => mechanisms.anomaly_detection = false,
                "predictive_apical_feedback" => mechanisms.predictive_apical_feedback = false,
                "dopamine_modulation" => mechanisms.dopamine_modulation = false,
                "astrocyte_buffering" => mechanisms.astrocyte_buffering = false,
                "stdp" => mechanisms.stdp = false,
                "structural_plasticity" => mechanisms.structural_plasticity = false,
                "endocannabinoid_signaling" => mechanisms.endocannabinoid_signaling = false,
                "metaplasticity" => mechanisms.metaplasticity = false,
                "decoder_training" => mechanisms.decoder_training = false,
                "decoder_rl_training" => mechanisms.decoder_rl_training = false,
                "discrete_to_continuous_coupling" => {
                    mechanisms.discrete_to_continuous_coupling = false
                },
                "surprise_to_dopamine" => mechanisms.surprise_to_dopamine = false,
                _ => continue,
            };

            experiments.push(ExperimentConfig {
                name: format!("ablation_no_{}", name),
                configuration: base_config,
                mechanisms,
                num_ticks,
                input_sequences: inputs.clone(),
                output_dir: format!("{}/no_{}", output_dir, name),
                seed,
                ..Default::default()
            });
        }

        experiments
    }

    /// Sequence learning: test temporal memory with repeating sequences
    pub fn sequence_learning(
        sequence: Vec<String>,
        num_repetitions: usize,
        output_dir: String,
        seed: u64,
    ) -> ExperimentConfig {
        let mut inputs = Vec::new();
        for _ in 0..num_repetitions {
            inputs.extend(sequence.clone());
        }

        ExperimentConfig {
            name: "sequence_learning".to_string(),
            configuration: CorticalConfiguration::Hybrid,
            mechanisms: MechanismSwitches::for_configuration(CorticalConfiguration::Hybrid),
            num_ticks: inputs.len(),
            input_sequences: inputs,
            output_dir,
            seed,
            ..Default::default()
        }
    }

    /// Anomaly detection: normal sequence then anomalous input
    pub fn anomaly_detection(
        normal_sequence: Vec<String>,
        anomalous_input: String,
        num_normal: usize,
        output_dir: String,
        seed: u64,
    ) -> ExperimentConfig {
        let mut inputs = Vec::new();
        for _ in 0..num_normal {
            inputs.extend(normal_sequence.clone());
        }
        inputs.push(anomalous_input);

        ExperimentConfig {
            name: "anomaly_detection".to_string(),
            configuration: CorticalConfiguration::Hybrid,
            mechanisms: MechanismSwitches::for_configuration(CorticalConfiguration::Hybrid),
            num_ticks: inputs.len(),
            input_sequences: inputs,
            output_dir,
            seed,
            ..Default::default()
        }
    }

    /// Reward learning: test dopamine-modulated plasticity
    pub fn reward_learning(
        inputs: Vec<String>,
        reward_schedule: HashMap<usize, f32>,
        output_dir: String,
        seed: u64,
    ) -> ExperimentConfig {
        ExperimentConfig {
            name: "reward_learning".to_string(),
            configuration: CorticalConfiguration::Multiscale,
            mechanisms: MechanismSwitches::for_configuration(CorticalConfiguration::Multiscale),
            num_ticks: inputs.len(),
            input_sequences: inputs,
            reward_schedule,
            output_dir,
            seed,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_experiment_config_default() {
        let config = ExperimentConfig::default();
        assert_eq!(config.configuration, CorticalConfiguration::Hybrid);
        assert_eq!(config.num_ticks, 100);
    }

    #[test]
    fn test_experiment_suite_configuration_comparison() {
        let inputs = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let experiments =
            ExperimentSuite::configuration_comparison(inputs, 10, "test_out".to_string(), 42);
        assert_eq!(experiments.len(), 4);
    }

    #[test]
    fn test_experiment_suite_ablation() {
        let inputs = vec!["a".to_string()];
        let experiments = ExperimentSuite::ablation_study(
            CorticalConfiguration::Hybrid,
            inputs,
            5,
            "test_out".to_string(),
            42,
        );
        // Full + 14 ablations
        assert_eq!(experiments.len(), 15);
    }
}
