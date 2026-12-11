//! Neocortex SNN Configuration
//!
//! Configuration types for the neocortical spiking neural network engine.
//! The authoritative definitions live in the `spec-ai-neocortex` crate; this
//! module re-exports them so existing configuration paths keep working.

pub use spec_ai_neocortex::config;
pub use spec_ai_neocortex::config::{
    BiophysicalConfig, CouplingConfig, DiscreteMemoryConfig, Layer, NeocortexConfig, NeuronId,
    NeuronType,
};
pub use spec_ai_neocortex::unified_config::{
    CorticalConfiguration, DecoderConfig, ExperimentMetadata, MechanismSwitches, TimingConfig,
    UnifiedCorticalConfig,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_flattened_config_remains_toml_compatible() {
        let config: NeocortexConfig =
            toml::from_str("num_classes = 5\ntelemetry_interval = 7\n").unwrap();
        assert_eq!(config.biophysical.num_classes, 5);
        assert_eq!(config.telemetry_interval, 7);
        assert_eq!(config.biophysical.telemetry_interval, 7);
        let mut config = config;
        config.biophysical.telemetry_interval = 11;
        let serialized = toml::to_string(&config).unwrap();
        let restored: NeocortexConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(restored.biophysical.num_classes, 5);
        assert_eq!(restored.telemetry_interval, 7);
        assert_eq!(restored.biophysical.telemetry_interval, 11);
    }
}
