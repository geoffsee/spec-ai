pub mod a2a;
pub mod agent;
pub mod atif;
pub mod bootstrap_self;
pub mod cli;
pub mod clipboard;
#[cfg(feature = "cloud")]
pub mod cloud;
pub mod embeddings;
pub mod export;
pub mod files;
pub mod goals;
pub mod instructions;
pub mod jobs;
#[cfg(feature = "api")]
pub mod mesh;
pub mod neocortex;
pub mod ocr;
pub mod spec;
pub mod speech;
#[cfg(feature = "api")]
pub mod sync;
pub mod test_utils;
pub mod tools;

/// Reserved namespace for graphs that participate in distributed sync.
pub const SYNC_GRAPH_NAMESPACE: &str = "graph-sync";

pub use crate::neocortex::agent_adapter::{NeocortexAgentBuilder, NeocortexAgentConfig};
pub use crate::neocortex::{Neocortex, NeocortexAgent};
pub use spec_ai_config::neocortex::{
    BiophysicalConfig, Layer, NeocortexConfig, NeuronId, NeuronType,
};
pub use spec_ai_config::{config, persistence, types};
pub use spec_ai_policy::{plugin, policy};
