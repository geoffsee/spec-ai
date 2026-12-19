//! Neocortex Spiking Neural Network Runtime
//!
//! A biologically-constrained cortical column simulation with two-compartment
//! pyramidal neurons, three-factor plasticity, glial homeostasis, and structural
//! remodeling — running in pure Rust.
//!
//! This crate is self-contained: it depends on no agent runtime, no model
//! provider, and no database. The agent-facing adapters live in
//! `spec-ai-core` and build on the types exported here.

pub mod adjacency;
pub mod astrocyte;
pub mod column;
pub mod config;
pub mod core;
pub mod coupling;
pub mod decoder;
pub mod discrete_memory;
pub mod effects;
pub mod embeddings;
pub mod encoding;
pub mod experiments;
pub mod gap_junction;
pub mod graph_salience;
pub mod kernel;
pub mod neuron;
pub mod observer;
pub mod output;
pub mod persistence;
pub mod plasticity;
pub mod route_head;
pub mod structural;
pub mod synapse;
pub mod telemetry;
pub mod unified;
pub mod unified_config;
pub mod views;

/// Main Neocortex simulation state (legacy - use `UnifiedCortex` for new code)
pub use core::Neocortex;

/// Configuration for the neocortex engine
pub use config::{
    BiophysicalConfig, CouplingConfig, DiscreteMemoryConfig, Layer, NeocortexConfig, NeuronId,
    NeuronType,
};

/// Unified cortical architecture configuration
pub use unified_config::{
    CorticalConfiguration, DecoderConfig, ExperimentMetadata, MechanismSwitches, TimingConfig,
    UnifiedCorticalConfig,
};

pub use embeddings::EmbeddingProvider;
pub use encoding::{SparseProjection, feature_hash_text};
pub use experiments::{ExperimentConfig, ExperimentResult, ExperimentRunner, ExperimentSuite};
pub use graph_salience::{
    CALIBRATED_TEST_MISMATCH_WEIGHT, CALIBRATED_WEIGHTS_FULL, CALIBRATED_WEIGHTS_NO_TEST_PENALTY,
    DEFAULT_TEST_MISMATCH_WEIGHT, GraphSalienceHead, GraphSalienceSnapshot, SALIENCE_CLASSES,
    SALIENCE_DIM,
};
pub use observer::{CortexObserver, CortexSignals, ObserverConfig};
pub use output::CortexStepOutput;
pub use route_head::{
    ROUTE_CLASSES, ROUTE_DIM, ROUTE_EMBED_DIM, ROUTE_META_DIM, RouteHeadConfig, RouteHeadKind,
    RouteHeadSnapshot, TinymindRouteHead,
};
/// Unified cortical architecture (four configurations)
pub use unified::{UnifiedCortex, UnifiedTelemetrySample};
