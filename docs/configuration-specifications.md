# Configuration Specifications: Unified Cortical Architecture

## Overview
Detailed specifications for each of the four independently testable cortical configurations.

---

## 1. Discrete Configuration

### Purpose
Pure sequence memory using Sparse Distributed Representations (SDR) and Temporal Memory (TM) with anomaly detection. Optimized for fast, discrete-time sequence learning and prediction.

### Components
- **SDR Encoder**: Converts scalar/category inputs to sparse binary vectors (2% sparsity)
- **Temporal Memory**: Mini-column based sequence memory with distal segments
- **Anomaly Detector**: Computes anomaly score from prediction mismatch

### Configuration Parameters

```rust
pub struct DiscreteMemoryConfig {
    // SDR Parameters
    pub input_dimensions: usize = 2048,      // Input vector size
    pub active_bits: usize = 41,             // 2% sparsity
    
    // Mini-column Parameters
    pub num_columns: usize = 2048,           // Mini-columns
    pub cells_per_column: usize = 4,         // Cells per mini-column
    
    // Temporal Memory Parameters
    pub max_segments_per_cell: usize = 128,  // Distal segments per cell
    pub max_synapses_per_segment: usize = 32, // Synapses per segment
    pub permanence_inc: f32 = 0.1,           // Permanence increment
    pub permanence_dec: f32 = 0.05,          // Permanence decrement
    pub connected_permanence: f32 = 0.5,     // Connection threshold
    pub min_threshold: usize = 10,           // Min active synapses to predict
    pub activation_threshold: usize = 12,    // Min active synapses to activate
    
    // Anomaly Parameters
    pub anomaly_window: usize = 100,         // Rolling window for anomaly
}
```

### Mechanism Switches (3)
| Switch | Default | Description |
|--------|---------|-------------|
| `enable_sdr` | true | SDR encoding of inputs |
| `enable_temporal_memory` | true | Temporal memory learning |
| `enable_anomaly` | true | Anomaly score computation |

### Timing Contract
- **Tick Duration**: 1.0 ms (discrete time steps)
- **Refractory**: None (instantaneous update)
- **Deterministic**: Yes (given seed)

### Input/Output
- **Input**: String (encoded to SDR via hashing)
- **Output**: 
  - `predicted_sdr`: Vec<u32> (active column indices)
  - `anomaly_score`: f32 [0,1]
  - `active_columns`: Vec<usize>

### State
- **Active Columns**: Current SDR (2% sparsity)
- **Predicted Columns**: TM prediction for next step
- **Cell States**: Active/predictive per cell
- **Segment Permanences**: Learned distal connections

### Snapshot Format
```json
{
  "type": "DiscreteMemory",
  "version": 1,
  "active_columns": [...],
  "predictive_cells": [...],
  "segments": [...],
  "permanences": [...],
  "anomaly_history": [...]
}
```

---

## 2. Laminar Configuration

### Purpose
Biophysically-constrained continuous-time spiking microcircuit simulating a cortical column with 6 layers and 8 populations.

### Components
- **Neocortex Core**: 6-layer, 8-population spiking network
- **Neuron Model**: Two-compartment pyramidal (somatic + apical) + single-compartment interneurons
- **Synapses**: Conductance-based (AMPA, NMDA, GABA_A, GABA_B) with STDP
- **Structural Plasticity**: Pruning, rewiring, motif detection
- **Astrocyte Modulation**: K+ clearance, pathological detection
- **Gap Junctions**: Inhibitory-inhibitory electrical coupling

### Configuration Parameters

```rust
pub struct BiophysicalConfig {
    // Network Architecture
    pub num_neurons: usize = 10000,          // Total neurons
    pub layer_sizes: [usize; 6] = [2000, 2000, 1500, 1500, 1500, 1500],
    pub ei_ratio: f32 = 0.8,                 // Excitatory/Inhibitory ratio
    
    // Neuron Parameters
    pub cm: f32 = 200.0,                     // Membrane capacitance (pF)
    pub gl: f32 = 10.0,                      // Leak conductance (nS)
    pub vl: f32 = -70.0,                     // Leak potential (mV)
    pub vt: f32 = -50.0,                     // Spike threshold (mV)
    pub vr: f32 = -60.0,                     // Reset potential (mV)
    pub tau_ref: f32 = 2.0,                  // Refractory period (ms)
    
    // Dendritic (Apical) Compartment
    pub apical_cm: f32 = 50.0,
    pub apical_gl: f32 = 5.0,
    pub coupling_conductance: f32 = 1.0,     // Soma-apical coupling
    
    // Synapse Parameters
    pub tau_ampa: f32 = 2.0,
    pub tau_nmda: f32 = 100.0,
    pub tau_gaba_a: f32 = 5.0,
    pub tau_gaba_b: f32 = 150.0,
    pub nmda_mg_block: f32 = 1.0,
    
    // STDP Parameters
    pub stdp_tau_plus: f32 = 20.0,
    pub stdp_tau_minus: f32 = 20.0,
    pub stdp_a_plus: f32 = 0.01,
    pub stdp_a_minus: f32 = 0.012,
    
    // Structural Plasticity
    pub pruning_threshold: f32 = 0.01,
    pub rewiring_probability: f32 = 0.001,
    pub motif_detection_window: usize = 1000,
    
    // Astrocyte
    pub astrocyte_tau_k: f32 = 100.0,
    pub pathological_k_threshold: f32 = 8.0,
    
    // Gap Junctions
    pub gap_junction_conductance: f32 = 0.5,
}
```

### Mechanism Switches (6)
| Switch | Default | Description |
|--------|---------|-------------|
| `enable_laminar` | true | Spiking microcircuit |
| `enable_astrocyte` | true | Astrocyte K+ modulation |
| `enable_gap_junctions` | true | Inhibitory electrical coupling |
| `enable_structural` | true | Pruning & rewiring |
| `enable_synaptic_scaling` | true | Homeostatic scaling |
| `enable_consolidation` | true | DA-gated consolidation |

### Timing Contract
- **Integration dt**: 0.1 ms
- **Refractory**: 2.0 ms (pyramidal), 1.0 ms (interneuron)
- **Spike Communication**: Event-driven with delay (0.5-2.0 ms)
- **Deterministic**: Yes (given seed, fixed dt)

### Input/Output
- **Input**: Feedforward current injection to L4 (pA)
- **Output**:
  - `population_rates`: [8] f32 (Hz per population)
  - `lfp`: f32 (Local Field Potential proxy)
  - `kuramoto_r`: f32 [0,1] (phase synchrony)
  - `spike_raster`: Optional spike times

### State
- **Membrane Potentials**: Somatic + apical per neuron
- **Synaptic Conductances**: AMPA, NMDA, GABA_A, GABA_B per synapse
- **STDP Traces**: Pre/post eligibility traces
- **Structural State**: Synapse weights, connectivity, motifs

### Snapshot Format
```json
{
  "type": "Laminar",
  "version": 1,
  "neurons": [...],
  "synapses": [...],
  "astrocyte_state": {...},
  "gap_junctions": [...],
  "structural_state": {...}
}
```

---

## 3. Multiscale Configuration

### Purpose
Laminar microcircuit enhanced with four neuromodulator systems and behavioral decoder for reward-modulated learning and readout.

### Components
- **All Laminar components** (6-layer spiking + structural + astrocyte + gap junctions)
- **Neuromodulation**: Four neuromodulator systems with volume transmission
- **Decoder**: Delta-rule readout from L5 excitatory population

### Neuromodulator Systems

| Modulator | Source | Targets | Effect | Decay τ |
|-----------|--------|---------|--------|---------|
| Dopamine (DA) | VTA/SNc | L2/3, L5 | Three-factor plasticity gate, consolidation | 200 ms |
| Acetylcholine (ACh) | Basal forebrain | All layers | Attention gain, NMDA unblock | 500 ms |
| Norepinephrine (NE) | Locus coeruleus | All layers | Arousal, signal-to-noise | 1000 ms |
| Serotonin (5-HT) | Raphe nuclei | All layers | Gain control, plasticity modulation | 2000 ms |

### Configuration Parameters

```rust
pub struct NeuromodConfig {
    // Global
    pub volume_transmission: bool = true,
    pub baseline_da: f32 = 0.1,
    pub baseline_ach: f32 = 0.1,
    pub baseline_ne: f32 = 0.1,
    pub baseline_5ht: f32 = 0.1,
    
    // Dopamine
    pub da_tau: f32 = 200.0,
    pub da_reward_scale: f32 = 1.0,
    pub da_consolidation_threshold: f32 = 0.5,
    
    // Acetylcholine
    pub ach_tau: f32 = 500.0,
    pub ach_attention_gain: f32 = 2.0,
    
    // Norepinephrine
    pub ne_tau: f32 = 1000.0,
    pub ne_arousal_gain: f32 = 1.5,
    
    // Serotonin
    pub serotonin_tau: f32 = 2000.0,
    pub serotonin_plasticity_mod: f32 = 0.5,
}
```

### Decoder Configuration

```rust
pub struct DecoderConfig {
    pub num_classes: usize = 10,
    pub learning_rate: f32 = 0.01,
    pub source_population: Population = L5E,
    pub readout_window: usize = 10,  // Ticks to average
    pub confidence_threshold: f32 = 0.7,
}
```

### Mechanism Switches (9 = Laminar 6 + 3 new)
| Switch | Default | Description |
|--------|---------|-------------|
| `enable_laminar` | true | Base spiking circuit |
| `enable_astrocyte` | true | Astrocyte modulation |
| `enable_gap_junctions` | true | Gap junctions |
| `enable_structural` | true | Structural plasticity |
| `enable_synaptic_scaling` | true | Synaptic scaling |
| `enable_consolidation` | true | DA-gated consolidation |
| `enable_neuromod` | true | Four neuromodulators |
| `enable_decoder` | true | Delta-rule readout |
| `surprise_to_dopamine` | false | Ablation: surprise→DA |

### Timing Contract
- **Integration dt**: 0.1 ms (same as Laminar)
- **Neuromodulator Update**: Every 1 ms (coarser)
- **Decoder Update**: Every 1 ms (supervised)
- **Deterministic**: Yes

### Input/Output
- **Input**: Feedforward current + optional reward signal
- **Output**: All Laminar outputs +:
  - `decoded_probs`: [num_classes] f32 (softmax)
  - `predicted_class`: usize
  - `confidence`: f32
  - `modulator_levels`: {da, ach, ne, 5ht}

### State
- All Laminar state +
- **Modulator Concentrations**: Per-layer volume transmission
- **Decoder Weights**: [num_classes × L5E_neurons] f32
- **Eligibility Traces**: Three-factor plasticity traces

### Snapshot Format
```json
{
  "type": "Multiscale",
  "version": 1,
  "laminar": {...},
  "neuromodulators": {...},
  "decoder": {...}
}
```

---

## 4. Hybrid Configuration

### Purpose
Full integration of all three models with predictive coupling: discrete sequence predictions drive continuous apical feedback.

### Components
- **All Discrete components** (SDR + TM + Anomaly)
- **All Multiscale components** (Laminar + Neuromod + Decoder)
- **Coupling Layer**: Predictive coupling with delay buffer

### Coupling Mechanism

```
Discrete TM Prediction (t) 
    → Delay Buffer (5 steps default)
    → Apical Feedback Current (t+5)
    → Laminar Apical Compartments
    → Modulates L5/L6 Pyramidal Activity
    → Influences Population Dynamics
    → Affects Decoder Readout
```

### Coupling Configuration

```rust
pub struct CouplingConfig {
    pub delay_steps: usize = 5,              // Prediction delay
    pub feedback_strength: f32 = 10.0,       // Apical current (pA)
    pub target_layers: Vec<Layer> = [L5, L6], // Target pyramidal layers
    pub prediction_weight: f32 = 1.0,        // SDR→current scaling
    pub surprise_gate: bool = true,          // Gate by anomaly
    pub reward_gate: bool = false,           // Optional reward gating
}
```

### Mechanism Switches (13 = Multiscale 9 + Discrete 3 + Coupling 1)
| Switch | Default | Description |
|--------|---------|-------------|
| `enable_sdr` | true | SDR encoding |
| `enable_temporal_memory` | true | Temporal memory |
| `enable_anomaly` | true | Anomaly detection |
| `enable_laminar` | true | Spiking circuit |
| `enable_astrocyte` | true | Astrocytes |
| `enable_gap_junctions` | true | Gap junctions |
| `enable_structural` | true | Structural plasticity |
| `enable_synaptic_scaling` | true | Synaptic scaling |
| `enable_consolidation` | true | DA consolidation |
| `enable_neuromod` | true | Neuromodulators |
| `enable_decoder` | true | Behavioral decoder |
| `enable_coupling` | true | Predictive coupling |
| `surprise_to_dopamine` | false | Ablation only |

### Timing Contract
- **Discrete Tick**: 1.0 ms
- **Continuous dt**: 0.1 ms (10 sub-steps per discrete tick)
- **Coupling Delay**: 5 discrete ticks (configurable)
- **Deterministic**: Yes (seeded sub-step RNG)

### Input/Output
- **Input**: String (discrete) + optional reward
- **Output**: All Multiscale outputs +:
  - `coupling_active`: bool
  - `delayed_prediction`: Vec<usize> (active columns from t-5)
  - `apical_feedback_current`: f32 (injected current)

### State
- All Discrete state + All Multiscale state +
- **Coupling Buffer**: Ring buffer of discrete predictions
- **Coupling Statistics**: Hit/miss rates, feedback magnitude

### Snapshot Format
```json
{
  "type": "Hybrid",
  "version": 1,
  "discrete": {...},
  "multiscale": {...},
  "coupling": {...}
}
```

---

## Configuration Creation API

```rust
// Create from preset
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Discrete);
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Laminar);
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Multiscale);
let config = UnifiedCorticalConfig::for_configuration(CorticalConfiguration::Hybrid);

// Customize mechanisms
let config = config.with_mechanisms(MechanismSwitches {
    enable_sdr: true,
    enable_temporal_memory: true,
    enable_anomaly: false,  // Disable anomaly
    // ...
});

// Customize timing
let config = config.with_timing(TimingConfig {
    dt_ms: 0.1,
    discrete_tick_ms: 1.0,
    coupling_delay_steps: 5,
});

// Set experiment metadata
let config = config.with_experiment_metadata(ExperimentMetadata {
    run_id: "exp-001".to_string(),
    description: "Ablation: no anomaly".to_string(),
    tags: vec!["ablation".to_string()],
});

// Build cortex
let cortex = UnifiedCortex::new(config)?;
```

---

## Validation Rules

| Rule | Enforcement |
|------|-------------|
| Discrete requires enable_sdr | Compile-time (config validation) |
| Temporal memory requires SDR | Runtime (UnifiedCortex::new) |
| Coupling requires Discrete + Laminar | Runtime |
| Decoder requires Laminar (L5E) | Runtime |
| Neuromod requires Laminar | Runtime |
| Structural requires Laminar | Runtime |
| Astrocyte requires Laminar | Runtime |
| Gap junctions requires Laminar | Runtime |

---

## References
- Implementation: `crates/spec-ai-core/src/neocortex/unified_config.rs`
- Components: `discrete_memory.rs`, `unified.rs`, `coupling.rs`
- Experiments: `crates/spec-ai-core/src/neocortex/experiments.rs`
