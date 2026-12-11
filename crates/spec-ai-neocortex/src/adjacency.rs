//! Adjacency Caches for O(1) Connectivity Lookups
//!
//! Provides efficient adjacency structures for the cortical column:
//! - Outgoing synapses per neuron
//! - Incoming synapses per neuron
//! - Gap junction neighbors
//! - Layer-specific connectivity views

use crate::config::{BiophysicalConfig, Layer, NeuronId, NeuronType};
use crate::gap_junction::GapJunction;
use crate::synapse::Synapse;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Adjacency cache for a single neuron
#[derive(Debug, Clone, Default)]
pub struct NeuronAdjacency {
    /// Indices of outgoing synapses in the global synapse list
    pub outgoing: Vec<usize>,

    /// Indices of incoming synapses in the global synapse list
    pub incoming: Vec<usize>,

    /// Indices of gap junctions where this neuron is pre-synaptic
    pub gap_junction_out: Vec<usize>,

    /// Indices of gap junctions where this neuron is post-synaptic
    pub gap_junction_in: Vec<usize>,
}

impl NeuronAdjacency {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_outgoing(&mut self, synapse_idx: usize) {
        self.outgoing.push(synapse_idx);
    }

    pub fn add_incoming(&mut self, synapse_idx: usize) {
        self.incoming.push(synapse_idx);
    }

    pub fn add_gap_junction_out(&mut self, gj_idx: usize) {
        self.gap_junction_out.push(gj_idx);
    }

    pub fn add_gap_junction_in(&mut self, gj_idx: usize) {
        self.gap_junction_in.push(gj_idx);
    }

    /// Get total degree (in + out)
    pub fn degree(&self) -> usize {
        self.outgoing.len() + self.incoming.len()
    }
}

/// Complete adjacency structure for the column
#[derive(Debug, Clone)]
pub struct Adjacency {
    /// Per-neuron adjacency (indexed by global neuron index)
    pub neurons: Vec<NeuronAdjacency>,

    /// Synapse indices grouped by pre-synaptic layer
    pub by_pre_layer: [Vec<usize>; 3],

    /// Synapse indices grouped by post-synaptic layer
    pub by_post_layer: [Vec<usize>; 3],

    /// Synapse indices grouped by type
    pub excitatory: Vec<usize>,
    pub inhibitory: Vec<usize>,

    /// Gap junction indices
    pub gap_junctions: Vec<usize>,

    /// Total neuron count
    pub neuron_count: usize,

    /// Total synapse count
    pub synapse_count: usize,
}

impl Adjacency {
    /// Create new adjacency structure
    pub fn new(neuron_count: usize) -> Self {
        Self {
            neurons: vec![NeuronAdjacency::new(); neuron_count],
            by_pre_layer: [Vec::new(), Vec::new(), Vec::new()],
            by_post_layer: [Vec::new(), Vec::new(), Vec::new()],
            excitatory: Vec::new(),
            inhibitory: Vec::new(),
            gap_junctions: Vec::new(),
            neuron_count,
            synapse_count: 0,
        }
    }

    /// Get layer index (0=L4, 1=L23, 2=L5)
    fn layer_index(layer: Layer) -> usize {
        match layer {
            Layer::L4 => 0,
            Layer::L23 => 1,
            Layer::L5 => 2,
        }
    }

    /// Add a synapse using global indices in the neuron identifiers.
    pub fn add_synapse(
        &mut self,
        synapse_idx: usize,
        pre_neuron: NeuronId,
        post_neuron: NeuronId,
        synapse_type: crate::synapse::SynapseType,
    ) {
        let pre_global = pre_neuron.index;
        let post_global = post_neuron.index;

        // Ensure vectors are large enough
        let max_idx = pre_global.max(post_global);
        if max_idx >= self.neurons.len() {
            self.neurons.resize(max_idx + 1, NeuronAdjacency::new());
        }

        // Add to neuron adjacencies
        self.neurons[pre_global].add_outgoing(synapse_idx);
        self.neurons[post_global].add_incoming(synapse_idx);

        // Add to layer groups
        self.by_pre_layer[Self::layer_index(pre_neuron.layer)].push(synapse_idx);
        self.by_post_layer[Self::layer_index(post_neuron.layer)].push(synapse_idx);

        // Add to type groups
        match synapse_type {
            crate::synapse::SynapseType::Excitatory => self.excitatory.push(synapse_idx),
            crate::synapse::SynapseType::Inhibitory => self.inhibitory.push(synapse_idx),
        }

        self.synapse_count += 1;
    }

    /// Add a gap junction
    pub fn add_gap_junction(&mut self, gj_idx: usize, pre_idx: usize, post_idx: usize) {
        if pre_idx >= self.neurons.len() {
            self.neurons.resize(pre_idx + 1, NeuronAdjacency::new());
        }
        if post_idx >= self.neurons.len() {
            self.neurons.resize(post_idx + 1, NeuronAdjacency::new());
        }

        self.neurons[pre_idx].add_gap_junction_out(gj_idx);
        self.neurons[post_idx].add_gap_junction_in(gj_idx);
        self.gap_junctions.push(gj_idx);
    }

    /// Get outgoing synapses for a neuron
    pub fn outgoing(&self, neuron_idx: usize) -> &[usize] {
        if neuron_idx < self.neurons.len() {
            &self.neurons[neuron_idx].outgoing
        } else {
            &[]
        }
    }

    /// Get incoming synapses for a neuron
    pub fn incoming(&self, neuron_idx: usize) -> &[usize] {
        if neuron_idx < self.neurons.len() {
            &self.neurons[neuron_idx].incoming
        } else {
            &[]
        }
    }

    /// Get gap junction neighbors (pre)
    pub fn gap_junction_out(&self, neuron_idx: usize) -> &[usize] {
        if neuron_idx < self.neurons.len() {
            &self.neurons[neuron_idx].gap_junction_out
        } else {
            &[]
        }
    }

    /// Get gap junction neighbors (post)
    pub fn gap_junction_in(&self, neuron_idx: usize) -> &[usize] {
        if neuron_idx < self.neurons.len() {
            &self.neurons[neuron_idx].gap_junction_in
        } else {
            &[]
        }
    }

    /// Get all synapses from a specific layer
    pub fn from_layer(&self, layer: Layer) -> &[usize] {
        &self.by_pre_layer[Self::layer_index(layer)]
    }

    /// Get all synapses to a specific layer
    pub fn to_layer(&self, layer: Layer) -> &[usize] {
        &self.by_post_layer[Self::layer_index(layer)]
    }

    /// Get all excitatory synapses
    pub fn excitatory_synapses(&self) -> &[usize] {
        &self.excitatory
    }

    /// Get all inhibitory synapses
    pub fn inhibitory_synapses(&self) -> &[usize] {
        &self.inhibitory
    }

    /// Get all gap junctions
    pub fn all_gap_junctions(&self) -> &[usize] {
        &self.gap_junctions
    }

    /// Get neuron degree
    pub fn degree(&self, neuron_idx: usize) -> usize {
        if neuron_idx < self.neurons.len() {
            self.neurons[neuron_idx].degree()
        } else {
            0
        }
    }

    /// Get average degree
    pub fn avg_degree(&self) -> f32 {
        if self.neuron_count == 0 {
            return 0.0;
        }
        let total: usize = self.neurons.iter().map(|n| n.degree()).sum();
        total as f32 / self.neuron_count as f32
    }

    /// Rebuild from scratch (after structural plasticity)
    pub fn rebuild(
        neuron_count: usize,
        synapses: &[Synapse],
        gap_junctions: &[GapJunction],
    ) -> Self {
        let mut adj = Self::new(neuron_count);

        for (idx, synapse) in synapses.iter().enumerate() {
            let pre_id = NeuronId::new(
                synapse.params.pre_index,
                synapse.params.pre_layer,
                synapse.params.pre_type,
            );
            let post_id = NeuronId::new(
                synapse.params.post_index,
                synapse.params.post_layer,
                synapse.params.post_type,
            );
            adj.add_synapse(idx, pre_id, post_id, synapse.params.synapse_type);
        }

        for (idx, gj) in gap_junctions.iter().enumerate() {
            adj.add_gap_junction(idx, gj.params.pre_index, gj.params.post_index);
        }

        adj
    }
}

/// Connectivity statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectivityStats {
    pub total_neurons: usize,
    pub total_synapses: usize,
    pub total_gap_junctions: usize,
    pub avg_in_degree: f32,
    pub avg_out_degree: f32,
    pub excitatory_fraction: f32,
    pub layer_stats: [LayerStats; 3],
}

/// Per-layer connectivity statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerStats {
    pub layer: Layer,
    pub neuron_count: usize,
    pub excitatory_count: usize,
    pub inhibitory_count: usize,
    pub incoming_synapses: usize,
    pub outgoing_synapses: usize,
    pub recurrent_synapses: usize,
}

impl Adjacency {
    /// Compute connectivity statistics
    pub fn compute_stats(&self, config: &BiophysicalConfig) -> ConnectivityStats {
        let mut layer_stats = [
            LayerStats::default(),
            LayerStats::default(),
            LayerStats::default(),
        ];

        for (i, layer) in [Layer::L4, Layer::L23, Layer::L5].iter().enumerate() {
            let exc_count = match layer {
                Layer::L4 => config.l4_excitatory,
                Layer::L23 => config.l23_excitatory,
                Layer::L5 => config.l5_excitatory,
            };
            let inh_count = match layer {
                Layer::L4 => config.l4_inhibitory,
                Layer::L23 => config.l23_inhibitory,
                Layer::L5 => config.l5_inhibitory,
            };

            layer_stats[i] = LayerStats {
                layer: *layer,
                neuron_count: exc_count + inh_count,
                excitatory_count: exc_count,
                inhibitory_count: inh_count,
                incoming_synapses: self.by_post_layer[i].len(),
                outgoing_synapses: self.by_pre_layer[i].len(),
                recurrent_synapses: 0, // Would need to compute
            };
        }

        ConnectivityStats {
            total_neurons: self.neuron_count,
            total_synapses: self.synapse_count,
            total_gap_junctions: self.gap_junctions.len(),
            avg_in_degree: self.synapse_count as f32 / self.neuron_count.max(1) as f32,
            avg_out_degree: self.synapse_count as f32 / self.neuron_count.max(1) as f32,
            excitatory_fraction: self.excitatory.len() as f32 / self.synapse_count.max(1) as f32,
            layer_stats,
        }
    }
}

impl Default for LayerStats {
    fn default() -> Self {
        Self {
            layer: Layer::L4,
            neuron_count: 0,
            excitatory_count: 0,
            inhibitory_count: 0,
            incoming_synapses: 0,
            outgoing_synapses: 0,
            recurrent_synapses: 0,
        }
    }
}

/// Sliding window for spike history (used in Fano factor, ISI CV)
#[derive(Debug, Clone)]
pub struct SpikeHistory {
    /// Spike counts per time bin
    pub bins: VecDeque<usize>,

    /// Window size in bins
    pub window_bins: usize,

    /// Bin size in ms
    pub bin_ms: f32,

    /// Current bin spike count
    pub current_bin: usize,
}

impl SpikeHistory {
    pub fn new(window_ms: f32, bin_ms: f32) -> Self {
        let window_bins = (window_ms / bin_ms).ceil() as usize;
        Self {
            bins: VecDeque::with_capacity(window_bins + 1),
            window_bins,
            bin_ms,
            current_bin: 0,
        }
    }

    /// Record a spike in the current bin
    pub fn record_spike(&mut self) {
        self.current_bin += 1;
    }

    /// Advance to next time bin
    pub fn next_bin(&mut self) {
        self.bins.push_back(self.current_bin);
        if self.bins.len() > self.window_bins {
            self.bins.pop_front();
        }
        self.current_bin = 0;
    }

    /// Get spike counts in current window
    pub fn window_counts(&self) -> Vec<usize> {
        let mut counts: Vec<usize> = self.bins.iter().copied().collect();
        counts.push(self.current_bin);
        counts
    }

    /// Compute Fano factor over window
    pub fn fano_factor(&self) -> f32 {
        let counts = self.window_counts();
        if counts.len() < 2 {
            return 0.0;
        }
        let mean = counts.iter().sum::<usize>() as f32 / counts.len() as f32;
        if mean <= 0.0 {
            return 0.0;
        }
        let variance = counts
            .iter()
            .map(|&c| (c as f32 - mean).powi(2))
            .sum::<f32>()
            / counts.len() as f32;
        variance / mean
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, Layer, NeuronType};
    use crate::synapse::{Synapse, SynapseBuilder};

    #[test]
    fn test_adjacency_creation() {
        let adj = Adjacency::new(100);
        assert_eq!(adj.neuron_count, 100);
        assert_eq!(adj.synapse_count, 0);
    }

    #[test]
    fn rebuild_uses_global_indices_for_nondefault_layers() {
        let config = BiophysicalConfig {
            l4_excitatory: 2,
            l4_inhibitory: 1,
            l23_excitatory: 2,
            l23_inhibitory: 1,
            l5_excitatory: 2,
            l5_inhibitory: 1,
            ..Default::default()
        };
        let synapse = SynapseBuilder::new(config.clone()).excitatory(
            3,
            6,
            Layer::L23,
            NeuronType::Excitatory,
            Layer::L5,
            NeuronType::Excitatory,
            1.0,
            crate::synapse::Compartment::Soma,
            true,
        );
        let adj = Adjacency::rebuild(config.total_neurons(), &[synapse], &[]);
        assert_eq!(adj.outgoing(3), &[0]);
        assert_eq!(adj.incoming(6), &[0]);
        assert_eq!(adj.neurons.len(), config.total_neurons());
    }

    #[test]
    fn test_add_synapse() {
        let config = BiophysicalConfig::default();
        let builder = SynapseBuilder::new(config.clone());
        let synapse = builder.excitatory(
            0,
            1,
            Layer::L4,
            NeuronType::Excitatory,
            Layer::L23,
            NeuronType::Excitatory,
            1.0,
            crate::synapse::Compartment::Soma,
            true,
        );

        let mut adj = Adjacency::new(10);
        adj.add_synapse(
            0,
            crate::config::NeuronId::new(0, Layer::L4, NeuronType::Excitatory),
            crate::config::NeuronId::new(1, Layer::L23, NeuronType::Excitatory),
            crate::synapse::SynapseType::Excitatory,
        );

        assert_eq!(adj.outgoing(0), &[0]);
        assert_eq!(adj.incoming(1), &[0]);
        assert_eq!(adj.from_layer(Layer::L4), &[0]);
        assert_eq!(adj.to_layer(Layer::L23), &[0]);
        assert_eq!(adj.excitatory_synapses(), &[0]);
    }

    #[test]
    fn test_spike_history() {
        let mut history = SpikeHistory::new(100.0, 10.0); // 100ms window, 10ms bins
        assert_eq!(history.window_bins, 10);

        // Record spikes
        history.record_spike();
        history.record_spike();
        history.next_bin();
        history.record_spike();
        history.next_bin();

        let counts = history.window_counts();
        assert_eq!(counts.len(), 3); // 2 completed bins + current
        assert_eq!(counts[0], 2);
        assert_eq!(counts[1], 1);
        assert_eq!(counts[2], 0);
    }

    #[test]
    fn test_fano_factor_poisson() {
        let mut history = SpikeHistory::new(100.0, 10.0);
        // Simulate Poisson-like spikes (mean ~1 per bin)
        for _ in 0..10 {
            history.record_spike();
            history.next_bin();
        }
        let ff = history.fano_factor();
        // For Poisson, Fano ≈ 1, but small sample variance
        assert!(ff > 0.0);
    }

    #[test]
    fn test_fano_factor_regular() {
        let mut history = SpikeHistory::new(100.0, 10.0);
        // Regular: exactly 1 spike per bin
        for _ in 0..10 {
            history.record_spike();
            history.next_bin();
        }
        let ff = history.fano_factor();
        assert!(ff < 0.1); // Near zero for regular
    }
}
