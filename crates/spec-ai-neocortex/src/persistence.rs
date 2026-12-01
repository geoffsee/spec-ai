//! Persistence - Serialization and Hydration
//!
//! Implements `serializeNeocortex` / `hydrateNeocortex` from neocortex.ts
//! using serde for deterministic JSON snapshots.

use crate::config::{BiophysicalConfig, NeocortexConfig};
use crate::core::{Neocortex, NeocortexSnapshot};
use crate::telemetry::TelemetrySample;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// Serializable snapshot format (versioned)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializableSnapshot {
    /// Format version
    pub version: u32,
    /// Timestamp
    pub timestamp: String,
    /// Configuration
    pub config: BiophysicalConfig,
    /// High-level config
    pub neocortex_config: NeocortexConfig,
    /// Simulation state
    pub step: u64,
    pub time_ms: f32,
    /// Neuron states
    pub neurons: Vec<crate::neuron::NeuronState>,
    /// Synapse states
    pub synapses: Vec<crate::synapse::SynapseState>,
    /// Connection identities, absent in legacy snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synapse_params: Option<Vec<crate::synapse::SynapseParams>>,
    /// Gap junction states
    pub gap_junctions: Vec<crate::gap_junction::GapJunctionState>,
    /// Electrical connection identities, absent in legacy snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_junction_params: Option<Vec<crate::gap_junction::GapJunctionParams>>,
    /// Astrocyte state
    pub astrocyte: crate::astrocyte::AstrocyteState,
    /// Decoder weights
    pub decoder_weights: Vec<Vec<f32>>,
    /// Decoder bias
    pub decoder_bias: Vec<f32>,
    /// RNG state (simplified)
    pub rng_seed: u64,
}

impl SerializableSnapshot {
    pub const VERSION: u32 = 1;

    pub fn from_neocortex(neocortex: &Neocortex) -> Self {
        let snapshot = neocortex.snapshot();
        Self {
            version: Self::VERSION,
            timestamp: chrono::Utc::now().to_rfc3339(),
            config: snapshot.config,
            neocortex_config: neocortex.neocortex_config.clone(),
            step: snapshot.step,
            time_ms: snapshot.time_ms,
            neurons: snapshot.neurons,
            synapses: snapshot.synapses,
            synapse_params: Some(
                neocortex
                    .synapses
                    .iter()
                    .map(|s| s.params.clone())
                    .collect(),
            ),
            gap_junctions: snapshot.gap_junctions,
            gap_junction_params: Some(
                neocortex
                    .gap_junctions
                    .iter()
                    .map(|g| g.params.clone())
                    .collect(),
            ),
            astrocyte: snapshot.astrocyte,
            decoder_weights: snapshot.decoder_weights,
            decoder_bias: snapshot.decoder_bias,
            rng_seed: neocortex.config.seed,
        }
    }

    /// Save to file
    pub fn save<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        let __started = std::time::Instant::now();
        let __result = self.save_instrumented(path);
        spec_ai_otel::instrument::record_histogram(
            "neocortex.snapshot.save",
            __started.elapsed().as_secs_f64() * 1000.0,
            &[spec_ai_otel::KeyValue::new(
                "outcome",
                if __result.is_ok() { "success" } else { "error" },
            )],
        );
        __result
    }

    fn save_instrumented<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)?;
        Ok(())
    }

    /// Load from file
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let json = fs::read_to_string(path)?;
        let snapshot: Self = serde_json::from_str(&json)?;
        Ok(snapshot)
    }
}

/// Neocortex persistence extensions
impl Neocortex {
    /// Save snapshot to file
    pub fn save_snapshot<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        let snapshot = SerializableSnapshot::from_neocortex(self);
        snapshot.save(path)
    }

    /// Load snapshot from file
    pub fn load_snapshot<P: AsRef<Path>>(path: P) -> Result<Self> {
        let snapshot = SerializableSnapshot::load(path)?;

        // Validate version
        if snapshot.version != SerializableSnapshot::VERSION {
            anyhow::bail!(
                "Snapshot version mismatch: expected {}, got {}",
                SerializableSnapshot::VERSION,
                snapshot.version
            );
        }

        // Create new instance with loaded config
        let config = snapshot.config.clone();
        let neocortex_config = snapshot.neocortex_config.clone();
        let mut neocortex = Self::new(config, neocortex_config)?;

        // Legacy snapshots only contain states, so reconstruct their seeded column.
        if snapshot.synapse_params.is_none() || snapshot.gap_junction_params.is_none() {
            neocortex.build_column();
        }
        if let Some(params) = snapshot.synapse_params {
            neocortex.synapses = params
                .into_iter()
                .map(crate::synapse::Synapse::new)
                .collect();
        } else if snapshot.synapses.is_empty() {
            neocortex.synapses.clear();
        }
        if let Some(params) = snapshot.gap_junction_params {
            neocortex.gap_junctions = params
                .into_iter()
                .map(crate::gap_junction::GapJunction::new)
                .collect();
        } else if snapshot.gap_junctions.is_empty() {
            neocortex.gap_junctions.clear();
        }
        if neocortex.synapse_count() != snapshot.synapses.len()
            || neocortex.gap_junctions.len() != snapshot.gap_junctions.len()
        {
            anyhow::bail!("Snapshot connection identities do not match saved states");
        }

        // Restore state
        neocortex.restore(NeocortexSnapshot {
            config: snapshot.config,
            step: snapshot.step,
            time_ms: snapshot.time_ms,
            neurons: snapshot.neurons,
            synapses: snapshot.synapses,
            gap_junctions: snapshot.gap_junctions,
            astrocyte: snapshot.astrocyte,
            decoder_weights: snapshot.decoder_weights,
            decoder_bias: snapshot.decoder_bias,
            rng_seed: snapshot.rng_seed,
        })?;

        // Reset RNG with saved seed
        neocortex.set_rng_seed(snapshot.rng_seed);

        Ok(neocortex)
    }
}

/// Checkpoint manager for periodic saves
pub struct CheckpointManager {
    /// Save directory
    dir: std::path::PathBuf,
    /// Save interval (steps)
    interval: u64,
    /// Maximum checkpoints to keep
    max_checkpoints: usize,
    /// Step counter
    next_save_step: u64,
}

impl CheckpointManager {
    pub fn new<P: AsRef<Path>>(dir: P, interval: u64, max_checkpoints: usize) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            interval,
            max_checkpoints,
            next_save_step: interval,
        })
    }

    /// Try to save checkpoint if interval reached
    pub fn maybe_save(&mut self, neocortex: &Neocortex) -> Result<Option<std::path::PathBuf>> {
        if neocortex.step >= self.next_save_step {
            let path = self
                .dir
                .join(format!("checkpoint_step_{}.json", neocortex.step));
            neocortex.save_snapshot(&path)?;

            // Clean old checkpoints
            self.cleanup()?;

            self.next_save_step += self.interval;
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    /// Clean up old checkpoints beyond max_checkpoints
    fn cleanup(&self) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(&self.dir)?
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("checkpoint_step_")
            })
            .collect();

        entries.sort_by_key(|e| e.file_name());

        while entries.len() > self.max_checkpoints {
            let oldest = entries.remove(0);
            fs::remove_file(oldest.path())?;
        }

        Ok(())
    }

    /// List available checkpoints
    pub fn list_checkpoints(&self) -> Result<Vec<std::path::PathBuf>> {
        let mut entries: Vec<_> = fs::read_dir(&self.dir)?
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("checkpoint_step_")
            })
            .map(|e| e.path())
            .collect();
        entries.sort();
        Ok(entries)
    }

    /// Load latest checkpoint
    pub fn load_latest(&self) -> Result<Option<Neocortex>> {
        let checkpoints = self.list_checkpoints()?;
        if let Some(latest) = checkpoints.last() {
            Ok(Some(Neocortex::load_snapshot(latest)?))
        } else {
            Ok(None)
        }
    }
}

/// Export telemetry to CSV
pub fn export_telemetry_csv(samples: &[TelemetrySample], path: &Path) -> Result<()> {
    use std::io::Write;
    let mut file = fs::File::create(path)?;

    // Header
    writeln!(
        file,
        "step,time_ms,lfp,kuramoto_r,population_rate_hz,mean_v_soma,mean_v_apical,fano_factor,dopamine,k_out_mm,e_leak_mv,predicted_label,confidence"
    )?;

    for sample in samples {
        writeln!(
            file,
            "{},{},{},{},{},{},{},{},{},{},{},{},{}",
            sample.step,
            sample.time_ms,
            sample.lfp,
            sample.kuramoto_r,
            sample.population_rate_hz,
            sample.mean_v_soma,
            sample.mean_v_apical,
            sample.fano_factor,
            sample.dopamine,
            sample.k_out_mm,
            sample.e_leak_mv,
            sample.predicted_label(),
            sample.confidence()
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BiophysicalConfig, NeocortexConfig};
    use crate::core::Neocortex;
    use tempfile::tempdir;

    #[test]
    fn test_snapshot_save_load() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config.clone(), neocortex_config.clone()).unwrap();
        neocortex.build_column();

        // Run a few steps
        for _ in 0..5 {
            neocortex.step();
        }
        // Persist changed topology, not just the seeded initial column.
        neocortex.synapses.remove(0);
        neocortex.synapses.swap(0, 1);

        let dir = tempdir().unwrap();
        let path = dir.path().join("test_snapshot.json");

        // Save
        neocortex.save_snapshot(&path).unwrap();
        assert!(path.exists());

        // Load
        let loaded = Neocortex::load_snapshot(&path).unwrap();
        assert_eq!(loaded.step, 5);
        assert_eq!(loaded.time_ms, 5.0);
        assert_eq!(loaded.neuron_count(), neocortex.neuron_count());
        assert_eq!(loaded.synapse_count(), neocortex.synapse_count());
        assert_eq!(loaded.gap_junctions.len(), neocortex.gap_junctions.len());
        for (original, restored) in neocortex.synapses.iter().zip(&loaded.synapses) {
            assert_eq!(original.params.pre_index, restored.params.pre_index);
            assert_eq!(original.params.post_index, restored.params.post_index);
            assert_eq!(original.state.weight, restored.state.weight);
        }
    }

    #[test]
    fn test_checkpoint_manager() {
        let config = BiophysicalConfig::default();
        let neocortex_config = NeocortexConfig::default();
        let mut neocortex = Neocortex::new(config, neocortex_config).unwrap();
        neocortex.build_column();

        let dir = tempdir().unwrap();
        let mut manager = CheckpointManager::new(dir.path(), 2, 3).unwrap();

        // Step 1 - no save
        neocortex.step();
        assert!(manager.maybe_save(&neocortex).unwrap().is_none());

        // Step 2 - save
        neocortex.step();
        let path = manager.maybe_save(&neocortex).unwrap();
        assert!(path.is_some());

        // Step 3 - no save
        neocortex.step();
        assert!(manager.maybe_save(&neocortex).unwrap().is_none());

        // Step 4 - save
        neocortex.step();
        let path2 = manager.maybe_save(&neocortex).unwrap();
        assert!(path2.is_some());

        // Check checkpoints
        let checkpoints = manager.list_checkpoints().unwrap();
        assert_eq!(checkpoints.len(), 2);
    }

    #[test]
    fn test_csv_export() {
        let samples = vec![
            TelemetrySample {
                step: 0,
                time_ms: 0.0,
                lfp: 0.1,
                kuramoto_r: 0.5,
                population_rate_hz: 5.0,
                mean_v_soma: -70.0,
                mean_v_apical: -70.0,
                fano_factor: 1.0,
                decoded_probs: vec![0.1; 10],
                dopamine: 0.02,
                k_out_mm: 3.5,
                e_leak_mv: -70.0,
            },
            TelemetrySample {
                step: 100,
                time_ms: 100.0,
                lfp: -0.2,
                kuramoto_r: 0.7,
                population_rate_hz: 8.0,
                mean_v_soma: -68.0,
                mean_v_apical: -69.0,
                fano_factor: 0.8,
                decoded_probs: vec![0.05, 0.8, 0.05, 0.05, 0.05, 0.0, 0.0, 0.0, 0.0, 0.05],
                dopamine: 0.1,
                k_out_mm: 3.6,
                e_leak_mv: -69.5,
            },
        ];

        let dir = tempdir().unwrap();
        let path = dir.path().join("telemetry.csv");
        export_telemetry_csv(&samples, &path).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("step,time_ms"));
        let rows: Vec<_> = content.lines().skip(1).collect();
        assert_eq!(rows.len(), 2);
        let first: Vec<_> = rows[0].split(',').collect();
        let second: Vec<_> = rows[1].split(',').collect();
        assert_eq!(first[0].parse::<u64>().unwrap(), 0);
        assert_eq!(first[1].parse::<f32>().unwrap(), 0.0);
        assert_eq!(second[0].parse::<u64>().unwrap(), 100);
        assert_eq!(second[1].parse::<f32>().unwrap(), 100.0);
    }
}
