# Integration Guide: Unified Cortical Architecture

## Overview
Guide for integrating the unified cortical architecture into applications, research workflows, and custom experiments.

## Quick Start

### 1. Add Dependencies
```toml
# Cargo.toml
[dependencies]
spec-ai-core = { workspace = true, features = [] }
spec-ai-config = { workspace = true }
```

### 2. Basic Usage
```rust
use spec_ai_core::neocortex::{
    UnifiedCortex, UnifiedCorticalConfig, CorticalConfiguration,
    MechanismSwitches, TimingConfig
};

#[tokio::main]
async fn main() -> Result<()> {
    // Create configuration
    let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid)
        .with_mechanisms(MechanismSwitches::for_configuration(CorticalConfiguration::Hybrid))
        .with_seed(42)
        .with_timing(TimingConfig::default());
    
    // Build cortex
    let mut cortex = UnifiedCortex::new(config)?;
    
    // Run steps
    for input in ["A", "B", "C", "D"] {
        let output = cortex.run_step(input, None).await?;
        println!("Response: {}", output.response);
        
        // Access telemetry
        if let Some(telemetry) = cortex.telemetry() {
            println!("Anomaly: {:.3}, Kuramoto R: {:.3}", 
                     telemetry.anomaly_score, telemetry.kuramoto_r);
        }
    }
    
    Ok(())
}
```

## Configuration Patterns

### Pattern 1: Minimal Discrete (Fast Inference)
```rust
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Discrete)
    .with_mechanisms(MechanismSwitches {
        enable_sdr: true,
        enable_temporal_memory: true,
        enable_anomaly: true,
        ..Default::default()
    })
    .with_seed(42);
```

### Pattern 2: Biophysical Research (Laminar)
```rust
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Laminar)
    .with_mechanisms(MechanismSwitches {
        enable_laminar: true,
        enable_astrocyte: true,
        enable_gap_junctions: true,
        enable_structural: true,
        enable_synaptic_scaling: true,
        enable_consolidation: true,
        ..Default::default()
    })
    .with_timing(TimingConfig {
        dt_ms: 0.05,  // Higher resolution
        ..Default::default()
    })
    .with_seed(42);
```

### Pattern 3: Reinforcement Learning (Multiscale)
```rust
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Multiscale)
    .with_mechanisms(MechanismSwitches::for_configuration(CorticalConfiguration::Multiscale))
    .with_seed(42);
    
let mut cortex = UnifiedCortex::new(config)?;

// Reward-modulated learning
for (tick, input) in inputs.iter().enumerate() {
    if tick == reward_tick {
        cortex.set_reward(1.0);  // Phasic dopamine
    }
    let output = cortex.run_step(input, embeddings).await?;
}
```

### Pattern 4: Full Integration (Hybrid)
```rust
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid)
    .with_mechanisms(MechanismSwitches::for_configuration(CorticalConfiguration::Hybrid))
    .with_timing(TimingConfig {
        coupling_delay_steps: 5,
        ..Default::default()
    })
    .with_seed(42);
    
let mut cortex = UnifiedCortex::new(config)?;

// Coupling automatically active
// Discrete predictions → apical feedback after 5 steps
```

## Embeddings Integration

### With EmbeddingsClient
```rust
use spec_ai_core::embeddings::EmbeddingsClient;

let embeddings = EmbeddingsClient::new("text-embedding-3-small").await?;

let output = cortex.run_step("semantic input", Some(&embeddings)).await?;
```

### Custom Embeddings
```rust
use spec_ai_core::embeddings::{EmbeddingsClient, EmbeddingsService};
use async_trait::async_trait;

struct MyEmbeddings;
#[async_trait]
impl EmbeddingsService for MyEmbeddings {
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        // Your implementation
    }
}

let embeddings = EmbeddingsClient::with_service("custom", Arc::new(MyEmbeddings));
```

## Telemetry Integration

### Real-time Streaming
```rust
use spec_ai_core::neocortex::telemetry::{UnifiedTelemetryManager, UnifiedTelemetrySample};

let mut manager = UnifiedTelemetryManager::new(1, 1000); // Sample every step

loop {
    let output = cortex.run_step(input, None).await?;
    
    if let Some(telemetry) = cortex.telemetry() {
        manager.update(telemetry.clone());
        
        // Process latest sample
        if let Some(sample) = manager.latest() {
            // Your real-time analysis
            if sample.anomaly_score > 0.8 {
                trigger_alert(sample);
            }
        }
    }
}
```

### Batch Collection
```rust
use spec_ai_core::neocortex::telemetry::UnifiedTelemetryCollector;

let mut collector = UnifiedTelemetryCollector::new(10000);
collector.add_metadata("experiment", "my_experiment");

for input in inputs {
    let output = cortex.run_step(input, None).await?;
    if let Some(telemetry) = cortex.telemetry() {
        collector.add(telemetry.clone());
    }
}

// Export
collector.export_csv("telemetry.csv")?;
collector.export_jsonl("telemetry.jsonl")?;
```

### Analysis Helpers
```rust
// Detect state transitions
let transitions: Vec<usize> = collector.samples()
    .windows(2)
    .enumerate()
    .filter_map(|(i, w)| {
        if w[0].kuramoto_r < 0.5 && w[1].kuramoto_r > 0.5 {
            Some(i)
        } else { None }
    })
    .collect();

// Compute statistics
let mean_anomaly = collector.samples()
    .map(|s| s.anomaly_score)
    .sum::<f32>() / collector.samples().len() as f32;
```

## Experiment Integration

### Running Predefined Suites
```rust
use spec_ai_core::neocortex::experiments::{ExperimentSuite, ExperimentRunner};

let inputs = vec!["A".to_string(), "B".to_string(), "C".to_string()];
let experiments = ExperimentSuite::configuration_comparison(
    inputs, 100, "./results".to_string(), 42
);

for mut exp in experiments {
    let result = exp.run(None).await?;
    println!("{}: anomaly={:.3}", result.experiment_name, result.final_anomaly);
}
```

### Custom Experiment
```rust
use spec_ai_core::neocortex::experiments::{ExperimentConfig, ExperimentRunner};
use std::collections::HashMap;

let mut rewards = HashMap::new();
rewards.insert(10, 1.0);
rewards.insert(50, 1.0);

let config = ExperimentConfig {
    name: "my_experiment".to_string(),
    configuration: CorticalConfiguration::Hybrid,
    mechanisms: MechanismSwitches::for_configuration(CorticalConfiguration::Hybrid),
    num_ticks: 200,
    input_sequences: (0..200).map(|i| format!("item_{}", i % 10)).collect(),
    reward_schedule: rewards,
    expected_labels: Some((0..200).map(|i| i % 10).collect()),
    output_dir: "./my_results".to_string(),
    seed: 12345,
};

let mut runner = ExperimentRunner::new(config)?;
let result = runner.run(None).await?;

// Access collected telemetry
let samples = runner.telemetry_collector.samples();
```

### Config File Experiments
```toml
# experiment.toml
name = "config_experiment"
configuration = "hybrid"
num_ticks = 500
seed = 42
output_dir = "./config_results"

[mechanisms]
enable_sdr = true
enable_temporal_memory = true
enable_anomaly = true
enable_laminar = true
enable_neuromod = true
enable_decoder = true
enable_coupling = true

input_sequences = ["A", "B", "C", "D", "E"]
reward_schedule = { 100 = 1.0, 200 = 1.0, 300 = 1.0 }
expected_labels = [0, 1, 2, 3, 4]
```

```rust
// Load and run
let config_toml = std::fs::read_to_string("experiment.toml")?;
let config: ExperimentConfig = toml::from_str(&config_toml)?;
let mut runner = ExperimentRunner::new(config)?;
let result = runner.run(None).await?;
```

## CLI Integration

### Programmatic CLI
```rust
use spec_ai_cli::experiments::{handle_experiment_command, ExperimentCommands};

let cmd = ExperimentCommands::Compare(CompareConfigsArgs {
    inputs: "A,B,C".to_string(),
    ticks: 100,
    seeds: 10,
    output: "./cli_results".into(),
});

handle_experiment_command(cmd).await?;
```

### Shell Integration
```bash
# Configuration comparison
spec-ai experiment compare --inputs "A,B,C" --ticks 100 --seeds 5 --output ./results

# Ablation study
spec-ai experiment ablate --config hybrid --inputs "A,B,C" --ticks 50 --seeds 5 --output ./ablation

# Sequence learning
spec-ai experiment sequence --pattern "A,B,C,D" --repetitions 4 --ticks 100 --output ./sequence

# Anomaly detection
spec-ai experiment anomaly --normal "A,B,C" --anomalous "X,Y,Z" --ticks 100 --output ./anomaly

# Reward learning
spec-ai experiment reward --inputs "A,B,C,D" --rewards "10:1.0,50:1.0" --ticks 100 --output ./reward

# From config file
spec-ai experiment run --config experiment.toml --output ./config_run

# List available
spec-ai experiment list
```

## Advanced Patterns

### Custom Mechanism Combinations
```rust
// Hybrid without coupling (for comparison)
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid)
    .with_mechanisms(MechanismSwitches {
        enable_coupling: false,  // Disable coupling
        ..MechanismSwitches::for_configuration(CorticalConfiguration::Hybrid)
    });

// Laminar with only structural plasticity
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Laminar)
    .with_mechanisms(MechanismSwitches {
        enable_structural: true,
        enable_synaptic_scaling: false,
        enable_consolidation: false,
        enable_astrocyte: false,
        enable_gap_junctions: false,
        ..MechanismSwitches::for_configuration(CorticalConfiguration::Laminar)
    });
```

### State Inspection
```rust
// Get component states
let discrete_state = cortex.discrete_state();
let laminar_state = cortex.laminar_state();
let coupling_state = cortex.coupling_state();
let decoder_state = cortex.decoder_state();

// Snapshot for checkpointing
let snapshot = cortex.snapshot()?;
std::fs::write("checkpoint.bin", snapshot)?;

// Restore
let mut cortex2 = UnifiedCortex::new(config)?;
cortex2.restore_snapshot(&snapshot)?;
```

### Reward Shaping
```rust
// Continuous reward
cortex.set_reward(reward_value);  // Persists until next set_reward

// Or per-step via run_step (if modified)
// Currently: set_reward before run_step
```

### Parallel Experiments
```rust
use futures::future::join_all;

let configs = vec![
    CorticalConfiguration::Discrete,
    CorticalConfiguration::Laminar,
    CorticalConfiguration::Multiscale,
    CorticalConfiguration::Hybrid,
];

let futures = configs.into_iter().map(|config| async move {
    let cfg = UnifiedCorticalConfig::for_configuration(config).with_seed(42);
    let mut cortex = UnifiedCortex::new(cfg)?;
    // Run experiment...
    cortex.run_step("test", None).await
});

let results = join_all(futures).await;
```

## Error Handling

### Common Errors
```rust
use spec_ai_core::neocortex::unified::UnifiedError;

match UnifiedCortex::new(config) {
    Ok(cortex) => cortex,
    Err(UnifiedError::InvalidConfiguration(msg)) => {
        eprintln!("Config error: {}", msg);
    }
    Err(UnifiedError::ComponentMissing(msg)) => {
        eprintln!("Required component missing: {}", msg);
    }
    Err(UnifiedError::SnapshotMismatch) => {
        eprintln!("Snapshot version mismatch");
    }
    Err(e) => eprintln!("Other error: {}", e),
}
```

### Validation
```rust
// Validate before building
config.validate()?;

// Or let UnifiedCortex::new validate
let cortex = UnifiedCortex::new(config)?;  // Validates internally
```

## Performance Tuning

### Memory Optimization
```rust
// Reduce telemetry buffer for long runs
let collector = UnifiedTelemetryCollector::new(1000);  // Smaller buffer

// Or disable telemetry entirely (not recommended)
let manager = UnifiedTelemetryManager::new(0, 0);  // No sampling
```

### Speed Optimization
```rust
// Larger dt for faster simulation (less accurate)
let config = config.with_timing(TimingConfig {
    dt_ms: 0.2,  // 5x faster than 0.1ms
    ..Default::default()
});

// Disable expensive mechanisms
let mechanisms = MechanismSwitches {
    enable_structural: false,      // Expensive
    enable_gap_junctions: false,   // Expensive
    enable_astrocyte: false,       // Moderate
    ..MechanismSwitches::for_configuration(CorticalConfiguration::Hybrid)
};
```

### Parallelism
```rust
// Use rayon for batch telemetry analysis
use rayon::prelude::*;

let mean_rates: Vec<f32> = collector.samples()
    .par_iter()
    .map(|s| s.population_rate_hz)
    .collect();
```

## Testing Integration

### Unit Test Pattern
```rust
#[cfg(test)]
mod tests {
    use super::*;
    
    #[tokio::test]
    async fn test_my_integration() {
        let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Discrete)
            .with_seed(42);
        let mut cortex = UnifiedCortex::new(config).unwrap();
        
        let output = cortex.run_step("test", None).await.unwrap();
        assert!(!output.response.is_empty());
        
        let telemetry = cortex.telemetry().unwrap();
        assert!(telemetry.anomaly_score >= 0.0);
    }
}
```

### Property-Based Testing
```rust
use proptest::prelude::*;

proptest! {
    #[test]
    fn test_deterministic(seed in any::<u64>()) {
        let config1 = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid).with_seed(seed);
        let config2 = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid).with_seed(seed);
        
        let mut cortex1 = UnifiedCortex::new(config1).unwrap();
        let mut cortex2 = UnifiedCortex::new(config2).unwrap();
        
        for _ in 0..10 {
            let out1 = cortex1.run_step("test", None).await.unwrap();
            let out2 = cortex2.run_step("test", None).await.unwrap();
            prop_assert_eq!(out1.response, out2.response);
        }
    }
}
```

## Troubleshooting

### Issue: High Memory Usage
- Reduce telemetry buffer size
- Disable structural plasticity
- Use smaller network (num_neurons)

### Issue: Slow Simulation
- Increase dt_ms
- Disable gap junctions, astrocytes
- Use Discrete or Laminar config instead of Hybrid

### Issue: Non-Deterministic Results
- Verify same seed used
- Check for unseeded RNG in custom code
- Ensure single-threaded execution

### Issue: Coupling Not Working
- Verify `enable_coupling: true`
- Check `CorticalConfiguration::Hybrid`
- Verify discrete components enabled

### Issue: Decoder Not Training
- Verify `enable_decoder: true`
- Check `expected_labels` provided in experiment
- Ensure L5E population exists (laminar enabled)

## References
- Core API: `crates/spec-ai-neocortex/src/unified.rs`
- Config: `crates/spec-ai-neocortex/src/unified_config.rs`
- Experiments: `crates/spec-ai-neocortex/src/experiments.rs`
- CLI: `crates/spec-ai-cli/src/experiments.rs`
- Telemetry: `crates/spec-ai-neocortex/src/telemetry.rs`
