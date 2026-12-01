//! Neocortex Telemetry Model
//!
//! Stores telemetry measurements from the neocortex SNN engine per conversation turn.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Telemetry measurement from a single neocortex simulation step/turn
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeocortexTelemetry {
    /// Unique ID for this telemetry record
    pub id: Uuid,
    /// Session ID this telemetry belongs to
    pub session_id: String,
    /// Turn/step number in the conversation
    pub turn: i64,
    /// Simulation step within the turn
    pub sim_step: u64,
    /// Simulation time (ms)
    pub time_ms: f32,
    /// LFP proxy (mean transmembrane current, nA)
    pub lfp: f32,
    /// Kuramoto order parameter R (0-1)
    pub kuramoto_r: f32,
    /// Population firing rate (Hz)
    pub population_rate_hz: f32,
    /// Mean somatic membrane potential (mV)
    pub mean_v_soma: f32,
    /// Mean apical membrane potential (mV)
    pub mean_v_apical: f32,
    /// Fano factor (variance/mean of spike counts)
    pub fano_factor: f32,
    /// Decoded class probabilities (JSON array)
    pub decoded_probs: serde_json::Value,
    /// Current dopamine level
    pub dopamine: f32,
    /// Extracellular K+ concentration (mM)
    pub k_out_mm: f32,
    /// Leak reversal potential (mV) - from astrocyte
    pub e_leak_mv: f32,
    /// Predicted class label
    pub predicted_label: i64,
    /// Prediction confidence (max probability)
    pub confidence: f32,
    /// Timestamp when this record was created
    pub created_at: DateTime<Utc>,
}

impl NeocortexTelemetry {
    /// Create a new telemetry record with generated UUID and timestamp
    pub fn new(
        session_id: String,
        turn: i64,
        sim_step: u64,
        time_ms: f32,
        lfp: f32,
        kuramoto_r: f32,
        population_rate_hz: f32,
        mean_v_soma: f32,
        mean_v_apical: f32,
        fano_factor: f32,
        decoded_probs: Vec<f32>,
        dopamine: f32,
        k_out_mm: f32,
        e_leak_mv: f32,
    ) -> Self {
        let predicted_label = decoded_probs
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
            .map(|(i, _)| i as i64)
            .unwrap_or(0);
        let confidence = decoded_probs.iter().fold(0.0f32, |a, &b| a.max(b));

        Self {
            id: Uuid::new_v4(),
            session_id,
            turn,
            sim_step,
            time_ms,
            lfp,
            kuramoto_r,
            population_rate_hz,
            mean_v_soma,
            mean_v_apical,
            fano_factor,
            decoded_probs: serde_json::to_value(decoded_probs).unwrap_or_default(),
            dopamine,
            k_out_mm,
            e_leak_mv,
            predicted_label,
            confidence,
            created_at: Utc::now(),
        }
    }
}
