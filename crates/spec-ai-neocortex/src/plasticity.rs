//! Plasticity Mechanisms - STDP, Three-Factor Consolidation, Synaptic Scaling
//!
//! Implements the learning rules from neocortex.ts with eligibility traces,
//! dopamine-gated consolidation, and homeostatic scaling.

use crate::config::BiophysicalConfig;
use crate::kernel::*;
use crate::synapse::Synapse;

/// STDP eligibility trace for a synapse
#[derive(Debug, Clone, Default)]
pub struct STDPEligibility {
    /// Combined eligibility trace (pre-post timing)
    pub trace: f32,
    /// Pre-synaptic trace
    pub pre_trace: f32,
    /// Post-synaptic trace
    pub post_trace: f32,
}

impl STDPEligibility {
    /// Update with pre-synaptic spike
    pub fn on_pre_spike(&mut self, config: &BiophysicalConfig, dt_ms: f32) {
        (self.trace, self.pre_trace, self.post_trace) = update_stdp_pair(
            self.trace,
            self.pre_trace,
            self.post_trace,
            true,
            dt_ms,
            config,
        );
    }

    /// Update with post-synaptic spike
    pub fn on_post_spike(&mut self, config: &BiophysicalConfig, dt_ms: f32) {
        (self.trace, self.pre_trace, self.post_trace) = update_stdp_pair(
            self.trace,
            self.pre_trace,
            self.post_trace,
            false,
            dt_ms,
            config,
        );
    }

    /// Decay traces (call each time step)
    pub fn decay(&mut self, config: &BiophysicalConfig, dt_ms: f32) {
        self.pre_trace *= (-dt_ms / config.stdp_tau_pre_ms).exp();
        self.post_trace *= (-dt_ms / config.stdp_tau_post_ms).exp();
        self.trace *= (-dt_ms / config.stdp_tau_elig_ms).exp();
    }

    /// Consolidate with dopamine (three-factor rule)
    pub fn consolidate(&self, dopamine: f32, config: &BiophysicalConfig) -> f32 {
        consolidate_stdp(self.trace, dopamine, config)
    }
}

/// Synaptic scaling (homeostatic plasticity)
pub struct SynapticScaling {
    /// Target firing rate (Hz)
    pub target_rate_hz: f32,
    /// Time constant (ms)
    pub tau_ms: f32,
    /// Minimum weight
    pub w_min: f32,
    /// Maximum weight
    pub w_max: f32,
}

impl SynapticScaling {
    pub fn new(config: &BiophysicalConfig) -> Self {
        Self {
            target_rate_hz: config.scaling_target_rate_hz,
            tau_ms: config.scaling_tau_ms,
            w_min: config.w_min,
            w_max: config.w_max,
        }
    }

    /// Apply scaling to a weight based on actual firing rate
    pub fn scale(&self, weight: f32, actual_rate_hz: f32, dt_ms: f32) -> f32 {
        synaptic_scaling(
            weight,
            actual_rate_hz,
            self.target_rate_hz,
            self.tau_ms,
            dt_ms,
            self.w_min,
            self.w_max,
        )
    }
}

/// Budget-based synaptic scaling (enforces total weight budget per neuron)
pub struct BudgetScaling {
    /// Maximum total synaptic weight per neuron
    pub max_total_weight: f32,
    /// Target total weight
    pub target_total_weight: f32,
}

impl BudgetScaling {
    pub fn new(max_total_weight: f32, target_fraction: f32) -> Self {
        Self {
            max_total_weight,
            target_total_weight: max_total_weight * target_fraction,
        }
    }

    /// Normalize outgoing weights to meet budget
    pub fn normalize_outgoing(&self, weights: &mut [f32]) {
        let total: f32 = weights.iter().sum();
        if total >= self.max_total_weight && total > 0.0 {
            let scale = self.target_total_weight / total;
            for w in weights.iter_mut() {
                *w *= scale;
            }
        }
    }
}

/// Dopamine dynamics for three-factor plasticity
#[derive(Debug, Clone)]
pub struct DopamineSystem {
    /// Current dopamine level (0-1)
    pub level: f32,
    /// Tonic baseline
    pub tonic: f32,
    /// Decay time constant (ms)
    pub tau_ms: f32,
    /// Phasic pulse amplitude
    pub phasic_amplitude: f32,
}

impl DopamineSystem {
    pub fn new(config: &BiophysicalConfig) -> Self {
        Self {
            level: config.dopamine_baseline,
            tonic: config.dopamine_baseline,
            tau_ms: config.tau_dopamine_ms,
            phasic_amplitude: config.dopamine_baseline, // Use baseline as phasic amplitude proxy
        }
    }

    /// Step dopamine dynamics
    pub fn step(&mut self, dt_ms: f32) {
        // Decay toward tonic level
        self.level += (self.tonic - self.level) * dt_ms / self.tau_ms;
        self.level = self.level.clamp(0.0, 1.0);
    }

    /// Deliver phasic reward signal
    pub fn reward(&mut self) {
        self.level = (self.level + self.phasic_amplitude).min(1.0);
    }

    /// Deliver phasic punishment signal
    pub fn punish(&mut self) {
        self.level = (self.level - self.phasic_amplitude * 0.5).max(0.0);
    }

    /// Get current level
    pub fn level(&self) -> f32 {
        self.level
    }
}

/// Metaplasticity: sliding threshold for LTP/LTD (BCM-like)
#[derive(Debug, Clone)]
pub struct Metaplasticity {
    /// Sliding modification threshold
    pub theta_m: f32,
    /// Time constant for threshold adaptation (ms)
    pub tau_theta_ms: f32,
    /// Target postsynaptic activity
    pub target_activity: f32,
}

impl Metaplasticity {
    pub fn new(initial_theta: f32, tau_theta_ms: f32, target_activity: f32) -> Self {
        Self {
            theta_m: initial_theta,
            tau_theta_ms,
            target_activity,
        }
    }

    /// Update threshold based on postsynaptic activity
    pub fn update(&mut self, post_rate_hz: f32, dt_ms: f32) {
        // BCM rule: dθ/dt = (post_activity² - θ) / τ
        let activity_sq = post_rate_hz * post_rate_hz;
        self.theta_m += (activity_sq - self.theta_m) * dt_ms / self.tau_theta_ms;
        self.theta_m = self.theta_m.max(0.1); // Prevent zero
    }

    /// Get LTP/LTD threshold
    pub fn threshold(&self) -> f32 {
        self.theta_m
    }

    /// Determine plasticity direction given eligibility and threshold
    pub fn plasticity_direction(&self, eligibility: f32, post_rate_hz: f32) -> f32 {
        // If post_rate > theta_m -> LTP, else LTD
        if post_rate_hz > self.theta_m {
            eligibility.abs() // LTP
        } else {
            -eligibility.abs() // LTD
        }
    }
}

/// Endocannabinoid-mediated retrograde plasticity
#[derive(Debug, Clone)]
pub struct EndocannabinoidPlasticity {
    /// Endocannabinoid level (0-1)
    pub ecb_level: f32,
    /// Production rate per post-synaptic spike
    pub production_rate: f32,
    /// Decay time constant (ms)
    pub tau_ms: f32,
    /// LTD threshold
    pub ltd_threshold: f32,
}

impl EndocannabinoidPlasticity {
    pub fn new(production_rate: f32, tau_ms: f32, ltd_threshold: f32) -> Self {
        Self {
            ecb_level: 0.0,
            production_rate,
            tau_ms,
            ltd_threshold,
        }
    }

    /// Step dynamics
    pub fn step(&mut self, dt_ms: f32, post_spiked: bool) {
        if post_spiked {
            self.ecb_level = (self.ecb_level + self.production_rate).min(1.0);
        }
        self.ecb_level *= (-dt_ms / self.tau_ms).exp();
    }

    /// Check if retrograde LTD should occur
    pub fn should_ltd(&self) -> bool {
        self.ecb_level > self.ltd_threshold
    }

    /// Apply retrograde LTD to incoming synapses
    pub fn apply_retrograde_ltd(
        &self,
        synapses: &mut [Synapse],
        magnitude: f32,
        config: &BiophysicalConfig,
    ) {
        if !self.should_ltd() {
            return;
        }
        for synapse in synapses.iter_mut() {
            if synapse.state.plastic {
                synapse.state.weight = (synapse.state.weight - magnitude).max(config.w_min);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BiophysicalConfig;

    #[test]
    fn test_stdp_eligibility() {
        let config = BiophysicalConfig::default();
        let mut elig = STDPEligibility::default();

        // An isolated spike updates the pre trace, but creates no pair eligibility.
        elig.on_pre_spike(&config, 1.0);
        assert_eq!(elig.trace, 0.0);
        assert!(elig.pre_trace > 0.0);

        // Post spike
        elig.on_post_spike(&config, 1.0);
        assert!(elig.trace > 0.0);
    }

    #[test]
    fn isolated_post_spike_has_no_pair_eligibility() {
        let mut elig = STDPEligibility::default();
        elig.on_post_spike(&BiophysicalConfig::default(), 1.0);
        assert_eq!(elig.trace, 0.0);
        assert_eq!(elig.post_trace, 1.0);
    }

    #[test]
    fn test_consolidation() {
        let config = BiophysicalConfig::default();
        let mut elig = STDPEligibility::default();

        elig.on_pre_spike(&config, 1.0);
        elig.on_post_spike(&config, 1.0);

        // High dopamine -> consolidation
        let dw = elig.consolidate(1.0, &config);
        assert!(dw > 0.0);

        // Low dopamine -> no consolidation
        let dw = elig.consolidate(0.01, &config);
        assert_eq!(dw, 0.0);
    }

    #[test]
    fn test_synaptic_scaling() {
        let config = BiophysicalConfig::default();
        let scaling = SynapticScaling::new(&config);

        // High rate -> scale down
        let w = scaling.scale(1.0, 10.0, 1000.0);
        assert!(w < 1.0);

        // Low rate -> scale up
        let w = scaling.scale(1.0, 2.0, 1000.0);
        assert!(w > 1.0);
    }

    #[test]
    fn test_budget_scaling() {
        let budget = BudgetScaling::new(10.0, 0.8);
        let mut weights = vec![2.0, 2.0, 2.0, 2.0, 2.0]; // Total = 10.0
        budget.normalize_outgoing(&mut weights);
        // Total should be 8.0 (80% of 10)
        let total: f32 = weights.iter().sum();
        assert!((total - 8.0).abs() < 0.1);
    }

    #[test]
    fn test_dopamine_system() {
        let config = BiophysicalConfig::default();
        let mut da = DopamineSystem::new(&config);

        assert!((da.level() - config.dopamine_baseline).abs() < 0.01);

        da.reward();
        assert!(da.level() > config.dopamine_baseline);

        da.punish();
        assert!(da.level() < 1.0);
    }

    #[test]
    fn test_metaplasticity() {
        let mut meta = Metaplasticity::new(10.0, 10000.0, 5.0); // theta=10Hz, target=5Hz

        // High activity -> theta increases
        meta.update(10.0, 1000.0);
        assert!(meta.threshold() > 10.0);

        // Low activity decreases the current threshold, not necessarily below its initial value.
        let high_activity_threshold = meta.threshold();
        meta.update(1.0, 1000.0);
        assert!(meta.threshold() < high_activity_threshold);
        assert!((meta.threshold() - 17.2).abs() < 1e-6);
    }
}
