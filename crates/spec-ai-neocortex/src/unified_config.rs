//! Unified Cortical Configuration
//!
//! Configuration types for the four-configuration unified cortical architecture.
//! Defined in spec-ai-config to avoid circular dependencies with spec-ai-core.

use crate::config::{BiophysicalConfig, CouplingConfig, DiscreteMemoryConfig, Layer, NeuronType};
use chrono;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Four independently testable cortical configurations
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash, Default)]
pub enum CorticalConfiguration {
    /// Discrete sequence memory only (SDR + TM + Anomaly)
    Discrete,
    /// Continuous laminar microcircuit only (spiking dynamics)
    Laminar,
    /// Multiscale biophysical (laminar + neuromod + decoder)
    #[default]
    Multiscale,
    /// Hybrid: all three integrated with predictive coupling
    Hybrid,
}

impl std::fmt::Display for CorticalConfiguration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Discrete => write!(f, "discrete"),
            Self::Laminar => write!(f, "laminar"),
            Self::Multiscale => write!(f, "multiscale"),
            Self::Hybrid => write!(f, "hybrid"),
        }
    }
}

impl std::str::FromStr for CorticalConfiguration {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "discrete" => Ok(Self::Discrete),
            "laminar" => Ok(Self::Laminar),
            "multiscale" => Ok(Self::Multiscale),
            "hybrid" => Ok(Self::Hybrid),
            _ => Err(format!("Unknown configuration: {}", s)),
        }
    }
}

/// Fine-grained mechanism switches for ablation studies
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MechanismSwitches {
    // Discrete mechanisms
    /// Sparse Distributed Representation encoder
    #[serde(default = "default_true")]
    pub discrete_sdr_encoder: bool,
    /// Temporal memory with distal segments
    #[serde(default = "default_true")]
    pub temporal_memory: bool,
    /// Anomaly detection (Jaccard distance)
    #[serde(default = "default_true")]
    pub anomaly_detection: bool,

    // Continuous mechanisms
    /// Predictive apical feedback (top-down modulation)
    #[serde(default = "default_true")]
    pub predictive_apical_feedback: bool,
    /// Dopamine-modulated three-factor plasticity
    #[serde(default = "default_true")]
    pub dopamine_modulation: bool,
    /// Astrocytic K+ buffering homeostasis
    #[serde(default = "default_true")]
    pub astrocyte_buffering: bool,
    /// STDP eligibility traces
    #[serde(default = "default_true")]
    pub stdp: bool,
    /// Structural plasticity (pruning + sprouting)
    #[serde(default = "default_true")]
    pub structural_plasticity: bool,
    /// Endocannabinoid retrograde signaling
    #[serde(default = "default_true")]
    pub endocannabinoid_signaling: bool,
    /// Metaplasticity (sliding threshold)
    #[serde(default = "default_true")]
    pub metaplasticity: bool,

    // Decoder mechanisms
    /// Supervised decoder training (delta rule)
    #[serde(default = "default_true")]
    pub decoder_training: bool,
    /// RL-compatible decoder updates (policy gradient)
    #[serde(default = "default_false")]
    pub decoder_rl_training: bool,

    // Coupling mechanisms (hybrid only)
    /// Discrete→Continuous predictive coupling
    #[serde(default = "default_true")]
    pub discrete_to_continuous_coupling: bool,
    /// Surprise→Dopamine conflation (ABLATION ONLY - normally false)
    #[serde(default = "default_false")]
    pub surprise_to_dopamine: bool,
}

fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
}

impl Default for MechanismSwitches {
    fn default() -> Self {
        Self {
            discrete_sdr_encoder: true,
            temporal_memory: true,
            anomaly_detection: true,
            predictive_apical_feedback: true,
            dopamine_modulation: true,
            astrocyte_buffering: true,
            stdp: true,
            structural_plasticity: true,
            endocannabinoid_signaling: true,
            metaplasticity: true,
            decoder_training: true,
            decoder_rl_training: false,
            discrete_to_continuous_coupling: true,
            surprise_to_dopamine: false,
        }
    }
}

impl MechanismSwitches {
    /// Get preset switches for a configuration
    pub fn for_configuration(config: CorticalConfiguration) -> Self {
        match config {
            CorticalConfiguration::Discrete => Self {
                discrete_sdr_encoder: true,
                temporal_memory: true,
                anomaly_detection: true,
                predictive_apical_feedback: false,
                dopamine_modulation: false,
                astrocyte_buffering: false,
                stdp: false,
                structural_plasticity: false,
                endocannabinoid_signaling: false,
                metaplasticity: false,
                decoder_training: false,
                decoder_rl_training: false,
                discrete_to_continuous_coupling: false,
                surprise_to_dopamine: false,
            },
            CorticalConfiguration::Laminar => Self {
                discrete_sdr_encoder: false,
                temporal_memory: false,
                anomaly_detection: false,
                predictive_apical_feedback: true,
                dopamine_modulation: true,
                astrocyte_buffering: true,
                stdp: true,
                structural_plasticity: true,
                endocannabinoid_signaling: true,
                metaplasticity: true,
                decoder_training: false,
                decoder_rl_training: false,
                discrete_to_continuous_coupling: false,
                surprise_to_dopamine: false,
            },
            CorticalConfiguration::Multiscale => Self {
                discrete_sdr_encoder: false,
                temporal_memory: false,
                anomaly_detection: false,
                predictive_apical_feedback: true,
                dopamine_modulation: true,
                astrocyte_buffering: true,
                stdp: true,
                structural_plasticity: true,
                endocannabinoid_signaling: true,
                metaplasticity: true,
                decoder_training: true,
                decoder_rl_training: false,
                discrete_to_continuous_coupling: false,
                surprise_to_dopamine: false,
            },
            CorticalConfiguration::Hybrid => Self {
                discrete_sdr_encoder: true,
                temporal_memory: true,
                anomaly_detection: true,
                predictive_apical_feedback: true,
                dopamine_modulation: true,
                astrocyte_buffering: true,
                stdp: true,
                structural_plasticity: true,
                endocannabinoid_signaling: true,
                metaplasticity: true,
                decoder_training: true,
                decoder_rl_training: false,
                discrete_to_continuous_coupling: true,
                surprise_to_dopamine: false,
            },
        }
    }

    /// Convert to 14-bit bitmap for provenance tracking
    pub fn to_bitmap(&self) -> u16 {
        let mut bitmap = 0u16;
        if self.discrete_sdr_encoder {
            bitmap |= 1 << 0;
        }
        if self.temporal_memory {
            bitmap |= 1 << 1;
        }
        if self.anomaly_detection {
            bitmap |= 1 << 2;
        }
        if self.predictive_apical_feedback {
            bitmap |= 1 << 3;
        }
        if self.dopamine_modulation {
            bitmap |= 1 << 4;
        }
        if self.astrocyte_buffering {
            bitmap |= 1 << 5;
        }
        if self.stdp {
            bitmap |= 1 << 6;
        }
        if self.structural_plasticity {
            bitmap |= 1 << 7;
        }
        if self.endocannabinoid_signaling {
            bitmap |= 1 << 8;
        }
        if self.metaplasticity {
            bitmap |= 1 << 9;
        }
        if self.decoder_training {
            bitmap |= 1 << 10;
        }
        if self.decoder_rl_training {
            bitmap |= 1 << 11;
        }
        if self.discrete_to_continuous_coupling {
            bitmap |= 1 << 12;
        }
        if self.surprise_to_dopamine {
            bitmap |= 1 << 13;
        }
        bitmap
    }

    /// Create from bitmap
    pub fn from_bitmap(bitmap: u16) -> Self {
        Self {
            discrete_sdr_encoder: bitmap & (1 << 0) != 0,
            temporal_memory: bitmap & (1 << 1) != 0,
            anomaly_detection: bitmap & (1 << 2) != 0,
            predictive_apical_feedback: bitmap & (1 << 3) != 0,
            dopamine_modulation: bitmap & (1 << 4) != 0,
            astrocyte_buffering: bitmap & (1 << 5) != 0,
            stdp: bitmap & (1 << 6) != 0,
            structural_plasticity: bitmap & (1 << 7) != 0,
            endocannabinoid_signaling: bitmap & (1 << 8) != 0,
            metaplasticity: bitmap & (1 << 9) != 0,
            decoder_training: bitmap & (1 << 10) != 0,
            decoder_rl_training: bitmap & (1 << 11) != 0,
            discrete_to_continuous_coupling: bitmap & (1 << 12) != 0,
            surprise_to_dopamine: bitmap & (1 << 13) != 0,
        }
    }
}

/// Timing contract between discrete and continuous domains
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimingConfig {
    /// Discrete sequence tick duration (ms)
    #[serde(default = "default_tick_duration_ms")]
    pub tick_duration_ms: f32,
    /// Continuous simulation steps per discrete tick
    #[serde(default = "default_sim_steps_per_tick")]
    pub sim_steps_per_tick: usize,
    /// Apical feedback latency (sim steps)
    #[serde(default = "default_apical_feedback_delay_steps")]
    pub apical_feedback_delay_steps: usize,
    /// Decoder update frequency (sim steps)
    #[serde(default = "default_decoder_update_interval")]
    pub decoder_update_interval: usize,
    /// Telemetry sample interval (sim steps)
    #[serde(default = "default_telemetry_interval")]
    pub telemetry_interval: usize,
}

fn default_tick_duration_ms() -> f32 {
    100.0
}
fn default_sim_steps_per_tick() -> usize {
    100
}
fn default_apical_feedback_delay_steps() -> usize {
    5
}
fn default_decoder_update_interval() -> usize {
    10
}
fn default_telemetry_interval() -> usize {
    100
}

impl Default for TimingConfig {
    fn default() -> Self {
        Self {
            tick_duration_ms: default_tick_duration_ms(),
            sim_steps_per_tick: default_sim_steps_per_tick(),
            apical_feedback_delay_steps: default_apical_feedback_delay_steps(),
            decoder_update_interval: default_decoder_update_interval(),
            telemetry_interval: default_telemetry_interval(),
        }
    }
}

impl TimingConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.tick_duration_ms <= 0.0 {
            return Err("tick_duration_ms must be > 0".to_string());
        }
        if self.sim_steps_per_tick == 0 {
            return Err("sim_steps_per_tick must be > 0".to_string());
        }
        if self.apical_feedback_delay_steps == 0 {
            return Err("apical_feedback_delay_steps must be > 0".to_string());
        }
        if self.decoder_update_interval == 0 {
            return Err("decoder_update_interval must be > 0".to_string());
        }
        if self.telemetry_interval == 0 {
            return Err("telemetry_interval must be > 0".to_string());
        }
        Ok(())
    }
}

/// Experiment metadata for provenance
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentMetadata {
    /// Unique run identifier
    #[serde(default = "default_run_id")]
    pub run_id: String,
    /// Random seed
    #[serde(default = "default_seed")]
    pub seed: u64,
    /// Configuration name
    #[serde(default)]
    pub configuration_name: String,
    /// Mechanism enablement bitmap
    #[serde(default)]
    pub mechanisms_bitmap: u16,
    /// Parent run ID (for checkpoint lineage)
    #[serde(default)]
    pub parent_run_id: Option<String>,
    /// Git commit hash
    #[serde(default)]
    pub git_commit: Option<String>,
    /// Timestamp
    #[serde(default = "default_timestamp")]
    pub timestamp: String,
    /// Custom tags
    #[serde(default)]
    pub tags: HashMap<String, String>,
}

fn default_run_id() -> String {
    format!("run-{}", chrono::Utc::now().timestamp_micros())
}
fn default_seed() -> u64 {
    42
}
fn default_timestamp() -> String {
    chrono::Utc::now().to_rfc3339()
}

impl Default for ExperimentMetadata {
    fn default() -> Self {
        Self {
            run_id: default_run_id(),
            seed: default_seed(),
            configuration_name: String::new(),
            mechanisms_bitmap: 0,
            parent_run_id: None,
            git_commit: None,
            timestamp: default_timestamp(),
            tags: HashMap::new(),
        }
    }
}

/// Decoder configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecoderConfig {
    /// Readout from L5 excitatory population
    #[serde(default = "default_readout_l5")]
    pub readout_l5: bool,
    /// Decoder learning rate
    #[serde(default = "default_decoder_lr")]
    pub decoder_lr: f32,
    /// Decoder weight decay (L2)
    #[serde(default = "default_decoder_weight_decay")]
    pub weight_decay: f32,
    /// Confidence threshold for response
    #[serde(default = "default_confidence_threshold")]
    pub confidence_threshold: f32,
    /// Map class indices to text responses
    #[serde(default)]
    pub class_labels: Vec<String>,
}

fn default_readout_l5() -> bool {
    true
}
fn default_decoder_lr() -> f32 {
    0.01
}
fn default_decoder_weight_decay() -> f32 {
    0.001
}
fn default_confidence_threshold() -> f32 {
    0.5
}

impl Default for DecoderConfig {
    fn default() -> Self {
        Self {
            readout_l5: default_readout_l5(),
            decoder_lr: default_decoder_lr(),
            weight_decay: default_decoder_weight_decay(),
            confidence_threshold: default_confidence_threshold(),
            class_labels: Vec::new(),
        }
    }
}

/// Main unified cortical configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedCorticalConfig {
    /// Which configuration to run
    #[serde(default)]
    pub configuration: CorticalConfiguration,

    /// Fine-grained mechanism switches (overrides configuration preset)
    #[serde(default)]
    pub mechanisms: MechanismSwitches,

    /// Timing contract
    #[serde(default)]
    pub timing: TimingConfig,

    /// Biophysical parameters (for laminar/multiscale/hybrid)
    #[serde(default)]
    pub biophysical: BiophysicalConfig,

    /// Discrete memory config (for discrete/hybrid)
    #[serde(default)]
    pub discrete: DiscreteMemoryConfig,

    /// Decoder config
    #[serde(default)]
    pub decoder: DecoderConfig,

    /// Coupling gains (hybrid only)
    #[serde(default)]
    pub coupling: CouplingConfig,

    /// Experimental metadata
    #[serde(default)]
    pub experiment: ExperimentMetadata,
}

impl UnifiedCorticalConfig {
    /// Create config for a specific configuration preset
    pub fn for_configuration(config: CorticalConfiguration) -> Self {
        let mut cfg = Self::default();
        cfg.configuration = config;
        cfg.mechanisms = MechanismSwitches::for_configuration(config);
        cfg
    }

    /// Set mechanism switches
    pub fn with_mechanisms(mut self, mechanisms: MechanismSwitches) -> Self {
        self.mechanisms = mechanisms;
        self
    }

    /// Set random seed
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.experiment.seed = seed;
        self
    }

    /// Set timing configuration
    pub fn with_timing(mut self, timing: TimingConfig) -> Self {
        self.timing = timing;
        self
    }

    /// Set experiment metadata
    pub fn with_experiment_metadata(mut self, metadata: ExperimentMetadata) -> Self {
        self.experiment = metadata;
        self
    }

    /// Validate configuration consistency
    pub fn validate(&self) -> Result<(), String> {
        // Discrete requires SDR
        if self.mechanisms.temporal_memory && !self.mechanisms.discrete_sdr_encoder {
            return Err("Temporal memory requires SDR encoding".to_string());
        }
        if self.mechanisms.anomaly_detection && !self.mechanisms.discrete_sdr_encoder {
            return Err("Anomaly detection requires SDR encoding".to_string());
        }

        // Coupling requires Discrete + Laminar
        if self.mechanisms.discrete_to_continuous_coupling {
            if !self.mechanisms.discrete_sdr_encoder || !self.mechanisms.temporal_memory {
                return Err("Coupling requires discrete sequence memory (SDR + TM)".to_string());
            }
            if !self.mechanisms.predictive_apical_feedback {
                return Err(
                    "Coupling requires laminar circuit (predictive apical feedback)".to_string(),
                );
            }
        }

        // Decoder requires Laminar (L5E)
        if self.mechanisms.decoder_training && !self.mechanisms.predictive_apical_feedback {
            return Err(
                "Decoder requires laminar circuit (predictive apical feedback / L5E)".to_string(),
            );
        }

        // Continuous mechanisms require Laminar
        if self.mechanisms.dopamine_modulation && !self.mechanisms.predictive_apical_feedback {
            return Err("Dopamine modulation requires laminar circuit".to_string());
        }
        if self.mechanisms.astrocyte_buffering && !self.mechanisms.predictive_apical_feedback {
            return Err("Astrocyte buffering requires laminar circuit".to_string());
        }
        if self.mechanisms.stdp && !self.mechanisms.predictive_apical_feedback {
            return Err("STDP requires laminar circuit".to_string());
        }
        if self.mechanisms.structural_plasticity && !self.mechanisms.predictive_apical_feedback {
            return Err("Structural plasticity requires laminar circuit".to_string());
        }
        if self.mechanisms.endocannabinoid_signaling && !self.mechanisms.predictive_apical_feedback
        {
            return Err("Endocannabinoid signaling requires laminar circuit".to_string());
        }
        if self.mechanisms.metaplasticity && !self.mechanisms.predictive_apical_feedback {
            return Err("Metaplasticity requires laminar circuit".to_string());
        }

        Ok(())
    }

    /// Check if configuration requires laminar microcircuit
    pub fn requires_laminar(&self) -> bool {
        matches!(
            self.configuration,
            CorticalConfiguration::Laminar
                | CorticalConfiguration::Multiscale
                | CorticalConfiguration::Hybrid
        )
    }

    /// Check if configuration requires discrete memory
    pub fn requires_discrete(&self) -> bool {
        matches!(
            self.configuration,
            CorticalConfiguration::Discrete | CorticalConfiguration::Hybrid
        )
    }

    /// Check if configuration requires decoder
    pub fn requires_decoder(&self) -> bool {
        matches!(
            self.configuration,
            CorticalConfiguration::Multiscale | CorticalConfiguration::Hybrid
        )
    }

    /// Check if configuration requires coupling
    pub fn requires_coupling(&self) -> bool {
        matches!(self.configuration, CorticalConfiguration::Hybrid)
    }
}

impl Default for UnifiedCorticalConfig {
    fn default() -> Self {
        Self {
            configuration: CorticalConfiguration::Multiscale,
            mechanisms: MechanismSwitches::for_configuration(CorticalConfiguration::Multiscale),
            timing: TimingConfig::default(),
            biophysical: BiophysicalConfig::default(),
            discrete: DiscreteMemoryConfig::default(),
            decoder: DecoderConfig::default(),
            coupling: CouplingConfig::default(),
            experiment: ExperimentMetadata::default(),
        }
    }
}
