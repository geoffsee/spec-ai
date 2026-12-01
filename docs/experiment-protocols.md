# Experiment Protocols: Unified Cortical Architecture

## Overview
Standardized experiment protocols for the unified cortical architecture. All experiments use the `ExperimentRunner` and `ExperimentSuite` infrastructure.

## Common Protocol Elements

### Experiment Configuration
Every experiment uses `ExperimentConfig`:
```rust
pub struct ExperimentConfig {
    pub name: String,
    pub configuration: CorticalConfiguration,
    pub mechanisms: MechanismSwitches,
    pub num_ticks: usize,
    pub input_sequences: Vec<String>,
    pub reward_schedule: HashMap<usize, f32>,
    pub expected_labels: Option<Vec<usize>>,
    pub output_dir: String,
    pub seed: u64,
}
```

### Embeddings
Optional `EmbeddingsClient` for semantic input encoding:
```rust
let embeddings = EmbeddingsClient::new("text-embedding-3-small").await?;
let result = runner.run(Some(&embeddings)).await?;
```

### Telemetry Collection
Automatic collection with configurable sampling:
```rust
let collector = UnifiedTelemetryCollector::new(10000);
collector.add_metadata("protocol", "sequence_learning");
collector.add_metadata("version", "1.0");
```

### Output Artifacts
Every experiment produces:
- `results.json` - `ExperimentResult` summary
- `telemetry.csv` - Full telemetry time series
- `telemetry.jsonl` - Streaming telemetry
- `config.toml` - Experiment configuration used

---

## Protocol 1: Configuration Comparison

### Purpose
Compare all four configurations on identical inputs to characterize capability differences.

### Design
- **Inputs**: Identical sequence for all configurations
- **Ticks**: 100 (configurable)
- **Repetitions**: 10 seeds (configurable)
- **Metric**: Final anomaly, population rate, Kuramoto R, decoder accuracy

### ExperimentSuite API
```rust
let inputs = vec!["A".to_string(), "B".to_string(), "C".to_string()];
let experiments = ExperimentSuite::configuration_comparison(
    inputs,           // Input sequence
    100,              // Ticks per experiment
    "output/comparison".to_string(),
    42                // Base seed
);
// Returns 4 experiments (one per configuration)
```

### Per-Configuration Expectations

| Configuration | Expected Behavior |
|---------------|-------------------|
| Discrete | Low anomaly on learned sequence, high on novel |
| Laminar | Stable oscillations, moderate population rate |
| Multiscale | Decoder learns if supervised, neuromod dynamics |
| Hybrid | Coupling reduces anomaly, apical feedback visible |

### Analysis
```python
# Compare final anomaly across configurations
for config in ['discrete', 'laminar', 'multiscale', 'hybrid']:
    df = pd.read_csv(f'{config}/telemetry.csv')
    print(f"{config}: mean_anomaly={df['anomaly_score'].mean():.3f}")
```

### CLI
```bash
spec-ai experiment compare --inputs "A,B,C" --ticks 100 --seeds 10 --output ./results
```

---

## Protocol 2: Ablation Study

### Purpose
Systematically disable each mechanism to measure its contribution.

### Design
- **Base Configuration**: Hybrid (all mechanisms)
- **Experiments**: 1 full + 14 single-mechanism disables = 15 total
- **Inputs**: Fixed sequence (e.g., "A,B,C,A,B,C")
- **Ticks**: 50 per experiment
- **Seeds**: 5 per ablation (configurable)

### ExperimentSuite API
```rust
let experiments = ExperimentSuite::ablation_study(
    CorticalConfiguration::Hybrid,
    inputs,
    50,
    "output/ablation".to_string(),
    42
);
// Returns 15 experiments
```

### Ablation Matrix

| Experiment | Disabled Mechanism | Expected Effect |
|------------|-------------------|-----------------|
| 0 (full) | None | Baseline |
| 1 | enable_sdr | No discrete encoding |
| 2 | enable_temporal_memory | No sequence prediction |
| 3 | enable_anomaly | No anomaly signal |
| 4 | enable_laminar | No spiking dynamics |
| 5 | enable_astrocyte | No K+ modulation |
| 6 | enable_gap_junctions | No inhibitory coupling |
| 7 | enable_structural | No pruning/rewiring |
| 8 | enable_synaptic_scaling | No homeostasis |
| 9 | enable_consolidation | No DA-gated consolidation |
| 10 | enable_neuromod | No neuromodulators |
| 11 | enable_decoder | No behavioral readout |
| 12 | enable_coupling | No discrete→continuous |
| 13 | (reserved) | - |
| 14 | surprise_to_dopamine | Ablation: surprise→DA |

### Analysis
```python
# Plot mechanism importance
import pandas as pd
results = []
for exp in experiments:
    df = pd.read_csv(f'{exp.name}/telemetry.csv')
    results.append({
        'mechanism': exp.mechanisms_bitmap,
        'mean_anomaly': df['anomaly_score'].mean(),
        'mean_kuramoto_r': df['kuramoto_r'].mean(),
    })
pd.DataFrame(results).to_csv('ablation_summary.csv')
```

### CLI
```bash
spec-ai experiment ablate --config hybrid --inputs "A,B,C,A,B,C" --ticks 50 --seeds 5 --output ./ablation
```

---

## Protocol 3: Sequence Learning

### Purpose
Test sequence learning capacity with repeating patterns.

### Design
- **Pattern**: Repeating sequence (e.g., "A,B,C,D" × 25)
- **Configurations**: Discrete, Hybrid (sequence-capable)
- **Ticks**: 100 (4 cycles)
- **Metric**: Anomaly decrease over cycles, prediction overlap increase

### ExperimentSuite API
```rust
let experiments = ExperimentSuite::sequence_learning(
    "ABCD".to_string(),     // Pattern
    4,                      // Repetitions
    "output/sequence".to_string(),
    42
);
// Returns 2 experiments (Discrete + Hybrid)
```

### Expected Learning Curve
```
Cycle 1: High anomaly (~0.8), low overlap (~0.1)
Cycle 2: Medium anomaly (~0.5), medium overlap (~0.4)
Cycle 3: Low anomaly (~0.2), high overlap (~0.8)
Cycle 4: Very low anomaly (~0.1), very high overlap (~0.95)
```

### Anomaly Reset Test
After learning, inject novel pattern "X,Y,Z" → anomaly should spike.

### Analysis
```python
# Track anomaly per cycle
df['cycle'] = df['step'] // 25
cycle_stats = df.groupby('cycle')['anomaly_score'].mean()
```

### CLI
```bash
spec-ai experiment sequence --pattern "A,B,C,D" --repetitions 4 --ticks 100 --output ./sequence
```

---

## Protocol 4: Anomaly Detection

### Purpose
Test anomaly detection: normal sequence → anomalous sequence.

### Design
- **Phase 1** (ticks 0-49): Normal repeating pattern "A,B,C"
- **Phase 2** (ticks 50-99): Anomalous pattern "X,Y,Z" (never seen)
- **Configurations**: Discrete, Hybrid
- **Metric**: Anomaly score spike at transition, recovery time

### ExperimentSuite API
```rust
let experiments = ExperimentSuite::anomaly_detection(
    vec!["A".to_string(), "B".to_string(), "C".to_string()],  // Normal
    vec!["X".to_string(), "Y".to_string(), "Z".to_string()],  // Anomalous
    "output/anomaly".to_string(),
    42
);
// Returns 2 experiments
```

### Expected Response
```
Ticks 0-49:  Low anomaly (~0.1-0.2), learning normal pattern
Tick 50:     Anomaly spikes (>0.8) on first anomalous input
Ticks 51-55: High anomaly persists
Ticks 56-99: Anomaly may decrease if pattern repeats (new learning)
```

### Metrics
- **Detection Latency**: Ticks from transition to anomaly > 0.7
- **Peak Anomaly**: Maximum anomaly during anomalous phase
- **Recovery Time**: Ticks to return to anomaly < 0.3 (if pattern repeats)

### Analysis
```python
# Detect transition
transition = 50
pre = df[df['step'] < transition]['anomaly_score'].mean()
post = df[df['step'] >= transition]['anomaly_score'].mean()
detection_latency = df[(df['step'] >= transition) & (df['anomaly_score'] > 0.7)]['step'].min() - transition
```

### CLI
```bash
spec-ai experiment anomaly --normal "A,B,C" --anomalous "X,Y,Z" --ticks 100 --output ./anomaly
```

---

## Protocol 5: Reward-Modulated Learning

### Purpose
Test dopamine-modulated plasticity with reward schedule.

### Design
- **Configuration**: Multiscale, Hybrid (require neuromod + decoder)
- **Inputs**: Sequence with rewarded transitions
- **Reward Schedule**: Sparse rewards at specific ticks
- **Metric**: Decoder accuracy improvement, DA dynamics, consolidation events

### ExperimentSuite API
```rust
let mut rewards = HashMap::new();
rewards.insert(10, 1.0);   // Reward at tick 10
rewards.insert(25, 1.0);   // Reward at tick 25
rewards.insert(40, 1.0);   // Reward at tick 40

let experiments = ExperimentSuite::reward_learning(
    inputs,
    rewards,
    "output/reward".to_string(),
    42
);
// Returns 2 experiments (Multiscale + Hybrid)
```

### Reward Schedule Examples

| Schedule | Description |
|----------|-------------|
| `{10: 1.0, 25: 1.0, 40: 1.0}` | Sparse rewards |
| `{i: 0.1 for i in 0..100}` | Dense weak rewards |
| `{50: -1.0}` | Punishment (negative reward) |
| `{}` | No reward (control) |

### Expected Dynamics
- **DA Phasic Response**: Sharp DA increase at reward ticks
- **Consolidation**: Weight changes gated by DA > threshold
- **Decoder Improvement**: Accuracy increases after rewarded transitions
- **Anomaly Reduction**: Predictions improve for rewarded patterns

### Analysis
```python
# Correlate DA with consolidation
df['consolidation'] = df['consolidation_events'] > 0
df['high_da'] = df['da_level'] > 0.5
# Contingency table
```

### CLI
```bash
spec-ai experiment reward --inputs "A,B,C,D" --rewards "10:1.0,25:1.0,40:1.0" --ticks 50 --output ./reward
```

---

## Protocol 6: Custom Experiment (From Config File)

### Purpose
Run arbitrary experiment from TOML/JSON configuration.

### Config File Format (TOML)
```toml
name = "custom_experiment"
configuration = "hybrid"
num_ticks = 200
seed = 12345
output_dir = "./custom_out"

[mechanisms]
enable_sdr = true
enable_temporal_memory = true
enable_anomaly = true
enable_laminar = true
enable_neuromod = true
enable_decoder = true
enable_coupling = true
# ... others

input_sequences = ["A", "B", "C", "D", "E"]
reward_schedule = { 50 = 1.0, 100 = 1.0, 150 = 1.0 }
expected_labels = [0, 1, 2, 3, 4]
```

### CLI
```bash
spec-ai experiment run --config custom.toml --output ./custom_results
```

---

## Reproducibility Requirements

### Mandatory
- [ ] Fixed seed (`seed: u64`)
- [ ] Exact input sequence (`input_sequences: Vec<String>`)
- [ ] Configuration enum (`configuration: CorticalConfiguration`)
- [ ] Mechanism bitmap (`mechanisms: MechanismSwitches`)
- [ ] Timing config (`TimingConfig`)
- [ ] Experiment metadata (`ExperimentMetadata`)

### Recommended
- [ ] Embeddings model version (if used)
- [ ] Hardware/OS info
- [ ] Rust/crate versions (`Cargo.lock`)
- [ ] Random state snapshots (via `UnifiedCortex::snapshot()`)

### Manifest Generation
```rust
// Auto-generated with each experiment
let manifest = ExperimentManifest {
    config: experiment_config.clone(),
    cargo_lock: std::fs::read_to_string("Cargo.lock")?,
    git_commit: git_commit_hash()?,
    timestamp: chrono::Utc::now(),
    hostname: hostname::get()?,
    rust_version: rustc_version()?,
};
```

---

## Statistical Rigor

### Multiple Seeds
- Minimum 5 seeds per condition
- Report mean ± std
- Use same seeds across configurations for paired comparison

### Effect Size
- Cohen's d for pairwise comparisons
- Confidence intervals (95%)

### Correction
- Bonferroni for multiple mechanism ablations (14 comparisons)
- FDR for exploratory analyses

---

## References
- Implementation: `crates/spec-ai-core/src/neocortex/experiments.rs`
- CLI: `crates/spec-ai-cli/src/experiments.rs`
- Config: `crates/spec-ai-core/src/neocortex/unified_config.rs`
