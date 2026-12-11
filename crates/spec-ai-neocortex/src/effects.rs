//! Algebraic Effect Handlers for Neocortex
//!
//! Implements the `withAlgebraicEffectHandler` decorator pattern from neocortex.ts
//! using Rust traits for composable effect handling.

use crate::config::BiophysicalConfig;
use crate::core::{Neocortex, StepResult};
use crate::telemetry::TelemetrySample;
use async_trait::async_trait;
use std::sync::Arc;

/// Effect type for simulation lifecycle
#[derive(Debug, Clone)]
pub enum SimulationEffect {
    /// Emitted before each simulation step
    PreStep { step: u64 },
    /// Emitted after each simulation step
    PostStep { step: u64, result: StepResult },
    /// Emitted when neuron spikes
    NeuronSpike {
        neuron_idx: usize,
        layer: crate::config::Layer,
        neuron_type: crate::config::NeuronType,
    },
    /// Emitted when synapse weight changes
    SynapseWeightChange {
        synapse_idx: usize,
        old_weight: f32,
        new_weight: f32,
    },
    /// Emitted when structural change occurs
    StructuralChange { pruned: usize, sprouted: usize },
    /// Emitted at telemetry interval
    Telemetry { sample: TelemetrySample },
    /// Custom user effect
    Custom {
        name: String,
        data: serde_json::Value,
    },
}

/// Effect handler trait
#[async_trait]
pub trait EffectHandler: Send + Sync {
    /// Handle an effect (async for I/O handlers)
    async fn handle(&self, effect: SimulationEffect);

    /// Get handler name for debugging
    fn name(&self) -> &str;
}

/// Composite handler that chains multiple handlers
#[derive(Default)]
pub struct CompositeHandler {
    handlers: Vec<Arc<dyn EffectHandler>>,
}

impl CompositeHandler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_handler(&mut self, handler: Arc<dyn EffectHandler>) {
        self.handlers.push(handler);
    }

    pub fn handlers(&self) -> &[Arc<dyn EffectHandler>] {
        &self.handlers
    }
}

#[async_trait]
impl EffectHandler for CompositeHandler {
    async fn handle(&self, effect: SimulationEffect) {
        for handler in &self.handlers {
            handler.handle(effect.clone()).await;
        }
    }

    fn name(&self) -> &str {
        "CompositeHandler"
    }
}

/// Logging effect handler
pub struct LoggingHandler {
    name: String,
}

impl LoggingHandler {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

#[async_trait]
impl EffectHandler for LoggingHandler {
    async fn handle(&self, effect: SimulationEffect) {
        match effect {
            SimulationEffect::PreStep { step } => {
                tracing::debug!("[{}] PreStep: {}", self.name, step);
            },
            SimulationEffect::PostStep { step, result } => {
                tracing::debug!(
                    "[{}] PostStep: {} spikes={} rate={:.1}Hz",
                    self.name,
                    step,
                    result.spike_count,
                    result.population_rate_hz
                );
            },
            SimulationEffect::NeuronSpike {
                neuron_idx,
                layer,
                neuron_type,
            } => {
                tracing::trace!(
                    "[{}] Spike: neuron={} layer={:?} type={:?}",
                    self.name,
                    neuron_idx,
                    layer,
                    neuron_type
                );
            },
            SimulationEffect::SynapseWeightChange {
                synapse_idx,
                old_weight,
                new_weight,
            } => {
                tracing::trace!(
                    "[{}] WeightChange: synapse={} {:.3}->{:.3}",
                    self.name,
                    synapse_idx,
                    old_weight,
                    new_weight
                );
            },
            SimulationEffect::StructuralChange { pruned, sprouted } => {
                tracing::info!(
                    "[{}] StructuralChange: pruned={} sprouted={}",
                    self.name,
                    pruned,
                    sprouted
                );
            },
            SimulationEffect::Telemetry { sample } => {
                tracing::debug!(
                    "[{}] Telemetry: step={} R={:.3} rate={:.1}Hz label={}",
                    self.name,
                    sample.step,
                    sample.kuramoto_r,
                    sample.population_rate_hz,
                    sample.predicted_label()
                );
            },
            SimulationEffect::Custom { name, data } => {
                tracing::debug!("[{}] Custom: {} = {}", self.name, name, data);
            },
        }
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Metrics collection handler
pub struct MetricsHandler {
    name: String,
    spike_counts: Arc<parking_lot::Mutex<Vec<usize>>>,
    rate_history: Arc<parking_lot::Mutex<Vec<f32>>>,
}

impl MetricsHandler {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            spike_counts: Arc::new(parking_lot::Mutex::new(Vec::new())),
            rate_history: Arc::new(parking_lot::Mutex::new(Vec::new())),
        }
    }

    pub fn spike_counts(&self) -> Vec<usize> {
        self.spike_counts.lock().clone()
    }

    pub fn rate_history(&self) -> Vec<f32> {
        self.rate_history.lock().clone()
    }
}

#[async_trait]
impl EffectHandler for MetricsHandler {
    async fn handle(&self, effect: SimulationEffect) {
        match effect {
            SimulationEffect::PostStep { result, .. } => {
                self.spike_counts.lock().push(result.spike_count);
                self.rate_history.lock().push(result.population_rate_hz);
            },
            _ => {},
        }
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Telemetry streaming handler
pub struct TelemetryStreamHandler {
    sender: tokio::sync::mpsc::UnboundedSender<TelemetrySample>,
}

impl TelemetryStreamHandler {
    pub fn new(sender: tokio::sync::mpsc::UnboundedSender<TelemetrySample>) -> Self {
        Self { sender }
    }
}

#[async_trait]
impl EffectHandler for TelemetryStreamHandler {
    async fn handle(&self, effect: SimulationEffect) {
        if let SimulationEffect::Telemetry { sample } = effect {
            let _ = self.sender.send(sample);
        }
    }

    fn name(&self) -> &str {
        "TelemetryStreamHandler"
    }
}

/// Homeostatic control handler (adjusts parameters to maintain targets)
pub struct HomeostaticControlHandler {
    name: String,
    target_rate_hz: f32,
    target_kuramoto_r: f32,
    adjustment_strength: f32,
}

impl HomeostaticControlHandler {
    pub fn new(
        name: impl Into<String>,
        target_rate_hz: f32,
        target_kuramoto_r: f32,
        adjustment_strength: f32,
    ) -> Self {
        Self {
            name: name.into(),
            target_rate_hz,
            target_kuramoto_r,
            adjustment_strength,
        }
    }
}

#[async_trait]
impl EffectHandler for HomeostaticControlHandler {
    async fn handle(&self, effect: SimulationEffect) {
        if let SimulationEffect::Telemetry { sample } = effect {
            // This would adjust Neocortex parameters in a real implementation
            // For now, just log the adjustments needed
            let rate_error = self.target_rate_hz - sample.population_rate_hz;
            let sync_error = self.target_kuramoto_r - sample.kuramoto_r;

            if rate_error.abs() > 1.0 || sync_error.abs() > 0.1 {
                tracing::debug!(
                    "[{}] Homeostatic adjustment needed: rate_error={:.2} sync_error={:.3}",
                    self.name,
                    rate_error,
                    sync_error
                );
            }
        }
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Effect dispatcher for Neocortex
pub struct EffectDispatcher {
    handler: Arc<CompositeHandler>,
}

impl EffectDispatcher {
    pub fn new(handler: Arc<CompositeHandler>) -> Self {
        Self { handler }
    }

    /// Dispatch an effect
    pub async fn dispatch(&self, effect: SimulationEffect) {
        self.handler.handle(effect).await;
    }

    /// Dispatch pre-step
    pub async fn pre_step(&self, step: u64) {
        self.dispatch(SimulationEffect::PreStep { step }).await;
    }

    /// Dispatch post-step
    pub async fn post_step(&self, step: u64, result: StepResult) {
        self.dispatch(SimulationEffect::PostStep { step, result })
            .await;
    }

    /// Dispatch neuron spike
    pub async fn neuron_spike(
        &self,
        neuron_idx: usize,
        layer: crate::config::Layer,
        neuron_type: crate::config::NeuronType,
    ) {
        self.dispatch(SimulationEffect::NeuronSpike {
            neuron_idx,
            layer,
            neuron_type,
        })
        .await;
    }

    /// Dispatch synapse weight change
    pub async fn synapse_weight_change(
        &self,
        synapse_idx: usize,
        old_weight: f32,
        new_weight: f32,
    ) {
        self.dispatch(SimulationEffect::SynapseWeightChange {
            synapse_idx,
            old_weight,
            new_weight,
        })
        .await;
    }

    /// Dispatch structural change
    pub async fn structural_change(&self, pruned: usize, sprouted: usize) {
        self.dispatch(SimulationEffect::StructuralChange { pruned, sprouted })
            .await;
    }

    /// Dispatch telemetry
    pub async fn telemetry(&self, sample: TelemetrySample) {
        self.dispatch(SimulationEffect::Telemetry { sample }).await;
    }

    /// Dispatch custom effect
    pub async fn custom(&self, name: String, data: serde_json::Value) {
        self.dispatch(SimulationEffect::Custom { name, data }).await;
    }
}

/// Builder for creating Neocortex with effect handlers
pub struct NeocortexWithEffects {
    neocortex: Neocortex,
    dispatcher: EffectDispatcher,
}

impl NeocortexWithEffects {
    pub fn new(neocortex: Neocortex, handler: Arc<CompositeHandler>) -> Self {
        let dispatcher = EffectDispatcher::new(handler);
        Self {
            neocortex,
            dispatcher,
        }
    }

    /// Run a step with effect dispatching
    pub async fn step_with_effects(&mut self) -> StepResult {
        let step = self.neocortex.step;
        self.dispatcher.pre_step(step).await;

        let result = self.neocortex.step();

        // Dispatch spike effects
        for &neuron_idx in &result.spiked_neurons {
            if neuron_idx < self.neocortex.neurons.len() {
                let neuron = &self.neocortex.neurons[neuron_idx];
                self.dispatcher
                    .neuron_spike(neuron_idx, neuron.params.layer, neuron.params.neuron_type)
                    .await;
            }
        }

        self.dispatcher.post_step(step, result.clone()).await;

        // Dispatch telemetry if interval
        if step % self.neocortex.config.telemetry_interval as u64 == 0 {
            let views = crate::views::PopulationViews::new(&self.neocortex);
            let sample = TelemetrySample::from_neocortex(&self.neocortex, &views, &result);
            self.dispatcher.telemetry(sample).await;
        }

        result
    }

    /// Get reference to inner neocortex
    pub fn neocortex(&self) -> &Neocortex {
        &self.neocortex
    }

    /// Get mutable reference to inner neocortex
    pub fn neocortex_mut(&mut self) -> &mut Neocortex {
        &mut self.neocortex
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};
    use crate::core::Neocortex;

    #[tokio::test]
    async fn test_composite_handler() {
        let mut composite = CompositeHandler::new();
        composite.add_handler(Arc::new(LoggingHandler::new("test")));
        composite.add_handler(Arc::new(MetricsHandler::new("metrics")));

        composite
            .handle(SimulationEffect::PreStep { step: 1 })
            .await;
        composite
            .handle(SimulationEffect::PostStep {
                step: 1,
                result: StepResult {
                    spike_count: 5,
                    population_rate_hz: 10.0,
                    ..Default::default()
                },
            })
            .await;
    }

    #[tokio::test]
    async fn test_effect_dispatcher() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let neocortex = Neocortex::new(config, neocortex_config).unwrap();

        let mut composite = CompositeHandler::new();
        composite.add_handler(Arc::new(LoggingHandler::new("dispatcher")));

        let dispatcher = EffectDispatcher::new(Arc::new(composite));
        dispatcher.pre_step(1).await;
        dispatcher.post_step(1, StepResult::default()).await;
    }
}
