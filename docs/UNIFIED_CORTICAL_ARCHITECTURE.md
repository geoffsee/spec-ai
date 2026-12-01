# Unified Cortical Architecture Specification

**Phase 2 Deliverable** — Architecture Specification & Data-Flow Diagrams  
**Based on**: Phase 1 Capability Matrix (NEOCORTEX_CAPABILITY_MATRIX.md)  
**Status**: Draft for Review

---

## 1. Overview

This specification defines a **composable cortical architecture** in which four configurations operate independently or cooperatively:

| Configuration | Components | Purpose |
|---------------|------------|---------|
| **discrete** | SDR Encoder + Temporal Memory + Anomaly Detector | Pure discrete sequence memory & prediction |
| **laminar** | Continuous Laminar Microcircuit (existing Neocortex core) | Electrophysiological dynamics only |
| **multiscale** | Laminar + Neuromodulation + Astrocytes + Decoder (existing full) | Biophysical learning & decoding |
| **hybrid** | Discrete + Laminar + Multiscale integrated | Combined predictive processing |

**Design Principle**: Each mechanism has an independent enable switch for ablation studies. No mechanism is hardcoded as "always on."

---

## 2. Mathematical Foundations

### 2.1 Time Synchronization Contract

The fundamental synchronization primitive:

```
┌─────────────────────────────────────────────────────────────────┐
│                    TIME DOMAIN MAPPING                          │
├─────────────────────────────────────────────────────────────────┤
│                                                                 │
│  Discrete Domain (Sequence Ticks)     Continuous Domain (Sim)  │
│  ═══════════════════════════════       ═════════════════════    │
│                                                                 │
│  t_d ∈ ℕ (tick index)               t_c ∈ ℝ⁺ (ms)              │
│  Δt_d = 1 tick                      Δt_c = dt_ms = 1.0 ms       │
│                                                                 │
│  Mapping: t_c = t_d × T_tick                                    │
│  where T_tick = sim_steps_per_tick × dt_ms                      │
│                                                                 │
│  Default: T_tick = 100 steps × 1.0ms = 100ms per sequence tick  │
│                                                                 │
└─────────────────────────────────────────────────────────────────┘
```

**Configuration Parameters**:

```rust
pub struct TimingConfig {
    /// Discrete sequence tick duration (ms)
    pub tick_duration_ms: f32,           // = sim_steps_per_tick * dt_ms
    /// Continuous simulation steps per discrete tick
    pub sim_steps_per_tick: usize,       // Default: 100
    /// Apical feedback latency (sim steps)
    pub apical_feedback_delay_steps: usize,  // Default: 5
    /// Decoder update frequency (sim steps)
    pub decoder_update_interval: usize,  // Default: 10
}
```

### 2.2 Data Transformations (Every Hop Documented)

```
┌────────────────────────────────────────────────────────────────────────────┐
│                        COMPLETE DATA FLOW PIPELINE                         │
├────────────────────────────────────────────────────────────────────────────┤
│                                                                            │
│  INPUT                                                                     │
│  ────                                                                     │
│  Text/String  ──embed──►  ℝ^D (embedding)  ──project+sparsify──►  ℝ^N_L4  │
│                           (D=384)                    (N_L4=64, k≈6)       │
│                                                                            │
│  DISCRETE SEQUENCE MEMORY (when enabled)                                   │
│  ────────────────────────────────────────────                              │
│  ℝ^N_L4 (sparse)  ──SDR encode──►  SDR (binary, w bits on)               │
│  SDR  ──TM compute──►  Predicted SDR (t+1)  ──decode──►  Predictive Ctx   │
│       ▲                                                         │         │
│       │                    Anomaly Score ←────────────────────┘         │
│       └──── Active Columns (context) ←─────────────────────────────────┘  │
│                                                                            │
│  CONTINUOUS LAMINAR MICROCIRCUIT                                           │
│  ────────────────────────────────────                                      │
│  Feedforward:  L4  ──(p=0.3)──►  L2/3  ──(p=0.2)──►  L5 (soma)           │
│  Feedback:     L5  ──(p=0.15)──►  L2/3 (apical)                          │
│  Recurrent:    L2/3↔L2/3, L5↔L5, E↔I per layer                           │
│                                                                            │
│  PREDICTIVE MODULATION (hybrid only)                                       │
│  ──────────────────────────────────                                        │
│  Predictive Context (from TM)  ──gain──►  Apical Drive (nS)              │
│       │                                                                  │
│       └──► L2/3 & L5 excitatory apical compartments                      │
│            (modulates NMDA/AMPA conductance on apical)                    │
│                                                                            │
│  NEUROMODULATION                                                           │
│  ────────────────                                                           │
│  Dopamine:  Reward signal  ──three-factor──►  STDP Consolidation          │
│  Astrocyte: K⁺ influx  ──buffer──►  E_leak, E_K  ──►  Neuron excitability │
│  Endocann:  Post-synaptic V  ──retrograde──►  Pre-synaptic release prob   │
│                                                                            │
│  STRUCTURAL PLASTICITY                                                     │
│  ────────────────────────                                                  │
│  Weight < prune_thresh  ──►  Prune                                        │
│  Causal motifs (pre→post spike)  ──►  Sprout new connections             │
│                                                                            │
│  DECODER (BEHAVIORAL READOUT)                                              │
│  ─────────────────────────────                                             │
│  L5 Excitatory Rates  ──linear──►  Logits  ──softmax──►  Class Probs     │
│       ▲                                                                  │
│       │              Supervised: target  ──delta──►  Weight Update        │
│       └──────────── RL: reward  ──policy grad──►  Weight Update (NEW)    │
│                                                                            │
│  OUTPUT                                                                    │
│  ─────                                                                     │
│  Class Probs  ──argmax──►  Predicted Label  ──map──►  Text Response      │
│  Confidence = max(probs)                                                   │
│  Anomaly Flag = (anomaly_score > threshold)                               │
│                                                                            │
└────────────────────────────────────────────────────────────────────────────┘
```

### 2.3 Key Mathematical Transformations

| Transformation | Formula | Parameters |
|----------------|---------|------------|
| **Embedding → L4 Drive** | `drive_i = embedding[j] × scale` for j ∈ projection(i) | `scale=10.0 nS`, top-k sparsity |
| **SDR Encoding** | `SDR[k] = 1` if `drive_k` in top-w | `w = sparsity × N_L4 ≈ 6` |
| **TM Prediction** | `predicted[t+1] = ∪_segments active_segments(t)` | Distal segments, θ=0.5 activation |
| **Anomaly Score** | `A = 1 - |predicted ∩ actual| / |predicted ∪ actual|` | Jaccard distance |
| **Predictive Context → Apical** | `I_apical = gain × anomaly_modulated_context` | `gain ∈ [0,1]`, modulated by confidence |
| **LFP** | `LFP = (1/N) Σ_i I_transmembrane,i` | Mean transmembrane current |
| **Kuramoto R** | `R = |(1/N) Σ_j exp(iφ_j)|` | `φ_j = phase(V_soma,j)` |
| **Fano Factor** | `F = Var(spike_count) / E[spike_count]` | Sliding window (1s default) |
| **Decoder Forward** | `logits_c = b_c + Σ_i w_ci × rate_i` | L5 exc rates as features |
| **Decoder Update (sup.)** | `w_ci ← w_ci + lr × (target_c - p_c) × rate_i` | Delta rule, weight decay |
| **STDP Trace Update** | `pre_trace ← pre_trace·exp(-dt/τ_pre) + δ_pre` | τ_pre=20ms, τ_post=20ms |
| **STDP Eligibility** | `elig ← elig·exp(-dt/τ_elig) + A+·pre - A-·post` | τ_elig=500ms |
| **Consolidation** | `Δw = elig × dopamine × (1 if dopamine>θ else 0)` | Three-factor rule |
| **Synaptic Scaling** | `w ← w × exp((target - actual) × dt / τ_scaling)` | τ_scaling=10s, target=5Hz |
| **Astrocyte K⁺** | `dk_out/dt = -uptake·(k_out - k_base) + influx - pump` | GHK for E_leak, Nernst for E_K |

---

## 3. Four Configurations Specification

### 3.1 Configuration Enum

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CorticalConfiguration {
    /// Discrete sequence memory only (SDR + TM + Anomaly)
    Discrete,
    /// Continuous laminar microcircuit only (spiking dynamics)
    Laminar,
    /// Multiscale biophysical (laminar + neuromod + decoder)
    Multiscale,
    /// Hybrid: all three integrated with predictive coupling
    Hybrid,
}

impl Default for CorticalConfiguration {
    fn default() -> Self { Self::Multiscale }
}
```

### 3.2 Mechanism Enable Switches (for Ablation)

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MechanismSwitches {
    // Discrete mechanisms
    pub discrete_sequence_memory: bool,      // SDR + TM
    pub anomaly_detection: bool,             // Anomaly score computation
    
    // Continuous mechanisms  
    pub predictive_apical_feedback: bool,    // Top-down apical modulation
    pub dopamine_modulation: bool,           // Three-factor plasticity
    pub astrocyte_buffering: bool,           // K+ homeostasis
    pub stdp: bool,                          // STDP eligibility traces
    pub structural_plasticity: bool,         // Pruning + sprouting
    pub endocannabinoid_signaling: bool,     // Retrograde signaling
    pub metaplasticity: bool,                // Sliding threshold
    
    // Decoder mechanisms
    pub decoder_training: bool,              // Supervised delta rule
    pub decoder_rl_training: bool,           // RL-compatible updates (NEW)
    
    // Coupling mechanisms (hybrid only)
    pub discrete_to_continuous_coupling: bool,  // Context → apical drive
    pub surprise_to_dopamine: bool,             // Surprise ≠ reward (separation)
}

impl Default for MechanismSwitches {
    fn default() -> Self {
        Self {
            discrete_sequence_memory: true,
            anomaly_detection: true,
            predictive_apical_feedback: true,
            dopamine_modulation: true,
            astrocyte_buffering: true,
            stdp: true,
            structural_plasticity: true,
            endocannabinoid_signaling: true,
            metaplasticity: true,
            decoder_training: true,
            decoder_rl_training: false,  // Off by default
            discrete_to_continuous_coupling: true,
            surprise_to_dopamine: false,  // CRITICAL: surprise ≠ reward
        }
    }
}
```

### 3.3 Configuration Profiles

```rust
impl MechanismSwitches {
    pub fn for_configuration(config: CorticalConfiguration) -> Self {
        match config {
            CorticalConfiguration::Discrete => Self {
                discrete_sequence_memory: true,
                anomaly_detection: true,
                predictive_apical_feedback: false,
                dopamine_modulation: false,
                astrocyte_buffering: false,
                stdp: false,
                structural_plasticity: false,
                endocannabinoid_signaling: false,
                metaplasticity: false,
                decoder_training: false,
                decoder_rl_training: false,
                discrete_to_continuous_coupling: false,
                surprise_to_dopamine: false,
            },
            CorticalConfiguration::Laminar => Self {
                discrete_sequence_memory: false,
                anomaly_detection: false,
                predictive_apical_feedback: true,
                dopamine_modulation: false,
                astrocyte_buffering: false,
                stdp: true,
                structural_plasticity: false,
                endocannabinoid_signaling: false,
                metaplasticity: false,
                decoder_training: false,
                decoder_rl_training: false,
                discrete_to_continuous_coupling: false,
                surprise_to_dopamine: false,
            },
            CorticalConfiguration::Multiscale => Self {
                discrete_sequence_memory: false,
                anomaly_detection: false,
                predictive_apical_feedback: true,
                dopamine_modulation: true,
                astrocyte_buffering: true,
                stdp: true,
                structural_plasticity: true,
                endocannabinoid_signaling: true,
                metaplasticity: true,
                decoder_training: true,
                decoder_rl_training: false,
                discrete_to_continuous_coupling: false,
                surprise_to_dopamine: false,
            },
            CorticalConfiguration::Hybrid => Self::default(),  // All enabled
        }
    }
}
```

---

## 4. Eight-Fold Separation (Hard Boundaries)

The following **never blur together** in design, code, or data:

| # | Separation | Implementation Enforcement |
|---|------------|----------------------------|
| 1 | **Sensory Input** vs **Predictive Context** | Separate drive arrays: `ff_drive` (L4) vs `fb_drive` (L2/3,L5 apical) |
| 2 | **Predictive Context** vs **Prediction Error** | Error = `actual - predicted` computed in TM, not in continuous dynamics |
| 3 | **Prediction Error** vs **Anomaly/Surprise** | Anomaly = Jaccard(pred, actual); Surprise = -log P(actual\|context) |
| 4 | **Anomaly/Surprise** vs **External Reward** | **Hard rule**: `surprise_to_dopamine = false` by default. Reward only from environment. |
| 5 | **External Reward** vs **Cortical Plasticity** | Reward → dopamine → STDP consolidation (three-factor). No direct weight change. |
| 6 | **Cortical Plasticity** vs **Decoder Training** | Separate weight matrices. Decoder reads L5 rates; never writes to synapses. |
| 7 | **Decoder Training** vs **Behavioral Output** | Output = argmax(decoder); training target comes from environment, not output. |
| 8 | **Behavioral Output** vs **Sensory Input** | Output feeds back only via discrete memory (if enabled), never directly to L4. |

**Leak Prevention Architecture**:

```
┌────────────────────────────────────────────────────────────────┐
│                    LEAK PREVENTION BARRIERS                    │
├────────────────────────────────────────────────────────────────┤
│                                                                │
│  FUTURE STIMULUS  ──────X──────►  PREDICTION (blocked)        │
│       │                                                     │  │
│       │  TARGET LABEL  ────X──────►  DECODER TRAINING       │  │
│       │        (only at training time,                     │  │
│       │         never during prediction)                   │  │
│       │                                                     │  │
│       ▼                                                     ▼  │
│  ┌─────────────┐                                    ┌─────────┐ │
│  │   ENCODER   │                                    │ DECODER │ │
│  │  (no access │                                    │(targets  │ │
│  │  to targets)│                                    │ only at  │ │
│  └─────────────┘                                    │train time)│
│       │                                             └─────────┘ │
│       ▼                                                      ▼  │
│  ┌─────────────────────────────────────────────────────────┐   │
│  │              CORTICAL COLUMN (continuous)               │   │
│  │  • No access to future stimuli                          │   │
│  │  No access to target labels                             │   │
│  │  Predictive context from DISCRETE MEMORY only (past)   │   │
│  └─────────────────────────────────────────────────────────┘   │
│                                                                │
└────────────────────────────────────────────────────────────────┘
```

---

## 5. Unified Architecture Data Structures

### 5.1 Main Configuration

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedCorticalConfig {
    /// Which configuration to run
    pub configuration: CorticalConfiguration,
    
    /// Fine-grained mechanism switches (overrides configuration preset)
    pub mechanisms: MechanismSwitches,
    
    /// Timing contract
    pub timing: TimingConfig,
    
    /// Existing biophysical config (for laminar/multiscale/hybrid)
    pub biophysical: BiophysicalConfig,
    
    /// Discrete memory config (for discrete/hybrid)
    pub discrete: DiscreteMemoryConfig,
    
    /// Decoder config
    pub decoder: DecoderConfig,
    
    /// Coupling gains (hybrid only)
    pub coupling: CouplingConfig,
    
    /// Experimental metadata
    pub experiment: ExperimentMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscreteMemoryConfig {
    /// SDR sparsity (fraction of bits on)
    pub sparsity: f32,              // Default: 0.02 (2%)
    /// SDR dimensions
    pub sdr_dimensions: usize,      // Default: 2048
    /// Active bits per SDR
    pub active_bits: usize,         // Default: 40
    /// Temporal memory: segments per cell
    pub segments_per_cell: usize,   // Default: 8
    /// TM: synapses per segment
    pub synapses_per_segment: usize, // Default: 16
    /// TM: activation threshold
    pub segment_threshold: usize,   // Default: 8
    /// TM: learning threshold
    pub learning_threshold: usize,  // Default: 12
    /// Anomaly threshold (Jaccard)
    pub anomaly_threshold: f32,     // Default: 0.5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouplingConfig {
    /// Predictive context → apical drive gain
    pub context_to_apical_gain: f32,      // Default: 2.0 nS
    /// Anomaly modulation of gain (0=ignore, 1=full)
    pub anomaly_gain_modulation: f32,     // Default: 0.5
    /// Confidence modulation of gain
    pub confidence_gain_modulation: f32,  // Default: 1.0
    /// Delay steps for apical feedback
    pub apical_delay_steps: usize,        // Default: 5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExperimentMetadata {
    /// Run identifier
    pub run_id: String,
    /// Random seed
    pub seed: u64,
    /// Configuration name
    pub configuration_name: String,
    /// Mechanism enablement bitmap
    pub mechanisms_bitmap: u16,
    /// Checkpoint lineage (parent run_id)
    pub parent_run_id: Option<String>,
    /// Git commit hash
    pub git_commit: Option<String>,
    /// Timestamp
    pub timestamp: String,
}
```

### 5.2 Core State (Unified)

```rust
pub struct UnifiedCortex {
    /// Configuration (immutable after creation)
    config: UnifiedCorticalConfig,
    
    /// Continuous laminar microcircuit (always present for laminar/multiscale/hybrid)
    laminar: Option<Neocortex>,
    
    /// Discrete sequence memory (present for discrete/hybrid)
    discrete: Option<DiscreteSequenceMemory>,
    
    /// Decoder (present for multiscale/hybrid)
    decoder: Option<OnlineDecoder>,
    
    /// Coupling state (hybrid only)
    coupling: Option<CouplingState>,
    
    /// Current simulation step (continuous)
    sim_step: u64,
    
    /// Current discrete tick
    discrete_tick: u64,
    
    /// Telemetry collector
    telemetry: TelemetryCollector,
    
    /// Experiment metadata
    experiment: ExperimentMetadata,
}
```

### 5.3 Discrete Sequence Memory (NEW - to be implemented)

```rust
/// Sparse Distributed Representation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SDR {
    /// Indices of active bits (sorted)
    pub active_indices: Vec<usize>,
    /// Total dimensions
    pub dimensions: usize,
    /// Number of active bits
    pub density: usize,
}

impl SDR {
    pub fn overlap(&self, other: &SDR) -> usize {
        // Count intersection of active bits
    }
    pub fn jaccard(&self, other: &SDR) -> f32 {
        let inter = self.overlap(other) as f32;
        let union = (self.density + other.density - self.overlap(other)) as f32;
        if union == 0.0 { 1.0 } else { inter / union }
    }
}

/// Temporal Memory Cell with Distal Segments
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TMCell {
    /// Distal dendritic segments
    pub segments: Vec<TMSegment>,
    /// Current predictive state (this cell predicts next)
    pub predictive: bool,
    /// Active state (this cell active now)
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TMSegment {
    /// Synapses: (presynaptic_cell_idx, permanence)
    pub synapses: Vec<(usize, f32)>,
    /// Segment active (enough connected synapses active)
    pub active: bool,
    /// Segment matching (enough synapses active for learning)
    pub matching: bool,
}

/// Discrete Sequence Memory Engine
pub struct DiscreteSequenceMemory {
    config: DiscreteMemoryConfig,
    /// Column of cells (each cell = minicolumn)
    cells: Vec<TMCell>,
    /// Current active columns (SDR)
    active_columns: SDR,
    /// Predicted columns for next tick
    predicted_columns: SDR,
    /// Anomaly score for current transition
    anomaly_score: f32,
    /// Previous active columns (for learning)
    prev_active_columns: Option<SDR>,
    /// RNG for stochastic operations
    rng: fastrand::Rng,
}

impl DiscreteSequenceMemory {
    pub fn new(config: DiscreteMemoryConfig, seed: u64) -> Self { ... }
    
    /// Process one discrete tick: encode input, predict, learn, compute anomaly
    pub fn tick(&mut self, input_sdr: &SDR) -> DiscreteOutput { ... }
    
    /// Get predictive context for continuous coupling
    pub fn get_predictive_context(&self) -> PredictiveContext { ... }
    
    /// Get anomaly score
    pub fn anomaly_score(&self) -> f32 { self.anomaly_score }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscreteOutput {
    pub predicted_sdr: SDR,
    pub anomaly_score: f32,
    pub active_columns: SDR,
    pub predictive_columns: SDR,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictiveContext {
    /// Predicted active columns (normalized to [0,1] per L4 neuron)
    pub predicted_pattern: Vec<f32>,  // Length = L4 excitatory count
    /// Confidence in prediction (0-1)
    pub confidence: f32,
    /// Anomaly level (0-1)
    pub anomaly: f32,
}
```

### 5.4 Coupling State (Hybrid Only)

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouplingState {
    /// Pending apical drive from discrete prediction
    pending_apical_drive: Vec<f32>,  // Length = L2/3+L5 excitatory
    /// Steps until apical drive applies (delay line)
    apical_delay_line: VecDeque<Vec<f32>>,
    /// Last discrete tick's predictive context
    last_predictive_context: Option<PredictiveContext>,
    /// Surprise signal (separate from reward)
    surprise: f32,
    /// External reward (from environment)
    reward: f32,
}

impl CouplingState {
    pub fn new(l23_l5_exc_count: usize, delay_steps: usize) -> Self {
        Self {
            pending_apical_drive: vec![0.0; l23_l5_exc_count],
            apical_delay_line: VecDeque::from(vec![vec![0.0; l23_l5_exc_count]; delay_steps]),
            last_predictive_context: None,
            surprise: 0.0,
            reward: 0.0,
        }
    }
    
    /// Called each discrete tick: compute apical drive from predictive context
    pub fn update_from_discrete(&mut self, context: &PredictiveContext, gain: f32) {
        // Map predicted columns to L2/3+L5 apical drive
        // Apply confidence and anomaly modulation
        let modulated_gain = gain * context.confidence * (1.0 - context.anomaly * 0.5);
        // ... projection logic ...
        self.apical_delay_line.push_back(computed_drive);
    }
    
    /// Called each sim step: pop delayed apical drive
    pub fn step(&mut self) -> Vec<f32> {
        self.apical_delay_line.pop_front().unwrap_or_default()
    }
    
    /// Set external reward (environment)
    pub fn set_reward(&mut self, reward: f32) {
        self.reward = reward.clamp(-1.0, 1.0);
    }
    
    /// Get dopamine signal (three-factor: surprise ≠ reward)
    pub fn dopamine(&self, config: &MechanismSwitches) -> f32 {
        if config.surprise_to_dopamine {
            // DEPRECATED PATH - only for ablation comparison
            (self.surprise + self.reward).clamp(0.0, 1.0)
        } else {
            // CORRECT PATH - reward only
            self.reward.max(0.0)
        }
    }
}
```

---

## 6. Simulation Loop (Unified)

```rust
impl UnifiedCortex {
    /// Run one agent interaction step
    pub async fn run_step(&mut self, input: &str, embeddings: Option<&EmbeddingsClient>) 
        -> Result<AgentOutput> 
    {
        // 1. Encode input to L4 drive
        let ff_drive = self.encode_input(input, embeddings).await?;
        
        // 2. If discrete enabled: process discrete tick
        let discrete_output = if let Some(discrete) = &mut self.discrete {
            let input_sdr = self.drive_to_sdr(&ff_drive)?;
            Some(discrete.tick(&input_sdr))
        } else { None };
        
        // 3. If hybrid: update coupling from discrete output
        if let (Some(coupling), Some(disc_out)) = (&mut self.coupling, &discrete_output) {
            let context = self.discrete.as_ref().unwrap().get_predictive_context();
            coupling.update_from_discrete(&context, self.config.coupling.context_to_apical_gain);
        }
        
        // 4. Run continuous simulation steps
        let sim_steps = self.config.timing.sim_steps_per_tick;
        let mut final_result = StepResult::default();
        
        for sim_step in 0..sim_steps {
            // 4a. Get apical drive from coupling (hybrid)
            let fb_drive = if let Some(coupling) = &mut self.coupling {
                coupling.step()
            } else {
                vec![0.0; self.get_fb_drive_len()]
            };
            
            // 4b. Apply drives
            if let Some(laminar) = &mut self.laminar {
                laminar.set_ff_drive(&ff_drive);
                laminar.set_fb_drive(&fb_drive);
            }
            
            // 4c. Step continuous dynamics
            if let Some(laminar) = &mut self.laminar {
                final_result = laminar.step();
            }
            
            // 4d. Update telemetry
            self.collect_telemetry(sim_step, &final_result);
        }
        
        // 5. Update decoder (if enabled)
        if let (Some(decoder), Some(laminar)) = (&mut self.decoder, &self.laminar) {
            self.update_decoder(decoder, laminar)?;
        }
        
        // 6. Compute surprise (separate from reward!)
        if let Some(coupling) = &mut self.coupling {
            if let Some(disc_out) = &discrete_output {
                coupling.surprise = disc_out.anomaly_score;
            }
        }
        
        // 7. Decode output
        let response = self.decode_output(&final_result).await?;
        
        Ok(AgentOutput { response, ... })
    }
}
```

---

## 7. Telemetry Extensions (Phase 4 Preview)

### 7.1 Extended Telemetry Sample

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedTelemetrySample {
    // Existing fields (from NeocortexTelemetry)
    pub step: u64,
    pub time_ms: f32,
    pub lfp: f32,
    pub kuramoto_r: f32,
    pub population_rate_hz: f32,
    pub mean_v_soma: f32,
    pub mean_v_apical: f32,
    pub fano_factor: f32,
    pub decoded_probs: Vec<f32>,
    pub dopamine: f32,
    pub k_out_mm: f32,
    pub e_leak_mv: f32,
    
    // NEW: Discrete memory fields
    pub discrete_tick: u64,
    pub predicted_label: i64,
    pub confidence: f32,
    pub anomaly_score: f32,
    pub surprise: f32,
    pub reward: f32,
    pub active_columns_count: usize,
    pub predicted_columns_count: usize,
    pub predictive_confidence: f32,
    
    // NEW: Coupling fields
    pub apical_drive_strength: f32,
    pub context_gain: f32,
    
    // NEW: Plasticity fields
    pub stdp_ltp_count: u64,
    pub stdp_ltd_count: u64,
    pub weight_change_mean: f32,
    pub weight_change_std: f32,
    pub structural_pruned: usize,
    pub structural_sprouted: usize,
    
    // NEW: Decoder fields
    pub decoder_accuracy: f32,
    pub decoder_weight_norm: f32,
    
    // Provenance
    pub run_id: String,
    pub seed: u64,
    pub configuration: String,
    pub mechanisms_bitmap: u16,
    pub parent_run_id: Option<String>,
}
```

### 7.2 Raw vs Derived Distinction

```rust
impl UnifiedTelemetrySample {
    /// Raw measurements (directly observed)
    pub fn raw_fields(&self) -> Vec<(&str, f32)> {
        vec![
            ("lfp", self.lfp),
            ("kuramoto_r", self.kuramoto_r),
            ("population_rate_hz", self.population_rate_hz),
            ("mean_v_soma", self.mean_v_soma),
            ("mean_v_apical", self.mean_v_apical),
            ("fano_factor", self.fano_factor),
            ("dopamine", self.dopamine),
            ("k_out_mm", self.k_out_mm),
            ("e_leak_mv", self.e_leak_mv),
            ("anomaly_score", self.anomaly_score),
            ("surprise", self.surprise),
            ("reward", self.reward),
            ("apical_drive_strength", self.apical_drive_strength),
        ]
    }
    
    /// Derived statistics (computed from raw)
    pub fn derived_fields(&self) -> Vec<(&str, f32)> {
        vec![
            ("confidence", self.confidence),
            ("predictive_confidence", self.predictive_confidence),
            ("context_gain", self.context_gain),
            ("decoder_accuracy", self.decoder_accuracy),
            ("weight_change_mean", self.weight_change_mean),
        ]
    }
}
```

---

## 8. Experimental Run Provenance

Every run carries metadata for reproducibility:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunProvenance {
    pub run_id: String,
    pub seed: u64,
    pub configuration: CorticalConfiguration,
    pub mechanisms: MechanismSwitches,
    pub git_commit: String,
    pub timestamp: DateTime<Utc>,
    pub parent_run_id: Option<String>,  // For checkpoint lineage
    pub checkpoint_step: Option<u64>,   // If restored from checkpoint
}
```

**Storage**: New `experiment_runs` table in DuckDB with foreign key to `neocortex_telemetry`.

---

## 9. Implementation Phases

| Phase | Scope | Deliverable |
|-------|-------|-------------|
| **2a** | Discrete Sequence Memory module | `discrete_memory.rs` with SDR, TM, Anomaly |
| **2b** | Coupling infrastructure | `coupling.rs` with delay line, gain modulation |
| **2c** | UnifiedCortex orchestrator | `unified.rs` with four configurations |
| **2d** | Mechanism switches integration | All existing code paths respect switches |
| **2e** | Extended telemetry schema | Migration 0011 + updated `NeocortexTelemetry` |
| **2f** | Experiment metadata & provenance | `experiment_runs` table, run_id propagation |
| **2g** | Configuration validation | Validate all four configs + switch combinations |

---

## 10. Validation Checklist (Phase 2 Gate)

Before Phase 3 implementation begins, verify:

- [ ] Timing contract mathematically specified and documented
- [ ] All 8 separations have hard code boundaries (not conventions)
- [ ] Surprise ≠ reward structurally enforced (not just config)
- [ ] No future stimulus or target labels reach prediction path
- [ ] Four configurations independently testable
- [ ] All 12 mechanism switches have clear on/off semantics
- [ ] Discrete→Continuous mapping function specified
- [ ] Telemetry schema captures raw vs derived distinction
- [ ] Checkpoint/restore includes discrete memory + coupling state
- [ ] RNG state management specified for all components

---

## 11. Files to Create/Modify (Phase 3 Implementation Plan)

### New Files
```
crates/spec-ai-core/src/neocortex/
├── discrete_memory.rs      # SDR + Temporal Memory + Anomaly
├── coupling.rs             # Discrete→Continuous coupling
├── unified.rs              # UnifiedCortex orchestrator
├── unified_config.rs       # UnifiedCorticalConfig + switches
└── experiment.rs           # Run provenance, metadata
```

### Modified Files
```
crates/spec-ai-core/src/neocortex/
├── mod.rs                  # Export new modules
├── core.rs                 # Respect mechanism switches in step()
├── agent_adapter.rs        # Use UnifiedCortex instead of Neocortex
├── telemetry.rs            # Extended TelemetrySample
└── persistence.rs          # Extended snapshot/checkpoint
```

```
crates/spec-ai-config/src/
├── neocortex/config.rs     # Add UnifiedCorticalConfig re-export
├── persistence/migrations/0011_extended_telemetry.sql
└── persistence/models/neocortex_telemetry.rs  # Extended model
```

---

*End of Phase 2 Specification. Ready for review before Phase 3 implementation.*
