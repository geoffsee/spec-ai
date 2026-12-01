# Architecture Decision Record: Unified Cortical Architecture

## Status
Accepted

## Context
The spec-ai codebase contained three independently implemented cortical models:
1. **Discrete Sequence Memory** - SDR + Temporal Memory + Anomaly Detection (HTM-inspired)
2. **Continuous Laminar Microcircuit** - Biophysically-constrained spiking neural network with 6 layers, 8 populations
3. **Multiscale Neuromodulation** - Laminar + dopamine/acetylcholine/norepinephrine/serotonin systems + behavioral decoder

These models shared no common infrastructure, had incompatible interfaces, and could not be composed or compared experimentally.

## Decision
Implement a **unified cortical architecture** with four independently testable configurations:

| Configuration | Components | Use Case |
|---------------|------------|----------|
| **Discrete** | SDR + TM + Anomaly | Pure sequence memory, fast inference |
| **Laminar** | Spiking microcircuit | Biophysical dynamics, oscillation analysis |
| **Multiscale** | Laminar + Neuromod + Decoder | Learning with reward, behavioral readout |
| **Hybrid** | All + Predictive Coupling | Full integration, discrete→continuous prediction |

### Key Architectural Principles
1. **Optional Components**: Each configuration instantiates only required components (no dead code)
2. **Mechanism Switches**: 14 boolean flags enable ablation studies via bitmap provenance
3. **Reward/Surprise Separation**: Only reward drives dopamine; surprise→dopamine is ablation-only
4. **Predictive Coupling**: Discrete predictions → apical feedback with configurable delay (default 5 steps)
3. **Snapshot/Restore**: Full checkpointing for all components enabling reproducibility

## Consequences

### Positive
- Single unified API (`UnifiedCortex`) replaces three incompatible interfaces
- Four configurations enable controlled comparison experiments
- 14 mechanism switches enable systematic ablation studies (15 experiments per config)
- Unified telemetry (35+ fields) enables cross-configuration analysis
- Experiment harness automates configuration comparison, ablation, sequence learning, anomaly detection, reward learning
- Full reproducibility via seed, timing config, experiment metadata, mechanism bitmap

### Negative
- Increased complexity in unified orchestrator
- Optional component pattern requires careful None handling
- Configuration validation needed to prevent invalid combinations

## Alternatives Considered

### Alternative 1: Separate Crates with Common Traits
Rejected: Would not enable joint simulation or predictive coupling between discrete and continuous.

### Alternative 2: Single Monolithic Model with All Features
Rejected: Violates "independently testable" requirement; makes ablation studies difficult.

### Alternative 3: Composition via Message Passing
Rejected: Adds latency and complexity; shared memory is more efficient for tight coupling.

## Related Decisions
- ADR-002: Telemetry Schema Design
- ADR-003: Experiment Protocol Standardization
- ADR-004: Configuration Validation Rules

## References
- `crates/spec-ai-neocortex/src/unified.rs`
- `crates/spec-ai-neocortex/src/unified_config.rs`
- `crates/spec-ai-neocortex/src/experiments.rs`
