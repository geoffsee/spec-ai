//! Unified Cortical Architecture Orchestrator
//!
//! Combines discrete sequence memory, continuous laminar microcircuit,
//! and multiscale neuromodulation into four independently testable configurations.

use crate::config::{BiophysicalConfig, Layer, NeocortexConfig, NeuronType};
use crate::core::{Neocortex, StepResult};
use crate::coupling::{CouplingSnapshot, CouplingState};
use crate::decoder::OnlineDecoder;
use crate::discrete_memory::{
    DiscreteMemorySnapshot, DiscreteOutput, DiscreteSequenceMemory, PredictiveContext, SDR,
};
use crate::embeddings::EmbeddingProvider;
use crate::encoding::{SparseProjection, drive_to_sdr_indices};
use crate::output::CortexStepOutput;
use crate::telemetry::TelemetrySample;
use crate::views::PopulationViews;
use crate::{
    CorticalConfiguration, CouplingConfig, DiscreteMemoryConfig, ExperimentMetadata,
    MechanismSwitches, TimingConfig, UnifiedCorticalConfig,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tracing::{debug, info, warn};

/// Extended telemetry sample for unified cortex
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedTelemetrySample {
    // Base telemetry (from NeocortexTelemetry)
    pub step: u64,
    pub time_ms: f32,
    pub lfp: f32,
    pub kuramoto_r: f32,
    pub population_rate_hz: f32,
    pub mean_v_soma: f32,
    pub mean_v_apical: f32,
    pub fano_factor: f32,
    pub decoded_probs: Vec<f32>,
    pub dopamine: f32,
    pub k_out_mm: f32,
    pub e_leak_mv: f32,

    // Discrete memory fields
    pub discrete_tick: u64,
    pub predicted_label: i64,
    pub confidence: f32,
    pub anomaly_score: f32,
    pub surprise: f32,
    pub reward: f32,
    pub active_columns_count: usize,
    pub predicted_columns_count: usize,
    pub predictive_confidence: f32,

    // Coupling fields
    pub apical_drive_strength: f32,
    pub context_gain: f32,

    // Plasticity fields
    pub stdp_ltp_count: u64,
    pub stdp_ltd_count: u64,
    pub weight_change_mean: f32,
    pub weight_change_std: f32,
    pub structural_pruned: usize,
    pub structural_sprouted: usize,

    // Decoder fields
    pub decoder_accuracy: f32,
    pub decoder_weight_norm: f32,

    // Provenance
    pub run_id: String,
    pub seed: u64,
    pub configuration: String,
    pub mechanisms_bitmap: u16,
    pub parent_run_id: Option<String>,
}

impl UnifiedTelemetrySample {
    /// Create from unified cortex state
    pub fn from_unified(
        cortex: &UnifiedCortex,
        step_result: &StepResult,
        views: &PopulationViews,
        laminar: &Neocortex,
        discrete_output: Option<&DiscreteOutput>,
        coupling: Option<&CouplingState>,
    ) -> Self {
        let decoded_probs = cortex.decoded_probs();
        let predicted_label = decoded_probs
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
            .map(|(i, _)| i as i64)
            .unwrap_or(0);
        let confidence = decoded_probs.iter().fold(0.0f32, |a, &b| a.max(b));

        let (anomaly_score, surprise, active_count, predicted_count, pred_conf) =
            if let Some(disc) = discrete_output {
                (
                    disc.anomaly_score,
                    disc.anomaly_score,
                    disc.active_columns.density(),
                    disc.predictive_columns.density(),
                    if disc.active_columns.density() > 0 {
                        disc.active_columns.overlap(&disc.predictive_columns) as f32
                            / disc.active_columns.density() as f32
                    } else {
                        1.0
                    },
                )
            } else {
                (0.0, 0.0, 0, 0, 1.0)
            };

        let (apical_drive, context_gain) = if let Some(coup) = coupling {
            let drive = coup.current_apical_drive();
            (
                drive.iter().sum::<f32>(),
                coup.config.context_to_apical_gain,
            )
        } else {
            (0.0, 0.0)
        };

        // Compute plasticity stats
        let (ltp, ltd, w_mean, w_std) = if let Some(lam) = cortex.laminar.as_ref() {
            let mut ltp = 0u64;
            let mut ltd = 0u64;
            let mut weights = Vec::new();
            for syn in &lam.synapses {
                if syn.state.ltp_count > 0 {
                    ltp += syn.state.ltp_count;
                }
                if syn.state.ltd_count > 0 {
                    ltd += syn.state.ltd_count;
                }
                weights.push(syn.state.weight);
            }
            let mean = if weights.is_empty() {
                0.0
            } else {
                weights.iter().sum::<f32>() / weights.len() as f32
            };
            let std = if weights.len() > 1 {
                let variance =
                    weights.iter().map(|w| (w - mean).powi(2)).sum::<f32>() / weights.len() as f32;
                variance.sqrt()
            } else {
                0.0
            };
            (ltp, ltd, mean, std)
        } else {
            (0, 0, 0.0, 0.0)
        };

        let (pruned, sprouted) = (0, 0); // Would need structural plasticity step tracking

        // Decoder stats
        let (decoder_acc, decoder_norm) = if let Some(dec) = cortex.decoder.as_ref() {
            let weights_norm: f32 = dec
                .weights()
                .iter()
                .flatten()
                .map(|w| w * w)
                .sum::<f32>()
                .sqrt();
            (0.0, weights_norm) // Accuracy would need labeled data
        } else {
            (0.0, 0.0)
        };

        Self {
            step: cortex.sim_step,
            time_ms: cortex.time_ms,
            lfp: views.lfp(),
            kuramoto_r: views.kuramoto_r(),
            population_rate_hz: views.population_rate(),
            mean_v_soma: step_result.mean_v_soma,
            mean_v_apical: step_result.mean_v_apical,
            fano_factor: views.fano_factor(),
            decoded_probs: decoded_probs.clone(),
            dopamine: laminar.dopamine,
            k_out_mm: laminar.astrocyte.state.k_out_mm,
            e_leak_mv: laminar.astrocyte.e_leak_ghk(),
            discrete_tick: cortex.discrete_tick,
            predicted_label,
            confidence,
            anomaly_score,
            surprise,
            reward: coupling.map(|c| c.reward()).unwrap_or(0.0),
            active_columns_count: active_count,
            predicted_columns_count: predicted_count,
            predictive_confidence: pred_conf,
            apical_drive_strength: apical_drive,
            context_gain,
            stdp_ltp_count: ltp,
            stdp_ltd_count: ltd,
            weight_change_mean: w_mean,
            weight_change_std: w_std,
            structural_pruned: pruned,
            structural_sprouted: sprouted,
            decoder_accuracy: decoder_acc,
            decoder_weight_norm: decoder_norm,
            run_id: cortex.experiment.run_id.clone(),
            seed: cortex.experiment.seed,
            configuration: cortex.config.configuration.to_string(),
            mechanisms_bitmap: cortex.config.mechanisms.to_bitmap(),
            parent_run_id: cortex.experiment.parent_run_id.clone(),
        }
    }
}

/// Unified cortex orchestrating all configurations
pub struct UnifiedCortex {
    config: UnifiedCorticalConfig,

    /// Continuous laminar microcircuit (laminar/multiscale/hybrid)
    laminar: Option<Neocortex>,

    /// Discrete sequence memory (discrete/hybrid)
    discrete: Option<DiscreteSequenceMemory>,

    /// Online decoder (multiscale/hybrid)
    decoder: Option<OnlineDecoder>,

    /// Coupling state (hybrid only)
    coupling: Option<CouplingState>,

    /// Population views for observables
    views: Option<PopulationViews>,

    /// Current simulation step (continuous)
    sim_step: u64,

    /// Current discrete tick
    discrete_tick: u64,

    /// Current simulation time (ms)
    time_ms: f32,

    /// Experiment metadata
    experiment: ExperimentMetadata,

    /// RNG for any stochastic operations at unified level
    rng: fastrand::Rng,

    /// Fixed seeded projection from input vectors to the L4 drive pattern
    projection: SparseProjection,
}

impl UnifiedCortex {
    /// Create new unified cortex from configuration
    pub fn new(config: UnifiedCorticalConfig) -> Result<Self> {
        config.validate().map_err(anyhow::Error::msg)?;

        let experiment = config.experiment.clone();
        let rng = fastrand::Rng::with_seed(experiment.seed);

        // Create laminar microcircuit if needed
        let laminar = if config.requires_laminar() {
            let neocortex_config = NeocortexConfig {
                biophysical: config.biophysical.clone(),
                steps_per_agent_step: config.timing.sim_steps_per_tick,
                learning_enabled: config.mechanisms.stdp || config.mechanisms.dopamine_modulation,
                telemetry_enabled: true,
                telemetry_interval: config.timing.telemetry_interval,
                embedding_dim: config.biophysical.input_channels,
            };
            let mut nc = Neocortex::from_config(neocortex_config)?;
            nc.build_column();
            Some(nc)
        } else {
            None
        };

        // Create discrete memory if needed
        let discrete = if config.requires_discrete() {
            Some(DiscreteSequenceMemory::new(
                config.discrete.clone(),
                experiment.seed.wrapping_add(1),
            )?)
        } else {
            None
        };

        // Create decoder if needed
        let decoder = if let Some(lam) = laminar.as_ref().filter(|_| config.requires_decoder()) {
            let l5_exc_indices: Vec<usize> = lam
                .neurons
                .iter()
                .enumerate()
                .filter(|(_, n)| {
                    n.params.layer == Layer::L5 && n.params.neuron_type == NeuronType::Excitatory
                })
                .map(|(i, _)| i)
                .collect();
            Some(OnlineDecoder::with_seed(
                config.biophysical.num_classes,
                l5_exc_indices,
                config.decoder.decoder_lr,
                config.decoder.weight_decay,
                experiment.seed ^ 0xD3C0_DE22,
            ))
        } else {
            None
        };

        // Create coupling if needed
        let coupling = if let Some(lam) = laminar
            .as_ref()
            .filter(|_| config.requires_coupling() && discrete.is_some())
        {
            let l23_l5_exc = lam
                .neurons
                .iter()
                .filter(|n| {
                    (n.params.layer == Layer::L23 || n.params.layer == Layer::L5)
                        && n.params.neuron_type == NeuronType::Excitatory
                })
                .count();
            Some(CouplingState::new(l23_l5_exc, config.coupling.clone())?)
        } else {
            None
        };

        // Create views if laminar exists
        let views = laminar.as_ref().map(PopulationViews::new);

        // One projection for every configuration: the discrete path encodes
        // the same drive pattern into an SDR, so both see the same input.
        let projection = SparseProjection::new(config.biophysical.l4_excitatory, experiment.seed);

        Ok(Self {
            config,
            laminar,
            discrete,
            decoder,
            coupling,
            views,
            sim_step: 0,
            discrete_tick: 0,
            time_ms: 0.0,
            experiment,
            rng,
            projection,
        })
    }

    /// Check if configuration requires laminar microcircuit
    fn requires_laminar(&self) -> bool {
        matches!(
            self.config.configuration,
            CorticalConfiguration::Laminar
                | CorticalConfiguration::Multiscale
                | CorticalConfiguration::Hybrid
        )
    }

    /// Check if configuration requires discrete memory
    fn requires_discrete(&self) -> bool {
        matches!(
            self.config.configuration,
            CorticalConfiguration::Discrete | CorticalConfiguration::Hybrid
        )
    }

    /// Check if configuration requires decoder
    fn requires_decoder(&self) -> bool {
        matches!(
            self.config.configuration,
            CorticalConfiguration::Multiscale | CorticalConfiguration::Hybrid
        )
    }

    /// Check if configuration requires coupling
    fn requires_coupling(&self) -> bool {
        matches!(self.config.configuration, CorticalConfiguration::Hybrid)
    }

    /// Run one agent interaction step (discrete tick + continuous steps)
    pub async fn run_step(
        &mut self,
        input: &str,
        embeddings_client: Option<&dyn EmbeddingProvider>,
    ) -> Result<CortexStepOutput> {
        self.discrete_tick += 1;

        // 1. Encode input to L4 feedforward drive
        let ff_drive = self.encode_input(input, embeddings_client).await?;

        // 2. Process discrete tick if enabled
        let discrete_output = if self.discrete.is_some() {
            // Convert ff_drive to SDR (sparse encoding)
            let input_sdr = self.drive_to_sdr(&ff_drive)?;
            self.discrete
                .as_mut()
                .map(|discrete| discrete.tick(&input_sdr))
        } else {
            None
        };

        // 3. Update coupling from discrete output (hybrid)
        if let (Some(coupling), Some(disc_out)) = (&mut self.coupling, &discrete_output) {
            if let Some(discrete) = &self.discrete {
                let context = discrete.get_predictive_context(
                    self.laminar
                        .as_ref()
                        .unwrap()
                        .neurons
                        .iter()
                        .filter(|n| {
                            (n.params.layer == Layer::L23 || n.params.layer == Layer::L5)
                                && n.params.neuron_type == NeuronType::Excitatory
                        })
                        .count(),
                );
                coupling.update_from_discrete(&context);
            }
        }

        // 4. Run continuous simulation steps
        let sim_steps = self.config.timing.sim_steps_per_tick;
        let mut final_result = StepResult::default();

        for sim_step in 0..sim_steps {
            // 4a. Get apical drive from coupling
            let fb_drive = if let Some(coupling) = &mut self.coupling {
                if self.config.mechanisms.discrete_to_continuous_coupling {
                    coupling.step()
                } else {
                    vec![0.0; self.get_fb_drive_len()]
                }
            } else {
                vec![0.0; self.get_fb_drive_len()]
            };

            // 4b. Apply drives to laminar. The feedforward pattern is held
            // for the whole tick: one pulse cannot bring a resting cell to
            // threshold.
            if let Some(laminar) = &mut self.laminar {
                laminar.set_sustained_ff_drive(&ff_drive);
                laminar.set_fb_drive(&fb_drive);

                // 4c. Step continuous dynamics
                final_result = laminar.step();

                // 4d. Update views
                if let Some(views) = &mut self.views {
                    views.update(laminar, &final_result);
                }

                // 4e. Update decoder periodically
                if self.config.mechanisms.decoder_training
                    && self.sim_step as usize % self.config.timing.decoder_update_interval == 0
                    && let Some(decoder) = &mut self.decoder
                {
                    // In a real implementation, would have target label from environment
                    // For now, decoder maintains structure
                }
            }

            // 4f. Collect telemetry
            if self.sim_step as usize % self.config.timing.telemetry_interval == 0 {
                self.collect_telemetry(sim_step, &final_result);
            }

            self.sim_step += 1;
            self.time_ms += self.config.biophysical.dt_ms;
        }

        // 5. Decode output
        let response = self.decode_output(&final_result).await?;

        Ok(CortexStepOutput {
            response,
            run_id: format!("run-{}", self.experiment.seed),
            finish_reason: Some("unified_cortex_step".to_string()),
        })
    }

    /// Encode text input to L4 feedforward drive. Every configuration uses
    /// the same seeded random projection, so the discrete and continuous
    /// paths see the same input pattern.
    async fn encode_input(
        &mut self,
        input: &str,
        embeddings: Option<&dyn EmbeddingProvider>,
    ) -> Result<Vec<f32>> {
        match embeddings {
            Some(client) => {
                let embedding = client.embed(input).await?;
                Ok(self.projection.encode(&embedding))
            },
            // Without an embedding provider the input becomes a
            // feature-hashed bag of words through the same projection, so
            // texts that share tokens still share active cells.
            None => Ok(self.encode_text_drive(input)),
        }
    }

    /// Encode text without an embedding provider.
    pub fn encode_text_drive(&self, input: &str) -> Vec<f32> {
        self.projection.encode_text(input)
    }

    /// The input projection in use.
    pub fn projection(&self) -> &SparseProjection {
        &self.projection
    }

    /// Convert L4 drive to SDR for discrete memory
    fn drive_to_sdr(&self, drive: &[f32]) -> Result<SDR> {
        let active_bits = self.config.discrete.active_bits;
        let dimensions = self.config.discrete.sdr_dimensions;
        Ok(SDR::new(
            drive_to_sdr_indices(drive, dimensions, active_bits),
            dimensions,
        ))
    }

    /// Get length of feedback drive vector
    fn get_fb_drive_len(&self) -> usize {
        if let Some(laminar) = &self.laminar {
            laminar
                .neurons
                .iter()
                .filter(|n| {
                    (n.params.layer == Layer::L23 || n.params.layer == Layer::L5)
                        && n.params.neuron_type == NeuronType::Excitatory
                })
                .count()
        } else {
            self.config.biophysical.l23_excitatory + self.config.biophysical.l5_excitatory
        }
    }

    /// Decode L5 activity to text response
    async fn decode_output(&self, step_result: &StepResult) -> Result<String> {
        if self.laminar.is_some() {
            let probs = self.decoded_probs();
            let predicted = probs
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
                .map(|(i, _)| i)
                .unwrap_or(0);
            let confidence = probs[predicted];

            let label = if predicted < self.config.decoder.class_labels.len() {
                self.config.decoder.class_labels[predicted].clone()
            } else {
                format!("class_{}", predicted)
            };

            let response = if confidence > self.config.decoder.confidence_threshold {
                format!("Prediction: {} (confidence: {:.2})", label, confidence)
            } else {
                format!(
                    "Uncertain: top={} (conf={:.2}), rate={:.1}Hz, LFP={:.3}, R={:.3}",
                    label,
                    confidence,
                    step_result.population_rate_hz,
                    step_result.lfp_proxy,
                    step_result.kuramoto_r
                )
            };
            Ok(response)
        } else {
            // Discrete-only output
            if let Some(discrete) = &self.discrete {
                Ok(format!(
                    "Discrete: anomaly={:.2}, active={}, predicted={}",
                    discrete.anomaly_score(),
                    discrete.active_columns().density(),
                    discrete.predicted_columns().density()
                ))
            } else {
                Ok("No output".to_string())
            }
        }
    }

    /// Collect telemetry sample
    fn collect_telemetry(&self, sim_step: usize, step_result: &StepResult) {
        if let (Some(laminar), Some(views)) = (&self.laminar, &self.views) {
            let sample = UnifiedTelemetrySample::from_unified(
                self,
                step_result,
                views,
                laminar,
                None, // discrete_output not available here
                self.coupling.as_ref(),
            );
            // In real implementation, would send to telemetry callback or persistence
            debug!(
                "Telemetry: step={} R={:.3} rate={:.1}Hz",
                sample.step, sample.kuramoto_r, sample.population_rate_hz
            );
        }
    }

    /// Set external reward (environment feedback)
    pub fn set_reward(&mut self, reward: f32) {
        if let Some(coupling) = &mut self.coupling {
            coupling.set_reward(reward);
        }
        if let Some(laminar) = &mut self.laminar {
            if self.config.mechanisms.dopamine_modulation {
                laminar.dopamine = (laminar.dopamine + reward.max(0.0)).min(1.0);
            }
        }
    }

    /// Train decoder with target label (supervised). Trains the same readout
    /// that [`UnifiedCortex::decoded_probs`] reports, so training is visible
    /// in replies and telemetry.
    pub fn train_decoder(&mut self, target_label: usize) {
        // Extract features first (immutable borrow)
        let features = if let Some(laminar) = &self.laminar {
            self.extract_l5_rates(laminar)
        } else {
            return;
        };

        if let Some(decoder) = &mut self.decoder {
            decoder.update(&features, target_label);
        } else if let Some(laminar) = &mut self.laminar {
            let lr = self.config.decoder.decoder_lr;
            laminar.train_decoder(target_label, lr);
        }
    }

    /// Class probabilities from the readout in use: the online decoder when
    /// the configuration has one, otherwise the laminar readout.
    pub fn decoded_probs(&self) -> Vec<f32> {
        match (&self.decoder, &self.laminar) {
            (Some(decoder), Some(laminar)) => {
                let features = self.extract_l5_rates(laminar);
                decoder.predict_proba(&features)
            },
            (_, Some(laminar)) => laminar.decode(),
            _ => Vec::new(),
        }
    }

    /// Extract L5 excitatory rates for decoder
    fn extract_l5_rates(&self, laminar: &Neocortex) -> Vec<f32> {
        laminar
            .neurons
            .iter()
            .filter(|n| {
                n.params.layer == Layer::L5 && n.params.neuron_type == NeuronType::Excitatory
            })
            .map(|n| n.firing_rate())
            .collect()
    }

    /// Get current telemetry sample
    pub fn telemetry(&self) -> Option<UnifiedTelemetrySample> {
        if let (Some(laminar), Some(views)) = (&self.laminar, &self.views) {
            let step_result = StepResult {
                population_rate_hz: views.population_rate(),
                lfp_proxy: views.lfp(),
                kuramoto_r: views.kuramoto_r(),
                mean_v_soma: views.mean_v_soma(laminar),
                mean_v_apical: views.mean_v_apical(laminar),
                ..Default::default()
            };
            Some(UnifiedTelemetrySample::from_unified(
                self,
                &step_result,
                views,
                laminar,
                None,
                self.coupling.as_ref(),
            ))
        } else {
            None
        }
    }

    /// Get population views
    pub fn views(&self) -> Option<&PopulationViews> {
        self.views.as_ref()
    }

    /// Get mutable population views
    pub fn views_mut(&mut self) -> Option<&mut PopulationViews> {
        self.views.as_mut()
    }

    /// Get laminar reference
    pub fn laminar(&self) -> Option<&Neocortex> {
        self.laminar.as_ref()
    }

    /// Get mutable laminar reference
    pub fn laminar_mut(&mut self) -> Option<&mut Neocortex> {
        self.laminar.as_mut()
    }

    /// Get discrete memory reference
    pub fn discrete(&self) -> Option<&DiscreteSequenceMemory> {
        self.discrete.as_ref()
    }

    /// Get mutable discrete memory reference
    pub fn discrete_mut(&mut self) -> Option<&mut DiscreteSequenceMemory> {
        self.discrete.as_mut()
    }

    /// Get decoder reference
    pub fn decoder(&self) -> Option<&OnlineDecoder> {
        self.decoder.as_ref()
    }

    /// Get coupling reference
    pub fn coupling(&self) -> Option<&CouplingState> {
        self.coupling.as_ref()
    }

    /// Get configuration
    pub fn config(&self) -> &UnifiedCorticalConfig {
        &self.config
    }

    /// Get current simulation step
    pub fn sim_step(&self) -> u64 {
        self.sim_step
    }

    /// Get current discrete tick
    pub fn discrete_tick(&self) -> u64 {
        self.discrete_tick
    }

    /// Get current time
    pub fn time_ms(&self) -> f32 {
        self.time_ms
    }

    /// Create snapshot for persistence
    pub fn snapshot(&self) -> UnifiedSnapshot {
        UnifiedSnapshot {
            config: self.config.clone(),
            laminar: self.laminar.as_ref().map(|l| l.snapshot()),
            discrete: self.discrete.as_ref().map(|d| d.snapshot()),
            coupling: self.coupling.as_ref().map(|c| c.snapshot()),
            sim_step: self.sim_step,
            discrete_tick: self.discrete_tick,
            time_ms: self.time_ms,
            experiment: self.experiment.clone(),
            rng_seed: self.rng.get_seed(),
        }
    }

    /// Restore from snapshot
    pub fn restore(&mut self, snapshot: UnifiedSnapshot) -> Result<()> {
        self.config = snapshot.config;
        self.sim_step = snapshot.sim_step;
        self.discrete_tick = snapshot.discrete_tick;
        self.time_ms = snapshot.time_ms;
        self.experiment = snapshot.experiment;
        self.rng = fastrand::Rng::with_seed(snapshot.rng_seed);

        if let Some(laminar_snap) = snapshot.laminar {
            let neocortex_config = NeocortexConfig {
                biophysical: self.config.biophysical.clone(),
                steps_per_agent_step: self.config.timing.sim_steps_per_tick,
                learning_enabled: self.config.mechanisms.stdp
                    || self.config.mechanisms.dopamine_modulation,
                telemetry_enabled: true,
                telemetry_interval: self.config.timing.telemetry_interval,
                embedding_dim: self.config.biophysical.input_channels,
            };
            let mut laminar = Neocortex::from_config(neocortex_config)?;
            laminar.build_column();
            laminar.restore(laminar_snap)?;
            self.views = Some(PopulationViews::new(&laminar));
            self.laminar = Some(laminar);
        }

        if let Some(discrete_snap) = snapshot.discrete {
            let mut discrete = DiscreteSequenceMemory::new(self.config.discrete.clone(), 0)?;
            discrete.restore(discrete_snap);
            self.discrete = Some(discrete);
        }

        if let Some(coupling_snap) = snapshot.coupling {
            let target_count = coupling_snap.target_neuron_count();
            let config = coupling_snap.config.clone();
            let mut coupling = CouplingState::new(target_count, config)?;
            coupling.restore(coupling_snap);
            self.coupling = Some(coupling);
        }

        Ok(())
    }
}

/// Snapshot for unified cortex persistence
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedSnapshot {
    pub config: UnifiedCorticalConfig,
    pub laminar: Option<crate::core::NeocortexSnapshot>,
    pub discrete: Option<DiscreteMemorySnapshot>,
    pub coupling: Option<CouplingSnapshot>,
    pub sim_step: u64,
    pub discrete_tick: u64,
    pub time_ms: f32,
    pub experiment: ExperimentMetadata,
    pub rng_seed: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CorticalConfiguration;

    #[test]
    fn test_unified_creation_discrete() {
        let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Discrete);
        let cortex = UnifiedCortex::new(config).unwrap();
        assert!(cortex.discrete.is_some());
        assert!(cortex.laminar.is_none());
        assert!(cortex.decoder.is_none());
        assert!(cortex.coupling.is_none());
    }

    #[test]
    fn test_unified_creation_laminar() {
        let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Laminar);
        let cortex = UnifiedCortex::new(config).unwrap();
        assert!(cortex.discrete.is_none());
        assert!(cortex.laminar.is_some());
        assert!(cortex.decoder.is_none());
        assert!(cortex.coupling.is_none());
    }

    #[test]
    fn test_unified_creation_multiscale() {
        let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Multiscale);
        let cortex = UnifiedCortex::new(config).unwrap();
        assert!(cortex.discrete.is_none());
        assert!(cortex.laminar.is_some());
        assert!(cortex.decoder.is_some());
        assert!(cortex.coupling.is_none());
    }

    #[test]
    fn test_unified_creation_hybrid() {
        let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid);
        let cortex = UnifiedCortex::new(config).unwrap();
        assert!(cortex.discrete.is_some());
        assert!(cortex.laminar.is_some());
        assert!(cortex.decoder.is_some());
        assert!(cortex.coupling.is_some());
    }

    #[test]
    fn test_unified_snapshot_restore() {
        let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid);
        let mut cortex = UnifiedCortex::new(config).unwrap();

        // Run a few steps
        for _ in 0..3 {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(cortex.run_step("test input", None)).unwrap();
        }

        let snapshot = cortex.snapshot();
        assert_eq!(snapshot.sim_step, 300); // 3 ticks * 100 steps
        assert_eq!(snapshot.discrete_tick, 3);

        // Restore into new instance
        let config2 = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid);
        let mut cortex2 = UnifiedCortex::new(config2).unwrap();
        cortex2.restore(snapshot).unwrap();

        assert_eq!(cortex2.sim_step(), 300);
        assert_eq!(cortex2.discrete_tick(), 3);
    }

    #[tokio::test]
    async fn test_discrete_configuration_encodes_a_real_sdr() {
        let mut cortex = UnifiedCortex::new(UnifiedCorticalConfig::for_configuration(
            CorticalConfiguration::Discrete,
        ))
        .unwrap();
        cortex
            .run_step("list the files in this project", None)
            .await
            .unwrap();
        let a = cortex.discrete().unwrap().active_columns().clone();
        assert!(a.density() > 0, "discrete input encoded to nothing");

        let mut other = UnifiedCortex::new(UnifiedCorticalConfig::for_configuration(
            CorticalConfiguration::Discrete,
        ))
        .unwrap();
        other
            .run_step("explain quantum chromodynamics", None)
            .await
            .unwrap();
        let b = other.discrete().unwrap().active_columns().clone();
        assert_ne!(a, b, "different inputs produced the same columns");
    }

    #[test]
    fn test_decoder_training_changes_what_decoding_reports() {
        let mut cortex = UnifiedCortex::new(UnifiedCorticalConfig::for_configuration(
            CorticalConfiguration::Multiscale,
        ))
        .unwrap();
        let before = cortex.decoded_probs();
        for _ in 0..20 {
            cortex.train_decoder(1);
        }
        let after = cortex.decoded_probs();
        assert_ne!(before, after, "training did not reach the decoder in use");
        assert!(after[1] > after[0], "probs {after:?}");
    }
}
