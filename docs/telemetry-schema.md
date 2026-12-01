# Telemetry Schema: Unified Cortical Architecture

## Overview
Unified telemetry schema with 35+ fields covering all four configurations. Extends the base `TelemetrySample` with `UnifiedTelemetrySample`.

## Base TelemetrySample (Legacy)

```rust
pub struct TelemetrySample {
    pub step: u64,
    pub time_ms: f32,
    pub lfp: f32,
    pub population_rate_hz: f32,
    pub kuramoto_r: f32,
    pub da_level: f32,
    pub ach_level: f32,
    pub ne_level: f32,
    pub serotonin_level: f32,
    pub decoded_probs: Vec<f32>,      // 10 classes
    pub predicted_class: usize,
    pub confidence: f32,
    // Population-specific (8 populations)
    pub l23e_rate: f32, pub l23i_rate: f32,
    pub l4e_rate: f32, pub l4i_rate: f32,
    pub l5e_rate: f32, pub l5i_rate: f32,
    pub l6e_rate: f32, pub l6i_rate: f32,
}
```

## UnifiedTelemetrySample (Extended)

```rust
pub struct UnifiedTelemetrySample {
    // Base fields (inherited)
    pub step: u64,
    pub time_ms: f32,
    pub lfp: f32,
    pub population_rate_hz: f32,
    pub kuramoto_r: f32,
    pub da_level: f32,
    pub ach_level: f32,
    pub ne_level: f32,
    pub serotonin_level: f32,
    pub decoded_probs: Vec<f32>,
    pub predicted_class: usize,
    pub confidence: f32,
    pub l23e_rate: f32,
    pub l23i_rate: f32,
    pub l4e_rate: f32,
    pub l4i_rate: f32,
    pub l5e_rate: f32,
    pub l5i_rate: f32,
    pub l6e_rate: f32,
    pub l6i_rate: f32,
    
    // === Discrete Memory Fields ===
    pub anomaly_score: f32,              // [0,1] anomaly from TM
    pub active_columns: u32,             // Count of active mini-columns
    pub predicted_columns: u32,          // Count of predicted mini-columns
    pub prediction_overlap: f32,         // Overlap ratio [0,1]
    pub active_cells: u32,               // Total active cells
    pub predictive_cells: u32,           // Total predictive cells
    pub num_segments: u32,               // Active distal segments
    pub mean_permanence: f32,            // Mean distal permanence
    
    // === Coupling Fields ===
    pub coupling_active: bool,           // Coupling enabled & active
    pub delayed_prediction_step: i64,    // Source step of delayed prediction (-1 if none)
    pub apical_feedback_current: f32,    // Injected apical current (pA)
    pub coupling_hit_rate: f32,          // Prediction hit rate [0,1]
    
    // === Plasticity Fields ===
    pub stdp_events: u32,                // STDP weight updates this step
    pub consolidation_events: u32,       // DA-gated consolidations
    pub structural_changes: u32,         // Pruning/rewiring events
    pub synaptic_scaling_factor: f32,    // Global scaling factor
    
    // === Decoder Fields ===
    pub decoder_loss: f32,               // Delta-rule loss
    pub decoder_accuracy: f32,           // Running accuracy [0,1]
    pub decoder_weight_norm: f32,        // L2 norm of decoder weights
    
    // === Provenance Fields ===
    pub configuration: String,           // "discrete"|"laminar"|"multiscale"|"hybrid"
    pub mechanisms_bitmap: u16,          // 14-bit mechanism bitmap
    pub experiment_run_id: String,       // Experiment identifier
    pub seed: u64,                       // Random seed for reproducibility
}
```

## Field Reference

### Core Timing
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `step` | u64 | ≥0 | Discrete tick counter |
| `time_ms` | f32 | ≥0 | Continuous simulation time (ms) |

### Laminar Dynamics
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `lfp` | f32 | ℝ | Local Field Potential proxy (weighted population sum) |
| `population_rate_hz` | f32 | ≥0 | Mean firing rate across all populations |
| `kuramoto_r` | f32 | [0,1] | Phase synchrony (Kuramoto order parameter) |
| `l23e_rate` ... `l6i_rate` | f32 | ≥0 | Per-population firing rates (Hz) |

### Neuromodulation
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `da_level` | f32 | [0,1] | Dopamine concentration (normalized) |
| `ach_level` | f32 | [0,1] | Acetylcholine concentration |
| `ne_level` | f32 | [0,1] | Norepinephrine concentration |
| `serotonin_level` | f32 | [0,1] | Serotonin concentration |

### Decoder
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `decoded_probs` | Vec<f32> | Σ=1.0 | Softmax class probabilities (10 classes) |
| `predicted_class` | usize | [0,9] | Argmax class |
| `confidence` | f32 | [0,1] | Max probability |

### Discrete Memory (NEW)
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `anomaly_score` | f32 | [0,1] | TM prediction mismatch (1 - overlap/predicted) |
| `active_columns` | u32 | [0,2048] | Active mini-columns this step |
| `predicted_columns` | u32 | [0,2048] | Predicted mini-columns for next step |
| `prediction_overlap` | f32 | [0,1] | Active ∩ Predicted / Predicted |
| `active_cells` | u32 | ≥0 | Total active cells (columns × cells) |
| `predictive_cells` | u32 | ≥0 | Total predictive cells |
| `num_segments` | u32 | ≥0 | Active distal segments |
| `mean_permanence` | f32 | [0,1] | Mean distal synapse permanence |

### Predictive Coupling (NEW)
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `coupling_active` | bool | - | True if coupling enabled and active |
| `delayed_prediction_step` | i64 | ≥-1 | Source step of delayed prediction (-1 = none) |
| `apical_feedback_current` | f32 | ≥0 | Injected apical current (pA) |
| `coupling_hit_rate` | f32 | [0,1] | Rolling prediction accuracy |

### Plasticity (NEW)
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `stdp_events` | u32 | ≥0 | STDP weight updates this step |
| `consolidation_events` | u32 | ≥0 | DA-gated consolidations this step |
| `structural_changes` | u32 | ≥0 | Pruning + rewiring events |
| `synaptic_scaling_factor` | f32 | >0 | Global homeostatic scaling factor |

### Decoder Extended (NEW)
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `decoder_loss` | f32 | ≥0 | Delta-rule MSE loss |
| `decoder_accuracy` | f32 | [0,1] | Running classification accuracy |
| `decoder_weight_norm` | f32 | ≥0 | L2 norm of decoder weight matrix |

### Provenance (NEW)
| Field | Type | Range | Description |
|-------|------|-------|-------------|
| `configuration` | String | enum | "discrete"\|"laminar"\|"multiscale"\|"hybrid" |
| `mechanisms_bitmap` | u16 | 14-bit | Bitmap of enabled mechanisms |
| `experiment_run_id` | String | - | Experiment identifier |
| `seed` | u64 | ≥0 | Random seed |

## Mechanism Bitmap (14 bits)

| Bit | Mechanism | Mask |
|-----|-----------|------|
| 0 | enable_sdr | 0x0001 |
| 1 | enable_temporal_memory | 0x0002 |
| 2 | enable_anomaly | 0x0004 |
| 3 | enable_laminar | 0x0008 |
| 4 | enable_astrocyte | 0x0010 |
| 5 | enable_gap_junctions | 0x0020 |
| 6 | enable_structural | 0x0040 |
| 7 | enable_synaptic_scaling | 0x0080 |
| 8 | enable_consolidation | 0x0100 |
| 9 | enable_neuromod | 0x0200 |
| 10 | enable_decoder | 0x0400 |
| 11 | enable_coupling | 0x0800 |
| 12 | (reserved) | 0x1000 |
| 13 | surprise_to_dopamine | 0x2000 |

## Export Formats

### CSV Export
Headers match field names exactly. Numeric precision: 6 decimal places.
```csv
step,time_ms,lfp,population_rate_hz,kuramoto_r,da_level,ach_level,ne_level,serotonin_level,predicted_class,confidence,l23e_rate,l23i_rate,l4e_rate,l4i_rate,l5e_rate,l5i_rate,l6e_rate,l6i_rate,anomaly_score,active_columns,predicted_columns,prediction_overlap,active_cells,predictive_cells,num_segments,mean_permanence,coupling_active,delayed_prediction_step,apical_feedback_current,coupling_hit_rate,stdp_events,consolidation_events,structural_changes,synaptic_scaling_factor,decoder_loss,decoder_accuracy,decoder_weight_norm,configuration,mechanisms_bitmap,experiment_run_id,seed
```

### JSON Lines Export
One JSON object per line, matching struct field names.
```json
{"step":100,"time_ms":10.0,"lfp":0.00123,"population_rate_hz":5.2,"kuramoto_r":0.34,"da_level":0.15,...}
```

## Collection & Streaming

### UnifiedTelemetryCollector
```rust
let collector = UnifiedTelemetryCollector::new(10000);  // Max samples
collector.add(sample);
collector.add_metadata("experiment_name", "ablation_01");
collector.export_csv("output.csv")?;
collector.export_jsonl("output.jsonl")?;
```

### UnifiedTelemetryManager (Streaming)
```rust
let manager = UnifiedTelemetryManager::new(
    sample_every: 1,      // Sample every N steps
    max_buffer: 10000     // Ring buffer size
);
manager.update(sample);   // Called each step
```

## Usage in Experiments

```rust
// Experiment runner automatically collects telemetry
let mut runner = ExperimentRunner::new(config)?;
let result = runner.run(None).await?;

// Access collected telemetry
let samples = runner.telemetry_collector.samples();
for sample in samples {
    println!("Step {}: anomaly={:.3}, kuramoto_r={:.3}", 
             sample.step, sample.anomaly_score, sample.kuramoto_r);
}

// Export for analysis
runner.telemetry_collector.export_csv("experiment.csv")?;
runner.telemetry_collector.export_jsonl("experiment.jsonl")?;
```

## Backward Compatibility

- `TelemetrySample` still produced by legacy `Neocortex` engine
- `UnifiedTelemetrySample` extends with `..Default::default()` for new fields
- Conversion: `UnifiedTelemetrySample::from_legacy(legacy_sample, config)`
- CSV/JSONL exports include all fields (new fields = 0/false/empty for legacy)

## Analysis Patterns

### Anomaly Detection
```python
# High anomaly + low prediction_overlap = surprise
df['surprise'] = df['anomaly_score'] > 0.7 & df['prediction_overlap'] < 0.3
```

### Synchrony States
```python
# Kuramoto R > 0.5 = synchronized
df['state'] = df['kuramoto_r'].apply(lambda r: 'sync' if r > 0.5 else 'async')
```

### Coupling Effectiveness
```python
# Coupling hit rate should improve over learning
df_coupled = df[df['coupling_active']]
df_coupled['coupling_hit_rate'].rolling(100).mean().plot()
```

### Mechanism Ablation Comparison
```python
# Group by mechanisms_bitmap
for bitmap, group in df.groupby('mechanisms_bitmap'):
    print(f"Config {bitmap:04x}: mean_anomaly={group['anomaly_score'].mean():.3f}")
```

## References
- Implementation: `crates/spec-ai-core/src/neocortex/telemetry.rs`
- Collection: `crates/spec-ai-core/src/neocortex/experiments.rs`
- Export: `UnifiedTelemetryCollector::export_csv/jsonl`
