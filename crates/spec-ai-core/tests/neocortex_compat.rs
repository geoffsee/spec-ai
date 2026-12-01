//! Verifies the historical neocortex import paths still resolve after the
//! simulation runtime moved into the standalone `spec-ai-neocortex` crate.

use spec_ai_config::config::unified_config::UnifiedCorticalConfig as CfgUnifiedCorticalConfig;
use spec_ai_config::neocortex::config::BiophysicalConfig as CfgBiophysicalConfig;
use spec_ai_config::neocortex::{
    BiophysicalConfig, CorticalConfiguration, CouplingConfig, DiscreteMemoryConfig, Layer,
    MechanismSwitches, NeocortexConfig, NeuronId, NeuronType, TimingConfig, UnifiedCorticalConfig,
};
use spec_ai_core::neocortex::UnifiedTelemetrySample;
use spec_ai_core::neocortex::config::UnifiedCorticalConfig as CoreUnifiedCorticalConfig;
use spec_ai_core::neocortex::core::Neocortex;
use spec_ai_core::neocortex::experiments::{ExperimentConfig, ExperimentRunner, ExperimentSuite};
use spec_ai_core::neocortex::unified::UnifiedCortex;
use spec_ai_core::neocortex::{
    EmbeddingProvider, ExperimentMetadata, MechanismSwitches as CoreMechanismSwitches,
};
use spec_ai_neocortex::CortexStepOutput;

#[test]
fn nested_config_module_paths_resolve() {
    // spec_ai_config::neocortex::config and spec_ai_config::config::unified_config
    // must remain valid module paths.
    let _ = CfgBiophysicalConfig::default();
    let cfg = CfgUnifiedCorticalConfig::default();
    assert_eq!(cfg.configuration, CorticalConfiguration::Multiscale);
}

#[test]
fn legacy_config_paths_resolve_to_the_same_types() {
    // spec_ai_config::neocortex and spec_ai_core::neocortex must expose the
    // very same authoritative definitions, not competing copies.
    let config: UnifiedCorticalConfig = UnifiedCorticalConfig::default();
    let core_config: CoreUnifiedCorticalConfig = config.clone();
    assert_eq!(config.configuration, core_config.configuration);

    let switches: MechanismSwitches = MechanismSwitches::default();
    let core_switches: CoreMechanismSwitches = switches.clone();
    assert_eq!(
        switches.discrete_sdr_encoder,
        core_switches.discrete_sdr_encoder
    );

    assert_eq!(
        UnifiedCorticalConfig::default().configuration,
        CorticalConfiguration::Multiscale
    );
}

#[test]
fn legacy_type_constructors_remain_usable() {
    let _ = BiophysicalConfig::default();
    let _ = CouplingConfig::default();
    let _ = DiscreteMemoryConfig::default();
    let _ = NeocortexConfig::default();
    let _ = TimingConfig::default();
    let _ = ExperimentMetadata::default();
    let _ = NeuronId::new(0, Layer::L4, NeuronType::Excitatory);
}

#[test]
fn simulation_entry_points_remain_constructible() {
    let cortex = UnifiedCortex::new(UnifiedCorticalConfig::default()).expect("cortex");
    assert_eq!(
        cortex.config().configuration,
        CorticalConfiguration::Multiscale
    );
    assert_eq!(cortex.sim_step(), 0);

    let config = ExperimentConfig {
        name: "compat".to_string(),
        ..Default::default()
    };
    let runner = ExperimentRunner::new(config).expect("runner");
    let suite = ExperimentSuite::configuration_comparison(
        vec!["a".to_string()],
        1,
        "/tmp/spec-ai-compat".to_string(),
        42,
    );
    assert!(!suite.is_empty());
    drop(runner);
}

#[test]
fn step_output_type_is_exported_from_the_new_crate() {
    let output = CortexStepOutput {
        response: "ok".to_string(),
        run_id: "run-1".to_string(),
        finish_reason: Some("done".to_string()),
    };
    assert_eq!(output.response, "ok");
}

#[test]
fn embedding_provider_trait_is_object_safe() {
    fn assert_object_safe(_: &dyn EmbeddingProvider) {}
    let _ = assert_object_safe;
}
