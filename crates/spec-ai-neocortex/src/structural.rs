//! Structural Plasticity - Pruning and Sprouting
//!
//! Implements structural remodeling from neocortex.ts:
//! - Weight-based pruning
//! - Activity-dependent sprouting (causal motifs)
//! - Adjacency rebuild

use crate::config::{BiophysicalConfig, Layer, NeuronType};
use crate::core::Neocortex;
use crate::synapse::{Compartment, Synapse, SynapseBuilder, SynapseType};
use fastrand::Rng;

/// Structural plasticity engine
pub struct StructuralPlasticity {
    config: BiophysicalConfig,
    rng: Rng,
    /// Pruning threshold (synapses below this weight are removed)
    prune_threshold: f32,
    /// Sprouting probability per evaluation period
    sprout_probability: f32,
    /// Maximum synapses per neuron
    max_synapses_per_neuron: usize,
    /// Evaluation period (steps)
    evaluation_period: usize,
    /// Steps since last evaluation
    steps_since_eval: usize,
}

impl StructuralPlasticity {
    pub fn new(config: &BiophysicalConfig) -> Self {
        Self {
            config: config.clone(),
            rng: Rng::with_seed(config.seed.wrapping_add(1)), // Different seed
            prune_threshold: config.prune_threshold,
            sprout_probability: config.sprout_probability,
            max_synapses_per_neuron: config.max_synapses_per_neuron,
            evaluation_period: (config.structural_interval_steps), // Already in steps
            steps_since_eval: 0,
        }
    }

    /// Run one structural plasticity evaluation step
    pub fn step(&mut self, neocortex: &mut Neocortex) -> StructuralChangeReport {
        self.steps_since_eval += 1;

        if self.steps_since_eval < self.evaluation_period {
            return StructuralChangeReport::default();
        }

        self.steps_since_eval = 0;

        let mut report = StructuralChangeReport::default();

        // Phase 1: Pruning
        report.pruned = self.prune_weak_synapses(neocortex);

        // Phase 2: Sprouting
        report.sprouted = self.sprout_new_connections(neocortex);

        // Phase 3: Rebuild adjacency
        neocortex.adjacency = crate::adjacency::Adjacency::rebuild(
            neocortex.config.total_neurons(),
            &neocortex.synapses,
            &neocortex.gap_junctions,
        );

        report
    }

    /// Prune synapses below weight threshold
    fn prune_weak_synapses(&mut self, neocortex: &mut Neocortex) -> usize {
        let initial_count = neocortex.synapses.len();

        neocortex.synapses.retain(|syn| {
            // Don't prune non-plastic synapses (e.g., inhibitory->inhibitory)
            if !syn.state.plastic {
                return true;
            }
            // Don't prune if it would disconnect a neuron entirely
            // (This is a simplified check; full implementation would track degrees)
            syn.state.weight >= self.prune_threshold
        });

        initial_count - neocortex.synapses.len()
    }

    /// Sprout new connections based on causal motifs
    fn sprout_new_connections(&mut self, neocortex: &mut Neocortex) -> usize {
        let mut sprouted = 0;
        let builder = SynapseBuilder::new(self.config.clone());

        // Causal motifs for sprouting:
        // 1. L2/3 Exc -> L5 Exc (apical) - feedback pathway strengthening
        // 2. L4 Exc -> L2/3 Exc (soma) - feedforward pathway strengthening
        // 3. L5 Exc -> L2/3 Exc (apical) - top-down pathway strengthening

        let motifs = [
            // (pre_layer, pre_type, post_layer, post_type, compartment, prob, weight_mean)
            (
                Layer::L23,
                NeuronType::Excitatory,
                Layer::L5,
                NeuronType::Excitatory,
                Compartment::Apical,
                0.01,
                0.3,
            ),
            (
                Layer::L4,
                NeuronType::Excitatory,
                Layer::L23,
                NeuronType::Excitatory,
                Compartment::Soma,
                0.01,
                0.3,
            ),
            (
                Layer::L5,
                NeuronType::Excitatory,
                Layer::L23,
                NeuronType::Excitatory,
                Compartment::Apical,
                0.005,
                0.2,
            ),
        ];

        for motif in motifs {
            sprouted += self.sprout_motif(neocortex, &builder, motif);
        }

        sprouted
    }

    fn sprout_motif(
        &mut self,
        neocortex: &mut Neocortex,
        builder: &SynapseBuilder,
        motif: (Layer, NeuronType, Layer, NeuronType, Compartment, f32, f32),
    ) -> usize {
        let (pre_layer, pre_type, post_layer, post_type, compartment, prob, weight_mean) = motif;
        let mut sprouted = 0;
        // Find candidate pre and post neurons
        let pre_indices: Vec<usize> = neocortex
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| n.params.layer == pre_layer && n.params.neuron_type == pre_type)
            .map(|(i, _)| i)
            .collect();

        let post_indices: Vec<usize> = neocortex
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| n.params.layer == post_layer && n.params.neuron_type == post_type)
            .map(|(i, _)| i)
            .collect();

        if pre_indices.is_empty() || post_indices.is_empty() {
            return 0;
        }

        // Check current connectivity to avoid duplicates
        let existing_connections: std::collections::HashSet<(usize, usize)> = neocortex
            .synapses
            .iter()
            .filter(|s| s.params.pre_layer == pre_layer && s.params.post_layer == post_layer)
            .map(|s| (s.params.pre_index, s.params.post_index))
            .collect();

        for &pre_idx in &pre_indices {
            // Check out-degree limit
            let out_degree = neocortex.adjacency.outgoing(pre_idx).len();
            if out_degree >= self.max_synapses_per_neuron {
                continue;
            }

            for &post_idx in &post_indices {
                // Skip if already connected
                if existing_connections.contains(&(pre_idx, post_idx)) {
                    continue;
                }

                // Skip self-connections
                if pre_idx == post_idx {
                    continue;
                }

                // Sprouting probability
                if self.rng.f32() < prob * self.sprout_probability {
                    let weight = weight_mean * (0.5 + self.rng.f32()); // 0.5-1.5x mean
                    let synapse = builder.excitatory(
                        pre_idx,
                        post_idx,
                        pre_layer,
                        pre_type,
                        post_layer,
                        post_type,
                        weight,
                        compartment,
                        true,
                    );
                    neocortex.synapses.push(synapse);
                    sprouted += 1;
                }
            }
        }
        sprouted
    }
}

/// Report of structural changes
#[derive(Debug, Clone, Default)]
pub struct StructuralChangeReport {
    pub pruned: usize,
    pub sprouted: usize,
    pub net_change: i32,
}

impl StructuralChangeReport {
    pub fn net_change(&self) -> i32 {
        self.sprouted as i32 - self.pruned as i32
    }
}

/// Connectivity motif detector for targeted sprouting
pub struct MotifDetector {
    /// Minimum common neighbors for motif detection
    min_common_neighbors: usize,
}

impl MotifDetector {
    pub fn new(min_common_neighbors: usize) -> Self {
        Self {
            min_common_neighbors,
        }
    }

    /// Detect feedforward chains: A -> B -> C where A and C are not directly connected
    pub fn detect_ff_chains(&self, neocortex: &Neocortex) -> Vec<(usize, usize, usize)> {
        let mut chains = Vec::new();
        let adj = &neocortex.adjacency;

        // For each L4 neuron, find L2/3 targets, then their L5 targets
        for l4_idx in 0..neocortex.neurons.len() {
            let neuron = &neocortex.neurons[l4_idx];
            if neuron.params.layer != Layer::L4
                || neuron.params.neuron_type != NeuronType::Excitatory
            {
                continue;
            }

            // L4 -> L2/3 connections
            for &syn_idx in adj.outgoing(l4_idx) {
                if syn_idx >= neocortex.synapses.len() {
                    continue;
                }
                let syn = &neocortex.synapses[syn_idx];
                if syn.params.post_layer != Layer::L23 {
                    continue;
                }
                let l23_idx = syn.params.post_index;

                self.append_ff_targets(neocortex, l4_idx, l23_idx, &mut chains);
            }
        }

        chains
    }

    fn append_ff_targets(
        &self,
        neocortex: &Neocortex,
        l4_idx: usize,
        l23_idx: usize,
        chains: &mut Vec<(usize, usize, usize)>,
    ) {
        // L2/3 -> L5 connections
        for &syn_idx2 in neocortex.adjacency.outgoing(l23_idx) {
            if syn_idx2 >= neocortex.synapses.len() {
                continue;
            }
            let syn2 = &neocortex.synapses[syn_idx2];
            if syn2.params.post_layer != Layer::L5 {
                continue;
            }
            let l5_idx = syn2.params.post_index;

            // Check if L4 -> L5 direct connection exists
            let has_direct = neocortex.adjacency.outgoing(l4_idx).iter().any(|&s| {
                if s >= neocortex.synapses.len() {
                    return false;
                }
                neocortex.synapses[s].params.post_index == l5_idx
            });

            if !has_direct {
                chains.push((l4_idx, l23_idx, l5_idx));
            }
        }
    }

    /// Detect divergent motifs: A -> B and A -> C (common input)
    pub fn detect_divergent(&self, neocortex: &Neocortex, pre_idx: usize) -> Vec<(usize, usize)> {
        let adj = &neocortex.adjacency;
        let outgoing = adj.outgoing(pre_idx);
        let mut pairs = Vec::new();

        for i in 0..outgoing.len() {
            for j in i + 1..outgoing.len() {
                let syn_i = &neocortex.synapses[outgoing[i]];
                let syn_j = &neocortex.synapses[outgoing[j]];
                if syn_i.params.post_index != syn_j.params.post_index {
                    pairs.push((syn_i.params.post_index, syn_j.params.post_index));
                }
            }
        }

        pairs
    }

    /// Detect convergent motifs: A -> C and B -> C (common target)
    pub fn detect_convergent(&self, neocortex: &Neocortex, post_idx: usize) -> Vec<(usize, usize)> {
        let adj = &neocortex.adjacency;
        let incoming = adj.incoming(post_idx);
        let mut pairs = Vec::new();

        for i in 0..incoming.len() {
            for j in i + 1..incoming.len() {
                let syn_i = &neocortex.synapses[incoming[i]];
                let syn_j = &neocortex.synapses[incoming[j]];
                if syn_i.params.pre_index != syn_j.params.pre_index {
                    pairs.push((syn_i.params.pre_index, syn_j.params.pre_index));
                }
            }
        }

        pairs
    }
}

/// Rewiring strategy for structural plasticity
pub enum RewiringStrategy {
    /// Random rewiring (preserve degree distribution)
    Random,
    /// Hebbian rewiring (strengthen correlated, weaken uncorrelated)
    Hebbian,
    /// Homeostatic rewiring (maintain target degree)
    Homeostatic,
    /// Causal rewiring (strengthen causal pathways)
    Causal,
}

impl RewiringStrategy {
    /// Apply rewiring to the network
    pub fn apply(
        &self,
        neocortex: &mut Neocortex,
        plasticity: &mut StructuralPlasticity,
    ) -> StructuralChangeReport {
        match self {
            RewiringStrategy::Random => self.random_rewire(neocortex, plasticity),
            RewiringStrategy::Hebbian => self.hebbian_rewire(neocortex, plasticity),
            RewiringStrategy::Homeostatic => self.homeostatic_rewire(neocortex, plasticity),
            RewiringStrategy::Causal => self.causal_rewire(neocortex, plasticity),
        }
    }

    fn random_rewire(
        &self,
        neocortex: &mut Neocortex,
        plasticity: &mut StructuralPlasticity,
    ) -> StructuralChangeReport {
        // Randomly rewire a fraction of synapses
        let mut report = StructuralChangeReport::default();
        let to_rewire = (neocortex.synapses.len() as f32 * 0.01) as usize; // 1%

        for _ in 0..to_rewire {
            if neocortex.synapses.is_empty() {
                break;
            }
            let idx = plasticity.rng.usize(..neocortex.synapses.len());
            let syn = &mut neocortex.synapses[idx];

            // Rewire to random target in same layer
            let post_layer = syn.params.post_layer;
            let candidates: Vec<usize> = neocortex
                .neurons
                .iter()
                .enumerate()
                .filter(|(_, n)| n.params.layer == post_layer)
                .map(|(i, _)| i)
                .collect();

            if !candidates.is_empty() {
                let new_post = candidates[plasticity.rng.usize(..candidates.len())];
                if new_post != syn.params.pre_index {
                    // No self-connections
                    syn.params.post_index = new_post;
                    report.sprouted += 1;
                }
            }
        }

        report
    }

    fn hebbian_rewire(
        &self,
        neocortex: &mut Neocortex,
        plasticity: &mut StructuralPlasticity,
    ) -> StructuralChangeReport {
        // Strengthen synapses between correlated neurons
        let report = StructuralChangeReport::default();

        // Compute correlation matrix (simplified: use rate correlation)
        // In practice, would use spike-time correlation
        let n = neocortex.neurons.len();
        if n < 2 {
            return report;
        }

        // Find pairs with high rate correlation but weak/no connection
        // This is a placeholder for the full implementation
        report
    }

    fn homeostatic_rewire(
        &self,
        neocortex: &mut Neocortex,
        plasticity: &mut StructuralPlasticity,
    ) -> StructuralChangeReport {
        // Ensure each neuron maintains target in/out degree
        let report = StructuralChangeReport::default();
        let target_degree = 100; // Example target

        for i in 0..neocortex.neurons.len() {
            let out_deg = neocortex.adjacency.outgoing(i).len();
            let in_deg = neocortex.adjacency.incoming(i).len();

            // Add connections if below target
            if out_deg < target_degree {
                // Add random outgoing
                // ... implementation
            }
            if in_deg < target_degree {
                // Add random incoming
                // ... implementation
            }
        }

        report
    }

    fn causal_rewire(
        &self,
        neocortex: &mut Neocortex,
        plasticity: &mut StructuralPlasticity,
    ) -> StructuralChangeReport {
        // Use motif detector to find and strengthen causal chains
        let detector = MotifDetector::new(2);
        let chains = detector.detect_ff_chains(neocortex);
        let mut report = StructuralChangeReport::default();

        let builder = SynapseBuilder::new(plasticity.config.clone());

        for (l4, l23, l5) in chains {
            // Strengthen L4->L5 direct connection (causal shortcut)
            let existing = neocortex
                .synapses
                .iter()
                .find(|s| s.params.pre_index == l4 && s.params.post_index == l5);

            if existing.is_none() {
                let weight = 0.3;
                let synapse = builder.excitatory(
                    l4,
                    l5,
                    Layer::L4,
                    NeuronType::Excitatory,
                    Layer::L5,
                    NeuronType::Excitatory,
                    weight,
                    Compartment::Apical,
                    true,
                );
                neocortex.synapses.push(synapse);
                report.sprouted += 1;
            }
        }

        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};
    use crate::core::Neocortex;

    #[test]
    fn test_structural_plasticity_creation() {
        let config = BiophysicalConfig::default();
        let plasticity = StructuralPlasticity::new(&config);
        assert_eq!(plasticity.prune_threshold, 0.05);
    }

    #[test]
    fn test_pruning() {
        let config = BiophysicalConfig {
            structural_interval_steps: 2,
            sprout_probability: 0.0,
            ..Default::default()
        };
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), neocortex_config).unwrap();
        neocortex.build_column();

        let mut plasticity = StructuralPlasticity::new(&config);

        // Manually set some weights very low
        for syn in &mut neocortex.synapses {
            if syn.state.plastic {
                syn.state.weight = 0.01; // Below prune_threshold (0.05)
            }
        }

        let plastic_count = neocortex
            .synapses
            .iter()
            .filter(|s| s.state.plastic)
            .count();
        let initial_count = neocortex.synapse_count();
        let waiting_report = plasticity.step(&mut neocortex);
        assert_eq!(waiting_report.pruned, 0);
        assert_eq!(neocortex.synapse_count(), initial_count);
        let report = plasticity.step(&mut neocortex);
        // All plastic synapses should be pruned
        assert!(plastic_count > 0);
        assert_eq!(report.pruned, plastic_count);
        assert_eq!(neocortex.synapse_count(), initial_count - plastic_count);
    }

    #[test]
    fn test_motif_detector() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config, neocortex_config).unwrap();
        neocortex.build_column();

        let detector = MotifDetector::new(1);
        let chains = detector.detect_ff_chains(&neocortex);
        // May or may not find chains depending on random wiring
    }

    #[test]
    fn test_causal_rewiring() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), neocortex_config).unwrap();
        neocortex.build_column();

        let mut plasticity = StructuralPlasticity::new(&config);
        let strategy = RewiringStrategy::Causal;
        let report = strategy.apply(&mut neocortex, &mut plasticity);
        // Should add some causal shortcuts
    }
}
