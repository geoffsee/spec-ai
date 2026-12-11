//! Unified cortical configuration types.
//!
//! The authoritative definitions live in the `spec-ai-neocortex` crate; this
//! module re-exports them so existing configuration paths keep working.

pub use spec_ai_neocortex::unified_config::{
    CorticalConfiguration, DecoderConfig, ExperimentMetadata, MechanismSwitches, TimingConfig,
    UnifiedCorticalConfig,
};
