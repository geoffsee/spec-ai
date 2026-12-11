//! Astrocyte Model for K⁺ Buffering and Homeostatic Regulation
//!
//! Implements the AstrocyteModel from neocortex.ts with K⁺ buffering ODE,
//! Na⁺/K⁺ pump homeostasis, and dynamic E_K/E_L computation.

use crate::config::BiophysicalConfig;
use crate::kernel::*;
use serde::{Deserialize, Serialize};

/// Astrocyte state (shared across the column)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AstrocyteState {
    /// Extracellular K⁺ concentration (mM)
    pub k_out_mm: f32,

    /// Intracellular K⁺ concentration (mM)
    pub k_in_mm: f32,

    /// Intracellular Na⁺ concentration (mM)
    pub na_in_mm: f32,

    /// Extracellular Na⁺ concentration (mM) - typically fixed
    pub na_out_mm: f32,

    /// Current K⁺ influx from neuronal activity (mM/ms)
    pub k_influx_mm_per_ms: f32,

    /// Accumulated K⁺ for buffering computation
    pub k_buffered_mm: f32,

    /// Current E_K (mV)
    pub e_k_mv: f32,

    /// Current E_Leak via GHK (mV)
    pub e_leak_ghk_mv: f32,
}

impl Default for AstrocyteState {
    fn default() -> Self {
        Self {
            k_out_mm: 3.5,
            k_in_mm: 140.0,
            na_in_mm: 15.0,
            na_out_mm: 145.0,
            k_influx_mm_per_ms: 0.0,
            k_buffered_mm: 0.0,
            e_k_mv: -90.0,
            e_leak_ghk_mv: -70.0,
        }
    }
}

/// Astrocyte parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AstrocyteParams {
    /// Baseline extracellular K⁺ (mM)
    pub k_out_baseline_mm: f32,

    /// K⁺ buffering time constant (ms)
    pub tau_astrocyte_k_ms: f32,

    /// Na⁺/K⁺ pump strength
    pub pump_strength: f32,

    /// Pump K⁺ affinity (mM)
    pub pump_k_affinity_mm: f32,

    /// Pump Na⁺ affinity (mM)
    pub pump_na_affinity_mm: f32,

    /// Temperature (Celsius)
    pub temperature_celsius: f32,
}

impl Default for AstrocyteParams {
    fn default() -> Self {
        Self {
            k_out_baseline_mm: 3.5,
            tau_astrocyte_k_ms: 200.0,
            pump_strength: 0.1,
            pump_k_affinity_mm: 2.0,
            pump_na_affinity_mm: 15.0,
            temperature_celsius: 37.0,
        }
    }
}

impl AstrocyteParams {
    pub fn from_config(config: &BiophysicalConfig) -> Self {
        Self {
            k_out_baseline_mm: config.k_out_baseline_mm,
            tau_astrocyte_k_ms: config.tau_astrocyte_k_ms,
            pump_strength: config.pump_strength,
            pump_k_affinity_mm: config.pump_k_affinity_mm,
            pump_na_affinity_mm: config.pump_na_affinity_mm,
            temperature_celsius: 37.0,
        }
    }
}

/// Complete astrocyte
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Astrocyte {
    pub params: AstrocyteParams,
    pub state: AstrocyteState,
}

impl Astrocyte {
    pub fn new(params: AstrocyteParams) -> Self {
        let mut astrocyte = Self {
            params,
            state: AstrocyteState::default(),
        };
        // Initialize reversal potentials
        astrocyte.update_reversal_potentials();
        astrocyte
    }

    pub fn from_config(config: &BiophysicalConfig) -> Self {
        Self::new(AstrocyteParams::from_config(config))
    }

    /// Update reversal potentials from current ion concentrations
    pub fn update_reversal_potentials(&mut self) {
        self.state.e_k_mv = compute_e_k(
            self.state.k_out_mm,
            self.state.k_in_mm,
            self.params.temperature_celsius,
        );
        self.state.e_leak_ghk_mv = compute_e_leak_ghk(
            self.state.k_out_mm,
            self.state.k_in_mm,
            self.state.na_out_mm,
            self.state.na_in_mm,
            self.params.temperature_celsius,
        );
    }

    /// Get current E_K
    pub fn e_k(&self) -> f32 {
        self.state.e_k_mv
    }

    /// Get current E_Leak (GHK)
    pub fn e_leak_ghk(&self) -> f32 {
        self.state.e_leak_ghk_mv
    }

    /// Add K⁺ influx from neuronal spiking
    ///
    /// Each spike releases ~0.1-1 mM K⁺ locally depending on neuron size and density
    pub fn add_k_influx(&mut self, k_mm_per_ms: f32) {
        self.state.k_influx_mm_per_ms += k_mm_per_ms;
    }

    /// Integrate astrocyte dynamics for one time step
    pub fn integrate(&mut self, dt_ms: f32) {
        // Update K⁺ concentration using the kernel function
        self.state.k_out_mm = update_astrocyte_k(
            self.state.k_out_mm,
            self.state.k_influx_mm_per_ms,
            &BiophysicalConfig {
                k_out_baseline_mm: self.params.k_out_baseline_mm,
                tau_astrocyte_k_ms: self.params.tau_astrocyte_k_ms,
                pump_strength: self.params.pump_strength,
                pump_k_affinity_mm: self.params.pump_k_affinity_mm,
                pump_na_affinity_mm: self.params.pump_na_affinity_mm,
                na_in_mm: self.state.na_in_mm,
                na_out_mm: self.state.na_out_mm,
                k_in_mm: self.state.k_in_mm,
                ..Default::default()
            },
            dt_ms,
        );

        // Reset influx for next step
        self.state.k_influx_mm_per_ms = 0.0;

        // Update reversal potentials
        self.update_reversal_potentials();
    }

    /// Compute K⁺ influx from a population spike
    ///
    /// Approximates K⁺ release per spike based on neuron count and spike rate
    pub fn compute_population_k_influx(
        spike_count: usize,
        neuron_count: usize,
        volume_fraction: f32,
    ) -> f32 {
        // Rough estimate: each spike releases ~1 pC of K⁺
        // 1 pC ≈ 10 fmol K⁺
        // In 1 mm³ tissue (~10⁵ neurons), 1 spike/neuron → ~0.1 mM K⁺ transient
        // Scale by active fraction and volume
        let spikes_per_neuron = spike_count as f32 / neuron_count.max(1) as f32;
        spikes_per_neuron * 0.1 * volume_fraction // mM/ms
    }

    /// Check for pathological K⁺ levels
    pub fn is_pathological(&self) -> bool {
        self.state.k_out_mm > 8.0 || self.state.k_out_mm < 2.0
    }

    /// Get K⁺ buffering status
    pub fn buffering_status(&self) -> AstrocyteStatus {
        if self.state.k_out_mm > self.params.k_out_baseline_mm * 1.5 {
            AstrocyteStatus::Overloaded
        } else if self.state.k_out_mm > self.params.k_out_baseline_mm * 1.2 {
            AstrocyteStatus::Stressed
        } else {
            AstrocyteStatus::Normal
        }
    }
}

/// Astrocyte functional status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AstrocyteStatus {
    Normal,
    Stressed,
    Overloaded,
}

impl Default for Astrocyte {
    fn default() -> Self {
        Self::from_config(&BiophysicalConfig::default())
    }
}

impl fmt::Display for Astrocyte {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Astrocyte[K_out={:.2}mM E_K={:.1}mV E_Leak={:.1}mV status={:?}]",
            self.state.k_out_mm,
            self.state.e_k_mv,
            self.state.e_leak_ghk_mv,
            self.buffering_status()
        )
    }
}

use std::fmt;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BiophysicalConfig;

    #[test]
    fn test_astrocyte_creation() {
        let config = BiophysicalConfig::default();
        let astrocyte = Astrocyte::from_config(&config);
        assert!((astrocyte.state.k_out_mm - 3.5).abs() < 0.01);
        assert!(astrocyte.state.e_k_mv < -80.0);
        assert!(astrocyte.state.e_leak_ghk_mv > -80.0);
    }

    #[test]
    fn test_astrocyte_integration() {
        let config = BiophysicalConfig::default();
        let mut astrocyte = Astrocyte::from_config(&config);

        // Add some K⁺ influx
        astrocyte.add_k_influx(0.01);
        let e_k_before = astrocyte.e_k();

        astrocyte.integrate(1.0);

        // Influx exceeds removal, raising extracellular K and depolarizing E_K.
        let e_k_after = astrocyte.e_k();
        assert!(e_k_after > e_k_before);
        let k_after_influx = astrocyte.state.k_out_mm;
        // With influx reset, buffering and pumping clear the excess.
        astrocyte.integrate(1.0);
        assert!(astrocyte.state.k_out_mm < k_after_influx);
        assert!(astrocyte.e_k() < e_k_after);
    }

    #[test]
    fn test_k_influx_computation() {
        let influx = Astrocyte::compute_population_k_influx(100, 1000, 1.0);
        assert!(influx > 0.0);
        assert!(influx < 1.0); // Should be small
    }

    #[test]
    fn test_pathological_detection() {
        let config = BiophysicalConfig::default();
        let mut astrocyte = Astrocyte::from_config(&config);

        assert!(!astrocyte.is_pathological());

        astrocyte.state.k_out_mm = 10.0;
        assert!(astrocyte.is_pathological());

        astrocyte.state.k_out_mm = 1.0;
        assert!(astrocyte.is_pathological());
    }

    #[test]
    fn test_status() {
        let config = BiophysicalConfig::default();
        let mut astrocyte = Astrocyte::from_config(&config);

        assert_eq!(astrocyte.buffering_status(), AstrocyteStatus::Normal);

        astrocyte.state.k_out_mm = 4.5; // 1.28 * baseline
        assert_eq!(astrocyte.buffering_status(), AstrocyteStatus::Stressed);

        astrocyte.state.k_out_mm = 6.0; // 1.7 * baseline
        assert_eq!(astrocyte.buffering_status(), AstrocyteStatus::Overloaded);
    }
}
