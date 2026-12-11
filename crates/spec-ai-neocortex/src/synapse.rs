//! Synapse Model with Vesicle Release, STDP, and Three-Factor Plasticity
//!
//! Implements the SynapseModel from neocortex.ts with AMPA/NMDA/GABA conductance,
//! vesicle release probability, eligibility traces, and dopamine-gated consolidation.

use crate::config::{BiophysicalConfig, Layer, NeuronType};
use crate::kernel::*;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Synapse target compartment
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Compartment {
    Soma,
    Apical,
}

/// Synapse type (neurotransmitter)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SynapseType {
    Excitatory, // AMPA + NMDA
    Inhibitory, // GABA
}

/// Plasticity eligibility trace state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EligibilityTrace {
    /// STDP eligibility trace (pre-post timing)
    pub trace: f32,

    /// Pre-synaptic spike trace
    pub pre_trace: f32,

    /// Post-synaptic spike trace
    pub post_trace: f32,

    /// Last update time (simulation steps)
    pub last_update_step: u64,
}

impl Default for EligibilityTrace {
    fn default() -> Self {
        Self {
            trace: 0.0,
            pre_trace: 0.0,
            post_trace: 0.0,
            last_update_step: 0,
        }
    }
}

/// Synapse state (dynamic)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynapseState {
    /// Current synaptic weight
    pub weight: f32,

    /// Vesicles available for release (0-1)
    pub vesicles: f32,

    /// Eligibility trace for STDP
    pub eligibility: EligibilityTrace,

    /// Whether plasticity is enabled for this synapse
    pub plastic: bool,

    /// Target compartment
    pub target_compartment: Compartment,

    /// Synapse type
    pub synapse_type: SynapseType,

    /// Total potentiation events
    pub ltp_count: u64,

    /// Total depression events
    pub ltd_count: u64,
}

impl Default for SynapseState {
    fn default() -> Self {
        Self {
            weight: 1.0,
            vesicles: 1.0,
            eligibility: EligibilityTrace::default(),
            plastic: true,
            target_compartment: Compartment::Soma,
            synapse_type: SynapseType::Excitatory,
            ltp_count: 0,
            ltd_count: 0,
        }
    }
}

/// Synapse parameters (static)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynapseParams {
    /// Pre-synaptic neuron global index
    pub pre_index: usize,

    /// Post-synaptic neuron global index
    pub post_index: usize,

    /// Pre-synaptic layer
    pub pre_layer: Layer,

    /// Pre-synaptic type
    pub pre_type: NeuronType,

    /// Post-synaptic layer
    pub post_layer: Layer,

    /// Post-synaptic type
    pub post_type: NeuronType,

    /// Initial weight
    pub initial_weight: f32,

    /// Target compartment
    pub target_compartment: Compartment,

    /// Synapse type
    pub synapse_type: SynapseType,

    /// Plasticity enabled
    pub plastic: bool,

    /// Axonal delay (ms)
    pub delay_ms: f32,
}

impl SynapseParams {
    pub fn new(
        pre_index: usize,
        post_index: usize,
        pre_layer: Layer,
        pre_type: NeuronType,
        post_layer: Layer,
        post_type: NeuronType,
        initial_weight: f32,
        target_compartment: Compartment,
        synapse_type: SynapseType,
        plastic: bool,
        delay_ms: f32,
    ) -> Self {
        Self {
            pre_index,
            post_index,
            pre_layer,
            pre_type,
            post_layer,
            post_type,
            initial_weight,
            target_compartment,
            synapse_type,
            plastic,
            delay_ms,
        }
    }
}

/// Complete synapse with params and state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Synapse {
    pub params: SynapseParams,
    pub state: SynapseState,
}

impl Synapse {
    /// Create a new synapse
    pub fn new(params: SynapseParams) -> Self {
        let mut state = SynapseState::default();
        state.weight = params.initial_weight;
        state.target_compartment = params.target_compartment;
        state.synapse_type = params.synapse_type;
        state.plastic = params.plastic;
        state.vesicles = 1.0;
        Self { params, state }
    }

    /// Get AMPA conductance for current weight
    pub fn g_ampa(&self, config: &BiophysicalConfig) -> f32 {
        if self.params.synapse_type == SynapseType::Excitatory {
            self.state.weight * (1.0 - config.nmda_ratio)
        } else {
            0.0
        }
    }

    /// Get NMDA conductance for current weight
    pub fn g_nmda(&self, config: &BiophysicalConfig) -> f32 {
        if self.params.synapse_type == SynapseType::Excitatory {
            self.state.weight * config.nmda_ratio
        } else {
            0.0
        }
    }

    /// Get GABA conductance for current weight
    pub fn g_gaba(&self) -> f32 {
        if self.params.synapse_type == SynapseType::Inhibitory {
            self.state.weight
        } else {
            0.0
        }
    }

    /// Process pre-synaptic spike
    ///
    /// Returns (released, g_ampa, g_nmda, g_gaba) conductances to add to post-synaptic neuron
    pub fn on_pre_spike(
        &mut self,
        config: &BiophysicalConfig,
        dt_ms: f32,
        rng: &mut fastrand::Rng,
    ) -> (bool, f32, f32, f32) {
        // Update vesicle pool
        let (new_vesicles, released) = update_vesicle_pool(
            self.state.vesicles,
            true,
            config.vesicle_release_frac,
            config.tau_vesicle_rec_ms,
            dt_ms,
        );
        self.state.vesicles = new_vesicles;

        // A pre spike pairs with earlier post spikes (LTD).
        if self.state.plastic {
            self.update_pair_eligibility(true, config, dt_ms);
        }

        if released {
            let g_ampa = self.g_ampa(config);
            let g_nmda = self.g_nmda(config);
            let g_gaba = self.g_gaba();
            (true, g_ampa, g_nmda, g_gaba)
        } else {
            (false, 0.0, 0.0, 0.0)
        }
    }

    /// Process post-synaptic spike (for STDP)
    pub fn on_post_spike(&mut self, config: &BiophysicalConfig, dt_ms: f32) {
        // A post spike pairs with earlier pre spikes (LTP).
        if self.state.plastic {
            self.update_pair_eligibility(false, config, dt_ms);
        }
    }

    fn update_pair_eligibility(&mut self, pre_spike: bool, config: &BiophysicalConfig, dt_ms: f32) {
        let eligibility = &mut self.state.eligibility;
        (
            eligibility.trace,
            eligibility.pre_trace,
            eligibility.post_trace,
        ) = update_stdp_pair(
            eligibility.trace,
            eligibility.pre_trace,
            eligibility.post_trace,
            pre_spike,
            dt_ms,
            config,
        );
    }

    /// Consolidate plasticity with dopamine signal (three-factor rule)
    ///
    /// Called periodically (e.g., every 100ms) with current dopamine level
    pub fn consolidate(&mut self, dopamine: f32, config: &BiophysicalConfig) -> f32 {
        if !self.state.plastic {
            return 0.0;
        }

        let dw = consolidate_stdp(self.state.eligibility.trace, dopamine, config);

        if dw > 0.0 {
            self.state.ltp_count += 1;
        } else if dw < 0.0 {
            self.state.ltd_count += 1;
        }

        // Apply weight change with bounds
        self.state.weight = (self.state.weight + dw).clamp(config.w_min, config.w_max);

        dw
    }

    /// Apply homeostatic synaptic scaling
    pub fn scale(&mut self, actual_rate_hz: f32, config: &BiophysicalConfig, dt_ms: f32) {
        if !self.state.plastic {
            return;
        }
        self.state.weight = synaptic_scaling(
            self.state.weight,
            actual_rate_hz,
            config.scaling_target_rate_hz,
            config.scaling_tau_ms,
            dt_ms,
            config.w_min,
            config.w_max,
        );
    }

    /// Decay vesicle pool (recovery)
    pub fn decay_vesicles(&mut self, config: &BiophysicalConfig, dt_ms: f32) {
        let (new_vesicles, _) = update_vesicle_pool(
            self.state.vesicles,
            false,
            config.vesicle_release_frac,
            config.tau_vesicle_rec_ms,
            dt_ms,
        );
        self.state.vesicles = new_vesicles;
    }

    /// Decay eligibility traces
    pub fn decay_eligibility(&mut self, config: &BiophysicalConfig, dt_ms: f32) {
        self.state.eligibility.pre_trace *= (-dt_ms / config.stdp_tau_pre_ms).exp();
        self.state.eligibility.post_trace *= (-dt_ms / config.stdp_tau_post_ms).exp();
        self.state.eligibility.trace *= (-dt_ms / config.stdp_tau_elig_ms).exp();
    }

    /// Check if synapse should be pruned (weight too low)
    pub fn should_prune(&self, config: &BiophysicalConfig) -> bool {
        self.state.weight < config.prune_threshold
    }

    /// Get effective conductance for post-synaptic neuron
    pub fn get_conductances(&self, config: &BiophysicalConfig) -> (f32, f32, f32) {
        (self.g_ampa(config), self.g_nmda(config), self.g_gaba())
    }
}

impl fmt::Display for Synapse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Synapse[{}->{}] w={:.3} vesicles={:.2} elig={:.4} {:?}->{:?} {:?}",
            self.params.pre_index,
            self.params.post_index,
            self.state.weight,
            self.state.vesicles,
            self.state.eligibility.trace,
            self.params.pre_layer,
            self.params.post_layer,
            self.params.synapse_type
        )
    }
}

/// Synapse builder for column construction
pub struct SynapseBuilder {
    config: BiophysicalConfig,
}

impl SynapseBuilder {
    pub fn new(config: BiophysicalConfig) -> Self {
        Self { config }
    }

    /// Create excitatory synapse (AMPA+NMDA)
    pub fn excitatory(
        &self,
        pre_index: usize,
        post_index: usize,
        pre_layer: Layer,
        pre_type: NeuronType,
        post_layer: Layer,
        post_type: NeuronType,
        weight: f32,
        target_compartment: Compartment,
        plastic: bool,
    ) -> Synapse {
        let params = SynapseParams::new(
            pre_index,
            post_index,
            pre_layer,
            pre_type,
            post_layer,
            post_type,
            weight,
            target_compartment,
            SynapseType::Excitatory,
            plastic,
            1.0, // 1ms axonal delay
        );
        Synapse::new(params)
    }

    /// Create inhibitory synapse (GABA)
    pub fn inhibitory(
        &self,
        pre_index: usize,
        post_index: usize,
        pre_layer: Layer,
        pre_type: NeuronType,
        post_layer: Layer,
        post_type: NeuronType,
        weight: f32,
        target_compartment: Compartment,
        plastic: bool,
    ) -> Synapse {
        let params = SynapseParams::new(
            pre_index,
            post_index,
            pre_layer,
            pre_type,
            post_layer,
            post_type,
            weight,
            target_compartment,
            SynapseType::Inhibitory,
            plastic,
            0.5, // Faster inhibitory delay
        );
        Synapse::new(params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BiophysicalConfig;

    #[test]
    fn test_synapse_creation() {
        let config = BiophysicalConfig::default();
        let synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );
        assert_eq!(synapse.params.pre_index, 0);
        assert_eq!(synapse.params.post_index, 1);
        assert_eq!(synapse.state.weight, 1.0);
        assert!(synapse.state.plastic);
    }

    #[test]
    fn test_excitatory_conductances() {
        let config = BiophysicalConfig::default();
        let synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );
        let (g_ampa, g_nmda, g_gaba) = synapse.get_conductances(&config);
        assert!((g_ampa - (1.0 - config.nmda_ratio)).abs() < 1e-6);
        assert!((g_nmda - config.nmda_ratio).abs() < 1e-6);
        assert_eq!(g_gaba, 0.0);
    }

    #[test]
    fn test_inhibitory_conductances() {
        let config = BiophysicalConfig::default();
        let synapse = SynapseBuilder::new(config.clone()).inhibitory(
            0,
            1,
            Layer::L4,
            NeuronType::Inhibitory,
            Layer::L4,
            NeuronType::Excitatory,
            2.0,
            Compartment::Soma,
            true,
        );
        let (g_ampa, g_nmda, g_gaba) = synapse.get_conductances(&config);
        assert_eq!(g_ampa, 0.0);
        assert_eq!(g_nmda, 0.0);
        assert_eq!(g_gaba, 2.0);
    }

    #[test]
    fn test_vesicle_release() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        let mut rng = fastrand::Rng::with_seed(42);
        // First spike should release (vesicles=1.0, p=0.3)
        let (released, g_ampa, g_nmda, g_gaba) = synapse.on_pre_spike(&config, 1.0, &mut rng);
        // Deterministic version always releases if vesicles > 0
        assert!(released);
        assert!(g_ampa > 0.0);
        assert!(g_nmda > 0.0);
    }

    #[test]
    fn test_vesicle_depletion() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        let mut rng = fastrand::Rng::with_seed(42);
        // Release multiple times
        for _ in 0..5 {
            synapse.on_pre_spike(&config, 1.0, &mut rng);
        }
        // Vesicles should be depleted
        assert!(synapse.state.vesicles < 0.5);
    }

    #[test]
    fn test_stdp_pre_before_post() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        let mut rng = fastrand::Rng::with_seed(42);
        // Pre spike
        synapse.on_pre_spike(&config, 1.0, &mut rng);
        // Post spike shortly after
        synapse.on_post_spike(&config, 1.0);
        // Should have positive eligibility trace (LTP)
        assert!(synapse.state.eligibility.trace > 0.0);
    }

    #[test]
    fn test_stdp_post_before_pre() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        // Post spike first
        synapse.on_post_spike(&config, 1.0);
        let mut rng = fastrand::Rng::with_seed(42);
        // Pre spike shortly after
        synapse.on_pre_spike(&config, 1.0, &mut rng);
        // Should have negative eligibility trace (LTD)
        assert!(synapse.state.eligibility.trace < 0.0);
    }

    #[test]
    fn test_consolidation_with_dopamine() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        let mut rng = fastrand::Rng::with_seed(42);
        // Pre then post -> LTP trace
        synapse.on_pre_spike(&config, 1.0, &mut rng);
        synapse.on_post_spike(&config, 1.0);

        // Consolidate with high dopamine -> should potentiate
        let dw = synapse.consolidate(1.0, &config);
        assert!(dw > 0.0);
        assert!(synapse.state.weight > 1.0);
        assert_eq!(synapse.state.ltp_count, 1);
    }

    #[test]
    fn test_consolidation_without_dopamine() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        let mut rng = fastrand::Rng::with_seed(42);
        synapse.on_pre_spike(&config, 1.0, &mut rng);
        synapse.on_post_spike(&config, 1.0);

        // Consolidate with low dopamine -> no change
        let dw = synapse.consolidate(0.01, &config); // Below threshold
        assert_eq!(dw, 0.0);
        assert_eq!(synapse.state.weight, 1.0);
    }

    #[test]
    fn test_synaptic_scaling() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        // High actual rate -> scale down
        synapse.scale(10.0, &config, 1000.0);
        assert!(synapse.state.weight < 1.0);

        // Reset
        synapse.state.weight = 1.0;
        // Low actual rate -> scale up
        synapse.scale(2.0, &config, 1000.0);
        assert!(synapse.state.weight > 1.0);
    }

    #[test]
    fn test_pruning() {
        let config = BiophysicalConfig::default();
        let mut synapse = SynapseBuilder::new(config.clone()).excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            Compartment::Soma,
            true,
        );

        assert!(!synapse.should_prune(&config));

        synapse.state.weight = 0.01; // Below prune_threshold (0.05)
        assert!(synapse.should_prune(&config));
    }
}
