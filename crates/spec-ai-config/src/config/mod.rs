pub mod agent;
pub mod agent_config;
pub mod cache;
pub mod registry;
pub mod telemetry;
pub mod unified_config;

// Re-export common types for convenience
pub use crate::neocortex::{
    BiophysicalConfig, CorticalConfiguration, CouplingConfig, DecoderConfig, DiscreteMemoryConfig,
    ExperimentMetadata, MechanismSwitches, NeocortexConfig, TimingConfig, UnifiedCorticalConfig,
};
pub use agent::AgentProfile;
pub use agent_config::{
    AppConfig, ApprovalConfig, ApprovalMode, AudioConfig, AuthConfig, DatabaseConfig,
    LoggingConfig, McpConfig, McpServerConfig, MeshConfig, ModelConfig, PluginConfig, SafetyConfig,
    SkillsConfig, SyncConfig, SyncNamespace, TtsConfig, UiConfig,
};
pub use registry::AgentRegistry;
pub use telemetry::{
    OTEL_RELAY_SIDECAR, SidecarConfig, TelemetryConfig, TelemetrySettings, find_config_file,
};
