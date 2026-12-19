//! Neocortex integration for the spec-ai agent runtime.
//!
//! The simulation runtime itself lives in the `spec-ai-neocortex` crate. This
//! module re-exports it for existing call sites and hosts the agent-facing
//! adapters that bind the cortex to the agent engine, tool registry, and
//! conversation persistence.

pub mod agent_adapter;
pub mod config;
pub mod unified_agent;

pub use spec_ai_neocortex::core::Neocortex;
pub use spec_ai_neocortex::experiments::{
    ExperimentConfig, ExperimentResult, ExperimentRunner, ExperimentSuite,
};
pub use spec_ai_neocortex::graph_salience::{
    CALIBRATED_TEST_MISMATCH_WEIGHT, CALIBRATED_WEIGHTS_FULL, CALIBRATED_WEIGHTS_NO_TEST_PENALTY,
    DEFAULT_TEST_MISMATCH_WEIGHT, GraphSalienceHead, GraphSalienceSnapshot, SALIENCE_CLASSES,
    SALIENCE_DIM,
};
pub use spec_ai_neocortex::observer::{CortexObserver, CortexSignals, ObserverConfig};
pub use spec_ai_neocortex::route_head::{
    RouteHeadConfig, RouteHeadKind, RouteHeadSnapshot, TinymindRouteHead,
};
pub use spec_ai_neocortex::unified::{UnifiedCortex, UnifiedTelemetrySample};
pub use spec_ai_neocortex::{
    BiophysicalConfig, CorticalConfiguration, CouplingConfig, DecoderConfig, DiscreteMemoryConfig,
    EmbeddingProvider, ExperimentMetadata, Layer, MechanismSwitches, NeocortexConfig, NeuronId,
    NeuronType, TimingConfig, UnifiedCorticalConfig,
};
pub use spec_ai_neocortex::{
    adjacency, astrocyte, column, core, coupling, decoder, discrete_memory, experiments,
    gap_junction, graph_salience, kernel, neuron, persistence, plasticity, route_head, structural,
    synapse, telemetry, unified, views,
};

pub use agent_adapter::NeocortexAgent;
pub use unified_agent::{UnifiedCortexAgent, UnifiedCortexAgentConfig, UnifiedCortexAgentEngine};

use crate::agent::output::AgentOutput;
use crate::embeddings::EmbeddingsClient;
use anyhow::Result;

/// Run a single interaction step with the neocortex engine (legacy)
pub async fn run_step(
    neocortex: &mut Neocortex,
    input: &str,
    embeddings_client: Option<&EmbeddingsClient>,
) -> Result<AgentOutput> {
    NeocortexAgent::run_step_static(neocortex, input, embeddings_client).await
}
