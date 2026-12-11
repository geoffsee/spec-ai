/// Result of a single cortex interaction step.
///
/// This is the cortex-native counterpart of the agent runtime's output type.
/// The agent adapter converts it into the richer agent output, keeping the
/// simulation runtime independent of the agent runtime.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CortexStepOutput {
    /// Decoded response text
    pub response: String,
    /// Run identifier for correlating this step with logs/telemetry
    pub run_id: String,
    /// Finish reason reported by the cortex
    pub finish_reason: Option<String>,
}
