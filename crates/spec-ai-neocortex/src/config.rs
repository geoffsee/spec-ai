//! Biophysical Configuration for Neocortex SNN
//!
//! All 50+ parameters from neocortex.ts BiophysicalConfig, validated via serde
//! with custom validators.

use anyhow;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Complete biophysical configuration for the cortical column simulation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BiophysicalConfig {
    // ========== Simulation Parameters ==========
    /// Time step in milliseconds (fixed at 1.0 ms for deterministic simulation)
    #[serde(default = "default_dt_ms")]
    pub dt_ms: f32,

    /// Random seed for deterministic stochasticity (vesicle release, connection probability)
    #[serde(default = "default_seed")]
    pub seed: u64,

    // ========== Neuron Biophysics ==========
    /// Membrane capacitance (pF)
    #[serde(default = "default_c_m_pf")]
    pub c_m_pf: f32,

    /// Soma leak reversal potential (mV)
    #[serde(default = "default_e_leak_mv")]
    pub e_leak_mv: f32,

    /// Soma leak conductance (nS)
    #[serde(default = "default_g_leak_ns")]
    pub g_leak_ns: f32,

    /// Apical leak reversal potential (mV)
    #[serde(default = "default_e_leak_apical_mv")]
    pub e_leak_apical_mv: f32,

    /// Apical leak conductance (nS)
    #[serde(default = "default_g_leak_apical_ns")]
    pub g_leak_apical_ns: f32,

    /// Axial coupling conductance between soma and apical (nS)
    #[serde(default = "default_g_coupling_ns")]
    pub g_coupling_ns: f32,

    /// Spike threshold (mV)
    #[serde(default = "default_v_threshold_mv")]
    pub v_threshold_mv: f32,

    /// Reset potential after spike (mV)
    #[serde(default = "default_v_reset_mv")]
    pub v_reset_mv: f32,

    /// Absolute refractory period (ms)
    #[serde(default = "default_refractory_ms")]
    pub refractory_ms: f32,

    /// AHP conductance increment per spike (nS)
    #[serde(default = "default_g_ahp_increment_ns")]
    pub g_ahp_increment_ns: f32,

    /// AHP decay time constant (ms)
    #[serde(default = "default_tau_ahp_ms")]
    pub tau_ahp_ms: f32,

    /// AHP reversal potential (mV)
    #[serde(default = "default_e_ahp_mv")]
    pub e_ahp_mv: f32,

    // ========== Synaptic Parameters ==========
    /// AMPA reversal potential (mV)
    #[serde(default = "default_e_ampa_mv")]
    pub e_ampa_mv: f32,

    /// NMDA reversal potential (mV)
    #[serde(default = "default_e_nmda_mv")]
    pub e_nmda_mv: f32,

    /// GABA_A reversal potential (mV)
    #[serde(default = "default_e_gaba_mv")]
    pub e_gaba_mv: f32,

    /// AMPA decay time constant (ms)
    #[serde(default = "default_tau_ampa_ms")]
    pub tau_ampa_ms: f32,

    /// NMDA decay time constant (ms)
    #[serde(default = "default_tau_nmda_ms")]
    pub tau_nmda_ms: f32,

    /// GABA_A decay time constant (ms)
    #[serde(default = "default_tau_gaba_ms")]
    pub tau_gaba_ms: f32,

    /// NMDA/AMPA conductance ratio at synapses
    #[serde(default = "default_nmda_ratio")]
    pub nmda_ratio: f32,

    /// Mg²⁺ concentration for NMDA voltage-dependent block (mM)
    #[serde(default = "default_mg_mm")]
    pub mg_mm: f32,

    /// NMDA voltage scale (mV) for Mg²⁺ unblock
    #[serde(default = "default_nmda_v_scale_mv")]
    pub nmda_v_scale_mv: f32,

    // ========== Synaptic Plasticity ==========
    /// STDP A+ potentiation amplitude
    #[serde(default = "default_stdp_a_plus")]
    pub stdp_a_plus: f32,

    /// STDP A- depression amplitude
    #[serde(default = "default_stdp_a_minus")]
    pub stdp_a_minus: f32,

    /// STDP pre-synaptic trace decay (ms)
    #[serde(default = "default_stdp_tau_pre_ms")]
    pub stdp_tau_pre_ms: f32,

    /// STDP post-synaptic trace decay (ms)
    #[serde(default = "default_stdp_tau_post_ms")]
    pub stdp_tau_post_ms: f32,

    /// STDP eligibility trace decay (ms) for three-factor learning
    #[serde(default = "default_stdp_tau_elig_ms")]
    pub stdp_tau_elig_ms: f32,

    /// STDP pre-synaptic trace decay (ms) - alias for backward compatibility
    #[serde(default = "default_stdp_tau_pre_ms")]
    pub stdp_tau_plus_ms: f32,

    /// STDP post-synaptic trace decay (ms) - alias for backward compatibility
    #[serde(default = "default_stdp_tau_post_ms")]
    pub stdp_tau_minus_ms: f32,

    /// Synaptic scaling target firing rate (Hz)
    #[serde(default = "default_scaling_target_rate_hz")]
    pub scaling_target_rate_hz: f32,

    /// Synaptic scaling target firing rate (Hz) - alias for backward compatibility
    #[serde(default = "default_scaling_target_rate_hz")]
    pub target_rate_hz: f32,

    /// Synaptic scaling time constant (ms)
    #[serde(default = "default_scaling_tau_ms")]
    pub scaling_tau_ms: f32,

    /// Synaptic scaling time constant (ms) - alias for backward compatibility
    #[serde(default = "default_scaling_tau_ms")]
    pub tau_scaling_ms: f32,

    /// Synaptic weight upper bound
    #[serde(default = "default_w_max")]
    pub w_max: f32,

    /// Synaptic weight lower bound
    #[serde(default = "default_w_min")]
    pub w_min: f32,

    /// Vesicle release fraction
    #[serde(default = "default_vesicle_release_frac")]
    pub vesicle_release_frac: f32,

    /// Vesicle recovery time constant (ms)
    #[serde(default = "default_tau_vesicle_rec_ms")]
    pub tau_vesicle_rec_ms: f32,

    // ========== Structural Plasticity ==========
    /// Enable structural plasticity (pruning/sprouting)
    #[serde(default)]
    pub structural_plasticity: bool,

    /// Pruning threshold (weights below this are candidates for removal)
    #[serde(default = "default_prune_threshold")]
    pub prune_threshold: f32,

    /// Sprouting probability per eligible pair per step
    #[serde(default = "default_sprout_probability")]
    pub sprout_probability: f32,

    /// Maximum synapses per neuron (hard cap)
    #[serde(default = "default_max_synapses_per_neuron")]
    pub max_synapses_per_neuron: usize,

    /// Structural plasticity check interval (steps)
    #[serde(default = "default_structural_interval_steps")]
    pub structural_interval_steps: usize,

    // ========== Astrocyte / Neuromodulation ==========
    /// Enable astrocyte K⁺ buffering
    #[serde(default)]
    pub astrocyte_enabled: bool,

    /// Astrocyte K⁺ uptake rate (mM/ms)
    #[serde(default = "default_astrocyte_k_uptake")]
    pub astrocyte_k_uptake: f32,

    /// Astrocyte K⁺ release rate (mM/ms)
    #[serde(default = "default_astrocyte_k_release")]
    pub astrocyte_k_release: f32,

    /// Baseline extracellular K⁺ (mM)
    #[serde(default = "default_k_out_baseline_mm")]
    pub k_out_baseline_mm: f32,

    /// Na⁺/K⁺ pump max rate (mM/ms)
    #[serde(default = "default_pump_max_rate")]
    pub pump_max_rate: f32,

    /// Pump K⁺ half-saturation (mM)
    #[serde(default = "default_pump_k_half_mm")]
    pub pump_k_half_mm: f32,

    /// Intracellular K⁺ concentration (mM)
    #[serde(default = "default_k_in_mm")]
    pub k_in_mm: f32,

    /// Extracellular Na⁺ concentration (mM)
    #[serde(default = "default_na_out_mm")]
    pub na_out_mm: f32,

    /// Na⁺/K⁺ pump strength (mM/ms)
    #[serde(default = "default_pump_strength")]
    pub pump_strength: f32,

    /// Pump K⁺ affinity (mM)
    #[serde(default = "default_pump_k_affinity_mm")]
    pub pump_k_affinity_mm: f32,

    /// Intracellular Na⁺ concentration (mM)
    #[serde(default = "default_na_in_mm")]
    pub na_in_mm: f32,

    /// Pump Na⁺ affinity (mM)
    #[serde(default = "default_pump_na_affinity_mm")]
    pub pump_na_affinity_mm: f32,

    /// Astrocyte time constant (ms)
    #[serde(default = "default_tau_astrocyte_k_ms")]
    pub tau_astrocyte_k_ms: f32,

    /// Enable dopamine modulation
    #[serde(default)]
    pub dopamine_enabled: bool,

    /// Dopamine baseline level
    #[serde(default = "default_dopamine_baseline")]
    pub dopamine_baseline: f32,

    /// Dopamine time constant (ms)
    #[serde(default = "default_tau_dopamine_ms")]
    pub tau_dopamine_ms: f32,

    /// Dopamine threshold for three-factor consolidation
    #[serde(default = "default_dopamine_threshold")]
    pub dopamine_threshold: f32,

    /// Enable endocannabinoid retrograde signaling
    #[serde(default)]
    pub endocannabinoid_enabled: bool,

    /// Endocannabinoid synthesis threshold (mV)
    #[serde(default = "default_ec_synthesis_threshold_mv")]
    pub ec_synthesis_threshold_mv: f32,

    /// Endocannabinoid decay time constant (ms)
    #[serde(default = "default_tau_ec_ms")]
    pub tau_ec_ms: f32,

    // ========== Network Architecture ==========
    /// L4 excitatory neuron count
    #[serde(default = "default_l4_excitatory")]
    pub l4_excitatory: usize,

    /// L4 inhibitory neuron count
    #[serde(default = "default_l4_inhibitory")]
    pub l4_inhibitory: usize,

    /// L2/3 excitatory neuron count
    #[serde(default = "default_l23_excitatory")]
    pub l23_excitatory: usize,

    /// L2/3 inhibitory neuron count
    #[serde(default = "default_l23_inhibitory")]
    pub l23_inhibitory: usize,

    /// L5 excitatory neuron count
    #[serde(default = "default_l5_excitatory")]
    pub l5_excitatory: usize,

    /// L5 inhibitory neuron count
    #[serde(default = "default_l5_inhibitory")]
    pub l5_inhibitory: usize,

    // ========== Connection Probabilities ==========
    /// L4→L2/3 connection probability
    #[serde(default = "default_p_l4_l23")]
    pub p_l4_l23: f32,

    /// L2/3→L5 connection probability
    #[serde(default = "default_p_l23_l5")]
    pub p_l23_l5: f32,

    /// L2/3→L5 *somatic* connection probability. The default wiring sends
    /// L2/3→L5 to the apical tuft only, which caps the somatic depolarization
    /// an L5 cell can reach at `g_coupling / (g_coupling + g_leak)` of the
    /// apical swing (about 12 mV, below the 20 mV threshold), so L5 can never
    /// spike. Set this above zero to add the basal/somatic feedforward path.
    #[serde(default = "default_p_l23_l5_soma")]
    pub p_l23_l5_soma: f32,

    /// Mean weight of the somatic L2/3→L5 projection.
    #[serde(default = "default_w_l23_l5_soma")]
    pub w_l23_l5_soma: f32,

    /// L5→L2/3 apical connection probability
    #[serde(default = "default_p_l5_l23_apical")]
    pub p_l5_l23_apical: f32,

    /// Recurrent L2/3 connection probability
    #[serde(default = "default_p_l23_rec")]
    pub p_l23_rec: f32,

    /// Recurrent L5 connection probability
    #[serde(default = "default_p_l5_rec")]
    pub p_l5_rec: f32,

    /// L2/3→L2/3 inhibitory connection probability
    #[serde(default = "default_p_l23_inh")]
    pub p_l23_inh: f32,

    /// L5→L5 inhibitory connection probability
    #[serde(default = "default_p_l5_inh")]
    pub p_l5_inh: f32,

    /// L4→L2/3 inhibitory connection probability
    #[serde(default = "default_p_l4_l23_inh")]
    pub p_l4_l23_inh: f32,

    /// L4→L4 inhibitory connection probability
    #[serde(default = "default_p_l4_inh")]
    pub p_l4_inh: f32,

    /// L5→L5 inhibitory connection probability (FS)
    #[serde(default = "default_p_l5_fs")]
    pub p_l5_fs: f32,

    /// Gap junction probability between inhibitory neurons
    #[serde(default = "default_p_gap_junction")]
    pub p_gap_junction: f32,

    /// Gap junction conductance (nS)
    #[serde(default = "default_g_gap_ns")]
    pub g_gap_ns: f32,

    // ========== Input/Output ==========
    /// Number of input channels (e.g., embedding dimensions)
    #[serde(default = "default_input_channels")]
    pub input_channels: usize,

    /// Input projection: channels per L4 neuron
    #[serde(default = "default_input_channels_per_neuron")]
    pub input_channels_per_neuron: usize,

    /// Readout: classes for L5 rate decoder
    #[serde(default = "default_num_classes")]
    pub num_classes: usize,

    /// Steps per run (for decoder training)
    #[serde(default = "default_sim_steps_per_run")]
    pub sim_steps_per_run: usize,

    /// Decoder learning rate
    #[serde(default = "default_decoder_lr")]
    pub decoder_lr: f32,

    /// Decoder weight decay
    #[serde(default = "default_decoder_weight_decay")]
    pub decoder_weight_decay: f32,

    /// Telemetry window (ms)
    #[serde(default = "default_telemetry_window_ms")]
    pub telemetry_window_ms: f32,

    /// Synaptic scaling update period (ms)
    #[serde(default = "default_scaling_period_ms")]
    pub scaling_period_ms: f32,

    /// Structural plasticity update period (ms)
    #[serde(default = "default_structural_period_ms")]
    pub structural_period_ms: f32,

    /// Telemetry sample interval (steps)
    #[serde(default = "default_telemetry_interval")]
    pub telemetry_interval: usize,

    // ========== Presets ==========
    /// Optional preset name for quick configuration
    #[serde(default)]
    pub preset: Option<String>,
}

// Default value functions for serde
fn default_dt_ms() -> f32 {
    1.0
}
fn default_seed() -> u64 {
    42
}
fn default_c_m_pf() -> f32 {
    200.0
}
fn default_e_leak_mv() -> f32 {
    -70.0
}
fn default_g_leak_ns() -> f32 {
    10.0
}
fn default_e_leak_apical_mv() -> f32 {
    -70.0
}
fn default_g_leak_apical_ns() -> f32 {
    10.0
}
fn default_g_coupling_ns() -> f32 {
    2.0
}
fn default_v_threshold_mv() -> f32 {
    -50.0
}
fn default_v_reset_mv() -> f32 {
    -60.0
}
fn default_refractory_ms() -> f32 {
    2.0
}
fn default_g_ahp_increment_ns() -> f32 {
    0.5
}
fn default_tau_ahp_ms() -> f32 {
    100.0
}
fn default_e_ahp_mv() -> f32 {
    -80.0
}
fn default_e_ampa_mv() -> f32 {
    0.0
}
fn default_e_nmda_mv() -> f32 {
    0.0
}
fn default_e_gaba_mv() -> f32 {
    -75.0
}
fn default_tau_ampa_ms() -> f32 {
    2.0
}
fn default_tau_nmda_ms() -> f32 {
    100.0
}
fn default_tau_gaba_ms() -> f32 {
    5.0
}
fn default_nmda_ratio() -> f32 {
    0.5
}
fn default_mg_mm() -> f32 {
    1.0
}
fn default_nmda_v_scale_mv() -> f32 {
    20.0
}
fn default_stdp_a_plus() -> f32 {
    0.01
}
fn default_stdp_a_minus() -> f32 {
    0.012
}
fn default_stdp_tau_pre_ms() -> f32 {
    20.0
}
fn default_stdp_tau_post_ms() -> f32 {
    20.0
}
fn default_stdp_tau_elig_ms() -> f32 {
    500.0
}
fn default_scaling_target_rate_hz() -> f32 {
    5.0
}
fn default_scaling_tau_ms() -> f32 {
    10000.0
}
fn default_w_max() -> f32 {
    5.0
}
fn default_w_min() -> f32 {
    0.0
}
fn default_vesicle_release_frac() -> f32 {
    0.2
}
fn default_tau_vesicle_rec_ms() -> f32 {
    500.0
}
fn default_prune_threshold() -> f32 {
    0.05
}
fn default_sprout_probability() -> f32 {
    0.001
}
fn default_max_synapses_per_neuron() -> usize {
    1000
}
fn default_structural_interval_steps() -> usize {
    10000
}
fn default_astrocyte_k_uptake() -> f32 {
    0.02
}
fn default_astrocyte_k_release() -> f32 {
    0.005
}
fn default_k_out_baseline_mm() -> f32 {
    3.5
}
fn default_pump_max_rate() -> f32 {
    0.01
}
fn default_pump_k_half_mm() -> f32 {
    2.0
}
fn default_pump_strength() -> f32 {
    0.01
}
fn default_pump_k_affinity_mm() -> f32 {
    2.0
}
fn default_na_in_mm() -> f32 {
    15.0
}
fn default_pump_na_affinity_mm() -> f32 {
    10.0
}
fn default_k_in_mm() -> f32 {
    140.0
}
fn default_na_out_mm() -> f32 {
    145.0
}
fn default_tau_astrocyte_k_ms() -> f32 {
    1000.0
}
fn default_dopamine_baseline() -> f32 {
    0.1
}
fn default_dopamine_threshold() -> f32 {
    0.05
}
fn default_tau_dopamine_ms() -> f32 {
    2000.0
}
fn default_ec_synthesis_threshold_mv() -> f32 {
    -40.0
}
fn default_tau_ec_ms() -> f32 {
    500.0
}
fn default_l4_excitatory() -> usize {
    64
}
fn default_l4_inhibitory() -> usize {
    16
}
fn default_l23_excitatory() -> usize {
    128
}
fn default_l23_inhibitory() -> usize {
    32
}
fn default_l5_excitatory() -> usize {
    64
}
fn default_l5_inhibitory() -> usize {
    16
}
fn default_p_l4_l23() -> f32 {
    0.3
}
fn default_p_l23_l5() -> f32 {
    0.2
}
fn default_p_l23_l5_soma() -> f32 {
    0.0
}
fn default_w_l23_l5_soma() -> f32 {
    2.0
}
fn default_p_l5_l23_apical() -> f32 {
    0.15
}
fn default_p_l23_rec() -> f32 {
    0.1
}
fn default_p_l5_rec() -> f32 {
    0.08
}
fn default_p_l23_inh() -> f32 {
    0.25
}
fn default_p_l5_inh() -> f32 {
    0.2
}
fn default_p_l4_l23_inh() -> f32 {
    0.2
}
fn default_p_l4_inh() -> f32 {
    0.3
}
fn default_p_l5_fs() -> f32 {
    0.4
}
fn default_p_gap_junction() -> f32 {
    0.1
}
fn default_g_gap_ns() -> f32 {
    0.5
}
fn default_input_channels() -> usize {
    32
}
fn default_input_channels_per_neuron() -> usize {
    4
}
fn default_num_classes() -> usize {
    2
}
fn default_sim_steps_per_run() -> usize {
    1000
}
fn default_decoder_lr() -> f32 {
    0.01
}
fn default_decoder_weight_decay() -> f32 {
    0.001
}
fn default_telemetry_window_ms() -> f32 {
    1000.0
}
fn default_scaling_period_ms() -> f32 {
    1000.0
}
fn default_structural_period_ms() -> f32 {
    10000.0
}
fn default_biophysical_telemetry_interval() -> usize {
    100
}

impl Default for BiophysicalConfig {
    fn default() -> Self {
        Self {
            dt_ms: default_dt_ms(),
            seed: default_seed(),
            c_m_pf: default_c_m_pf(),
            e_leak_mv: default_e_leak_mv(),
            g_leak_ns: default_g_leak_ns(),
            e_leak_apical_mv: default_e_leak_apical_mv(),
            g_leak_apical_ns: default_g_leak_apical_ns(),
            g_coupling_ns: default_g_coupling_ns(),
            v_threshold_mv: default_v_threshold_mv(),
            v_reset_mv: default_v_reset_mv(),
            refractory_ms: default_refractory_ms(),
            g_ahp_increment_ns: default_g_ahp_increment_ns(),
            tau_ahp_ms: default_tau_ahp_ms(),
            e_ahp_mv: default_e_ahp_mv(),
            e_ampa_mv: default_e_ampa_mv(),
            e_nmda_mv: default_e_nmda_mv(),
            e_gaba_mv: default_e_gaba_mv(),
            tau_ampa_ms: default_tau_ampa_ms(),
            tau_nmda_ms: default_tau_nmda_ms(),
            tau_gaba_ms: default_tau_gaba_ms(),
            nmda_ratio: default_nmda_ratio(),
            mg_mm: default_mg_mm(),
            nmda_v_scale_mv: default_nmda_v_scale_mv(),
            stdp_a_plus: default_stdp_a_plus(),
            stdp_a_minus: default_stdp_a_minus(),
            stdp_tau_pre_ms: default_stdp_tau_pre_ms(),
            stdp_tau_post_ms: default_stdp_tau_post_ms(),
            stdp_tau_plus_ms: default_stdp_tau_pre_ms(),
            stdp_tau_minus_ms: default_stdp_tau_post_ms(),
            stdp_tau_elig_ms: default_stdp_tau_elig_ms(),
            scaling_target_rate_hz: default_scaling_target_rate_hz(),
            scaling_tau_ms: default_scaling_tau_ms(),
            target_rate_hz: default_scaling_target_rate_hz(),
            tau_scaling_ms: default_scaling_tau_ms(),
            w_max: default_w_max(),
            w_min: default_w_min(),
            vesicle_release_frac: default_vesicle_release_frac(),
            tau_vesicle_rec_ms: default_tau_vesicle_rec_ms(),
            structural_plasticity: false,
            prune_threshold: default_prune_threshold(),
            sprout_probability: default_sprout_probability(),
            max_synapses_per_neuron: default_max_synapses_per_neuron(),
            structural_interval_steps: default_structural_interval_steps(),
            astrocyte_enabled: true,
            astrocyte_k_uptake: default_astrocyte_k_uptake(),
            astrocyte_k_release: default_astrocyte_k_release(),
            k_out_baseline_mm: default_k_out_baseline_mm(),
            pump_max_rate: default_pump_max_rate(),
            pump_k_half_mm: default_pump_k_half_mm(),
            pump_strength: default_pump_strength(),
            pump_k_affinity_mm: default_pump_k_affinity_mm(),
            na_in_mm: default_na_in_mm(),
            pump_na_affinity_mm: default_pump_na_affinity_mm(),
            k_in_mm: default_k_in_mm(),
            na_out_mm: default_na_out_mm(),
            tau_astrocyte_k_ms: default_tau_astrocyte_k_ms(),
            dopamine_enabled: true,
            dopamine_baseline: default_dopamine_baseline(),
            dopamine_threshold: default_dopamine_threshold(),
            tau_dopamine_ms: default_tau_dopamine_ms(),
            endocannabinoid_enabled: true,
            ec_synthesis_threshold_mv: default_ec_synthesis_threshold_mv(),
            tau_ec_ms: default_tau_ec_ms(),
            l4_excitatory: default_l4_excitatory(),
            l4_inhibitory: default_l4_inhibitory(),
            l23_excitatory: default_l23_excitatory(),
            l23_inhibitory: default_l23_inhibitory(),
            l5_excitatory: default_l5_excitatory(),
            l5_inhibitory: default_l5_inhibitory(),
            p_l4_l23: default_p_l4_l23(),
            p_l23_l5: default_p_l23_l5(),
            p_l23_l5_soma: default_p_l23_l5_soma(),
            w_l23_l5_soma: default_w_l23_l5_soma(),
            p_l5_l23_apical: default_p_l5_l23_apical(),
            p_l23_rec: default_p_l23_rec(),
            p_l5_rec: default_p_l5_rec(),
            p_l23_inh: default_p_l23_inh(),
            p_l5_inh: default_p_l5_inh(),
            p_l4_l23_inh: default_p_l4_l23_inh(),
            p_l4_inh: default_p_l4_inh(),
            p_l5_fs: default_p_l5_fs(),
            p_gap_junction: default_p_gap_junction(),
            g_gap_ns: default_g_gap_ns(),
            input_channels: default_input_channels(),
            input_channels_per_neuron: default_input_channels_per_neuron(),
            num_classes: default_num_classes(),
            sim_steps_per_run: default_sim_steps_per_run(),
            decoder_lr: default_decoder_lr(),
            decoder_weight_decay: default_decoder_weight_decay(),
            telemetry_window_ms: default_telemetry_window_ms(),
            scaling_period_ms: default_scaling_period_ms(),
            structural_period_ms: default_structural_period_ms(),
            telemetry_interval: default_biophysical_telemetry_interval(),
            preset: None,
        }
    }
}

impl BiophysicalConfig {
    /// Validate all parameters are within physiological bounds
    pub fn validate(&self) -> Result<(), String> {
        if self.dt_ms <= 0.0 || self.dt_ms > 10.0 {
            return Err("dt_ms must be in (0, 10]".to_string());
        }
        if self.c_m_pf <= 0.0 {
            return Err("c_m_pf must be positive".to_string());
        }
        if self.g_leak_ns <= 0.0 {
            return Err("g_leak_ns must be positive".to_string());
        }
        if self.g_leak_apical_ns <= 0.0 {
            return Err("g_leak_apical_ns must be positive".to_string());
        }
        if self.g_coupling_ns < 0.0 {
            return Err("g_coupling_ns must be non-negative".to_string());
        }
        if self.v_threshold_mv <= self.v_reset_mv {
            return Err("v_threshold_mv must be > v_reset_mv".to_string());
        }
        if self.refractory_ms < 0.0 {
            return Err("refractory_ms must be non-negative".to_string());
        }
        if self.tau_ahp_ms <= 0.0 {
            return Err("tau_ahp_ms must be positive".to_string());
        }
        if self.tau_ampa_ms <= 0.0 {
            return Err("tau_ampa_ms must be positive".to_string());
        }
        if self.tau_nmda_ms <= 0.0 {
            return Err("tau_nmda_ms must be positive".to_string());
        }
        if self.tau_gaba_ms <= 0.0 {
            return Err("tau_gaba_ms must be positive".to_string());
        }
        if !(0.0..=1.0).contains(&self.nmda_ratio) {
            return Err("nmda_ratio must be in [0, 1]".to_string());
        }
        if self.mg_mm < 0.0 {
            return Err("mg_mm must be non-negative".to_string());
        }
        if self.stdp_tau_pre_ms <= 0.0 {
            return Err("stdp_tau_pre_ms must be positive".to_string());
        }
        if self.stdp_tau_post_ms <= 0.0 {
            return Err("stdp_tau_post_ms must be positive".to_string());
        }
        if self.stdp_tau_elig_ms <= 0.0 {
            return Err("stdp_tau_elig_ms must be positive".to_string());
        }
        if self.scaling_target_rate_hz <= 0.0 {
            return Err("scaling_target_rate_hz must be positive".to_string());
        }
        if self.scaling_tau_ms <= 0.0 {
            return Err("scaling_tau_ms must be positive".to_string());
        }
        if self.w_max <= self.w_min {
            return Err("w_max must be > w_min".to_string());
        }
        if self.prune_threshold < 0.0 {
            return Err("prune_threshold must be non-negative".to_string());
        }
        if !(0.0..=1.0).contains(&self.sprout_probability) {
            return Err("sprout_probability must be in [0, 1]".to_string());
        }
        if self.max_synapses_per_neuron == 0 {
            return Err("max_synapses_per_neuron must be > 0".to_string());
        }
        if self.structural_interval_steps == 0 {
            return Err("structural_interval_steps must be > 0".to_string());
        }
        if self.astrocyte_k_uptake < 0.0 {
            return Err("astrocyte_k_uptake must be non-negative".to_string());
        }
        if self.astrocyte_k_release < 0.0 {
            return Err("astrocyte_k_release must be non-negative".to_string());
        }
        if self.k_out_baseline_mm < 0.0 {
            return Err("k_out_baseline_mm must be non-negative".to_string());
        }
        if self.pump_max_rate < 0.0 {
            return Err("pump_max_rate must be non-negative".to_string());
        }
        if self.pump_k_half_mm < 0.0 {
            return Err("pump_k_half_mm must be non-negative".to_string());
        }
        if self.tau_astrocyte_k_ms <= 0.0 {
            return Err("tau_astrocyte_k_ms must be positive".to_string());
        }
        if self.tau_dopamine_ms <= 0.0 {
            return Err("tau_dopamine_ms must be positive".to_string());
        }
        if self.tau_ec_ms <= 0.0 {
            return Err("tau_ec_ms must be positive".to_string());
        }
        if self.l4_excitatory == 0
            || self.l4_inhibitory == 0
            || self.l23_excitatory == 0
            || self.l23_inhibitory == 0
            || self.l5_excitatory == 0
            || self.l5_inhibitory == 0
        {
            return Err("all layer neuron counts must be > 0".to_string());
        }
        if self.input_channels == 0 {
            return Err("input_channels must be > 0".to_string());
        }
        if self.input_channels_per_neuron == 0 {
            return Err("input_channels_per_neuron must be > 0".to_string());
        }
        if self.num_classes == 0 {
            return Err("num_classes must be > 0".to_string());
        }
        if self.sim_steps_per_run == 0 {
            return Err("sim_steps_per_run must be > 0".to_string());
        }
        // Validate connection probabilities
        for (name, p) in [
            ("p_l4_l23", self.p_l4_l23),
            ("p_l23_l5", self.p_l23_l5),
            ("p_l23_l5_soma", self.p_l23_l5_soma),
            ("p_l5_l23_apical", self.p_l5_l23_apical),
            ("p_l23_rec", self.p_l23_rec),
            ("p_l5_rec", self.p_l5_rec),
            ("p_l23_inh", self.p_l23_inh),
            ("p_l5_inh", self.p_l5_inh),
            ("p_l4_l23_inh", self.p_l4_l23_inh),
            ("p_l4_inh", self.p_l4_inh),
            ("p_l5_fs", self.p_l5_fs),
            ("p_gap_junction", self.p_gap_junction),
        ] {
            if !(0.0..=1.0).contains(&p) {
                return Err(format!("{} must be in [0, 1]", name));
            }
        }
        if self.g_gap_ns < 0.0 {
            return Err("g_gap_ns must be non-negative".to_string());
        }
        Ok(())
    }

    /// Total number of neurons in the column
    pub fn total_neurons(&self) -> usize {
        self.l4_excitatory
            + self.l4_inhibitory
            + self.l23_excitatory
            + self.l23_inhibitory
            + self.l5_excitatory
            + self.l5_inhibitory
    }

    /// Total number of excitatory neurons
    pub fn total_excitatory(&self) -> usize {
        self.l4_excitatory + self.l23_excitatory + self.l5_excitatory
    }

    /// Total number of inhibitory neurons
    pub fn total_inhibitory(&self) -> usize {
        self.l4_inhibitory + self.l23_inhibitory + self.l5_inhibitory
    }
}

/// Layer specification for column topology
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Layer {
    L4,
    L23,
    L5,
}

/// Neuron type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum NeuronType {
    Excitatory,
    Inhibitory,
}

/// Neuron identifier with layer and type info
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct NeuronId {
    pub index: usize,
    pub layer: Layer,
    pub neuron_type: NeuronType,
}

impl NeuronId {
    pub fn new(index: usize, layer: Layer, neuron_type: NeuronType) -> Self {
        Self {
            index,
            layer,
            neuron_type,
        }
    }

    /// Get global index across all layers
    pub fn global_index(&self, config: &BiophysicalConfig) -> usize {
        let mut offset = 0;
        match self.layer {
            Layer::L4 => {},
            Layer::L23 => {
                offset += config.l4_excitatory + config.l4_inhibitory;
            },
            Layer::L5 => {
                offset += config.l4_excitatory
                    + config.l4_inhibitory
                    + config.l23_excitatory
                    + config.l23_inhibitory;
            },
        }
        match self.neuron_type {
            NeuronType::Excitatory => offset + self.index,
            NeuronType::Inhibitory => {
                let exc_count = match self.layer {
                    Layer::L4 => config.l4_excitatory,
                    Layer::L23 => config.l23_excitatory,
                    Layer::L5 => config.l5_excitatory,
                };
                offset + exc_count + self.index
            },
        }
    }
}

/// Complete neocortex configuration including biophysical params and engine settings
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "NeocortexConfigWire")]
pub struct NeocortexConfig {
    /// Biophysical parameters
    #[serde(flatten)]
    pub biophysical: BiophysicalConfig,

    /// Number of simulation steps per agent step
    #[serde(default = "default_steps_per_agent_step")]
    pub steps_per_agent_step: usize,

    /// Enable learning (STDP, scaling, structural)
    #[serde(default = "default_learning_enabled")]
    pub learning_enabled: bool,

    /// Enable telemetry collection
    #[serde(default = "default_telemetry_enabled")]
    pub telemetry_enabled: bool,

    /// Telemetry sample interval (steps)
    #[serde(default = "default_telemetry_interval")]
    pub telemetry_interval: usize,

    /// Input embedding dimension
    #[serde(default = "default_embedding_dim")]
    pub embedding_dim: usize,
}

// The flattened configuration has two telemetry intervals. Keep the established
// agent key and only emit an additional key when the simulation interval differs.
#[derive(Deserialize)]
struct NeocortexConfigWire {
    #[serde(flatten)]
    biophysical: BiophysicalConfig,
    #[serde(default = "default_steps_per_agent_step")]
    steps_per_agent_step: usize,
    #[serde(default = "default_learning_enabled")]
    learning_enabled: bool,
    #[serde(default = "default_telemetry_enabled")]
    telemetry_enabled: bool,
    #[serde(default = "default_telemetry_interval")]
    telemetry_interval: usize,
    #[serde(default)]
    biophysical_telemetry_interval: Option<usize>,
    #[serde(default = "default_embedding_dim")]
    embedding_dim: usize,
}

impl From<NeocortexConfigWire> for NeocortexConfig {
    fn from(mut wire: NeocortexConfigWire) -> Self {
        wire.biophysical.telemetry_interval = wire
            .biophysical_telemetry_interval
            .unwrap_or(wire.telemetry_interval);
        Self {
            biophysical: wire.biophysical,
            steps_per_agent_step: wire.steps_per_agent_step,
            learning_enabled: wire.learning_enabled,
            telemetry_enabled: wire.telemetry_enabled,
            telemetry_interval: wire.telemetry_interval,
            embedding_dim: wire.embedding_dim,
        }
    }
}

impl Serialize for NeocortexConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields =
            serde_json::to_value(&self.biophysical).map_err(serde::ser::Error::custom)?;
        let map = fields.as_object_mut().ok_or_else(|| {
            serde::ser::Error::custom("biophysical configuration must be an object")
        })?;
        // TOML has no null value; an absent optional preset retains its default.
        if self.biophysical.preset.is_none() {
            map.remove("preset");
        }
        map.insert(
            "steps_per_agent_step".into(),
            self.steps_per_agent_step.into(),
        );
        map.insert("learning_enabled".into(), self.learning_enabled.into());
        map.insert("telemetry_enabled".into(), self.telemetry_enabled.into());
        map.insert("telemetry_interval".into(), self.telemetry_interval.into());
        map.insert("embedding_dim".into(), self.embedding_dim.into());
        if self.biophysical.telemetry_interval != self.telemetry_interval {
            map.insert(
                "biophysical_telemetry_interval".into(),
                self.biophysical.telemetry_interval.into(),
            );
        }
        fields.serialize(serializer)
    }
}

fn default_steps_per_agent_step() -> usize {
    10
}
fn default_learning_enabled() -> bool {
    true
}
fn default_telemetry_enabled() -> bool {
    true
}
fn default_telemetry_interval() -> usize {
    100
}
fn default_embedding_dim() -> usize {
    384
}

impl Default for NeocortexConfig {
    fn default() -> Self {
        Self {
            biophysical: BiophysicalConfig::default(),
            steps_per_agent_step: default_steps_per_agent_step(),
            learning_enabled: default_learning_enabled(),
            telemetry_enabled: default_telemetry_enabled(),
            telemetry_interval: default_telemetry_interval(),
            embedding_dim: default_embedding_dim(),
        }
    }
}

impl NeocortexConfig {
    /// Validate the entire configuration
    pub fn validate(&self) -> Result<(), String> {
        self.biophysical.validate()?;
        if self.steps_per_agent_step == 0 {
            return Err("steps_per_agent_step must be > 0".to_string());
        }
        if self.embedding_dim == 0 {
            return Err("embedding_dim must be > 0".to_string());
        }
        if self.telemetry_interval == 0 {
            return Err("telemetry_interval must be > 0".to_string());
        }
        Ok(())
    }

    /// Preset: Anomaly detection (high sensitivity, fast dynamics)
    pub fn preset_anomaly() -> Self {
        let mut config = Self::default();
        config.biophysical.preset = Some("anomaly".to_string());
        config.biophysical.l4_excitatory = 32;
        config.biophysical.l4_inhibitory = 8;
        config.biophysical.l23_excitatory = 64;
        config.biophysical.l23_inhibitory = 16;
        config.biophysical.l5_excitatory = 32;
        config.biophysical.l5_inhibitory = 8;
        config.biophysical.p_l4_l23 = 0.4;
        config.biophysical.p_l23_l5 = 0.3;
        config.biophysical.p_l5_l23_apical = 0.2;
        config.biophysical.sim_steps_per_run = 500;
        config.biophysical.num_classes = 2;
        config.biophysical.k_out_baseline_mm = 3.0;
        config.biophysical.tau_astrocyte_k_ms = 500.0;
        config.biophysical.dopamine_enabled = false;
        config
    }

    /// Preset: Reinforcement learning (dopamine-gated plasticity)
    pub fn preset_rl() -> Self {
        let mut config = Self::default();
        config.biophysical.preset = Some("rl".to_string());
        config.biophysical.dopamine_enabled = true;
        config.biophysical.dopamine_baseline = 0.05;
        config.biophysical.stdp_a_plus = 0.02;
        config.biophysical.stdp_a_minus = 0.01;
        config.biophysical.stdp_tau_elig_ms = 1000.0;
        config.biophysical.scaling_tau_ms = 50000.0;
        config.biophysical.sim_steps_per_run = 2000;
        config.biophysical.num_classes = 10;
        config
    }

    /// Preset: Computational psychiatry (metabolic stress, altered E/I)
    pub fn preset_psychiatry() -> Self {
        let mut config = Self::default();
        config.biophysical.preset = Some("psychiatry".to_string());
        config.biophysical.l4_excitatory = 48;
        config.biophysical.l4_inhibitory = 12;
        config.biophysical.l23_excitatory = 96;
        config.biophysical.l23_inhibitory = 24;
        config.biophysical.l5_excitatory = 48;
        config.biophysical.l5_inhibitory = 12;
        config.biophysical.k_out_baseline_mm = 4.5; // Elevated K+ (seizure-like)
        config.biophysical.tau_astrocyte_k_ms = 5000.0; // Impaired buffering
        config.biophysical.sim_steps_per_run = 1000;
        config.biophysical.num_classes = 5; // Symptom clusters
        config
    }

    /// Get a preset by name
    pub fn from_preset(name: &str) -> Option<Self> {
        match name {
            "anomaly" => Some(Self::preset_anomaly()),
            "rl" => Some(Self::preset_rl()),
            "psychiatry" => Some(Self::preset_psychiatry()),
            _ => None,
        }
    }
}

/// Configuration for discrete sequence memory
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscreteMemoryConfig {
    /// Total SDR dimensions (bits)
    #[serde(default = "default_sdr_dimensions")]
    pub sdr_dimensions: usize,
    /// Number of active bits per SDR
    #[serde(default = "default_active_bits")]
    pub active_bits: usize,
    /// Number of mini-columns
    #[serde(default = "default_num_columns")]
    pub num_columns: usize,
    /// Cells per column
    #[serde(default = "default_cells_per_column")]
    pub cells_per_column: usize,
    /// Activation threshold for column (overlap with input)
    #[serde(default = "default_activation_threshold")]
    pub activation_threshold: usize,
    /// Learning radius for distal segments
    #[serde(default = "default_learning_radius")]
    pub learning_radius: usize,
    /// Maximum synapses per segment
    #[serde(default = "default_max_synapses_per_segment")]
    pub max_synapses_per_segment: usize,
    /// Minimum synapses for segment activation
    #[serde(default = "default_min_synapses")]
    pub min_synapses: usize,
    /// Permanence increment on reinforcement
    #[serde(default = "default_permanence_inc")]
    pub permanence_inc: f32,
    /// Permanence decrement on punishment
    #[serde(default = "default_permanence_dec")]
    pub permanence_dec: f32,
    /// Connected permanence threshold
    #[serde(default = "default_connected_permanence")]
    pub connected_permanence: f32,
    /// Initial permanence
    #[serde(default = "default_initial_permanence")]
    pub initial_permanence: f32,
    /// Global inhibition: top-k columns
    #[serde(default = "default_global_inhibition")]
    pub global_inhibition: usize,
    /// Anomaly threshold (Jaccard distance)
    #[serde(default = "default_anomaly_threshold")]
    pub anomaly_threshold: f32,
    /// Predictive window (how many steps to predict)
    #[serde(default = "default_predictive_window")]
    pub predictive_window: usize,
}

fn default_sdr_dimensions() -> usize {
    2048
}
fn default_active_bits() -> usize {
    40
}
fn default_num_columns() -> usize {
    2048
}
fn default_cells_per_column() -> usize {
    32
}
fn default_activation_threshold() -> usize {
    12
}
fn default_learning_radius() -> usize {
    16
}
fn default_max_synapses_per_segment() -> usize {
    40
}
fn default_min_synapses() -> usize {
    8
}
fn default_permanence_inc() -> f32 {
    0.1
}
fn default_permanence_dec() -> f32 {
    0.01
}
fn default_connected_permanence() -> f32 {
    0.5
}
fn default_initial_permanence() -> f32 {
    0.21
}
fn default_global_inhibition() -> usize {
    40
}
fn default_anomaly_threshold() -> f32 {
    0.5
}
fn default_predictive_window() -> usize {
    1
}

impl Default for DiscreteMemoryConfig {
    fn default() -> Self {
        Self {
            sdr_dimensions: default_sdr_dimensions(),
            active_bits: default_active_bits(),
            num_columns: default_num_columns(),
            cells_per_column: default_cells_per_column(),
            activation_threshold: default_activation_threshold(),
            learning_radius: default_learning_radius(),
            max_synapses_per_segment: default_max_synapses_per_segment(),
            min_synapses: default_min_synapses(),
            permanence_inc: default_permanence_inc(),
            permanence_dec: default_permanence_dec(),
            connected_permanence: default_connected_permanence(),
            initial_permanence: default_initial_permanence(),
            global_inhibition: default_global_inhibition(),
            anomaly_threshold: default_anomaly_threshold(),
            predictive_window: default_predictive_window(),
        }
    }
}

impl DiscreteMemoryConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.sdr_dimensions == 0 {
            anyhow::bail!("sdr_dimensions must be > 0");
        }
        if self.active_bits == 0 || self.active_bits > self.sdr_dimensions {
            anyhow::bail!("active_bits must be in (0, sdr_dimensions]");
        }
        if self.num_columns == 0 {
            anyhow::bail!("num_columns must be > 0");
        }
        if self.cells_per_column == 0 {
            anyhow::bail!("cells_per_column must be > 0");
        }
        if self.activation_threshold > self.active_bits {
            anyhow::bail!("activation_threshold cannot exceed active_bits");
        }
        if self.connected_permanence < 0.0 || self.connected_permanence > 1.0 {
            anyhow::bail!("connected_permanence must be in [0, 1]");
        }
        Ok(())
    }
}

/// Configuration for coupling gains and delays
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouplingConfig {
    /// Gain from context confidence to apical drive
    #[serde(default = "default_context_to_apical_gain")]
    pub context_to_apical_gain: f32,
    /// Gain from anomaly/surprise to apical drive
    #[serde(default = "default_anomaly_to_apical_gain")]
    pub anomaly_to_apical_gain: f32,
    /// Baseline apical drive
    #[serde(default = "default_apical_baseline")]
    pub apical_baseline: f32,
    /// Apical feedback delay (sim steps)
    #[serde(default = "default_apical_feedback_delay")]
    pub apical_feedback_delay: usize,
    /// Maximum apical drive
    #[serde(default = "default_max_apical_drive")]
    pub max_apical_drive: f32,
    /// Reward gain
    #[serde(default = "default_reward_gain")]
    pub reward_gain: f32,
    /// Surprise gain (for ablation only)
    #[serde(default = "default_surprise_gain")]
    pub surprise_gain: f32,
    /// Target L2/3+L5 excitatory neuron count
    #[serde(default)]
    pub target_neuron_count: usize,
}

fn default_context_to_apical_gain() -> f32 {
    0.5
}
fn default_anomaly_to_apical_gain() -> f32 {
    1.0
}
fn default_apical_baseline() -> f32 {
    0.1
}
fn default_apical_feedback_delay() -> usize {
    5
}
fn default_max_apical_drive() -> f32 {
    10.0
}
fn default_reward_gain() -> f32 {
    0.3
}
fn default_surprise_gain() -> f32 {
    0.0
}

impl Default for CouplingConfig {
    fn default() -> Self {
        Self {
            context_to_apical_gain: default_context_to_apical_gain(),
            anomaly_to_apical_gain: default_anomaly_to_apical_gain(),
            apical_baseline: default_apical_baseline(),
            apical_feedback_delay: default_apical_feedback_delay(),
            max_apical_drive: default_max_apical_drive(),
            reward_gain: default_reward_gain(),
            surprise_gain: default_surprise_gain(),
            target_neuron_count: 0,
        }
    }
}

impl CouplingConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.target_neuron_count == 0 {
            anyhow::bail!("target_neuron_count must be > 0");
        }
        if self.apical_feedback_delay == 0 {
            anyhow::bail!("apical_feedback_delay must be > 0");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neocortex_config_round_trips_distinct_telemetry_intervals() {
        let mut config = NeocortexConfig::default();
        config.telemetry_interval = 7;
        config.biophysical.telemetry_interval = 11;
        let json = serde_json::to_string(&config).unwrap();
        let restored: NeocortexConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.telemetry_interval, 7);
        assert_eq!(restored.biophysical.telemetry_interval, 11);
    }

    #[test]
    fn test_default_config_validates() {
        let config = BiophysicalConfig::default();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_config_total_neurons() {
        let config = BiophysicalConfig::default();
        assert_eq!(config.total_neurons(), 64 + 16 + 128 + 32 + 64 + 16); // 320
    }

    #[test]
    fn test_preset_anomaly() {
        let config = NeocortexConfig::preset_anomaly();
        assert_eq!(config.biophysical.preset, Some("anomaly".to_string()));
        assert_eq!(config.biophysical.num_classes, 2);
    }

    #[test]
    fn test_preset_rl() {
        let config = NeocortexConfig::preset_rl();
        assert_eq!(config.biophysical.preset, Some("rl".to_string()));
    }

    #[test]
    fn test_preset_psychiatry() {
        let config = NeocortexConfig::preset_psychiatry();
        assert_eq!(config.biophysical.preset, Some("psychiatry".to_string()));
    }
}
