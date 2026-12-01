//! Telemetry Streaming for Neocortex
//!
//! Implements the `observeTelemetry` functionality from neocortex.ts:
//! periodic sampling callback with time, E_L, LFP, R, Fano, decoded label.
//! Extended for unified cortex with discrete memory, coupling, and provenance.

use crate::config::BiophysicalConfig;
use crate::core::Neocortex;
use crate::unified::UnifiedTelemetrySample;
use crate::views::PopulationViews;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Telemetry sample emitted at each sampling interval
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySample {
    /// Simulation step
    pub step: u64,
    /// Simulation time (ms)
    pub time_ms: f32,
    /// LFP proxy (mean transmembrane current, nA)
    pub lfp: f32,
    /// Kuramoto order parameter R (0-1)
    pub kuramoto_r: f32,
    /// Population firing rate (Hz)
    pub population_rate_hz: f32,
    /// Mean somatic membrane potential (mV)
    pub mean_v_soma: f32,
    /// Mean apical membrane potential (mV)
    pub mean_v_apical: f32,
    /// Fano factor (variance/mean of spike counts)
    pub fano_factor: f32,
    /// Decoded class probabilities
    pub decoded_probs: Vec<f32>,
    /// Current dopamine level
    pub dopamine: f32,
    /// Extracellular K+ concentration (mM)
    pub k_out_mm: f32,
    /// Leak reversal potential (mV) - from astrocyte
    pub e_leak_mv: f32,
}

impl TelemetrySample {
    /// Create from Neocortex state and PopulationViews
    pub fn from_neocortex(
        neocortex: &Neocortex,
        views: &PopulationViews,
        step_result: &crate::core::StepResult,
    ) -> Self {
        Self {
            step: neocortex.step,
            time_ms: neocortex.time_ms,
            lfp: views.lfp(),
            kuramoto_r: views.kuramoto_r(),
            population_rate_hz: views.population_rate(),
            mean_v_soma: step_result.mean_v_soma,
            mean_v_apical: step_result.mean_v_apical,
            fano_factor: views.fano_factor(),
            decoded_probs: neocortex.decode(),
            dopamine: neocortex.dopamine,
            k_out_mm: neocortex.astrocyte.state.k_out_mm,
            e_leak_mv: neocortex.astrocyte.e_leak_ghk(),
        }
    }

    /// Get predicted class label
    pub fn predicted_label(&self) -> usize {
        self.decoded_probs
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    /// Get prediction confidence (max probability)
    pub fn confidence(&self) -> f32 {
        self.decoded_probs.iter().fold(0.0f32, |a, &b| a.max(b))
    }
}

/// Telemetry stream for async consumption
pub struct TelemetryStream {
    receiver: mpsc::UnboundedReceiver<TelemetrySample>,
}

impl TelemetryStream {
    /// Create new telemetry stream with channel
    pub fn new() -> (Self, mpsc::UnboundedSender<TelemetrySample>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { receiver: rx }, tx)
    }

    /// Get next telemetry sample (async)
    pub async fn next(&mut self) -> Option<TelemetrySample> {
        self.receiver.recv().await
    }

    /// Try to get next sample without blocking
    pub fn try_next(&mut self) -> Option<TelemetrySample> {
        self.receiver.try_recv().ok()
    }
}

/// Telemetry collector for batch processing
pub struct TelemetryCollector {
    samples: Vec<TelemetrySample>,
    max_samples: usize,
}

impl TelemetryCollector {
    pub fn new(max_samples: usize) -> Self {
        Self {
            samples: Vec::with_capacity(max_samples),
            max_samples,
        }
    }

    /// Add a sample
    pub fn add(&mut self, sample: TelemetrySample) {
        if self.samples.len() >= self.max_samples {
            self.samples.remove(0);
        }
        self.samples.push(sample);
    }

    /// Get all samples
    pub fn samples(&self) -> &[TelemetrySample] {
        &self.samples
    }

    /// Get latest sample
    pub fn latest(&self) -> Option<&TelemetrySample> {
        self.samples.last()
    }

    /// Compute average population rate over window
    pub fn avg_population_rate(&self, window: usize) -> f32 {
        let start = self.samples.len().saturating_sub(window);
        let samples = &self.samples[start..];
        if samples.is_empty() {
            return 0.0;
        }
        samples.iter().map(|s| s.population_rate_hz).sum::<f32>() / samples.len() as f32
    }

    /// Compute average Kuramoto R over window
    pub fn avg_kuramoto_r(&self, window: usize) -> f32 {
        let start = self.samples.len().saturating_sub(window);
        let samples = &self.samples[start..];
        if samples.is_empty() {
            return 0.0;
        }
        samples.iter().map(|s| s.kuramoto_r).sum::<f32>() / samples.len() as f32
    }

    /// Detect state transitions (e.g., UP/DOWN states)
    pub fn detect_state_transitions(&self, threshold_r: f32) -> Vec<usize> {
        let mut transitions = Vec::new();
        let mut prev_r = 0.0;

        for (i, sample) in self.samples.iter().enumerate() {
            if sample.kuramoto_r > threshold_r && prev_r <= threshold_r {
                transitions.push(i);
            }
            prev_r = sample.kuramoto_r;
        }
        transitions
    }

    /// Get decoded label sequence
    pub fn decoded_labels(&self) -> Vec<usize> {
        self.samples.iter().map(|s| s.predicted_label()).collect()
    }

    /// Clear history
    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Telemetry configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfig {
    /// Sampling interval (simulation steps)
    pub interval: usize,
    /// Enable LFP recording
    pub record_lfp: bool,
    /// Enable Kuramoto R recording
    pub record_kuramoto: bool,
    /// Enable Fano factor recording
    pub record_fano: bool,
    /// Enable decoded probabilities recording
    pub record_decoded: bool,
    /// Maximum samples to keep in collector
    pub max_samples: usize,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            interval: 100,
            record_lfp: true,
            record_kuramoto: true,
            record_fano: true,
            record_decoded: true,
            max_samples: 10000,
        }
    }
}

/// Telemetry manager for Neocortex integration
pub struct TelemetryManager {
    config: TelemetryConfig,
    collector: TelemetryCollector,
    views: PopulationViews,
    sender: Option<mpsc::UnboundedSender<TelemetrySample>>,
    step_counter: usize,
}

impl TelemetryManager {
    pub fn new(config: TelemetryConfig, neocortex: &Neocortex) -> Self {
        Self {
            config: config.clone(),
            collector: TelemetryCollector::new(config.max_samples),
            views: PopulationViews::new(neocortex),
            sender: None,
            step_counter: 0,
        }
    }

    /// Set async sender for streaming
    pub fn set_sender(&mut self, sender: mpsc::UnboundedSender<TelemetrySample>) {
        self.sender = Some(sender);
    }

    /// Update telemetry (call each simulation step)
    pub fn update(&mut self, neocortex: &Neocortex, step_result: &crate::core::StepResult) {
        self.step_counter += 1;

        // Update views
        self.views.update(neocortex, step_result);

        // Sample at interval
        if self.step_counter % self.config.interval == 0 {
            let sample = TelemetrySample::from_neocortex(neocortex, &self.views, step_result);

            // Add to collector
            self.collector.add(sample.clone());

            // Send to stream
            if let Some(sender) = &self.sender {
                let _ = sender.send(sample);
            }
        }
    }

    /// Get collector reference
    pub fn collector(&self) -> &TelemetryCollector {
        &self.collector
    }

    /// Get mutable collector reference
    pub fn collector_mut(&mut self) -> &mut TelemetryCollector {
        &mut self.collector
    }

    /// Get current views
    pub fn views(&self) -> &PopulationViews {
        &self.views
    }

    /// Get mutable views
    pub fn views_mut(&mut self) -> &mut PopulationViews {
        &mut self.views
    }

    /// Reset step counter
    pub fn reset(&mut self) {
        self.step_counter = 0;
        self.collector.clear();
        self.views = PopulationViews::new(&Neocortex::dummy());
    }
}

/// Create a dummy Neocortex for reset (hack - in real use, would store config)
impl Neocortex {
    fn dummy() -> Self {
        // This is a placeholder - real implementation would store config
        // and create a proper dummy
        panic!("Neocortex::dummy() not implemented - use proper initialization")
    }
}

#[cfg(test)]
mod legacy_telemetry_tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};
    use crate::core::Neocortex;

    #[test]
    fn test_telemetry_sample_creation() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();
        let views = PopulationViews::new(&neocortex);
        let step_result = crate::core::StepResult::default();

        let sample = TelemetrySample::from_neocortex(&neocortex, &views, &step_result);
        assert_eq!(sample.step, 0);
        assert_eq!(sample.time_ms, 0.0);
        assert_eq!(sample.decoded_probs.len(), 2);
    }

    #[test]
    fn test_telemetry_stream() {
        let (mut stream, sender) = TelemetryStream::new();

        let sample = TelemetrySample {
            step: 1,
            time_ms: 1.0,
            lfp: 0.0,
            kuramoto_r: 0.5,
            population_rate_hz: 5.0,
            mean_v_soma: -70.0,
            mean_v_apical: -70.0,
            fano_factor: 1.0,
            decoded_probs: vec![0.1; 10],
            dopamine: 0.02,
            k_out_mm: 3.5,
            e_leak_mv: -70.0,
        };

        sender.send(sample).unwrap();
        let received = stream.try_next();
        assert!(received.is_some());
        assert_eq!(received.unwrap().step, 1);
    }

    #[test]
    fn test_telemetry_collector() {
        let mut collector = TelemetryCollector::new(5);

        for i in 0..10 {
            let sample = TelemetrySample {
                step: i,
                time_ms: i as f32,
                lfp: 0.0,
                kuramoto_r: 0.5,
                population_rate_hz: 5.0,
                mean_v_soma: -70.0,
                mean_v_apical: -70.0,
                fano_factor: 1.0,
                decoded_probs: vec![0.1; 10],
                dopamine: 0.02,
                k_out_mm: 3.5,
                e_leak_mv: -70.0,
            };
            collector.add(sample);
        }

        assert_eq!(collector.samples().len(), 5); // Max 5 samples
        assert_eq!(collector.latest().unwrap().step, 9);
    }

    #[test]
    fn test_state_transition_detection() {
        let mut collector = TelemetryCollector::new(100);

        // Low R then high R
        for i in 0..20 {
            let r = if i < 10 { 0.1 } else { 0.8 };
            let sample = TelemetrySample {
                step: i,
                time_ms: i as f32,
                lfp: 0.0,
                kuramoto_r: r,
                population_rate_hz: 5.0,
                mean_v_soma: -70.0,
                mean_v_apical: -70.0,
                fano_factor: 1.0,
                decoded_probs: vec![0.1; 10],
                dopamine: 0.02,
                k_out_mm: 3.5,
                e_leak_mv: -70.0,
            };
            collector.add(sample);
        }

        let transitions = collector.detect_state_transitions(0.5);
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0], 10);
    }
}

/// Extended telemetry collector for unified cortex
pub struct UnifiedTelemetryCollector {
    samples: Vec<UnifiedTelemetrySample>,
    max_samples: usize,
    // Metadata for provenance
    run_metadata: HashMap<String, String>,
}

impl UnifiedTelemetryCollector {
    pub fn new(max_samples: usize) -> Self {
        Self {
            samples: Vec::with_capacity(max_samples),
            max_samples,
            run_metadata: HashMap::new(),
        }
    }

    /// Add run metadata
    pub fn add_metadata(&mut self, key: String, value: String) {
        self.run_metadata.insert(key, value);
    }

    /// Add a unified telemetry sample
    pub fn add(&mut self, sample: UnifiedTelemetrySample) {
        if self.samples.len() >= self.max_samples {
            self.samples.remove(0);
        }
        self.samples.push(sample);
    }

    /// Get all samples
    pub fn samples(&self) -> &[UnifiedTelemetrySample] {
        &self.samples
    }

    /// Get latest sample
    pub fn latest(&self) -> Option<&UnifiedTelemetrySample> {
        self.samples.last()
    }

    /// Export to CSV format
    pub fn to_csv(&self) -> String {
        // Header
        let mut csv = String::new();
        csv.push_str(
            "step,time_ms,lfp,kuramoto_r,population_rate_hz,mean_v_soma,mean_v_apical,fano_factor",
        );
        csv.push_str(",decoded_probs,confidence,predicted_label,dopamine,k_out_mm,e_leak_mv");
        csv.push_str(",discrete_tick,anomaly_score,surprise,reward,confidence_discrete");
        csv.push_str(",active_columns_count,predicted_columns_count,predictive_confidence");
        csv.push_str(",apical_drive_strength,context_gain");
        csv.push_str(",stdp_ltp_count,stdp_ltd_count,weight_change_mean,weight_change_std");
        csv.push_str(",structural_pruned,structural_sprouted");
        csv.push_str(",decoder_accuracy,decoder_weight_norm");
        csv.push_str(",run_id,seed,configuration,mechanisms_bitmap,parent_run_id");
        csv.push('\n');

        for sample in &self.samples {
            // Line 1: basic fields
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{},",
                sample.step,
                sample.time_ms,
                sample.lfp,
                sample.kuramoto_r,
                sample.population_rate_hz,
                sample.mean_v_soma,
                sample.mean_v_apical,
                sample.fano_factor
            ));

            // Decoded probs as semicolon-separated
            let probs_str = sample
                .decoded_probs
                .iter()
                .map(|p| format!("{:.6}", p))
                .collect::<Vec<_>>()
                .join(";");
            csv.push_str(&format!(
                "{},{},{},{},",
                probs_str, sample.confidence, sample.predicted_label, sample.dopamine
            ));

            csv.push_str(&format!(
                "{},{},{},{},{},",
                sample.k_out_mm,
                sample.e_leak_mv,
                sample.discrete_tick,
                sample.anomaly_score,
                sample.surprise
            ));

            csv.push_str(&format!(
                "{},{},{},{},{},",
                sample.reward,
                sample.confidence,
                sample.active_columns_count,
                sample.predicted_columns_count,
                sample.predictive_confidence
            ));

            csv.push_str(&format!(
                "{},{},{},{},{},{},{},",
                sample.apical_drive_strength,
                sample.context_gain,
                sample.stdp_ltp_count,
                sample.stdp_ltd_count,
                sample.weight_change_mean,
                sample.weight_change_std,
                sample.structural_pruned
            ));

            // Escape strings for CSV
            let run_id_escaped = sample.run_id.replace('"', "\"\"");
            let config_escaped = sample.configuration.replace('"', "\"\"");
            let parent_escaped = sample
                .parent_run_id
                .as_deref()
                .unwrap_or("")
                .replace('"', "\"\"");

            csv.push_str(&format!(
                "{},{},{},\"{}\",\"{}\",",
                sample.structural_sprouted,
                sample.decoder_accuracy,
                sample.decoder_weight_norm,
                run_id_escaped,
                config_escaped
            ));

            csv.push_str(&format!(
                "{},{},\"{}\"",
                sample.seed, sample.mechanisms_bitmap, parent_escaped
            ));
            csv.push('\n');
        }

        csv
    }

    /// Export to JSON Lines format
    pub fn to_json_lines(&self) -> String {
        self.samples
            .iter()
            .map(|s| serde_json::to_string(s).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Get metadata
    pub fn metadata(&self) -> &HashMap<String, String> {
        &self.run_metadata
    }

    /// Clear history
    pub fn clear(&mut self) {
        self.samples.clear();
        self.run_metadata.clear();
    }
}

/// Unified telemetry manager for streaming
pub struct UnifiedTelemetryManager {
    collector: UnifiedTelemetryCollector,
    sender: Option<mpsc::UnboundedSender<UnifiedTelemetrySample>>,
    step_counter: usize,
    interval: usize,
}

impl UnifiedTelemetryManager {
    pub fn new(interval: usize, max_samples: usize) -> Self {
        Self {
            collector: UnifiedTelemetryCollector::new(max_samples),
            sender: None,
            step_counter: 0,
            interval,
        }
    }

    /// Set async sender for streaming
    pub fn set_sender(&mut self, sender: mpsc::UnboundedSender<UnifiedTelemetrySample>) {
        self.sender = Some(sender);
    }

    /// Update telemetry (call each simulation step)
    pub fn update(&mut self, sample: UnifiedTelemetrySample) {
        self.step_counter += 1;

        if self.step_counter % self.interval == 0 {
            // Add to collector
            self.collector.add(sample.clone());

            // Send to stream
            if let Some(sender) = &self.sender {
                let _ = sender.send(sample);
            }
        }
    }

    /// Get collector reference
    pub fn collector(&self) -> &UnifiedTelemetryCollector {
        &self.collector
    }

    /// Get mutable collector reference
    pub fn collector_mut(&mut self) -> &mut UnifiedTelemetryCollector {
        &mut self.collector
    }

    /// Reset step counter
    pub fn reset(&mut self) {
        self.step_counter = 0;
        self.collector.clear();
    }
}

#[cfg(test)]
mod telemetry_tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};
    use crate::core::Neocortex;

    #[test]
    fn test_telemetry_sample_creation() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();
        let views = PopulationViews::new(&neocortex);
        let step_result = crate::core::StepResult::default();

        let sample = TelemetrySample::from_neocortex(&neocortex, &views, &step_result);
        assert_eq!(sample.step, 0);
        assert_eq!(sample.time_ms, 0.0);
        assert_eq!(sample.decoded_probs.len(), 2);
    }

    #[test]
    fn test_telemetry_stream() {
        let (mut stream, sender) = TelemetryStream::new();

        let sample = TelemetrySample {
            step: 1,
            time_ms: 1.0,
            lfp: 0.0,
            kuramoto_r: 0.5,
            population_rate_hz: 5.0,
            mean_v_soma: -70.0,
            mean_v_apical: -70.0,
            fano_factor: 1.0,
            decoded_probs: vec![0.1; 10],
            dopamine: 0.02,
            k_out_mm: 3.5,
            e_leak_mv: -70.0,
        };

        sender.send(sample).unwrap();
        let received = stream.try_next();
        assert!(received.is_some());
        assert_eq!(received.unwrap().step, 1);
    }

    #[test]
    fn test_telemetry_collector() {
        let mut collector = TelemetryCollector::new(5);

        for i in 0..10 {
            let sample = TelemetrySample {
                step: i,
                time_ms: i as f32,
                lfp: 0.0,
                kuramoto_r: 0.5,
                population_rate_hz: 5.0,
                mean_v_soma: -70.0,
                mean_v_apical: -70.0,
                fano_factor: 1.0,
                decoded_probs: vec![0.1; 10],
                dopamine: 0.02,
                k_out_mm: 3.5,
                e_leak_mv: -70.0,
            };
            collector.add(sample);
        }

        assert_eq!(collector.samples().len(), 5); // Max 5 samples
        assert_eq!(collector.latest().unwrap().step, 9);
    }

    #[test]
    fn test_state_transition_detection() {
        let mut collector = TelemetryCollector::new(100);

        // Low R then high R
        for i in 0..20 {
            let r = if i < 10 { 0.1 } else { 0.8 };
            let sample = TelemetrySample {
                step: i,
                time_ms: i as f32,
                lfp: 0.0,
                kuramoto_r: r,
                population_rate_hz: 5.0,
                mean_v_soma: -70.0,
                mean_v_apical: -70.0,
                fano_factor: 1.0,
                decoded_probs: vec![0.1; 10],
                dopamine: 0.02,
                k_out_mm: 3.5,
                e_leak_mv: -70.0,
            };
            collector.add(sample);
        }

        let transitions = collector.detect_state_transitions(0.5);
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0], 10);
    }

    #[test]
    fn test_unified_telemetry_collector() {
        let mut collector = UnifiedTelemetryCollector::new(10);
        collector.add_metadata("test_key".to_string(), "test_value".to_string());

        // Test CSV export
        let csv = collector.to_csv();
        assert!(csv.starts_with("step,time_ms"));
    }
}
