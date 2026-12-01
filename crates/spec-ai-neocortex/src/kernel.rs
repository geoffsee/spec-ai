//! Biophysical Kernel - Pure Functions for Neuronal Computation
//!
//! Implements the core biophysical computations from neocortex.ts `specializeKernel`:
//! - NMDA Mg²⁺ voltage-dependent unblock
//! - Goldman-Hodgkin-Katz (GHK) leak potential
//! - Nernst reversal potentials
//! - Cable equation coupling between soma and apical compartments

use crate::config::BiophysicalConfig;

/// NMDA receptor Mg²⁺ voltage-dependent unblock function
///
/// Implements the standard Mg²⁺ block formula:
/// B(V) = 1 / (1 + [Mg²⁺] * exp(-V / V_scale) / 3.57)
///
/// Where V_scale ≈ 16 mV at physiological temperature.
/// This is the key non-linearity enabling coincidence detection in NMDA receptors.
pub fn nmda_unblock(v_mv: f32, config: &BiophysicalConfig) -> f32 {
    let mg = config.mg_mm;
    let v_scale = config.nmda_v_scale_mv;
    // Standard formula: 1 / (1 + [Mg] * exp(-V/V_scale) / 3.57)
    // 3.57 is the concentration factor at 0 mV
    1.0 / (1.0 + mg * (-v_mv / v_scale).exp() / 3.57)
}

/// Goldman-Hodgkin-Katz voltage equation for leak potential
///
/// Computes the reversal potential for a leak channel permeable to
/// multiple ions (primarily K⁺ and Na⁺):
/// E_leak = (RT/F) * ln((P_K[K⁺]_out + P_Na[Na⁺]_out) / (P_K[K⁺]_in + P_Na[Na⁺]_in))
///
/// For typical leak channels, P_Na/P_K ≈ 0.02-0.05
pub fn ghk_leak_potential(
    k_out: f32,
    k_in: f32,
    na_out: f32,
    na_in: f32,
    p_na_over_p_k: f32,
    temperature_celsius: f32,
) -> f32 {
    // RT/F at given temperature (mV)
    let rt_over_f = 0.08617333 * (temperature_celsius + 273.15); // R/F in mV/K

    let numerator = k_out + p_na_over_p_k * na_out;
    let denominator = k_in + p_na_over_p_k * na_in;

    if denominator <= 0.0 {
        return -70.0; // Fallback
    }

    rt_over_f * (numerator / denominator).ln()
}

/// Nernst reversal potential for a single ion
///
/// E_ion = (RT/zF) * ln([ion]_out / [ion]_in)
/// For K⁺ (z=1): E_K ≈ 26.7 * ln([K⁺]_out / [K⁺]_in) at 37°C
/// For Na⁺ (z=1): E_Na ≈ 26.7 * ln([Na⁺]_out / [Na⁺]_in)
/// For Cl⁻ (z=-1): E_Cl ≈ -26.7 * ln([Cl⁻]_out / [Cl⁻]_in)
pub fn nernst_potential(ion_out: f32, ion_in: f32, valence: i32, temperature_celsius: f32) -> f32 {
    if ion_in <= 0.0 || ion_out <= 0.0 {
        return 0.0;
    }
    let rt_over_f = 0.08617333 * (temperature_celsius + 273.15);
    (rt_over_f / valence as f32) * (ion_out / ion_in).ln()
}

/// Cable equation coupling between soma and apical compartments
///
/// Computes the current flowing between two compartments:
/// I_coupling = g_coupling * (V_apical - V_soma)
///
/// Returns (I_soma, I_apical) where I_soma = -I_apical (current conservation)
pub fn cable_coupling(v_soma: f32, v_apical: f32, g_coupling_ns: f32) -> (f32, f32) {
    let i_coupling = g_coupling_ns * (v_apical - v_soma) * 1e-3; // nA
    (i_coupling, -i_coupling)
}

/// Compute synaptic currents for a single synapse
///
/// Returns (I_AMPA, I_NMDA, I_GABA) in nA
/// I_syn = g_syn * (V - E_rev) * conductance_fraction
pub fn synaptic_currents(
    v_mv: f32,
    g_ampa_ns: f32,
    g_nmda_ns: f32,
    g_gaba_ns: f32,
    config: &BiophysicalConfig,
) -> (f32, f32, f32) {
    // NMDA current with Mg²⁺ block
    let nmda_unblock_factor = nmda_unblock(v_mv, config);
    let i_nmda = g_nmda_ns * nmda_unblock_factor * (v_mv - config.e_nmda_mv) * 1e-3; // nS * mV = pA -> nA

    // AMPA current (no voltage dependence)
    let i_ampa = g_ampa_ns * (v_mv - config.e_ampa_mv) * 1e-3;

    // GABA current
    let i_gaba = g_gaba_ns * (v_mv - config.e_gaba_mv) * 1e-3;

    (i_ampa, i_nmda, i_gaba)
}

/// Compute AHP (after-hyperpolarization) current
///
/// I_AHP = g_AHP * (V - E_AHP)
pub fn ahp_current(v_mv: f32, g_ahp_ns: f32, e_ahp_mv: f32) -> f32 {
    g_ahp_ns * (v_mv - e_ahp_mv) * 1e-3
}

/// Compute leak current
///
/// I_leak = g_leak * (V - E_leak)
pub fn leak_current(v_mv: f32, g_leak_ns: f32, e_leak_mv: f32) -> f32 {
    g_leak_ns * (v_mv - e_leak_mv) * 1e-3
}

/// Update membrane potential using forward Euler integration
///
/// dV/dt = (I_injected - I_leak - I_syn - I_AHP + I_coupling) / C_m
/// Coupling current is inward-positive, unlike the outward-positive channel currents.
/// Returns new voltage (mV)
pub fn integrate_voltage(
    v_mv: f32,
    i_injected_na: f32,
    i_leak_na: f32,
    i_syn_na: f32,
    i_ahp_na: f32,
    i_coupling_na: f32,
    c_m_pf: f32,
    dt_ms: f32,
) -> f32 {
    // Total current (nA)
    let i_total = i_injected_na - i_leak_na - i_syn_na - i_ahp_na + i_coupling_na;

    // dV = I * dt / C; nA * ms / pF = volts, so convert to mV.
    let dv = i_total * dt_ms / c_m_pf * 1000.0;
    v_mv + dv
}

/// Exponential decay of a conductance
///
/// g(t+dt) = g(t) * exp(-dt / tau)
pub fn decay_conductance(g_ns: f32, tau_ms: f32, dt_ms: f32) -> f32 {
    if tau_ms <= 0.0 {
        return 0.0;
    }
    g_ns * (-dt_ms / tau_ms).exp()
}

/// Exponential decay with increment (for spike-triggered conductance increases)
///
/// g(t+dt) = g(t) * exp(-dt/tau) + increment
pub fn decay_and_increment(g_ns: f32, tau_ms: f32, dt_ms: f32, increment_ns: f32) -> f32 {
    decay_conductance(g_ns, tau_ms, dt_ms) + increment_ns
}

/// Vesicle release probability dynamics
///
/// On presynaptic spike: release with probability p_release
/// Vesicles recover with time constant tau_rec
pub fn update_vesicle_pool(
    vesicles_available: f32,
    spike_occurred: bool,
    p_release: f32,
    tau_rec_ms: f32,
    dt_ms: f32,
) -> (f32, bool) {
    // Recovery
    let recovered = (1.0 - vesicles_available) * (1.0 - (-dt_ms / tau_rec_ms).exp());
    let mut vesicles = vesicles_available + recovered;

    let mut released = false;
    if spike_occurred {
        // Stochastic release (deterministic for testing: compare with p_release)
        // In real implementation, this would use RNG
        if vesicles > 0.0 {
            // For deterministic simulation, we use a threshold
            // Real version would: released = rng.gen::<f32>() < p_release
            released = true;
            vesicles *= 1.0 - p_release;
        }
    }

    (vesicles.clamp(0.0, 1.0), released)
}

/// STDP eligibility trace update
///
/// On pre-before-post: trace += A+ * exp(-dt/tau_plus)
/// On post-before-pre: trace -= A- * exp(-dt/tau_minus)
/// Trace decays exponentially with tau_elig
pub fn update_stdp_trace(
    trace: f32,
    pre_spike: bool,
    post_spike: bool,
    dt_ms: f32,
    config: &BiophysicalConfig,
) -> f32 {
    let mut new_trace = trace * (-dt_ms / config.stdp_tau_elig_ms).exp();

    if pre_spike && post_spike {
        // Simultaneous - could be either, typically no change or small LTP
        new_trace += config.stdp_a_plus * 0.5;
    } else if pre_spike {
        // Pre before post -> LTP
        new_trace += config.stdp_a_plus;
    } else if post_spike {
        // Post before pre -> LTD
        new_trace -= config.stdp_a_minus;
    }

    new_trace
}

/// Update pair-based STDP from the elapsed time and the opposite spike trace.
/// A pre spike depresses earlier post spikes; a post spike potentiates earlier pre spikes.
/// Isolated spikes only update their own trace.
pub fn update_stdp_pair(
    trace: f32,
    pre_trace: f32,
    post_trace: f32,
    pre_spike: bool,
    dt_ms: f32,
    config: &BiophysicalConfig,
) -> (f32, f32, f32) {
    let mut pre = pre_trace * (-dt_ms / config.stdp_tau_pre_ms).exp();
    let mut post = post_trace * (-dt_ms / config.stdp_tau_post_ms).exp();
    let mut eligibility = trace * (-dt_ms / config.stdp_tau_elig_ms).exp();
    if pre_spike {
        eligibility -= config.stdp_a_minus * post;
        pre += 1.0;
    } else {
        eligibility += config.stdp_a_plus * pre;
        post += 1.0;
    }
    (eligibility, pre, post)
}

/// Three-factor STDP consolidation (dopamine-gated)
///
/// Weight change = eligibility_trace * dopamine_signal
/// Only consolidates when dopamine > threshold
pub fn consolidate_stdp(eligibility_trace: f32, dopamine: f32, config: &BiophysicalConfig) -> f32 {
    // Use dopamine_baseline as threshold proxy
    if dopamine > config.dopamine_baseline {
        eligibility_trace * dopamine
    } else {
        0.0
    }
}

/// Synaptic scaling (homeostatic plasticity)
///
/// Adjusts all synaptic weights to maintain target firing rate
/// Multiplicative scaling: w_new = w * (target_rate / actual_rate)^(dt/tau)
pub fn synaptic_scaling(
    weight: f32,
    actual_rate_hz: f32,
    target_rate_hz: f32,
    tau_scaling_ms: f32,
    dt_ms: f32,
    w_min: f32,
    w_max: f32,
) -> f32 {
    if actual_rate_hz <= 0.0 || tau_scaling_ms <= 0.0 {
        return weight.clamp(w_min, w_max);
    }

    let rate_ratio = target_rate_hz / actual_rate_hz;
    let scaling_factor = rate_ratio.powf(dt_ms / tau_scaling_ms);
    (weight * scaling_factor).clamp(w_min, w_max)
}

/// Astrocyte K⁺ buffering dynamics
///
/// d[K⁺]_out/dt = (K⁺_influx - pump_rate - buffer_rate) / volume
/// Buffer rate = ([K⁺]_out - baseline) / tau_astrocyte
pub fn update_astrocyte_k(
    k_out_mm: f32,
    k_influx_mm_per_ms: f32,
    config: &BiophysicalConfig,
    dt_ms: f32,
) -> f32 {
    // Na⁺/K⁺ pump rate (simplified Michaelis-Menten) - use available config fields
    let pump_rate = config.pump_max_rate * (k_out_mm / (k_out_mm + config.pump_k_half_mm)) * 0.5; // Simplified: assume constant Na⁺ factor

    // Astrocyte buffering
    let buffer_rate = (k_out_mm - config.k_out_baseline_mm) / config.tau_astrocyte_k_ms;

    // Net change
    let dk = (k_influx_mm_per_ms - pump_rate - buffer_rate) * dt_ms;
    (k_out_mm + dk).max(0.5) // Prevent unphysiological values
}

/// Dynamic E_K computation from intra/extracellular K⁺
pub fn compute_e_k(k_out_mm: f32, k_in_mm: f32, temperature_celsius: f32) -> f32 {
    nernst_potential(k_out_mm, k_in_mm, 1, temperature_celsius)
}

/// Dynamic E_Leak computation via GHK (K⁺ and Na⁺ permeable)
pub fn compute_e_leak_ghk(
    k_out_mm: f32,
    k_in_mm: f32,
    na_out_mm: f32,
    na_in_mm: f32,
    temperature_celsius: f32,
) -> f32 {
    // Typical leak channel permeability ratio P_Na/P_K ≈ 0.03
    ghk_leak_potential(
        k_out_mm,
        k_in_mm,
        na_out_mm,
        na_in_mm,
        0.03,
        temperature_celsius,
    )
}

/// Gap junction current between two neurons
///
/// I_gap = g_gap * (V_post - V_pre)
pub fn gap_junction_current(v_pre: f32, v_post: f32, g_gap_ns: f32) -> f32 {
    g_gap_ns * (v_post - v_pre) * 1e-3 // nA
}

/// Firing rate estimation from spike trace (exponential filter)
///
/// rate = trace / tau_rate
/// trace decays with tau_rate, increments by 1 on each spike
pub fn estimate_rate(spike_trace: f32, tau_rate_ms: f32) -> f32 {
    if tau_rate_ms <= 0.0 {
        0.0
    } else {
        spike_trace / tau_rate_ms * 1000.0 // Convert to Hz
    }
}

/// Update spike trace (exponential filter)
pub fn update_spike_trace(trace: f32, spike: bool, tau_ms: f32, dt_ms: f32) -> f32 {
    let decayed = trace * (-dt_ms / tau_ms).exp();
    if spike { decayed + 1.0 } else { decayed }
}

/// Inter-spike interval (ISI) statistics update
pub fn update_isi_stats(
    last_isi_ms: f32,
    isi_sum: f32,
    isi_sum_sq: f32,
    isi_count: usize,
    spike: bool,
    time_since_last_spike_ms: f32,
    dt_ms: f32,
) -> (f32, f32, f32, usize, f32) {
    let mut new_time = time_since_last_spike_ms + dt_ms;
    let mut new_isi_sum = isi_sum;
    let mut new_isi_sum_sq = isi_sum_sq;
    let mut new_isi_count = isi_count;
    let mut new_last_isi = last_isi_ms;

    if spike {
        new_last_isi = new_time;
        new_isi_sum += new_time;
        new_isi_sum_sq += new_time * new_time;
        new_isi_count += 1;
        new_time = 0.0;
    }

    (
        new_last_isi,
        new_isi_sum,
        new_isi_sum_sq,
        new_isi_count,
        new_time,
    )
}

/// Compute ISI coefficient of variation (CV = std/mean)
pub fn compute_isi_cv(isi_sum: f32, isi_sum_sq: f32, isi_count: usize) -> f32 {
    if isi_count < 2 {
        return 0.0;
    }
    let mean = isi_sum / isi_count as f32;
    let variance = (isi_sum_sq / isi_count as f32) - (mean * mean);
    if variance <= 0.0 || mean <= 0.0 {
        0.0
    } else {
        variance.sqrt() / mean
    }
}

/// Fano factor (variance/mean of spike counts in time window)
pub fn compute_fano_factor(spike_counts: &[usize], window_ms: f32, dt_ms: f32) -> f32 {
    if spike_counts.len() < 2 {
        return 0.0;
    }
    let counts_f32: Vec<f32> = spike_counts.iter().map(|&c| c as f32).collect();
    let mean = counts_f32.iter().sum::<f32>() / counts_f32.len() as f32;
    if mean <= 0.0 {
        return 0.0;
    }
    let variance =
        counts_f32.iter().map(|&c| (c - mean).powi(2)).sum::<f32>() / counts_f32.len() as f32;
    variance / mean
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BiophysicalConfig;

    #[test]
    fn test_nmda_unblock() {
        let config = BiophysicalConfig::default();
        // At -70 mV, strong block
        let block_at_rest = nmda_unblock(-70.0, &config);
        assert!(block_at_rest < 0.1);

        // At 0 mV and 1 mM Mg, B = 1/(1 + 1/3.57).
        let block_at_zero = nmda_unblock(0.0, &config);
        assert!((block_at_zero - 0.7811816).abs() < 1e-6);

        // At +40 mV, no block
        let block_at_pos = nmda_unblock(40.0, &config);
        assert!(block_at_pos > 0.95);
    }

    #[test]
    fn test_nernst_k() {
        // R*T/F = 26.72666 mV at 310.15 K; ln(3.5/140) gives -98.589 mV.
        let e_k = nernst_potential(3.5, 140.0, 1, 37.0);
        assert!((e_k - (-98.589)).abs() < 0.01);
    }

    #[test]
    fn test_nernst_na() {
        // Standard concentrations: [Na+]_in=15, [Na+]_out=145 -> E_Na ≈ +60 mV
        let e_na = nernst_potential(145.0, 15.0, 1, 37.0);
        assert!((e_na - 60.0).abs() < 5.0);
    }

    #[test]
    fn test_ghk_leak() {
        // GHK with P_Na/P_K = 0.03 should be close to E_K but slightly depolarized
        let e_leak = ghk_leak_potential(3.5, 140.0, 145.0, 15.0, 0.03, 37.0);
        let e_k = nernst_potential(3.5, 140.0, 1, 37.0);
        assert!(e_leak > e_k); // Na+ permeability depolarizes
        assert!(e_leak < -60.0); // But still hyperpolarized
    }

    #[test]
    fn test_cable_coupling() {
        let (i_soma, i_apical) = cable_coupling(-70.0, -60.0, 2.0);
        // V_apical > V_soma, so current flows from apical to soma
        assert!(i_soma > 0.0); // Inward current at soma (depolarizing)
        assert!(i_apical < 0.0); // Outward current at apical
        assert!((i_soma + i_apical).abs() < 1e-6); // Current conservation
        assert!((i_soma - 0.02).abs() < 1e-6); // 20 pA = 0.02 nA
    }

    #[test]
    fn test_coupling_reduces_voltage_difference() {
        let (i_soma, i_apical) = cable_coupling(-70.0, -60.0, 2.0);
        let soma = integrate_voltage(-70.0, 0.0, 0.0, 0.0, 0.0, i_soma, 200.0, 1.0);
        let apical = integrate_voltage(-60.0, 0.0, 0.0, 0.0, 0.0, i_apical, 200.0, 1.0);
        assert!(soma > -70.0);
        assert!(apical < -60.0);
        assert!((apical - soma).abs() < 10.0);
    }

    #[test]
    fn test_synaptic_currents() {
        let config = BiophysicalConfig::default();
        let (i_ampa, i_nmda, i_gaba) = synaptic_currents(-60.0, 10.0, 10.0, 5.0, &config);
        assert!(i_ampa < 0.0); // AMPA at -60mV: (V-E) = -60, inward
        assert!(i_nmda < 0.0); // NMDA at -60mV with partial block
        assert!(i_gaba > 0.0); // GABA at -60mV: (V-E) = 15, outward
    }

    #[test]
    fn test_integrate_voltage() {
        // Inject 1 nA into 200 pF for 1 ms -> dV = 5 mV
        let v_new = integrate_voltage(-70.0, 1.0, 0.0, 0.0, 0.0, 0.0, 200.0, 1.0);
        assert!((v_new - (-65.0)).abs() < 0.01);
    }

    #[test]
    fn test_decay_conductance() {
        let g = decay_conductance(10.0, 10.0, 1.0);
        assert!((g - 10.0 * (-0.1_f32).exp()).abs() < 1e-6);
    }

    #[test]
    fn test_estimate_rate() {
        // Spike trace of 10 with tau=100ms -> rate = 10/100 * 1000 = 100 Hz
        let rate = estimate_rate(10.0, 100.0);
        assert!((rate - 100.0).abs() < 0.01);
    }

    #[test]
    fn test_isi_cv() {
        // Regular spikes: ISI = 100ms, CV = 0
        let cv = compute_isi_cv(500.0, 50000.0, 5);
        assert!(cv < 0.01);

        // ISIs = 50, 150, 50, 150, 50, 150: mean=100, variance=2500.
        let cv = compute_isi_cv(600.0, 75000.0, 6);
        assert!((cv - 0.5).abs() < 1e-6);
    }

    #[test]
    fn test_fano_factor() {
        // Mean=5, population variance=0.5, so Fano=0.1.
        let counts = vec![5, 4, 6, 5, 5, 4, 6, 5];
        let ff = compute_fano_factor(&counts, 100.0, 1.0);
        assert!((ff - 0.1).abs() < 1e-6);

        // Regular: all same -> Fano = 0
        let counts = vec![5, 5, 5, 5, 5];
        let ff = compute_fano_factor(&counts, 100.0, 1.0);
        assert!(ff < 0.01);
    }

    #[test]
    fn test_astrocyte_k() {
        let config = BiophysicalConfig::default();
        let k_out = update_astrocyte_k(3.5, 0.0, &config, 1.0);
        // With no influx, K+ should decay toward baseline
        assert!((k_out - 3.5).abs() < 0.01);

        // With influx
        let k_out = update_astrocyte_k(3.5, 0.01, &config, 1.0);
        assert!(k_out > 3.5);
    }

    #[test]
    fn test_synaptic_scaling() {
        let w = synaptic_scaling(1.0, 10.0, 5.0, 60000.0, 1000.0, 0.0, 5.0);
        // Actual rate (10) > target (5) -> scale down
        assert!(w < 1.0);

        let w = synaptic_scaling(1.0, 2.0, 5.0, 60000.0, 1000.0, 0.0, 5.0);
        // Actual rate (2) < target (5) -> scale up
        assert!(w > 1.0);
    }
}
