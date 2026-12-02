//! Macroscopic Observables and Population Views
//!
//! Implements the functorial views from neocortex.ts:
//! - LFP proxy (mean transmembrane current)
//! - Kuramoto phase order parameter R
//! - Fast/slow spectral envelopes
//! - Fano factor (sliding window)
//! - ISI coefficient of variation

use crate::adjacency::SpikeHistory;
use crate::config::{BiophysicalConfig, Layer, NeuronType};
use crate::core::Neocortex;

/// LFP (Local Field Potential) proxy computation
#[derive(Clone, Debug)]
pub struct LFPProxy {
    /// Spatial weights for each neuron (simplified: uniform)
    weights: Vec<f32>,
}

impl LFPProxy {
    pub fn new(neuron_count: usize) -> Self {
        Self {
            weights: vec![1.0 / neuron_count as f32; neuron_count],
        }
    }

    /// Compute LFP as weighted sum of transmembrane currents
    pub fn compute(&self, neocortex: &Neocortex) -> f32 {
        let mut lfp = 0.0;
        for (i, neuron) in neocortex.neurons.iter().enumerate() {
            if i < self.weights.len() {
                let i_mem = neuron.transmembrane_current(&neocortex.config);
                lfp += self.weights[i] * i_mem;
            }
        }
        lfp
    }

    /// Compute layer-specific LFP
    pub fn compute_layer(&self, neocortex: &Neocortex, layer: Layer) -> f32 {
        let mut lfp = 0.0;
        let mut count = 0;
        for (i, neuron) in neocortex.neurons.iter().enumerate() {
            if neuron.params.layer == layer && i < self.weights.len() {
                let i_mem = neuron.transmembrane_current(&neocortex.config);
                lfp += self.weights[i] * i_mem;
                count += 1;
            }
        }
        if count > 0 { lfp / count as f32 } else { 0.0 }
    }
}

/// Kuramoto order parameter for phase synchronization
#[derive(Clone, Debug)]
pub struct KuramotoOrderParameter {
    /// History of phase estimates per neuron
    phase_history: Vec<Vec<f32>>,
    max_history: usize,
}

impl KuramotoOrderParameter {
    const ACTIVITY_EPSILON: f32 = 1e-3;
    const MIN_ACTIVE_CELLS: usize = 3;

    pub fn new(neuron_count: usize, max_history: usize) -> Self {
        Self {
            phase_history: vec![Vec::with_capacity(max_history); neuron_count],
            max_history,
        }
    }

    /// Update phases from membrane potentials (using Hilbert transform approximation)
    pub fn update_phases(&mut self, neocortex: &Neocortex) {
        for (i, neuron) in neocortex.neurons.iter().enumerate() {
            if i >= self.phase_history.len() {
                continue;
            }

            // Extract phase from membrane potential oscillation
            // Simplified: use normalized V_soma as phase proxy
            // Silent cells share a resting potential, not a meaningful phase.
            let phase = if neuron.state.spike_trace > Self::ACTIVITY_EPSILON {
                ((neuron.state.v_soma + 80.0) / 40.0 * std::f32::consts::PI).sin()
            } else {
                f32::NAN
            };
            self.phase_history[i].push(phase);
            if self.phase_history[i].len() > self.max_history {
                self.phase_history[i].remove(0);
            }
        }
    }

    /// Compute global Kuramoto order parameter R
    pub fn compute_r(&self) -> f32 {
        if self.phase_history.is_empty() {
            return 0.0;
        }

        // Use most recent phase for each neuron
        let mut mean_cos = 0.0;
        let mut mean_sin = 0.0;
        let mut count = 0;

        for history in &self.phase_history {
            if let Some(&phase) = history.last().filter(|p| p.is_finite()) {
                mean_cos += phase.cos();
                mean_sin += phase.sin();
                count += 1;
            }
        }

        if count < Self::MIN_ACTIVE_CELLS {
            return 0.0;
        }
        mean_cos /= count as f32;
        mean_sin /= count as f32;
        (mean_cos * mean_cos + mean_sin * mean_sin)
            .sqrt()
            .clamp(0.0, 1.0)
    }

    /// Compute layer-specific R
    pub fn compute_layer_r(&self, neocortex: &Neocortex, layer: Layer) -> f32 {
        let mut mean_cos = 0.0;
        let mut mean_sin = 0.0;
        let mut count = 0;

        for (i, neuron) in neocortex.neurons.iter().enumerate() {
            if neuron.params.layer == layer
                && i < self.phase_history.len()
                && let Some(&phase) = self.phase_history[i].last().filter(|p| p.is_finite())
            {
                mean_cos += phase.cos();
                mean_sin += phase.sin();
                count += 1;
            }
        }

        if count < Self::MIN_ACTIVE_CELLS {
            return 0.0;
        }
        mean_cos /= count as f32;
        mean_sin /= count as f32;
        (mean_cos * mean_cos + mean_sin * mean_sin)
            .sqrt()
            .clamp(0.0, 1.0)
    }
}

/// Spectral analysis (fast/slow envelope)
#[derive(Clone, Debug)]
pub struct SpectralEnvelope {
    /// Sampling rate (Hz)
    sample_rate_hz: f32,
    /// Fast band (Hz) - gamma
    fast_band: (f32, f32),
    /// Slow band (Hz) - theta/alpha
    slow_band: (f32, f32),
}

impl SpectralEnvelope {
    pub fn new(dt_ms: f32) -> Self {
        let sample_rate_hz = 1000.0 / dt_ms;
        Self {
            sample_rate_hz,
            fast_band: (30.0, 100.0), // Gamma
            slow_band: (4.0, 12.0),   // Theta/Alpha
        }
    }

    /// Compute power in frequency band using Goertzel algorithm (single bin DFT)
    fn band_power(&self, signal: &[f32], freq_low: f32, freq_high: f32) -> f32 {
        if signal.len() < 10 {
            return 0.0;
        }

        let n = signal.len() as f32;
        let mut total_power = 0.0;
        let bins_per_hz = n / self.sample_rate_hz;

        let start_bin = (freq_low * bins_per_hz).floor() as usize;
        let end_bin = (freq_high * bins_per_hz).ceil() as usize;

        // Simple periodogram approximation
        for k in start_bin..=end_bin.min(signal.len() / 2) {
            let mut real = 0.0;
            let mut imag = 0.0;
            for (t, &x) in signal.iter().enumerate() {
                let angle = 2.0 * std::f32::consts::PI * k as f32 * t as f32 / n;
                real += x * angle.cos();
                imag += x * angle.sin();
            }
            total_power += real * real + imag * imag;
        }

        total_power / n
    }

    /// Compute fast and slow envelope from LFP signal history
    pub fn compute(&self, lfp_history: &[f32]) -> (f32, f32) {
        let fast_power = self.band_power(lfp_history, self.fast_band.0, self.fast_band.1);
        let slow_power = self.band_power(lfp_history, self.slow_band.0, self.slow_band.1);
        (fast_power.sqrt(), slow_power.sqrt()) // Return amplitude envelopes
    }
}

/// Fano factor computation (variance/mean of spike counts)
#[derive(Clone, Debug)]
pub struct FanoFactor {
    spike_history: SpikeHistory,
}

impl FanoFactor {
    pub fn new(window_ms: f32, bin_ms: f32) -> Self {
        Self {
            spike_history: SpikeHistory::new(window_ms, bin_ms),
        }
    }

    /// Record population spike count for current bin
    pub fn record_population_spikes(&mut self, count: usize) {
        self.spike_history.current_bin = count;
    }

    /// Advance time bin
    pub fn next_bin(&mut self) {
        self.spike_history.next_bin();
    }

    /// Compute Fano factor
    pub fn compute(&self) -> f32 {
        self.spike_history.fano_factor()
    }
}

/// ISI coefficient of variation
#[derive(Clone, Debug)]
pub struct ISICV {
    /// Per-neuron ISI statistics
    isi_sum: Vec<f32>,
    isi_sum_sq: Vec<f32>,
    isi_count: Vec<usize>,
}

impl ISICV {
    pub fn new(neuron_count: usize) -> Self {
        Self {
            isi_sum: vec![0.0; neuron_count],
            isi_sum_sq: vec![0.0; neuron_count],
            isi_count: vec![0; neuron_count],
        }
    }

    /// Update with neuron's ISI stats
    pub fn update_neuron(&mut self, idx: usize, isi_sum: f32, isi_sum_sq: f32, isi_count: usize) {
        if idx < self.isi_sum.len() {
            self.isi_sum[idx] = isi_sum;
            self.isi_sum_sq[idx] = isi_sum_sq;
            self.isi_count[idx] = isi_count;
        }
    }

    /// Compute population average CV
    pub fn population_cv(&self) -> f32 {
        let mut total_cv = 0.0;
        let mut count = 0;
        for i in 0..self.isi_sum.len() {
            if self.isi_count[i] >= 2 {
                let mean = self.isi_sum[i] / self.isi_count[i] as f32;
                let variance = (self.isi_sum_sq[i] / self.isi_count[i] as f32) - (mean * mean);
                if variance > 0.0 && mean > 0.0 {
                    total_cv += variance.sqrt() / mean;
                    count += 1;
                }
            }
        }
        if count > 0 {
            total_cv / count as f32
        } else {
            0.0
        }
    }

    /// Compute CV for specific layer
    pub fn layer_cv(&self, neocortex: &Neocortex, layer: Layer) -> f32 {
        let mut total_cv = 0.0;
        let mut count = 0;
        for (i, neuron) in neocortex.neurons.iter().enumerate() {
            if neuron.params.layer == layer && i < self.isi_sum.len() {
                if self.isi_count[i] < 2 {
                    continue;
                }
                let mean = self.isi_sum[i] / self.isi_count[i] as f32;
                let variance = (self.isi_sum_sq[i] / self.isi_count[i] as f32) - (mean * mean);
                if variance > 0.0 && mean > 0.0 {
                    total_cv += variance.sqrt() / mean;
                    count += 1;
                }
            }
        }
        if count > 0 {
            total_cv / count as f32
        } else {
            0.0
        }
    }
}

/// Population rate estimator
#[derive(Clone, Debug)]
pub struct PopulationRate {
    /// Exponential filter time constant (ms)
    tau_ms: f32,
    /// Current rate estimate (Hz)
    rate: f32,
}

impl PopulationRate {
    pub fn new(tau_ms: f32) -> Self {
        Self { tau_ms, rate: 0.0 }
    }

    /// Update with spike count in dt_ms
    pub fn update(&mut self, spike_count: usize, neuron_count: usize, dt_ms: f32) {
        let instant_rate = if dt_ms > 0.0 {
            (spike_count as f32 / neuron_count as f32) * (1000.0 / dt_ms)
        } else {
            0.0
        };

        let alpha = dt_ms / self.tau_ms;
        self.rate = (1.0 - alpha) * self.rate + alpha * instant_rate;
    }

    /// Get current rate estimate
    pub fn rate(&self) -> f32 {
        self.rate
    }
}

/// Comprehensive population observables
#[derive(Debug, Clone)]
pub struct PopulationViews {
    pub lfp: LFPProxy,
    pub kuramoto: KuramotoOrderParameter,
    pub spectral: SpectralEnvelope,
    pub fano: FanoFactor,
    pub isi_cv: ISICV,
    pub rate: PopulationRate,
    /// LFP history for spectral analysis
    lfp_history: Vec<f32>,
    max_lfp_history: usize,
}

impl PopulationViews {
    pub fn new(neocortex: &Neocortex) -> Self {
        let neuron_count = neocortex.neuron_count();
        let dt_ms = neocortex.config.dt_ms;
        let max_history = 10000; // 10 seconds at 1ms dt

        Self {
            lfp: LFPProxy::new(neuron_count),
            kuramoto: KuramotoOrderParameter::new(neuron_count, 1000),
            spectral: SpectralEnvelope::new(dt_ms),
            fano: FanoFactor::new(1000.0, dt_ms), // 1 second window
            isi_cv: ISICV::new(neuron_count),
            rate: PopulationRate::new(100.0), // 100ms tau
            lfp_history: Vec::with_capacity(max_history),
            max_lfp_history: max_history,
        }
    }

    /// Update all views from current network state
    pub fn update(&mut self, neocortex: &Neocortex, step_result: &crate::core::StepResult) {
        // LFP
        let lfp = self.lfp.compute(neocortex);
        self.lfp_history.push(lfp);
        if self.lfp_history.len() > self.max_lfp_history {
            self.lfp_history.remove(0);
        }

        // Kuramoto
        self.kuramoto.update_phases(neocortex);

        // Fano factor
        self.fano.record_population_spikes(step_result.spike_count);
        self.fano.next_bin();

        // ISI CV
        for (i, neuron) in neocortex.neurons.iter().enumerate() {
            self.isi_cv.update_neuron(
                i,
                neuron.state.isi_sum,
                neuron.state.isi_sum_sq,
                neuron.state.isi_count,
            );
        }

        // Population rate
        self.rate.update(
            step_result.spike_count,
            neocortex.neuron_count(),
            neocortex.config.dt_ms,
        );
    }

    /// Get current LFP
    pub fn lfp(&self) -> f32 {
        self.lfp_history.last().copied().unwrap_or(0.0)
    }

    /// Get layer-specific LFP
    pub fn lfp_layer(&self, neocortex: &Neocortex, layer: Layer) -> f32 {
        self.lfp.compute_layer(neocortex, layer)
    }

    /// Get Kuramoto R
    pub fn kuramoto_r(&self) -> f32 {
        self.kuramoto.compute_r()
    }

    /// Get layer-specific Kuramoto R
    pub fn kuramoto_layer_r(&self, neocortex: &Neocortex, layer: Layer) -> f32 {
        self.kuramoto.compute_layer_r(neocortex, layer)
    }

    /// Get spectral envelopes (fast, slow)
    pub fn spectral_envelopes(&self) -> (f32, f32) {
        self.spectral.compute(&self.lfp_history)
    }

    /// Get Fano factor
    pub fn fano_factor(&self) -> f32 {
        self.fano.compute()
    }

    /// Get population ISI CV
    pub fn isi_cv(&self) -> f32 {
        self.isi_cv.population_cv()
    }

    /// Get layer ISI CV
    pub fn layer_isi_cv(&self, neocortex: &Neocortex, layer: Layer) -> f32 {
        self.isi_cv.layer_cv(neocortex, layer)
    }

    /// Get population rate
    pub fn population_rate(&self) -> f32 {
        self.rate.rate()
    }

    /// Get mean somatic membrane potential
    pub fn mean_v_soma(&self, neocortex: &Neocortex) -> f32 {
        if neocortex.neurons.is_empty() {
            return -70.0;
        }
        neocortex
            .neurons
            .iter()
            .map(|n| n.state.v_soma)
            .sum::<f32>()
            / neocortex.neurons.len() as f32
    }

    /// Get mean apical membrane potential
    pub fn mean_v_apical(&self, neocortex: &Neocortex) -> f32 {
        if neocortex.neurons.is_empty() {
            return -70.0;
        }
        neocortex
            .neurons
            .iter()
            .map(|n| n.state.v_apical)
            .sum::<f32>()
            / neocortex.neurons.len() as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};
    use crate::core::Neocortex;

    #[test]
    fn test_lfp_proxy() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();

        let lfp_proxy = LFPProxy::new(neocortex.neuron_count());
        let lfp = lfp_proxy.compute(&neocortex);
        // At rest, LFP should be near zero
        assert!(lfp.abs() < 1.0);
    }

    #[test]
    fn test_kuramoto() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();

        let mut kuramoto = KuramotoOrderParameter::new(neocortex.neuron_count(), 100);
        kuramoto.update_phases(&neocortex);
        let r = kuramoto.compute_r();
        assert!((0.0..=1.0).contains(&r));
    }

    #[test]
    fn test_kuramoto_ignores_silent_cells() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();

        let mut kuramoto = KuramotoOrderParameter::new(neocortex.neuron_count(), 100);
        kuramoto.update_phases(&neocortex);
        // Resting cells share one membrane potential; reporting perfect
        // synchrony for a network that never spiked is a phase artifact.
        assert_eq!(kuramoto.compute_r(), 0.0);
        assert_eq!(kuramoto.compute_layer_r(&neocortex, Layer::L5), 0.0);
    }

    #[test]
    fn test_spectral() {
        let config = BiophysicalConfig::default();
        let spectral = SpectralEnvelope::new(config.dt_ms);

        // Generate test signal (10 Hz oscillation)
        let dt = config.dt_ms;
        let signal: Vec<f32> = (0..1000)
            .map(|i| {
                let t = i as f32 * dt / 1000.0; // seconds
                (2.0 * std::f32::consts::PI * 10.0 * t).sin()
            })
            .collect();

        let (fast, slow) = spectral.compute(&signal);
        // 10 Hz should be in slow band
        assert!(slow > fast);
    }

    #[test]
    fn test_fano_factor() {
        let config = BiophysicalConfig::default();
        let mut fano = FanoFactor::new(100.0, config.dt_ms);

        // Regular: 1 spike per bin
        for _ in 0..10 {
            fano.record_population_spikes(1);
            fano.next_bin();
        }
        let ff = fano.compute();
        assert!(ff < 0.1);

        // Poisson-like: variable
        let mut fano2 = FanoFactor::new(100.0, config.dt_ms);
        for i in 0..10 {
            fano2.record_population_spikes(if i % 2 == 0 { 0 } else { 2 });
            fano2.next_bin();
        }
        let ff2 = fano2.compute();
        assert!(ff2 > 0.0);
    }

    #[test]
    fn test_population_views() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();

        let mut views = PopulationViews::new(&neocortex);
        let step_result = crate::core::StepResult::default();
        views.update(&neocortex, &step_result);

        assert!(views.lfp().abs() < 1.0);
        assert!(views.kuramoto_r() >= 0.0 && views.kuramoto_r() <= 1.0);
        assert!(views.population_rate() >= 0.0);
    }
}
