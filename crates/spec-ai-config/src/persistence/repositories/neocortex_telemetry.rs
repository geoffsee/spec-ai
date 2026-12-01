//! Neocortex Telemetry Repository Trait
//!
//! Defines the interface for storing and retrieving neocortex telemetry data.

use crate::persistence::models::NeocortexTelemetry;
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

/// Repository trait for neocortex telemetry operations
#[async_trait]
pub trait NeocortexTelemetryRepository: Send + Sync {
    /// Insert a telemetry record
    async fn insert_telemetry(&self, telemetry: &NeocortexTelemetry) -> Result<()>;

    /// Get all telemetry records for a session, ordered by turn then sim_step
    async fn list_telemetry_by_session(&self, session_id: &str) -> Result<Vec<NeocortexTelemetry>>;

    /// Get telemetry records for a specific turn
    async fn list_telemetry_by_turn(
        &self,
        session_id: &str,
        turn: i64,
    ) -> Result<Vec<NeocortexTelemetry>>;

    /// Get the latest telemetry record for a session
    async fn get_latest_telemetry(&self, session_id: &str) -> Result<Option<NeocortexTelemetry>>;

    /// Get telemetry records within a time range
    async fn list_telemetry_by_time_range(
        &self,
        session_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<NeocortexTelemetry>>;

    /// Get aggregated statistics for a session
    async fn get_session_stats(&self, session_id: &str) -> Result<NeocortexTelemetryStats>;

    /// Delete all telemetry for a session
    async fn delete_session_telemetry(&self, session_id: &str) -> Result<()>;
}

/// Aggregated statistics for a session
#[derive(Debug, Clone)]
pub struct NeocortexTelemetryStats {
    pub session_id: String,
    pub total_turns: i64,
    pub total_sim_steps: u64,
    pub avg_population_rate_hz: f32,
    pub avg_kuramoto_r: f32,
    pub avg_confidence: f32,
    pub avg_dopamine: f32,
    pub avg_k_out_mm: f32,
    pub first_turn: Option<i64>,
    pub last_turn: Option<i64>,
}
