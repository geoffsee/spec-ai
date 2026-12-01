//! Neocortex Core Simulation State
//!
//! The main MST-like root state for the cortical column simulation.
//! Manages neurons, synapses, astrocytes, gap junctions, and the simulation loop.

use crate::adjacency::{Adjacency, SpikeHistory};
use crate::astrocyte::Astrocyte;
use crate::config::{BiophysicalConfig, Layer, NeocortexConfig, NeuronId, NeuronType};
use crate::gap_junction::GapJunction;
use crate::kernel::*;
use crate::neuron::{Neuron, NeuronParams, NeuronState};
use crate::synapse::{Synapse, SynapseBuilder, SynapseType};
use crate::telemetry::TelemetrySample;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Simulation step result
#[derive(Debug, Clone, Default)]
pub struct StepResult {
    /// Neurons that spiked this step
    pub spiked_neurons: Vec<usize>,

    /// Total spikes this step
    pub spike_count: usize,

    /// Population firing rate (Hz)
    pub population_rate_hz: f32,

    /// LFP proxy (mean transmembrane current)
    pub lfp_proxy: f32,

    /// Kuramoto order parameter R
    pub kuramoto_r: f32,

    /// Mean membrane potential (soma)
    pub mean_v_soma: f32,

    /// Mean membrane potential (apical)
    pub mean_v_apical: f32,
}

/// Neocortex simulation snapshot for persistence
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeocortexSnapshot {
    pub config: BiophysicalConfig,
    pub step: u64,
    pub time_ms: f32,
    pub neurons: Vec<NeuronState>,
    pub synapses: Vec<crate::synapse::SynapseState>,
    pub gap_junctions: Vec<crate::gap_junction::GapJunctionState>,
    pub astrocyte: crate::astrocyte::AstrocyteState,
    pub decoder_weights: Vec<Vec<f32>>,
    pub decoder_bias: Vec<f32>,
    pub rng_seed: u64, // RNG seed for restoration
}

/// Main Neocortex simulation engine
pub struct Neocortex {
    /// Biophysical configuration
    pub config: BiophysicalConfig,

    /// High-level configuration
    pub neocortex_config: NeocortexConfig,

    /// All neurons in the column (indexed by global index)
    pub neurons: Vec<Neuron>,

    /// All synapses
    pub synapses: Vec<Synapse>,

    /// All gap junctions
    pub gap_junctions: Vec<GapJunction>,

    /// Astrocyte for K+ buffering
    pub astrocyte: Astrocyte,

    /// Adjacency caches for O(1) connectivity
    pub adjacency: Adjacency,

    /// Current simulation step
    pub step: u64,

    /// Current simulation time (ms)
    pub time_ms: f32,

    /// Online decoder weights [num_classes x num_L5_excitatory]
    pub decoder_weights: Vec<Vec<f32>>,

    /// Decoder bias [num_classes]
    pub decoder_bias: Vec<f32>,

    /// Spike history for Fano factor computation
    pub spike_history: SpikeHistory,

    /// Random number generator (seeded for determinism)
    rng: fastrand::Rng,

    /// Pending feedforward drive for L4
    pending_ff_drive: Vec<f32>,

    /// Pending feedback drive for L2/3, L5
    pending_fb_drive: Vec<f32>,

    /// Feedforward drive re-applied on every step until cleared
    sustained_ff_drive: Option<Vec<f32>>,

    /// Feedback drive re-applied on every step until cleared
    sustained_fb_drive: Option<Vec<f32>>,

    /// Dopamine signal for three-factor plasticity
    pub dopamine: f32,

    /// Telemetry callback (optional)
    pub telemetry_callback: Option<Box<dyn Fn(&TelemetrySample) + Send + Sync>>,
}

impl Neocortex {
    /// Create a new cortical column from configuration
    pub fn new(
        config: BiophysicalConfig,
        neocortex_config: NeocortexConfig,
    ) -> anyhow::Result<Self> {
        config.validate().map_err(|e| anyhow::anyhow!("{}", e))?;

        let rng = fastrand::Rng::with_seed(config.seed);
        let total_neurons = config.total_neurons();

        // Create neurons
        let mut neurons = Vec::with_capacity(total_neurons);
        let mut global_idx = 0;

        for layer in [Layer::L4, Layer::L23, Layer::L5] {
            let (exc_count, inh_count) = match layer {
                Layer::L4 => (config.l4_excitatory, config.l4_inhibitory),
                Layer::L23 => (config.l23_excitatory, config.l23_inhibitory),
                Layer::L5 => (config.l5_excitatory, config.l5_inhibitory),
            };

            // Excitatory neurons
            for i in 0..exc_count {
                let params =
                    NeuronParams::from_config(&config, global_idx, layer, NeuronType::Excitatory);
                neurons.push(Neuron::new(params));
                global_idx += 1;
            }

            // Inhibitory neurons
            for i in 0..inh_count {
                let params =
                    NeuronParams::from_config(&config, global_idx, layer, NeuronType::Inhibitory);
                neurons.push(Neuron::new(params));
                global_idx += 1;
            }
        }

        assert_eq!(neurons.len(), total_neurons);

        // Create synapses using column wiring (will be done by CorticalColumnBuilder)
        let synapses = Vec::new();
        let gap_junctions = Vec::new();

        // Create astrocyte
        let astrocyte = Astrocyte::from_config(&config);

        // Create adjacency (empty initially, built after wiring)
        let adjacency = Adjacency::new(total_neurons);

        // Initialize decoder weights. Identical weights across classes would
        // make every readout a tie no matter what the population does, so they
        // start at small distinct values drawn from a seed-derived stream
        // (separate from the simulation RNG, to keep dynamics reproducible).
        let l5_exc_count = config.l5_excitatory;
        let num_classes = neocortex_config.biophysical.num_classes;
        let mut decoder_rng = fastrand::Rng::with_seed(config.seed ^ 0xD3C0_DE11);
        let decoder_weights: Vec<Vec<f32>> = (0..num_classes)
            .map(|_| {
                (0..l5_exc_count)
                    .map(|_| (decoder_rng.f32() - 0.5) * 0.02)
                    .collect()
            })
            .collect();
        let decoder_bias = vec![0.0; num_classes];

        // Extract needed values before moving config
        let l4_excitatory = config.l4_excitatory;
        let l23_excitatory = config.l23_excitatory;
        let l5_excitatory = config.l5_excitatory;
        let dopamine_baseline = config.dopamine_baseline;
        let dt_ms = config.dt_ms;

        // Spike history for Fano factor
        let spike_history =
            SpikeHistory::new(neocortex_config.biophysical.telemetry_window_ms, dt_ms);

        Ok(Self {
            config,
            neocortex_config,
            neurons,
            synapses,
            gap_junctions,
            astrocyte,
            adjacency,
            step: 0,
            time_ms: 0.0,
            decoder_weights,
            decoder_bias,
            spike_history,
            rng,
            pending_ff_drive: vec![0.0; l4_excitatory],
            pending_fb_drive: vec![0.0; l23_excitatory + l5_excitatory],
            sustained_ff_drive: None,
            sustained_fb_drive: None,
            dopamine: dopamine_baseline,
            telemetry_callback: None,
        })
    }

    /// Create from high-level NeocortexConfig
    pub fn from_config(neocortex_config: NeocortexConfig) -> anyhow::Result<Self> {
        let config = neocortex_config.biophysical.clone();
        Self::new(config, neocortex_config)
    }

    /// Reset RNG with a specific seed (for snapshot restoration)
    pub fn set_rng_seed(&mut self, seed: u64) {
        self.rng = fastrand::Rng::with_seed(seed);
    }

    /// Build the cortical column connectivity (call after creation)
    pub fn build_column(&mut self) {
        let mut builder = crate::column::CorticalColumnBuilder::new(self.config.clone());
        builder.build(self);
        // Rebuild adjacency after wiring
        self.adjacency = Adjacency::rebuild(
            self.config.total_neurons(),
            &self.synapses,
            &self.gap_junctions,
        );
    }

    /// Run a single simulation step (dt_ms)
    pub fn step(&mut self) -> StepResult {
        // N02: aggregate step cost histogram (step level, not per neuron).
        let __started = std::time::Instant::now();
        let __result = self.step_inner();
        spec_ai_otel::instrument::record_histogram(
            "neocortex.sim.step",
            __started.elapsed().as_secs_f64() * 1000.0,
            &[],
        );
        spec_ai_otel::instrument::record_counter(
            "neocortex.sim.spikes",
            __result.spike_count as u64,
            &[],
        );
        __result
    }

    fn step_inner(&mut self) -> StepResult {
        let dt = self.config.dt_ms;
        let mut result = StepResult::default();

        // Apply pending drives
        self.apply_pending_drives();

        // Clear pending drives, then re-arm any sustained drive so the next
        // step sees the same input. A one-shot `set_ff_drive` still applies
        // for exactly one step.
        self.pending_ff_drive.fill(0.0);
        self.pending_fb_drive.fill(0.0);
        if let Some(sustained) = &self.sustained_ff_drive {
            let len = self.pending_ff_drive.len().min(sustained.len());
            self.pending_ff_drive[..len].copy_from_slice(&sustained[..len]);
        }
        if let Some(sustained) = &self.sustained_fb_drive {
            let len = self.pending_fb_drive.len().min(sustained.len());
            self.pending_fb_drive[..len].copy_from_slice(&sustained[..len]);
        }

        // Track spiking neurons for STDP
        let mut spiked_neurons = Vec::new();

        // --- Phase 1: Neuron integration (soma) ---
        for (idx, neuron) in self.neurons.iter_mut().enumerate() {
            let spiked = neuron.integrate(dt, &self.config, 0.0);
            if spiked {
                spiked_neurons.push(idx);
                self.spike_history.record_spike();
            }
        }

        result.spiked_neurons = spiked_neurons.clone();
        result.spike_count = spiked_neurons.len();

        // --- Phase 2: Synaptic delivery ---
        for &pre_idx in &spiked_neurons {
            // Deliver to outgoing synapses
            for &syn_idx in self.adjacency.outgoing(pre_idx) {
                if syn_idx >= self.synapses.len() {
                    continue;
                }
                let synapse = &mut self.synapses[syn_idx];
                let post_idx = synapse.params.post_index;

                let (released, g_ampa, g_nmda, g_gaba) =
                    synapse.on_pre_spike(&self.config, dt, &mut self.rng);

                if released && post_idx < self.neurons.len() {
                    let post_neuron = &mut self.neurons[post_idx];
                    match synapse.params.target_compartment {
                        crate::synapse::Compartment::Soma => {
                            post_neuron.state.g_ampa_soma += g_ampa;
                            post_neuron.state.g_nmda_soma += g_nmda;
                            post_neuron.state.g_gaba_soma += g_gaba;
                        }
                        crate::synapse::Compartment::Apical => {
                            post_neuron.state.g_ampa_apical += g_ampa;
                            post_neuron.state.g_nmda_apical += g_nmda;
                            post_neuron.state.g_gaba_apical += g_gaba;
                        }
                    }
                }
            }

            // Deliver to gap junctions (electrical coupling)
            for &gj_idx in self.adjacency.gap_junction_out(pre_idx) {
                if gj_idx >= self.gap_junctions.len() {
                    continue;
                }
                let gj = &self.gap_junctions[gj_idx];
                let post_idx = gj.params.post_index;
                if post_idx < self.neurons.len() {
                    let (i_pre, i_post) = gj.couple(
                        self.neurons[pre_idx].state.v_soma,
                        self.neurons[post_idx].state.v_soma,
                    );
                    // Convert current to voltage change (simplified)
                    // In a more detailed model, this would be integrated in neuron step
                }
            }
        }

        // --- Phase 3: Post-synaptic STDP updates ---
        for &post_idx in &spiked_neurons {
            for &syn_idx in self.adjacency.incoming(post_idx) {
                if syn_idx >= self.synapses.len() {
                    continue;
                }
                self.synapses[syn_idx].on_post_spike(&self.config, dt);
            }
        }

        // --- Phase 4: Gap junction coupling (simplified) ---
        // In a full implementation, this would be integrated into neuron integration
        // For now, we apply a simplified version
        for gj in &self.gap_junctions {
            let pre_idx = gj.params.pre_index;
            let post_idx = gj.params.post_index;
            if pre_idx < self.neurons.len() && post_idx < self.neurons.len() {
                let v_pre = self.neurons[pre_idx].state.v_soma;
                let v_post = self.neurons[post_idx].state.v_soma;
                let i = gj.current(v_pre, v_post);
                // Apply as injected current (simplified)
                // Actual implementation would integrate this properly
            }
        }

        // --- Phase 5: Astrocyte integration ---
        // Compute K+ influx from spiking
        let k_influx = Astrocyte::compute_population_k_influx(
            result.spike_count,
            self.neurons.len(),
            1.0, // volume fraction
        );
        self.astrocyte.add_k_influx(k_influx);
        self.astrocyte.integrate(dt);

        // Update neuron leak potentials from astrocyte
        let e_leak_new = self.astrocyte.e_leak_ghk();
        let e_k_new = self.astrocyte.e_k();
        for neuron in &mut self.neurons {
            neuron.params.e_leak_mv = e_leak_new;
            // E_K affects GABA reversal, but we keep it fixed for simplicity
        }

        // --- Phase 6: Plasticity consolidation (periodic) ---
        if self.step % 100 == 0 {
            // Every 100ms
            for synapse in &mut self.synapses {
                synapse.consolidate(self.dopamine, &self.config);
            }

            // Synaptic scaling (homeostasis)
            if self.step % (self.config.scaling_period_ms as u64 / dt as u64) == 0 {
                for neuron in &self.neurons {
                    for &syn_idx in self.adjacency.outgoing(neuron.params.global_index) {
                        if syn_idx < self.synapses.len() {
                            self.synapses[syn_idx].scale(neuron.firing_rate(), &self.config, dt);
                        }
                    }
                }
            }
        }

        // --- Phase 7: Structural plasticity (periodic) ---
        // Honours the `structural_plasticity` switch: pruning changes the
        // synapse list, which snapshots identify only by position.
        if self.config.structural_plasticity
            && self.step % (self.config.structural_period_ms as u64 / dt as u64) == 0
        {
            self.structural_plasticity_step();
        }

        // --- Phase 8: Update decoder (online learning) ---
        self.update_decoder(&spiked_neurons);

        // --- Phase 9: Compute macroscopic observables ---
        result.population_rate_hz = self.compute_population_rate();
        result.lfp_proxy = self.compute_lfp_proxy();
        result.kuramoto_r = self.compute_kuramoto_r();
        result.mean_v_soma = self.compute_mean_v_soma();
        result.mean_v_apical = self.compute_mean_v_apical();

        // --- Phase 9b: Dopamine relaxation toward baseline ---
        let baseline = self.config.dopamine_baseline;
        if self.config.tau_dopamine_ms > 0.0 && (self.dopamine - baseline).abs() > 1e-6 {
            let relaxed =
                self.dopamine + (baseline - self.dopamine) * (dt / self.config.tau_dopamine_ms);
            self.set_dopamine(relaxed);
        }

        // --- Phase 10: Advance time ---
        self.step += 1;
        self.time_ms += dt;
        self.spike_history.next_bin();

        // --- Phase 11: Telemetry ---
        if self.step % self.config.telemetry_interval as u64 == 0 {
            self.emit_telemetry(&result);
        }

        result
    }

    /// Apply pending feedforward and feedback drives
    fn apply_pending_drives(&mut self) {
        // FF drive to L4 excitatory
        let mut l4_exc_idx = 0;
        for neuron in &mut self.neurons {
            if neuron.params.layer == Layer::L4
                && neuron.params.neuron_type == NeuronType::Excitatory
            {
                if l4_exc_idx < self.pending_ff_drive.len() {
                    let drive = self.pending_ff_drive[l4_exc_idx];
                    if drive > 0.0 {
                        neuron.apply_ff_drive(drive, &self.config);
                    }
                    l4_exc_idx += 1;
                }
            }
        }

        // FB drive to L2/3 and L5 excitatory apical
        let mut fb_idx = 0;
        for neuron in &mut self.neurons {
            if (neuron.params.layer == Layer::L23 || neuron.params.layer == Layer::L5)
                && neuron.params.neuron_type == NeuronType::Excitatory
            {
                if fb_idx < self.pending_fb_drive.len() {
                    let drive = self.pending_fb_drive[fb_idx];
                    if drive > 0.0 {
                        neuron.apply_fb_drive(drive, &self.config);
                    }
                    fb_idx += 1;
                }
            }
        }
    }

    /// Set feedforward input drive pattern for L4 excitatory neurons
    pub fn set_ff_drive(&mut self, pattern: &[f32]) {
        let len = self.pending_ff_drive.len().min(pattern.len());
        self.pending_ff_drive[..len].copy_from_slice(&pattern[..len]);
    }

    /// Set feedback input drive pattern for L2/3 and L5 excitatory neurons
    pub fn set_fb_drive(&mut self, pattern: &[f32]) {
        let len = self.pending_fb_drive.len().min(pattern.len());
        self.pending_fb_drive[..len].copy_from_slice(&pattern[..len]);
    }

    /// Reset per-neuron dynamic state (voltages, conductances, spike and rate
    /// traces) while keeping learned synaptic weights, so one observation
    /// window does not leak activity into the next.
    pub fn reset_dynamics(&mut self) {
        for neuron in &mut self.neurons {
            *neuron = Neuron::new(neuron.params.clone());
        }
        self.spike_history = SpikeHistory::new(
            self.neocortex_config.biophysical.telemetry_window_ms,
            self.config.dt_ms,
        );
        self.clear_sustained_drive();
    }

    /// Hold a feedforward drive pattern for L4 excitatory neurons until
    /// [`Neocortex::clear_sustained_drive`] is called. A single pulse cannot
    /// depolarize a resting cell to threshold, so an observation window needs
    /// the input present on every step.
    pub fn set_sustained_ff_drive(&mut self, pattern: &[f32]) {
        self.set_ff_drive(pattern);
        self.sustained_ff_drive = Some(pattern.to_vec());
    }

    /// Hold a feedback drive pattern for L2/3 and L5 excitatory apical
    /// compartments until [`Neocortex::clear_sustained_drive`] is called.
    pub fn set_sustained_fb_drive(&mut self, pattern: &[f32]) {
        self.set_fb_drive(pattern);
        self.sustained_fb_drive = Some(pattern.to_vec());
    }

    /// Stop re-applying sustained drives. Drive already pending for the next
    /// step is dropped too.
    pub fn clear_sustained_drive(&mut self) {
        self.sustained_ff_drive = None;
        self.sustained_fb_drive = None;
        self.pending_ff_drive.fill(0.0);
        self.pending_fb_drive.fill(0.0);
    }

    /// Whether a sustained drive is currently held.
    pub fn has_sustained_drive(&self) -> bool {
        self.sustained_ff_drive.is_some() || self.sustained_fb_drive.is_some()
    }

    /// Total feedforward drive queued for the next step (diagnostics).
    pub fn pending_ff_drive_sum(&self) -> f32 {
        self.pending_ff_drive.iter().sum()
    }

    /// Apply a scalar reward in `[-1, 1]`, moving dopamine away from baseline
    /// so three-factor consolidation can act on the eligibility traces.
    /// Dopamine decays back to baseline over `tau_dopamine_ms`.
    pub fn apply_reward(&mut self, reward: f32) {
        let baseline = self.config.dopamine_baseline;
        let reward = reward.clamp(-1.0, 1.0);
        let target = if reward >= 0.0 {
            baseline + reward * (1.0 - baseline)
        } else {
            baseline * (1.0 + reward)
        };
        self.set_dopamine(target);
    }

    /// Set dopamine signal for three-factor plasticity
    pub fn set_dopamine(&mut self, dopamine: f32) {
        self.dopamine = dopamine.clamp(0.0, 1.0);
        for neuron in &mut self.neurons {
            neuron.set_dopamine(self.dopamine);
        }
    }

    /// Compute population firing rate (Hz)
    fn compute_population_rate(&self) -> f32 {
        if self.neurons.is_empty() {
            return 0.0;
        }
        let total_rate: f32 = self.neurons.iter().map(|n| n.firing_rate()).sum();
        total_rate / self.neurons.len() as f32
    }

    /// Compute LFP proxy (mean transmembrane current)
    fn compute_lfp_proxy(&self) -> f32 {
        if self.neurons.is_empty() {
            return 0.0;
        }
        let total_current: f32 = self
            .neurons
            .iter()
            .map(|n| n.transmembrane_current(&self.config))
            .sum();
        total_current / self.neurons.len() as f32
    }

    /// Compute Kuramoto order parameter R (phase synchronization)
    fn compute_kuramoto_r(&self) -> f32 {
        // Simplified: use spike trace phases
        // In full implementation, would compute phase from membrane potential oscillations
        let excitatory_neurons: Vec<_> = self
            .neurons
            .iter()
            .filter(|n| n.params.neuron_type == NeuronType::Excitatory)
            .collect();

        if excitatory_neurons.is_empty() {
            return 0.0;
        }

        // Silent cells all sit at phase zero, which would report perfect
        // synchrony for a network that is doing nothing. Only cells with
        // recent spiking carry a phase.
        let phases: Vec<f32> = excitatory_neurons
            .iter()
            .filter(|n| n.state.spike_trace > 1e-3)
            .map(|n| (n.state.spike_trace * 2.0 * std::f32::consts::PI).sin())
            .collect();
        if phases.len() < 3 {
            return 0.0;
        }

        let mean_cos = phases.iter().map(|&p| p.cos()).sum::<f32>() / phases.len() as f32;
        let mean_sin = phases.iter().map(|&p| p.sin()).sum::<f32>() / phases.len() as f32;
        (mean_cos * mean_cos + mean_sin * mean_sin)
            .sqrt()
            .clamp(0.0, 1.0)
    }

    /// Compute mean somatic membrane potential
    fn compute_mean_v_soma(&self) -> f32 {
        if self.neurons.is_empty() {
            return 0.0;
        }
        self.neurons.iter().map(|n| n.state.v_soma).sum::<f32>() / self.neurons.len() as f32
    }

    /// Compute mean apical membrane potential
    fn compute_mean_v_apical(&self) -> f32 {
        if self.neurons.is_empty() {
            return 0.0;
        }
        self.neurons.iter().map(|n| n.state.v_apical).sum::<f32>() / self.neurons.len() as f32
    }

    /// Update online decoder (delta rule)
    fn update_decoder(&mut self, spiked_neurons: &[usize]) {
        // Get L5 excitatory neuron indices
        let l5_exc_indices: Vec<usize> = self
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.params.layer == Layer::L5 && n.params.neuron_type == NeuronType::Excitatory
            })
            .map(|(i, _)| i)
            .collect();

        if l5_exc_indices.is_empty() {
            return;
        }

        // Compute L5 population rates
        let mut rates = vec![0.0; l5_exc_indices.len()];
        for (i, &idx) in l5_exc_indices.iter().enumerate() {
            rates[i] = self.neurons[idx].firing_rate();
        }

        // Simple delta rule: if we had a target, we'd update weights
        // For now, just maintain the decoder structure
        // In a real implementation, this would be called with a target label
    }

    /// Train decoder with target label (supervised)
    pub fn train_decoder(&mut self, target_label: usize, learning_rate: f32) {
        if target_label >= self.decoder_weights.len() {
            return;
        }

        // Get L5 excitatory neuron rates
        let l5_exc_indices: Vec<usize> = self
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.params.layer == Layer::L5 && n.params.neuron_type == NeuronType::Excitatory
            })
            .map(|(i, _)| i)
            .collect();

        if l5_exc_indices.is_empty() {
            return;
        }

        // Compute output (softmax)
        let mut outputs = vec![0.0; self.decoder_weights.len()];
        for c in 0..self.decoder_weights.len() {
            let mut sum = self.decoder_bias[c];
            for (i, &idx) in l5_exc_indices.iter().enumerate() {
                sum += self.decoder_weights[c][i] * self.neurons[idx].firing_rate();
            }
            outputs[c] = sum;
        }

        // Softmax
        let max_out = outputs.iter().fold(f32::NEG_INFINITY, |a, &b| a.max(b));
        let exps: Vec<f32> = outputs.iter().map(|&x| (x - max_out).exp()).collect();
        let sum_exps: f32 = exps.iter().sum();
        let probs: Vec<f32> = exps.iter().map(|&x| x / sum_exps).collect();

        // Delta rule: w += lr * (target - output) * input
        let target_one_hot: Vec<f32> = (0..self.decoder_weights.len())
            .map(|c| if c == target_label { 1.0 } else { 0.0 })
            .collect();

        for c in 0..self.decoder_weights.len() {
            let error = target_one_hot[c] - probs[c];
            self.decoder_bias[c] += learning_rate * error;
            for (i, &idx) in l5_exc_indices.iter().enumerate() {
                let rate = self.neurons[idx].firing_rate();
                self.decoder_weights[c][i] += learning_rate * error * rate;
                // Weight decay
                self.decoder_weights[c][i] *=
                    1.0 - self.neocortex_config.biophysical.decoder_weight_decay;
            }
        }
    }

    /// Decode current L5 activity to class probabilities
    pub fn decode(&self) -> Vec<f32> {
        let l5_exc_indices: Vec<usize> = self
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.params.layer == Layer::L5 && n.params.neuron_type == NeuronType::Excitatory
            })
            .map(|(i, _)| i)
            .collect();

        if l5_exc_indices.is_empty() {
            return vec![0.0; self.decoder_weights.len()];
        }

        let mut outputs = vec![0.0; self.decoder_weights.len()];
        for c in 0..self.decoder_weights.len() {
            let mut sum = self.decoder_bias[c];
            for (i, &idx) in l5_exc_indices.iter().enumerate() {
                sum += self.decoder_weights[c][i] * self.neurons[idx].firing_rate();
            }
            outputs[c] = sum;
        }

        // Softmax
        let max_out = outputs.iter().fold(f32::NEG_INFINITY, |a, &b| a.max(b));
        let exps: Vec<f32> = outputs.iter().map(|&x| (x - max_out).exp()).collect();
        let sum_exps: f32 = exps.iter().sum();
        exps.iter().map(|&x| x / sum_exps).collect()
    }

    /// Structural plasticity step (pruning + sprouting)
    fn structural_plasticity_step(&mut self) {
        // Prune weak synapses
        self.synapses.retain(|syn| !syn.should_prune(&self.config));

        // Sprout new connections (simplified)
        // In full implementation, would use motif-based wiring
        // For now, just rebuild adjacency
        self.adjacency = Adjacency::rebuild(
            self.config.total_neurons(),
            &self.synapses,
            &self.gap_junctions,
        );
    }

    /// Emit telemetry sample
    fn emit_telemetry(&self, step_result: &StepResult) {
        if let Some(callback) = &self.telemetry_callback {
            let sample = TelemetrySample {
                step: self.step,
                time_ms: self.time_ms,
                lfp: step_result.lfp_proxy,
                kuramoto_r: step_result.kuramoto_r,
                population_rate_hz: step_result.population_rate_hz,
                mean_v_soma: step_result.mean_v_soma,
                mean_v_apical: step_result.mean_v_apical,
                fano_factor: self.spike_history.fano_factor(),
                decoded_probs: self.decode(),
                dopamine: self.dopamine,
                k_out_mm: self.astrocyte.state.k_out_mm,
                e_leak_mv: self.astrocyte.state.e_leak_ghk_mv,
            };
            callback(&sample);
        }
    }

    /// Set telemetry callback
    pub fn set_telemetry_callback<F>(&mut self, callback: F)
    where
        F: Fn(&TelemetrySample) + Send + Sync + 'static,
    {
        self.telemetry_callback = Some(Box::new(callback));
    }

    /// Run multiple steps
    pub fn run_steps(&mut self, steps: usize) -> Vec<StepResult> {
        let mut results = Vec::with_capacity(steps);
        for _ in 0..steps {
            results.push(self.step());
        }
        results
    }

    /// Create snapshot for persistence
    pub fn snapshot(&self) -> NeocortexSnapshot {
        NeocortexSnapshot {
            config: self.config.clone(),
            step: self.step,
            time_ms: self.time_ms,
            neurons: self.neurons.iter().map(|n| n.state.clone()).collect(),
            synapses: self.synapses.iter().map(|s| s.state.clone()).collect(),
            gap_junctions: self.gap_junctions.iter().map(|g| g.state.clone()).collect(),
            astrocyte: self.astrocyte.state.clone(),
            decoder_weights: self.decoder_weights.clone(),
            decoder_bias: self.decoder_bias.clone(),
            rng_seed: self.config.seed,
        }
    }

    /// Restore from snapshot
    pub fn restore(&mut self, snapshot: NeocortexSnapshot) -> anyhow::Result<()> {
        self.config = snapshot.config;
        self.step = snapshot.step;
        self.time_ms = snapshot.time_ms;

        // Restore neuron states
        for (neuron, state) in self.neurons.iter_mut().zip(snapshot.neurons) {
            neuron.state = state;
        }

        // Restore synapse states
        for (synapse, state) in self.synapses.iter_mut().zip(snapshot.synapses) {
            synapse.state = state;
        }

        // Restore gap junction states
        for (gj, state) in self.gap_junctions.iter_mut().zip(snapshot.gap_junctions) {
            gj.state = state;
        }

        // Restore astrocyte, then re-derive the leak potential the neurons
        // were running with: it lives in neuron params, not neuron state.
        self.astrocyte.state = snapshot.astrocyte;
        self.astrocyte.update_reversal_potentials();
        let e_leak = self.astrocyte.e_leak_ghk();
        for neuron in &mut self.neurons {
            neuron.params.e_leak_mv = e_leak;
        }

        // Restore decoder
        self.decoder_weights = snapshot.decoder_weights;
        self.decoder_bias = snapshot.decoder_bias;

        // Restore RNG state
        self.rng = fastrand::Rng::with_seed(snapshot.rng_seed);

        // Rebuild adjacency
        self.adjacency = Adjacency::rebuild(
            self.config.total_neurons(),
            &self.synapses,
            &self.gap_junctions,
        );

        Ok(())
    }

    /// Get total neuron count
    pub fn neuron_count(&self) -> usize {
        self.neurons.len()
    }

    /// Get total synapse count
    pub fn synapse_count(&self) -> usize {
        self.synapses.len()
    }

    /// Get L5 excitatory neuron count
    pub fn l5_excitatory_count(&self) -> usize {
        self.neurons
            .iter()
            .filter(|n| {
                n.params.layer == Layer::L5 && n.params.neuron_type == NeuronType::Excitatory
            })
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};

    #[test]
    fn test_neocortex_creation() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();
        assert_eq!(neocortex.neuron_count(), 320);
        assert_eq!(neocortex.step, 0);
        assert_eq!(neocortex.time_ms, 0.0);
    }

    #[test]
    fn test_neocortex_step() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config, neocortex_config).unwrap();
        neocortex.build_column();

        let result = neocortex.step();
        assert_eq!(neocortex.step, 1);
        assert_eq!(neocortex.time_ms, 1.0);
    }

    #[test]
    fn test_set_ff_drive() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), neocortex_config).unwrap();
        neocortex.build_column();

        let drive = vec![1.0; config.l4_excitatory];
        neocortex.set_ff_drive(&drive);
        neocortex.step();

        // L4 excitatory neurons should have received drive
        let l4_exc_spikes: Vec<_> = neocortex
            .neurons
            .iter()
            .filter(|n| {
                n.params.layer == Layer::L4 && n.params.neuron_type == NeuronType::Excitatory
            })
            .filter(|n| n.state.spike_count > 0)
            .collect();
        // May or may not spike depending on drive strength
    }

    #[test]
    fn test_decode() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config, neocortex_config).unwrap();
        neocortex.build_column();

        let probs = neocortex.decode();
        assert_eq!(probs.len(), 2); // default num_classes
        let sum: f32 = probs.iter().sum();
        assert!((sum - 1.0).abs() < 1e-6); // Probabilities sum to 1
    }

    #[test]
    fn test_train_decoder() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config, neocortex_config).unwrap();
        neocortex.build_column();

        // Train with a valid label in the default two-class configuration.
        neocortex.train_decoder(1, 0.01);
        let probs = neocortex.decode();
        assert!(probs[1] > probs[0]);
    }

    #[test]
    fn test_sustained_ff_drive_drives_the_whole_window() {
        let config = BiophysicalConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), NeocortexConfig::default()).unwrap();
        neocortex.build_column();

        // An embedding-like input encoded through the shared projection.
        let mut rng = fastrand::Rng::with_seed(7);
        let embedding: Vec<f32> = (0..384).map(|_| rng.f32() * 2.0 - 1.0).collect();
        let drive = crate::encoding::SparseProjection::new(config.l4_excitatory, config.seed)
            .encode(&embedding);
        neocortex.set_sustained_ff_drive(&drive);

        let mut spiked = std::collections::HashSet::new();
        let mut last_rate = 0.0;
        for _ in 0..100 {
            let result = neocortex.step();
            spiked.extend(result.spiked_neurons.iter().copied());
            last_rate = result.population_rate_hz;
        }

        let active_fraction = spiked.len() as f32 / neocortex.neuron_count() as f32;
        assert!(last_rate > 0.0, "population rate was {last_rate} Hz");
        assert!(
            active_fraction >= 0.02,
            "active fraction was {active_fraction}"
        );
    }

    #[test]
    fn test_one_shot_ff_drive_is_cleared_after_one_step() {
        let config = BiophysicalConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), NeocortexConfig::default()).unwrap();
        neocortex.build_column();

        neocortex.set_ff_drive(&vec![5.0; config.l4_excitatory]);
        neocortex.step();
        assert!(neocortex.pending_ff_drive_sum() == 0.0);
    }

    #[test]
    fn test_sustained_drive_can_be_cleared() {
        let config = BiophysicalConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), NeocortexConfig::default()).unwrap();
        neocortex.build_column();

        neocortex.set_sustained_ff_drive(&vec![2.0; config.l4_excitatory]);
        neocortex.step();
        assert!(neocortex.pending_ff_drive_sum() > 0.0);
        neocortex.clear_sustained_drive();
        neocortex.step();
        assert_eq!(neocortex.pending_ff_drive_sum(), 0.0);
    }

    #[test]
    fn test_decoder_starts_asymmetric() {
        let config = BiophysicalConfig::default();
        let neocortex = Neocortex::new(config, NeocortexConfig::default()).unwrap();
        // Identical initial weights make every readout a tie regardless of input.
        assert_ne!(neocortex.decoder_weights[0], neocortex.decoder_weights[1]);
        let max_abs = neocortex
            .decoder_weights
            .iter()
            .flatten()
            .fold(0.0f32, |a, &b| a.max(b.abs()));
        assert!(max_abs > 0.0 && max_abs < 0.2, "max |w| = {max_abs}");
    }

    #[test]
    fn test_decoder_init_is_seed_deterministic() {
        let a = Neocortex::new(BiophysicalConfig::default(), NeocortexConfig::default()).unwrap();
        let b = Neocortex::new(BiophysicalConfig::default(), NeocortexConfig::default()).unwrap();
        assert_eq!(a.decoder_weights, b.decoder_weights);
        let mut other = BiophysicalConfig::default();
        other.seed = 7;
        let c = Neocortex::new(other, NeocortexConfig::default()).unwrap();
        assert_ne!(a.decoder_weights, c.decoder_weights);
    }

    #[test]
    fn test_kuramoto_r_is_zero_for_a_silent_network() {
        let config = BiophysicalConfig::default();
        let mut neocortex = Neocortex::new(config, NeocortexConfig::default()).unwrap();
        neocortex.build_column();
        let result = neocortex.step();
        // No cell has spiked, so there is no phase to be synchronized.
        assert_eq!(result.kuramoto_r, 0.0);
    }

    #[test]
    fn test_reward_moves_weights_but_baseline_dopamine_does_not() {
        fn run(reward: Option<f32>) -> Vec<f32> {
            let config = BiophysicalConfig::default();
            let mut cortex = Neocortex::new(config.clone(), NeocortexConfig::default()).unwrap();
            cortex.build_column();
            let drive = vec![3.0; config.l4_excitatory];
            cortex.set_sustained_ff_drive(&drive);
            for _ in 0..50 {
                cortex.step();
            }
            if let Some(r) = reward {
                cortex.apply_reward(r);
            }
            for _ in 0..60 {
                cortex.step();
            }
            cortex.synapses.iter().map(|s| s.state.weight).collect()
        }

        let baseline = run(None);
        let rewarded = run(Some(1.0));
        assert_eq!(baseline.len(), rewarded.len());
        let changed = baseline
            .iter()
            .zip(&rewarded)
            .filter(|(a, b)| (*a - *b).abs() > 1e-6)
            .count();
        assert!(changed > 0, "reward changed no weights");
    }

    #[test]
    fn test_reward_decays_back_to_baseline() {
        let config = BiophysicalConfig::default();
        let baseline = config.dopamine_baseline;
        let mut cortex = Neocortex::new(config, NeocortexConfig::default()).unwrap();
        cortex.build_column();
        cortex.apply_reward(1.0);
        let raised = cortex.dopamine;
        assert!(raised > baseline, "dopamine stayed at baseline");
        for _ in 0..200 {
            cortex.step();
        }
        assert!(cortex.dopamine < raised);
        assert!(cortex.dopamine >= baseline);

        cortex.apply_reward(-1.0);
        assert!(
            cortex.dopamine < baseline,
            "negative reward did not lower dopamine"
        );
    }
    #[test]
    fn test_snapshot_restore() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), neocortex_config).unwrap();
        neocortex.build_column();

        // Run a few steps
        for _ in 0..10 {
            neocortex.step();
        }

        let snapshot = neocortex.snapshot();
        assert_eq!(snapshot.step, 10);
        assert_eq!(snapshot.time_ms, 10.0);

        // Create new instance and restore
        let mut neocortex2 = Neocortex::new(config, NeocortexConfig::default()).unwrap();
        neocortex2.build_column();
        neocortex2.restore(snapshot).unwrap();

        assert_eq!(neocortex2.step, 10);
        assert_eq!(neocortex2.time_ms, 10.0);
    }
}
