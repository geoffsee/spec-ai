# Reproducibility Manifests: Unified Cortical Architecture

## Overview
Every experiment produces a complete reproducibility manifest enabling exact replication.

## Manifest Structure

### ExperimentManifest
```rust
pub struct ExperimentManifest {
    // Experiment identity
    pub experiment_name: String,
    pub configuration: CorticalConfiguration,
    pub mechanisms_bitmap: u16,
    pub seed: u64,
    pub num_ticks: usize,
    
    // Input specification
    pub input_sequences: Vec<String>,
    pub reward_schedule: HashMap<usize, f32>,
    pub expected_labels: Option<Vec<usize>>,
    
    // Configuration snapshots
    pub unified_config: UnifiedCorticalConfig,
    pub timing_config: TimingConfig,
    pub experiment_metadata: ExperimentMetadata,
    
    // Environment
    pub cargo_lock: String,           // Full Cargo.lock content
    pub git_commit: String,           // Git commit hash
    pub git_status: String,           // Git status (clean/dirty)
    pub rust_version: String,         // rustc --version
    pub target_triple: String,        // e.g., "x86_64-unknown-linux-gnu"
    pub hostname: String,             // Machine hostname
    pub timestamp: DateTime<Utc>,     // Experiment start time
    pub os_info: String,              // OS version
    pub cpu_info: String,             // CPU model
    
    // Execution
    pub duration_ms: u64,
    pub exit_code: i32,
    pub error_message: Option<String>,
    
    // Outputs
    pub telemetry_csv: String,
    pub telemetry_jsonl: String,
    pub results_json: String,
    pub snapshots: Vec<String>,       // Checkpoint paths
}
```

### UnifiedCorticalConfig (Snapshot)
Complete configuration state:
```rust
pub struct UnifiedCorticalConfig {
    pub configuration: CorticalConfiguration,
    pub mechanisms: MechanismSwitches,
    pub discrete_config: DiscreteMemoryConfig,
    pub biophysical_config: BiophysicalConfig,
    pub neuromod_config: NeuromodConfig,
    pub decoder_config: DecoderConfig,
    pub coupling_config: CouplingConfig,
    pub timing: TimingConfig,
    pub experiment: ExperimentMetadata,
}
```

### TimingConfig
```rust
pub struct TimingConfig {
    pub dt_ms: f32,                    // Continuous integration step
    pub discrete_tick_ms: f32,         // Discrete tick duration
    pub coupling_delay_steps: usize,   // Prediction delay
    pub decoder_update_interval: usize, // Decoder update frequency
    pub neuromod_update_interval: usize, // Neuromod update frequency
}
```

### ExperimentMetadata
```rust
pub struct ExperimentMetadata {
    pub run_id: String,
    pub description: String,
    pub tags: Vec<String>,
    pub parameters: HashMap<String, String>,  // Free-form parameters
}
```

## Manifest Generation

### Automatic (ExperimentRunner)
```rust
let mut runner = ExperimentRunner::new(config)?;
let result = runner.run(None).await?;

// Manifest auto-generated at: {output_dir}/{name}_manifest.json
```

### Manual (Custom Experiments)
```rust
use spec_ai_core::neocortex::experiments::generate_manifest;

let manifest = generate_manifest(
    &config,
    &result,
    &telemetry_collector,
    &cortex_snapshots,
)?;
std::fs::write("manifest.json", serde_json::to_string_pretty(&manifest)?)?;
```

## Manifest Validation

### Schema Validation
```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "required": [
    "experiment_name", "configuration", "mechanisms_bitmap", 
    "seed", "num_ticks", "input_sequences", "unified_config",
    "cargo_lock", "git_commit", "rust_version", "timestamp"
  ],
  "properties": {
    "configuration": { "enum": ["discrete", "laminar", "multiscale", "hybrid"] },
    "mechanisms_bitmap": { "type": "integer", "minimum": 0, "maximum": 16383 },
    "seed": { "type": "integer", "minimum": 0 },
    "num_ticks": { "type": "integer", "minimum": 1 }
  }
}
```

### Reproduction Checklist
```bash
# 1. Verify environment
rustc --version                    # Match manifest.rust_version
git log --oneline -1               # Match manifest.git_commit
git status                         # Should be clean (match manifest.git_status)

# 2. Restore dependencies
cargo build --locked               # Uses manifest.cargo_lock

# 3. Run reproduction
spec-ai experiment run \
  --config reproduced_config.toml \
  --output ./reproduction

# 4. Compare outputs
diff <(jq -S . original/results.json) <(jq -S . reproduction/results.json)
diff original/telemetry.csv reproduction/telemetry.csv
```

## Snapshot Format

### UnifiedCortex Snapshot
```json
{
  "version": 1,
  "timestamp_ms": 1234567890,
  "configuration": "hybrid",
  "discrete": {
    "active_columns": [...],
    "predictive_cells": [...],
    "segments": [...],
    "permanences": [...]
  },
  "laminar": {
    "neurons": [...],
    "synapses": [...],
    "astrocyte": {...},
    "gap_junctions": [...]
  },
  "neuromodulators": {
    "da": [...],
    "ach": [...],
    "ne": [...],
    "serotonin": [...]
  },
  "decoder": {
    "weights": [...],
    "bias": [...]
  },
  "coupling": {
    "delay_buffer": [...],
    "stats": {...}
  }
}
```

### Snapshot API
```rust
// Save snapshot
cortex.save_snapshot("checkpoint_100.bin")?;

// Load snapshot
let mut cortex = UnifiedCortex::new(config)?;
cortex.load_snapshot("checkpoint_100.bin")?;

// Verify
assert_eq!(cortex.step(), 100);
```

## Reproduction Scenarios

### Scenario 1: Exact Reproduction
Same code, same environment, same seed → bit-identical results.

```bash
# Original
spec-ai experiment compare --inputs "A,B,C" --ticks 100 --seeds 1 --output ./orig

# Reproduction (same machine)
spec-ai experiment compare --inputs "A,B,C" --ticks 100 --seeds 1 --output ./repro

# Verify
diff ./orig/comparison_discrete_1/telemetry.csv ./repro/comparison_discrete_1/telemetry.csv
# Should be identical
```

### Scenario 2: Cross-Platform Reproduction
Same code, different OS/CPU → statistically identical results.

```bash
# Linux (original)
spec-ai experiment ablate --config hybrid --inputs "A,B,C" --ticks 50 --seeds 5 --output ./linux

# macOS (reproduction)
spec-ai experiment ablate --config hybrid --inputs "A,B,C" --ticks 50 --seeds 5 --output ./macos

# Compare statistics (not bit-identical)
python compare_stats.py ./linux ./macos
```

### Scenario 3: Version Upgrade Reproduction
New code version, same manifest → validate backward compatibility.

```bash
# v1.0 (original)
git checkout v1.0
spec-ai experiment run --config exp.toml --output ./v1

# v1.1 (upgrade)
git checkout v1.1
spec-ai experiment run --config exp.toml --output ./v1.1

# Compare: should be compatible or document breaking changes
python compare_versions.py ./v1 ./v1.1
```

## CI/CD Integration

### GitHub Actions Workflow
```yaml
name: Reproducibility Test
on: [push, pull_request]
jobs:
  reproduce:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Build
        run: cargo build --locked --features cli
      - name: Run Canonical Experiment
        run: |
          cargo run --features cli -- experiment compare \
            --inputs "A,B,C" --ticks 50 --seeds 3 \
            --output ./canonical
      - name: Verify Manifest
        run: |
          python verify_manifest.py ./canonical/*/manifest.json
      - name: Compare with Baseline
        run: |
          python compare_baseline.py ./canonical ./baseline
```

### Baseline Storage
- Store canonical results in `tests/baseline/`
- Update baseline only on intentional changes
- Track drift with statistical tests

## Artifact Checklist

| Artifact | Path | Required |
|----------|------|----------|
| Manifest | `{output_dir}/{name}_manifest.json` | ✅ |
| Results | `{output_dir}/{name}_results.json` | ✅ |
| Telemetry CSV | `{output_dir}/{name}.csv` | ✅ |
| Telemetry JSONL | `{output_dir}/{name}.jsonl` | ✅ |
| Config | `{output_dir}/{name}_config.toml` | ✅ |
| Snapshots | `{output_dir}/snapshots/*.bin` | ⭕ (optional) |

## Verification Tools

### manifest_verify.rs
```rust
pub fn verify_manifest(manifest_path: &Path) -> Result<VerificationReport> {
    let manifest = ExperimentManifest::from_file(manifest_path)?;
    
    // Check schema
    validate_schema(&manifest)?;
    
    // Check environment match
    let env_match = check_environment(&manifest)?;
    
    // Check outputs exist
    let outputs_exist = check_outputs(&manifest)?;
    
    // Statistical verification (if baseline)
    let stats_match = compare_with_baseline(&manifest)?;
    
    Ok(VerificationReport {
        schema_valid: true,
        environment_match: env_match,
        outputs_exist: outputs_exist,
        statistical_match: stats_match,
    })
}
```

## References
- Manifest structs: `crates/spec-ai-core/src/neocortex/unified_config.rs`
- Experiment runner: `crates/spec-ai-core/src/neocortex/experiments.rs`
- Snapshot: `UnifiedCortex::save_snapshot/load_snapshot`
