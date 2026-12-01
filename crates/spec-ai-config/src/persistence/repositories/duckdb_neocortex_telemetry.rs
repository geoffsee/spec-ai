//! DuckDB Implementation of NeocortexTelemetryRepository

use crate::persistence::models::NeocortexTelemetry;
use crate::persistence::repositories::neocortex_telemetry::{
    NeocortexTelemetryRepository, NeocortexTelemetryStats,
};
use crate::persistence::storage_adaptors::query::{FromRow, QueryExecutor};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use duckdb::{Connection, Row, params};
use std::sync::{Arc, Mutex};

/// DuckDB implementation of NeocortexTelemetryRepository
pub struct DuckDBNeocortexTelemetryRepository {
    executor: QueryExecutor,
}

impl DuckDBNeocortexTelemetryRepository {
    pub fn new(executor: QueryExecutor) -> Self {
        Self { executor }
    }
}

impl FromRow for NeocortexTelemetry {
    fn from_row(row: &Row) -> Result<Self> {
        let decoded_probs_json: String = row.get("decoded_probs")?;
        let decoded_probs: serde_json::Value =
            serde_json::from_str(&decoded_probs_json).unwrap_or(serde_json::Value::Array(vec![]));

        let id_str: String = row.get("id")?;
        let id =
            uuid::Uuid::parse_str(&id_str).map_err(|e| anyhow::anyhow!("Invalid UUID: {}", e))?;

        let created_at_str: String = row.get("created_at")?;
        let created_at = DateTime::parse_from_rfc3339(&created_at_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());

        Ok(NeocortexTelemetry {
            id,
            session_id: row.get("session_id")?,
            turn: row.get("turn")?,
            sim_step: row.get("sim_step")?,
            time_ms: row.get("time_ms")?,
            lfp: row.get("lfp")?,
            kuramoto_r: row.get("kuramoto_r")?,
            population_rate_hz: row.get("population_rate_hz")?,
            mean_v_soma: row.get("mean_v_soma")?,
            mean_v_apical: row.get("mean_v_apical")?,
            fano_factor: row.get("fano_factor")?,
            decoded_probs,
            dopamine: row.get("dopamine")?,
            k_out_mm: row.get("k_out_mm")?,
            e_leak_mv: row.get("e_leak_mv")?,
            predicted_label: row.get("predicted_label")?,
            confidence: row.get("confidence")?,
            created_at,
        })
    }
}

#[async_trait]
impl NeocortexTelemetryRepository for DuckDBNeocortexTelemetryRepository {
    async fn insert_telemetry(&self, telemetry: &NeocortexTelemetry) -> Result<()> {
        let executor = self.executor.clone();
        let telemetry_clone = telemetry.clone();

        tokio::task::spawn_blocking(move || {
            let conn_arc = executor.connection();
            let conn = conn_arc.lock().expect("database connection mutex poisoned");
            conn.execute(
                r#"
                INSERT INTO neocortex_telemetry (
                    id, session_id, turn, sim_step, time_ms, lfp, kuramoto_r,
                    population_rate_hz, mean_v_soma, mean_v_apical, fano_factor,
                    decoded_probs, dopamine, k_out_mm, e_leak_mv,
                    predicted_label, confidence, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                "#,
                params![
                    telemetry_clone.id.to_string(),
                    telemetry_clone.session_id,
                    telemetry_clone.turn,
                    telemetry_clone.sim_step,
                    telemetry_clone.time_ms,
                    telemetry_clone.lfp,
                    telemetry_clone.kuramoto_r,
                    telemetry_clone.population_rate_hz,
                    telemetry_clone.mean_v_soma,
                    telemetry_clone.mean_v_apical,
                    telemetry_clone.fano_factor,
                    telemetry_clone.decoded_probs.to_string(),
                    telemetry_clone.dopamine,
                    telemetry_clone.k_out_mm,
                    telemetry_clone.e_leak_mv,
                    telemetry_clone.predicted_label,
                    telemetry_clone.confidence,
                    telemetry_clone.created_at.to_rfc3339(),
                ],
            )
            .map_err(|e| anyhow::anyhow!("Failed to insert telemetry: {}", e))?;
            Ok(())
        })
        .await?
    }

    async fn list_telemetry_by_session(&self, session_id: &str) -> Result<Vec<NeocortexTelemetry>> {
        let executor = self.executor.clone();
        let session_id = session_id.to_string();

        tokio::task::spawn_blocking(move || {
            let conn_arc = executor.connection();
            let conn = conn_arc.lock().expect("database connection mutex poisoned");
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM neocortex_telemetry
                WHERE session_id = ?
                ORDER BY turn ASC, sim_step ASC
                "#,
            )?;

            let rows = stmt.query_map(params![&session_id], |row| {
                NeocortexTelemetry::from_row(row)
                    .map_err(|e| duckdb::Error::ToSqlConversionFailure(e.into()))
            })?;
            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn list_telemetry_by_turn(
        &self,
        session_id: &str,
        turn: i64,
    ) -> Result<Vec<NeocortexTelemetry>> {
        let executor = self.executor.clone();
        let session_id = session_id.to_string();

        tokio::task::spawn_blocking(move || {
            let conn_arc = executor.connection();
            let conn = conn_arc.lock().expect("database connection mutex poisoned");
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM neocortex_telemetry
                WHERE session_id = ? AND turn = ?
                ORDER BY sim_step ASC
                "#,
            )?;

            let rows = stmt.query_map(params![&session_id, turn], |row| {
                NeocortexTelemetry::from_row(row)
                    .map_err(|e| duckdb::Error::ToSqlConversionFailure(e.into()))
            })?;
            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn get_latest_telemetry(&self, session_id: &str) -> Result<Option<NeocortexTelemetry>> {
        let executor = self.executor.clone();
        let session_id = session_id.to_string();

        tokio::task::spawn_blocking(move || {
            let conn_arc = executor.connection();
            let conn = conn_arc.lock().expect("database connection mutex poisoned");
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM neocortex_telemetry
                WHERE session_id = ?
                ORDER BY turn DESC, sim_step DESC
                LIMIT 1
                "#,
            )?;

            let result = stmt.query_row(params![&session_id], |row| {
                NeocortexTelemetry::from_row(row)
                    .map_err(|e| duckdb::Error::ToSqlConversionFailure(e.into()))
            });
            match result {
                Ok(telemetry) => Ok(Some(telemetry)),
                Err(duckdb::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("Failed to get latest telemetry: {}", e)),
            }
        })
        .await?
    }

    async fn list_telemetry_by_time_range(
        &self,
        session_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<NeocortexTelemetry>> {
        let executor = self.executor.clone();
        let session_id = session_id.to_string();
        let start_str = start.to_rfc3339();
        let end_str = end.to_rfc3339();

        tokio::task::spawn_blocking(move || {
            let conn_arc = executor.connection();
            let conn = conn_arc.lock().expect("database connection mutex poisoned");
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM neocortex_telemetry
                WHERE session_id = ? AND created_at >= ? AND created_at <= ?
                ORDER BY turn ASC, sim_step ASC
                "#,
            )?;

            let rows = stmt.query_map(params![&session_id, &start_str, &end_str], |row| {
                NeocortexTelemetry::from_row(row)
                    .map_err(|e| duckdb::Error::ToSqlConversionFailure(e.into()))
            })?;
            let mut results = Vec::new();
            for row in rows {
                results.push(row?);
            }
            Ok(results)
        })
        .await?
    }

    async fn get_session_stats(&self, session_id: &str) -> Result<NeocortexTelemetryStats> {
        let executor = self.executor.clone();
        let session_id = session_id.to_string();

        tokio::task::spawn_blocking(move || {
            let conn_arc = executor.connection();
            let conn = conn_arc.lock().expect("database connection mutex poisoned");

            // Get basic stats
            let mut stmt = conn.prepare(
                r#"
                SELECT
                    COUNT(DISTINCT turn) as total_turns,
                    MAX(sim_step) as total_sim_steps,
                    AVG(population_rate_hz) as avg_population_rate_hz,
                    AVG(kuramoto_r) as avg_kuramoto_r,
                    AVG(confidence) as avg_confidence,
                    AVG(dopamine) as avg_dopamine,
                    AVG(k_out_mm) as avg_k_out_mm,
                    MIN(turn) as first_turn,
                    MAX(turn) as last_turn
                FROM neocortex_telemetry
                WHERE session_id = ?
                "#,
            )?;

            let row = stmt.query_row(params![&session_id], |row| {
                Ok((
                    row.get::<_, i64>("total_turns")?,
                    row.get::<_, u64>("total_sim_steps")?,
                    row.get::<_, f32>("avg_population_rate_hz")?,
                    row.get::<_, f32>("avg_kuramoto_r")?,
                    row.get::<_, f32>("avg_confidence")?,
                    row.get::<_, f32>("avg_dopamine")?,
                    row.get::<_, f32>("avg_k_out_mm")?,
                    row.get::<_, Option<i64>>("first_turn")?,
                    row.get::<_, Option<i64>>("last_turn")?,
                ))
            })?;

            Ok(NeocortexTelemetryStats {
                session_id,
                total_turns: row.0,
                total_sim_steps: row.1,
                avg_population_rate_hz: row.2,
                avg_kuramoto_r: row.3,
                avg_confidence: row.4,
                avg_dopamine: row.5,
                avg_k_out_mm: row.6,
                first_turn: row.7,
                last_turn: row.8,
            })
        })
        .await?
    }

    async fn delete_session_telemetry(&self, session_id: &str) -> Result<()> {
        let executor = self.executor.clone();
        let session_id = session_id.to_string();

        tokio::task::spawn_blocking(move || {
            let conn_arc = executor.connection();
            let conn = conn_arc.lock().expect("database connection mutex poisoned");
            conn.execute(
                "DELETE FROM neocortex_telemetry WHERE session_id = ?",
                params![&session_id],
            )
            .map_err(|e| anyhow::anyhow!("Failed to delete telemetry: {}", e))?;
            Ok(())
        })
        .await?
    }
}
