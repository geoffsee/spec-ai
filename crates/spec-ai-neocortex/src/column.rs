//! Cortical Column Factory - Hylomorphic Construction
//!
//! Implements the `createCorticalColumn` hylomorphism from neocortex.ts:
//! unfold (coalgebra) → fold (algebra) with motif-based probabilistic wiring.

use crate::config::{BiophysicalConfig, Layer, NeuronId, NeuronType};
use crate::core::Neocortex;
use crate::gap_junction::GapJunctionBuilder;
use crate::synapse::{Compartment, Synapse, SynapseBuilder, SynapseType};
use fastrand::Rng;
use serde::{Deserialize, Serialize};

/// Layer specification for column topology
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LayerSpec {
    pub layer: Layer,
    pub excitatory: usize,
    pub inhibitory: usize,
}

/// Connection motif specification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionMotif {
    /// Source layer
    pub pre_layer: Layer,
    /// Source neuron type
    pub pre_type: NeuronType,
    /// Target layer
    pub post_layer: Layer,
    /// Target neuron type
    pub post_type: NeuronType,
    /// Connection probability (0-1)
    pub probability: f32,
    /// Mean weight
    pub weight_mean: f32,
    /// Weight standard deviation
    pub weight_std: f32,
    /// Target compartment
    pub target_compartment: Compartment,
    /// Synapse type
    pub synapse_type: SynapseType,
    /// Plasticity enabled
    pub plastic: bool,
}

/// Cortical column builder using hylomorphic construction
pub struct CorticalColumnBuilder {
    config: BiophysicalConfig,
    rng: Rng,
    motifs: Vec<ConnectionMotif>,
}

impl CorticalColumnBuilder {
    /// Create a new column builder with default motifs
    pub fn new(config: BiophysicalConfig) -> Self {
        let rng = Rng::with_seed(config.seed);
        let motifs = Self::default_motifs(&config);
        Self {
            config,
            rng,
            motifs,
        }
    }

    /// Create with custom seed
    pub fn with_seed(config: BiophysicalConfig, seed: u64) -> Self {
        let mut builder = Self::new(config);
        builder.rng = Rng::with_seed(seed);
        builder
    }

    /// Default laminar connectivity motifs (based on neocortical microcircuit data)
    fn default_motifs(config: &BiophysicalConfig) -> Vec<ConnectionMotif> {
        vec![
            // L4 -> L2/3 (feedforward excitation)
            ConnectionMotif {
                pre_layer: Layer::L4,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L23,
                post_type: NeuronType::Excitatory,
                probability: 0.3,
                weight_mean: 0.8,
                weight_std: 0.2,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L4,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L23,
                post_type: NeuronType::Inhibitory,
                probability: 0.4,
                weight_mean: 1.0,
                weight_std: 0.3,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            // L2/3 -> L5 (feedforward excitation)
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L5,
                post_type: NeuronType::Excitatory,
                probability: 0.2,
                weight_mean: 0.6,
                weight_std: 0.2,
                target_compartment: Compartment::Apical, // Apical tuft integration
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L5,
                post_type: NeuronType::Excitatory,
                probability: config.p_l23_l5_soma,
                weight_mean: config.w_l23_l5_soma,
                weight_std: config.w_l23_l5_soma * 0.25,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L5,
                post_type: NeuronType::Inhibitory,
                probability: 0.3,
                weight_mean: 0.8,
                weight_std: 0.2,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            // L5 -> L2/3 (feedback via apical)
            ConnectionMotif {
                pre_layer: Layer::L5,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L23,
                post_type: NeuronType::Excitatory,
                probability: 0.15,
                weight_mean: 0.4,
                weight_std: 0.1,
                target_compartment: Compartment::Apical,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            // L2/3 recurrent excitation
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L23,
                post_type: NeuronType::Excitatory,
                probability: 0.1,
                weight_mean: 0.3,
                weight_std: 0.1,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            // L5 recurrent excitation
            ConnectionMotif {
                pre_layer: Layer::L5,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L5,
                post_type: NeuronType::Excitatory,
                probability: 0.1,
                weight_mean: 0.3,
                weight_std: 0.1,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            // L4 recurrent (limited)
            ConnectionMotif {
                pre_layer: Layer::L4,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L4,
                post_type: NeuronType::Excitatory,
                probability: 0.05,
                weight_mean: 0.2,
                weight_std: 0.05,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            // Inhibitory -> Excitatory (per layer)
            ConnectionMotif {
                pre_layer: Layer::L4,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L4,
                post_type: NeuronType::Excitatory,
                probability: 0.5,
                weight_mean: 1.5,
                weight_std: 0.3,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L23,
                post_type: NeuronType::Excitatory,
                probability: 0.5,
                weight_mean: 1.5,
                weight_std: 0.3,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L5,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L5,
                post_type: NeuronType::Excitatory,
                probability: 0.5,
                weight_mean: 1.5,
                weight_std: 0.3,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: true,
            },
            // Cross-layer inhibition
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L4,
                post_type: NeuronType::Excitatory,
                probability: 0.2,
                weight_mean: 1.0,
                weight_std: 0.2,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L5,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L23,
                post_type: NeuronType::Excitatory,
                probability: 0.2,
                weight_mean: 1.0,
                weight_std: 0.2,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: true,
            },
            // Excitatory -> Inhibitory (disinhibition circuits)
            ConnectionMotif {
                pre_layer: Layer::L4,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L4,
                post_type: NeuronType::Inhibitory,
                probability: 0.4,
                weight_mean: 1.0,
                weight_std: 0.3,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L23,
                post_type: NeuronType::Inhibitory,
                probability: 0.4,
                weight_mean: 1.0,
                weight_std: 0.3,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            ConnectionMotif {
                pre_layer: Layer::L5,
                pre_type: NeuronType::Excitatory,
                post_layer: Layer::L5,
                post_type: NeuronType::Inhibitory,
                probability: 0.4,
                weight_mean: 1.0,
                weight_std: 0.3,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Excitatory,
                plastic: true,
            },
            // Inhibitory -> Inhibitory
            ConnectionMotif {
                pre_layer: Layer::L4,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L4,
                post_type: NeuronType::Inhibitory,
                probability: 0.3,
                weight_mean: 0.8,
                weight_std: 0.2,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: false,
            },
            ConnectionMotif {
                pre_layer: Layer::L23,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L23,
                post_type: NeuronType::Inhibitory,
                probability: 0.3,
                weight_mean: 0.8,
                weight_std: 0.2,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: false,
            },
            ConnectionMotif {
                pre_layer: Layer::L5,
                pre_type: NeuronType::Inhibitory,
                post_layer: Layer::L5,
                post_type: NeuronType::Inhibitory,
                probability: 0.3,
                weight_mean: 0.8,
                weight_std: 0.2,
                target_compartment: Compartment::Soma,
                synapse_type: SynapseType::Inhibitory,
                plastic: false,
            },
        ]
    }

    /// Add a custom connection motif
    pub fn add_motif(&mut self, motif: ConnectionMotif) {
        self.motifs.push(motif);
    }

    /// Build the column into a Neocortex instance
    pub fn build(&mut self, neocortex: &mut Neocortex) {
        let synapse_builder = SynapseBuilder::new(self.config.clone());
        let gj_builder = GapJunctionBuilder::new(self.config.g_gap_ns);

        // Build synapses for each motif
        let motifs = self.motifs.clone();
        for motif in &motifs {
            self.build_motif(neocortex, &synapse_builder, motif);
        }

        // Build gap junctions between inhibitory neurons (within layer)
        self.build_gap_junctions(neocortex, &gj_builder);
    }

    /// Build synapses for a single motif
    fn build_motif(
        &mut self,
        neocortex: &mut Neocortex,
        builder: &SynapseBuilder,
        motif: &ConnectionMotif,
    ) {
        // Get pre-synaptic neuron indices
        let pre_indices: Vec<usize> = neocortex
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.params.layer == motif.pre_layer && n.params.neuron_type == motif.pre_type
            })
            .map(|(i, _)| i)
            .collect();

        // Get post-synaptic neuron indices
        let post_indices: Vec<usize> = neocortex
            .neurons
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.params.layer == motif.post_layer && n.params.neuron_type == motif.post_type
            })
            .map(|(i, _)| i)
            .collect();

        if pre_indices.is_empty() || post_indices.is_empty() {
            return;
        }

        // Probabilistic connection
        for &pre_idx in &pre_indices {
            for &post_idx in &post_indices {
                // Skip self-connections
                if pre_idx == post_idx {
                    continue;
                }

                // Connection probability
                if self.rng.f32() < motif.probability {
                    // Sample weight from log-normal (or normal for simplicity)
                    let weight = (motif.weight_mean + self.rng.f32() * motif.weight_std * 2.0
                        - motif.weight_std)
                        .max(self.config.w_min)
                        .min(self.config.w_max);

                    let synapse = match motif.synapse_type {
                        SynapseType::Excitatory => builder.excitatory(
                            pre_idx,
                            post_idx,
                            motif.pre_layer,
                            motif.pre_type,
                            motif.post_layer,
                            motif.post_type,
                            weight,
                            motif.target_compartment,
                            motif.plastic,
                        ),
                        SynapseType::Inhibitory => builder.inhibitory(
                            pre_idx,
                            post_idx,
                            motif.pre_layer,
                            motif.pre_type,
                            motif.post_layer,
                            motif.post_type,
                            weight,
                            motif.target_compartment,
                            motif.plastic,
                        ),
                    };

                    neocortex.synapses.push(synapse);
                }
            }
        }
    }

    /// Build gap junctions between inhibitory neurons within each layer
    fn build_gap_junctions(&mut self, neocortex: &mut Neocortex, builder: &GapJunctionBuilder) {
        for layer in [Layer::L4, Layer::L23, Layer::L5] {
            let inh_indices: Vec<usize> = neocortex
                .neurons
                .iter()
                .enumerate()
                .filter(|(_, n)| {
                    n.params.layer == layer && n.params.neuron_type == NeuronType::Inhibitory
                })
                .map(|(i, _)| i)
                .collect();

            self.build_layer_gap_junctions(neocortex, builder, &inh_indices);
        }
    }

    fn build_layer_gap_junctions(
        &mut self,
        neocortex: &mut Neocortex,
        builder: &GapJunctionBuilder,
        inh_indices: &[usize],
    ) {
        // All-to-all gap junctions between inhibitory neurons (with probability)
        for i in 0..inh_indices.len() {
            for j in i + 1..inh_indices.len() {
                if self.rng.f32() < 0.3 {
                    // 30% connection probability
                    let gj = builder.inhibitory_inhibitory(inh_indices[i], inh_indices[j]);
                    neocortex.gap_junctions.push(gj);

                    // Add bidirectional
                    let gj = builder.inhibitory_inhibitory(inh_indices[j], inh_indices[i]);
                    neocortex.gap_junctions.push(gj);
                }
            }
        }
    }

    /// Get the motifs for inspection
    pub fn motifs(&self) -> &[ConnectionMotif] {
        &self.motifs
    }
}

/// High-level column specification for serialization
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnSpec {
    pub layers: Vec<LayerSpec>,
    pub motifs: Vec<ConnectionMotif>,
    pub gap_junction_prob: f32,
    pub gap_junction_g_ns: f32,
}

impl ColumnSpec {
    /// Create from BiophysicalConfig
    pub fn from_config(config: &BiophysicalConfig) -> Self {
        let layers = vec![
            LayerSpec {
                layer: Layer::L4,
                excitatory: config.l4_excitatory,
                inhibitory: config.l4_inhibitory,
            },
            LayerSpec {
                layer: Layer::L23,
                excitatory: config.l23_excitatory,
                inhibitory: config.l23_inhibitory,
            },
            LayerSpec {
                layer: Layer::L5,
                excitatory: config.l5_excitatory,
                inhibitory: config.l5_inhibitory,
            },
        ];

        let builder = CorticalColumnBuilder::new(config.clone());
        let motifs = builder.motifs().to_vec();

        Self {
            layers,
            motifs,
            gap_junction_prob: 0.3,
            gap_junction_g_ns: config.g_gap_ns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};

    #[test]
    fn test_builder_creation() {
        let config = BiophysicalConfig::default();
        let builder = CorticalColumnBuilder::new(config);
        assert!(!builder.motifs.is_empty());
    }

    #[test]
    fn test_column_build() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config, neocortex_config).unwrap();

        let mut builder = CorticalColumnBuilder::new(neocortex.config.clone());
        builder.build(&mut neocortex);

        // Should have created synapses
        assert!(neocortex.synapse_count() > 0);
        // Should have created gap junctions
        assert!(!neocortex.gap_junctions.is_empty());
    }

    #[test]
    fn test_motif_counts() {
        let config = BiophysicalConfig::default();
        let builder = CorticalColumnBuilder::new(config);

        // Check key motifs exist
        let ff_l4_l23 = builder.motifs.iter().find(|m| {
            m.pre_layer == Layer::L4
                && m.post_layer == Layer::L23
                && m.pre_type == NeuronType::Excitatory
                && m.post_type == NeuronType::Excitatory
        });
        assert!(ff_l4_l23.is_some());
        assert!(ff_l4_l23.unwrap().probability > 0.0);

        let fb_l5_l23 = builder.motifs.iter().find(|m| {
            m.pre_layer == Layer::L5
                && m.post_layer == Layer::L23
                && m.pre_type == NeuronType::Excitatory
                && m.post_type == NeuronType::Excitatory
        });
        assert!(fb_l5_l23.is_some());
        assert_eq!(fb_l5_l23.unwrap().target_compartment, Compartment::Apical);
    }

    #[test]
    fn test_deterministic_wiring() {
        let config = BiophysicalConfig {
            seed: 42,
            ..Default::default()
        };
        let neocortex_config = NeocortexConfig::default();

        let mut nc1 = Neocortex::new(config.clone(), neocortex_config.clone()).unwrap();
        let mut builder1 = CorticalColumnBuilder::new(config.clone());
        builder1.build(&mut nc1);

        let mut nc2 = Neocortex::new(config, neocortex_config).unwrap();
        let mut builder2 = CorticalColumnBuilder::new(nc2.config.clone());
        builder2.build(&mut nc2);

        // Same seed should produce identical connectivity
        assert_eq!(nc1.synapse_count(), nc2.synapse_count());
        assert_eq!(nc1.gap_junctions.len(), nc2.gap_junctions.len());
    }
}
