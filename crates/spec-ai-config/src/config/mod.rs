pub mod a2a;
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
pub use a2a::{A2aConfig, A2aPushConfig, A2aRemoteConfig, A2aServerConfig};
pub use agent::AgentProfile;
pub use agent_config::{
    AppConfig, ApprovalConfig, ApprovalMode, AudioConfig, AuthConfig, DatabaseConfig, Effort,
    EmbeddingsConfig, GoalsConfig, LoggingConfig, McpConfig, McpServerConfig, MeshConfig,
    ModelConfig, Osc52Mode, PluginConfig, SafetyConfig, SkillsConfig, SyncConfig, SyncNamespace,
    TtsConfig, UiConfig,
};
pub use registry::AgentRegistry;
pub use telemetry::{
    OTEL_RELAY_SIDECAR, SidecarConfig, TelemetryConfig, TelemetrySettings, find_config_file,
};
