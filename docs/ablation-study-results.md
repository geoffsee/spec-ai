# Ablation Study Results: Unified Cortical Architecture

## Overview
Systematic ablation of all 14 mechanism switches across four configurations. This document provides the experimental protocol and expected results framework.

## Experimental Design

### Ablation Matrix
| Config | Mechanisms | Experiments | Total |
|--------|------------|-------------|-------|
| Discrete | 3 | 4 (1 full + 3 ablations) | 4 |
| Laminar | 6 | 7 (1 full + 6 ablations) | 7 |
| Multiscale | 9 | 10 (1 full + 9 ablations) | 10 |
| Hybrid | 13 | 14 (1 full + 13 ablations) | 14 |

**Total: 35 experiments per seed**

### Standard Protocol
- **Inputs**: Repeating sequence "A,B,C,A,B,C,A,B,C,A" (100 ticks)
- **Seeds**: 5 per experiment (seeds 42, 43, 44, 45, 46)
- **Output**: Mean ± std across seeds
- **Metrics**: Final anomaly, mean anomaly, population rate, Kuramoto R, decoder accuracy

### Running Ablation Studies
```bash
# Discrete (4 experiments)
spec-ai experiment ablate --config discrete --inputs "A,B,C,A,B,C,A,B,C,A" --ticks 100 --seeds 5 --output ./ablation_discrete

# Laminar (7 experiments)
spec-ai experiment ablate --config laminar --inputs "A,B,C,A,B,C,A,B,C,A" --ticks 100 --seeds 5 --output ./ablation_laminar

# Multiscale (10 experiments)
spec-ai experiment ablate --config multiscale --inputs "A,B,C,A,B,C,A,B,C,A" --ticks 100 --seeds 5 --output ./ablation_multiscale

# Hybrid (14 experiments)
spec-ai experiment ablate --config hybrid --inputs "A,B,C,A,B,C,A,B,C,A" --ticks 100 --seeds 5 --output ./ablation_hybrid
```

## Expected Results Framework

### Discrete Configuration Ablations

| Experiment | Disabled | Expected Anomaly Δ | Expected Overlap Δ | Notes |
|------------|----------|-------------------|-------------------|-------|
| Full | None | Baseline (~0.15) | Baseline (~0.85) | Learns sequence |
| -SDR | enable_sdr | N/A (fails) | N/A | No encoding |
| -TM | enable_temporal_memory | +0.6 | -0.7 | No prediction |
| -Anomaly | enable_anomaly | N/A | N/A | No anomaly signal |

### Laminar Configuration Ablations

| Experiment | Disabled | Expected Rate Δ | Expected Kuramoto R Δ | Notes |
|------------|----------|----------------|----------------------|-------|
| Full | None | ~5 Hz | ~0.3 | Baseline oscillations |
| -Astrocyte | enable_astrocyte | +10% | -0.05 | K+ accumulation |
| -Gap Junctions | enable_gap_junctions | -5% | -0.15 | Less synchrony |
| -Structural | enable_structural | 0% | 0% | Long-term only |
| -Synaptic Scaling | enable_synaptic_scaling | +20% | +0.1 | Runaway excitation |
| -Consolidation | enable_consolidation | 0% | 0% | Long-term only |

### Multiscale Configuration Ablations

| Experiment | Disabled | Expected Decoder Acc Δ | Expected DA Dynamics | Notes |
|------------|----------|------------------------|---------------------|-------|
| Full | None | ~0.75 | Phasic at rewards | Baseline learning |
| -Neuromod | enable_neuromod | -0.4 | Flat | No plasticity gate |
| -Decoder | enable_decoder | N/A | Normal | No readout |
| -Consolidation | enable_consolidation | -0.2 | Normal | Slower learning |
| -Synaptic Scaling | enable_synaptic_scaling | -0.1 | Normal | Instability |
| -Surprise→DA | surprise_to_dopamine | +0.1 | Surprise-driven | Ablation test |

### Hybrid Configuration Ablations

| Experiment | Disabled | Expected Anomaly Δ | Expected Coupling Hit Δ | Notes |
|------------|----------|-------------------|------------------------|-------|
| Full | None | ~0.10 | ~0.70 | Best performance |
| -Coupling | enable_coupling | +0.20 | N/A | No prediction benefit |
| -Decoder | enable_decoder | +0.05 | Normal | No readout |
| -Neuromod | enable_neuromod | +0.15 | -0.2 | No DA gate |
| -TM | enable_temporal_memory | +0.40 | N/A | No discrete pred |
| -Laminar | enable_laminar | N/A | N/A | No continuous |
| -SDR | enable_sdr | N/A | N/A | No encoding |

## Analysis Template

### Statistical Comparison
```python
import pandas as pd
import numpy as np
from scipy import stats

def analyze_ablation(results_dir):
    """Analyze ablation results across configurations."""
    summary = []
    
    for config_dir in ['ablation_discrete', 'ablation_laminar', 
                       'ablation_multiscale', 'ablation_hybrid']:
        for exp_dir in os.listdir(config_dir):
            df = pd.read_csv(f'{config_dir}/{exp_dir}/telemetry.csv')
            result = pd.read_json(f'{config_dir}/{exp_dir}/results.json')
            
            summary.append({
                'config': config_dir.replace('ablation_', ''),
                'experiment': exp_dir,
                'mechanism_disabled': get_disabled_mechanism(exp_dir),
                'mean_anomaly': df['anomaly_score'].mean(),
                'std_anomaly': df['anomaly_score'].std(),
                'mean_kuramoto_r': df['kuramoto_r'].mean(),
                'mean_population_rate': df['population_rate_hz'].mean(),
                'decoder_accuracy': result.get('decoder_accuracy', np.nan),
                'duration_ms': result['duration_ms'],
            })
    
    return pd.DataFrame(summary)

# Effect size calculation
def cohens_d(control, ablation):
    """Calculate Cohen's d for ablation effect."""
    n1, n2 = len(control), len(ablation)
    var1, var2 = np.var(control, ddof=1), np.var(ablation, ddof=1)
    pooled_std = np.sqrt(((n1-1)*var1 + (n2-1)*var2) / (n1+n2-2))
    return (np.mean(ablation) - np.mean(control)) / pooled_std
```

### Visualization
```python
import matplotlib.pyplot as plt
import seaborn as sns

def plot_ablation_heatmap(df):
    """Heatmap of mechanism importance per metric."""
    # Pivot for heatmap
    pivot = df.pivot(index='mechanism_disabled', columns='config', values='mean_anomaly')
    
    plt.figure(figsize=(10, 8))
    sns.heatmap(pivot, annot=True, fmt='.3f', cmap='RdYlGn_r', center=pivot.loc['full'].mean())
    plt.title('Mean Anomaly by Mechanism Ablation')
    plt.tight_layout()
    plt.savefig('ablation_anomaly_heatmap.png')

def plot_mechanism_importance(df):
    """Bar plot of mechanism importance (Cohen's d)."""
    # Calculate effect sizes vs full
    full = df[df['experiment'] == 'full']
    ablations = df[df['experiment'] != 'full']
    
    effects = []
    for _, row in ablations.iterrows():
        control = full[full['config'] == row['config']]
        if len(control) > 0:
            d = cohens_d(
                control['mean_anomaly'].values,
                np.array([row['mean_anomaly']])
            )
            effects.append({
                'config': row['config'],
                'mechanism': row['mechanism_disabled'],
                'cohens_d': d
            })
    
    eff_df = pd.DataFrame(effects)
    eff_df = eff_df.sort_values('cohens_d', ascending=False)
    
    plt.figure(figsize=(10, 6))
    sns.barplot(data=eff_df, x='cohens_d', y='mechanism', hue='config')
    plt.title('Mechanism Importance (Cohen\'s d vs Full)')
    plt.axvline(0, color='black', linestyle='--')
    plt.tight_layout()
    plt.savefig('mechanism_importance.png')
```

## Expected Key Findings

### 1. Coupling is Critical for Hybrid
- **Prediction**: Disabling coupling in Hybrid increases anomaly by ~0.2
- **Reason**: Discrete predictions provide top-down constraint

### 2. Temporal Memory is Core for Sequence Tasks
- **Prediction**: Disabling TM in Discrete/Hybrid increases anomaly by ~0.4-0.6
- **Reason**: No sequence prediction without TM

### 3. Neuromodulation Gates Learning
- **Prediction**: Disabling neuromod in Multiscale/Hybrid reduces decoder accuracy by ~0.4
- **Reason**: No DA-gated plasticity consolidation

### 4. Synaptic Scaling Prevents Instability
- **Prediction**: Disabling scaling increases population rate by ~20%
- **Reason**: Runaway excitation without homeostasis

### 5. Gap Junctions Enhance Synchrony
- **Prediction**: Disabling gap junctions reduces Kuramoto R by ~0.15
- **Reason**: Less inhibitory coordination

### 6. Structural Plasticity is Long-Term
- **Prediction**: No effect at 100 ticks, significant at 1000+ ticks
- **Reason**: Pruning/rewiring requires extended time

### 7. Surprise→DA Ablation Tests Credit Assignment
- **Prediction**: surprise_to_dopamine improves anomaly detection but hurts reward learning
- **Reason**: Surprise drives exploration, reward drives exploitation

## Report Template

```markdown
# Ablation Study Report: [Configuration]

## Summary
- Configuration: [Discrete/Laminar/Multiscale/Hybrid]
- Date: [Date]
- Seeds: [5 seeds: 42-46]
- Total experiments: [4/7/10/14]

## Results Table
| Experiment | Disabled Mechanism | Mean Anomaly | Std Anomaly | Mean Kuramoto R | Decoder Acc |
|------------|-------------------|--------------|-------------|-----------------|-------------|
| full | None | 0.15 | 0.02 | 0.32 | 0.75 |
| ablation_1 | enable_temporal_memory | 0.72 | 0.05 | - | - |

## Effect Sizes
| Mechanism | Cohen's d (Anomaly) | Cohen's d (Kuramoto R) | Cohen's d (Decoder Acc) |
|-----------|---------------------|------------------------|-------------------------|
| enable_temporal_memory | 2.8 | - | - |
| enable_coupling | 1.5 | 0.8 | 0.3 |

## Key Findings
1. [Finding 1 with evidence]
2. [Finding 2 with evidence]

## Statistical Significance
- Bonferroni-corrected α = 0.05/14 = 0.0036
- Significant mechanisms (p < 0.0036): [list]

## Visualizations
- ablation_anomaly_heatmap.png
- mechanism_importance.png
- learning_curves.png
```

## References
- Protocol: `docs/experiment-protocols.md#protocol-2-ablation-study`
- Implementation: `crates/spec-ai-core/src/neocortex/experiments.rs`
- CLI: `crates/spec-ai-cli/src/experiments.rs`
