# Capability Matrix: Unified Cortical Architecture

## Overview
This matrix documents the capabilities of each configuration in the unified cortical architecture.

## Configuration Capabilities

| Capability | Discrete | Laminar | Multiscale | Hybrid |
|------------|----------|---------|------------|--------|
| **Sequence Memory** | ✅ Full | ❌ | ❌ | ✅ Full |
| SDR Encoding | ✅ | ❌ | ❌ | ✅ |
| Temporal Memory | ✅ | ❌ | ❌ | ✅ |
| Anomaly Detection | ✅ | ❌ | ❌ | ✅ |
| Mini-column Pooling | ✅ | ❌ | ❌ | ✅ |
| Distal Segments | ✅ | ❌ | ❌ | ✅ |
| Permanence Learning | ✅ | ❌ | ❌ | ✅ |
| **Spiking Dynamics** | ❌ | ✅ Full | ✅ Full | ✅ Full |
| 6-Layer Microcircuit | ❌ | ✅ | ✅ | ✅ |
| 8 Populations (L23E, L23I, L4E, L4I, L5E, L5I, L6E, L6I) | ❌ | ✅ | ✅ | ✅ |
| Two-Compartment Pyramidal | ❌ | ✅ | ✅ | ✅ |
| Dendritic Integration | ❌ | ✅ | ✅ | ✅ |
| **Oscillation Analysis** | ❌ | ✅ Full | ✅ Full | ✅ Full |
| Kuramoto Synchrony (R) | ❌ | ✅ | ✅ | ✅ |
| LFP Proxy | ❌ | ✅ | ✅ | ✅ |
| Population Rate Tracking | ❌ | ✅ | ✅ | ✅ |
| **Neuromodulation** | ❌ | ❌ | ✅ Full | ✅ Full |
| Dopamine (DA) | ❌ | ❌ | ✅ | ✅ |
| Acetylcholine (ACh) | ❌ | ❌ | ✅ | ✅ |
| Norepinephrine (NE) | ❌ | ❌ | ✅ | ✅ |
| Serotonin (5-HT) | ❌ | ❌ | ✅ | ✅ |
| Three-Factor Plasticity | ❌ | ❌ | ✅ | ✅ |
| **Behavioral Decoding** | ❌ | ❌ | ✅ Full | ✅ Full |
| Delta-Rule Readout (L5E) | ❌ | ❌ | ✅ | ✅ |
| Supervised Training | ❌ | ❌ | ✅ | ✅ |
| Confidence Estimation | ❌ | ❌ | ✅ | ✅ |
| **Predictive Coupling** | ❌ | ❌ | ❌ | ✅ Full |
| Discrete→Continuous Prediction | ❌ | ❌ | ❌ | ✅ |
| Apical Feedback Injection | ❌ | ❌ | ❌ | ✅ |
| Configurable Delay Buffer | ❌ | ❌ | ❌ | ✅ |
| Separate Reward/Surprise | ❌ | ❌ | ❌ | ✅ |
| **Structural Plasticity** | ❌ | ✅ | ✅ | ✅ |
| Synaptic Pruning | ❌ | ✅ | ✅ | ✅ |
| Causal Rewiring | ❌ | ✅ | ✅ | ✅ |
| Motif Detection | ❌ | ✅ | ✅ | ✅ |
| **Astrocyte Modulation** | ❌ | ✅ | ✅ | ✅ |
| K+ Clearance | ❌ | ✅ | ✅ | ✅ |
| Pathological Detection | ❌ | ✅ | ✅ | ✅ |
| Gap Junctions | ❌ | ✅ | ✅ | ✅ |
| **Telemetry** | ✅ Full | ✅ Full | ✅ Full | ✅ Full |
| 35+ Unified Fields | ✅ | ✅ | ✅ | ✅ |
| CSV Export | ✅ | ✅ | ✅ | ✅ |
| JSONL Streaming | ✅ | ✅ | ✅ | ✅ |
| **Experiment Support** | ✅ | ✅ | ✅ | ✅ |
| Configuration Comparison | ✅ | ✅ | ✅ | ✅ |
| Ablation Studies (14) | ✅ | ✅ | ✅ | ✅ |
| Sequence Learning | ✅ | ❌ | ❌ | ✅ |
| Anomaly Detection | ✅ | ❌ | ❌ | ✅ |
| Reward Learning | ❌ | ❌ | ✅ | ✅ |

## Mechanism Switches (14 Total)

| Switch | Discrete | Laminar | Multiscale | Hybrid | Description |
|--------|----------|---------|------------|--------|
| enable_sdr | ✅ | ❌ | ❌ | ✅ | Sparse Distributed Representation encoding |
| enable_temporal_memory | ✅ | ❌ | ❌ | ✅ | HTM-style temporal memory |
| enable_anomaly | ✅ | ❌ | ❌ | ✅ | Anomaly detection on predictions |
| enable_laminar | ❌ | ✅ | ✅ | ✅ | Spiking microcircuit simulation |
| enable_neuromod | ❌ | ❌ | ✅ | ✅ | Four neuromodulator systems |
| enable_decoder | ❌ | ❌ | ✅ | ✅ | Delta-rule behavioral readout |
| enable_coupling | ❌ | ❌ | ❌ | ✅ | Discrete→Continuous predictive coupling |
| enable_astrocyte | ❌ | ✅ | ✅ | ✅ | Astrocyte K+ modulation |
| enable_gap_junctions | ❌ | ✅ | ✅ | ✅ | Electrical coupling between inhibitory |
| enable_structural | ❌ | ✅ | ✅ | ✅ | Synaptic pruning & rewiring |
| enable_synaptic_scaling | ❌ | ✅ | ✅ | ✅ | Homeostatic synaptic scaling |
| enable_consolidation | ❌ | ✅ | ✅ | ✅ | Dopamine-gated consolidation |
| enable_metaplasticity | ❌ | ✅ | ✅ | ✅ | Sliding plasticity threshold |
| surprise_to_dopamine | ❌ | ❌ | ✅* | ✅* | Ablation: surprise drives DA (not standard) |

*Ablation-only flag - not enabled in standard configurations

## Configuration Defaults

### Discrete (Minimal)
- Components: SDR + TM + Anomaly
- Mechanisms: 3 enabled
- Timing: 1ms/tick, no refractory
- Memory: ~10k mini-columns, 4 cells each

### Laminar (Biophysical)
- Components: 6-layer spiking circuit
- Mechanisms: 6 enabled (laminar + structural + astrocyte)
- Timing: 0.1ms/dt, 2ms refractory
- Memory: ~10k neurons, conductance-based synapses

### Multiscale (Learning)
- Components: Laminar + Neuromod + Decoder
- Mechanisms: 9 enabled
- Timing: 0.1ms/dt, neuromodulator decay τ=200ms
- Memory: Laminar + decoder weights (10 classes)

### Hybrid (Full Integration)
- Components: All + Coupling
- Mechanisms: 13 enabled (all except surprise_to_dopamine)
- Timing: 1ms/tick discrete, 0.1ms continuous, 5-step coupling delay
- Memory: Full combined state

## Performance Characteristics

| Metric | Discrete | Laminar | Multiscale | Hybrid |
|--------|----------|---------|------------|--------|
| Tick Latency (est.) | ~0.1ms | ~2ms | ~3ms | ~4ms |
| Memory Footprint | ~50MB | ~200MB | ~250MB | ~300MB |
| Parallelizable | High | Medium | Medium | Low (coupling) |
| Deterministic (seeded) | ✅ | ✅ | ✅ | ✅ |

## Experiment Coverage

| Experiment Type | Configurations Tested |
|-----------------|----------------------|
| Configuration Comparison | All 4 |
| Ablation Studies | All 4 (15 each = 60 total) |
| Sequence Learning | Discrete, Hybrid |
| Anomaly Detection | Discrete, Hybrid |
| Reward Learning | Multiscale, Hybrid |

## References
- Implementation: `crates/spec-ai-core/src/neocortex/unified_config.rs`
- Experiments: `crates/spec-ai-core/src/neocortex/experiments.rs`
- CLI: `crates/spec-ai-cli/src/experiments.rs`
