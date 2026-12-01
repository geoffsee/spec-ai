//! Neocortex configuration types.
//!
//! The authoritative definitions live in the `spec-ai-neocortex` crate. This
//! module re-exports them so that `spec_ai_core::neocortex::config::*`
//! keeps resolving to the same types it always did.

pub use spec_ai_neocortex::config::{
    BiophysicalConfig, CouplingConfig, DiscreteMemoryConfig, Layer, NeocortexConfig, NeuronId,
    NeuronType,
};
pub use spec_ai_neocortex::unified_config::{
    CorticalConfiguration, DecoderConfig, ExperimentMetadata, MechanismSwitches, TimingConfig,
    UnifiedCorticalConfig,
};
