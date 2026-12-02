//! Capture a sequence-learning ablation or check a confirmed regression prefix.
use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spec_ai_neocortex::{ExperimentConfig, ExperimentSuite, UnifiedCortex, UnifiedCorticalConfig};
use std::{env, fs, path::Path};

#[derive(Serialize, Deserialize)]
struct Tick {
    tick: usize,
    input: String,
    expected: Option<usize>,
    observed: Option<usize>,
    confidence: Option<f32>,
    reward: Option<f32>,
    evidence: Value,
}
#[derive(Serialize, Deserialize)]
struct Capture {
    scenario: String,
    run_id: String,
    initial_state: String,
    config: ExperimentConfig,
    ticks: Vec<Tick>,
}
async fn capture(config: ExperimentConfig, length: usize) -> Result<Capture> {
    let setup = UnifiedCorticalConfig::for_configuration(config.configuration)
        .with_mechanisms(config.mechanisms.clone())
        .with_seed(config.seed);
    let mut cortex = UnifiedCortex::new(setup)?;
    let mut ticks = Vec::new();
    for tick in 0..length {
        let input = config
            .input_sequences
            .get(tick)
            .ok_or_else(|| anyhow!("missing input at {tick}"))?
            .clone();
        let reward = config.reward_schedule.get(&tick).copied();
        if let Some(value) = reward {
            cortex.set_reward(value);
        }
        cortex.run_step(&input, None).await?;
        let probs = cortex.decoded_probs();
        let prediction = probs
            .iter()
            .copied()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let sample = cortex.telemetry();
        let evidence = json!({"class_probabilities": probs, "memory": cortex.discrete().map(|d|json!({"anomaly":d.anomaly_score(),"active_columns":d.active_columns().density(),"predicted_columns":d.predicted_columns().density()})), "coupling":cortex.coupling().and(sample.as_ref()).map(|s|json!({"apical_drive_strength":s.apical_drive_strength,"context_gain":s.context_gain})), "population_rate_hz":sample.as_ref().map(|s|s.population_rate_hz), "kuramoto_r":sample.as_ref().map(|s|s.kuramoto_r)});
        ticks.push(Tick {
            tick,
            input,
            expected: config
                .expected_labels
                .as_ref()
                .and_then(|l| l.get(tick))
                .copied(),
            observed: prediction.map(|p| p.0),
            confidence: prediction.map(|p| p.1),
            reward,
            evidence,
        });
    }
    Ok(Capture {
        scenario: config.name.clone(),
        run_id: format!("{:016x}", fastrand::u64(..)),
        initial_state: "fresh-cortex/no-external-embeddings/v1".into(),
        config,
        ticks,
    })
}
#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("demo") => {
            let dir = Path::new(
                args.get(2)
                    .ok_or_else(|| anyhow!("provide output directory"))?,
            );
            fs::create_dir_all(dir)?;
            let mut cfg = ExperimentSuite::sequence_learning(
                vec!["alpha".into(), "beta".into()],
                2,
                dir.display().to_string(),
                42,
            );
            cfg.expected_labels = Some(vec![0, 1, 0, 1]);
            for name in ["baseline", "candidate"] {
                if name == "candidate" {
                    cfg.mechanisms.stdp = false;
                }
                let c = capture(cfg.clone(), cfg.num_ticks).await?;
                let path = dir.join(format!("{name}.behavior.json"));
                let temp = dir.join(format!("{}.partial", c.run_id));
                fs::write(&temp, serde_json::to_vec_pretty(&c)?)?;
                fs::rename(temp, &path)?;
                println!("{}", path.display());
            }
        },
        Some("run") => {
            let cfg: ExperimentConfig = serde_json::from_slice(&fs::read(
                args.get(2)
                    .ok_or_else(|| anyhow!("provide ExperimentConfig JSON"))?,
            )?)?;
            let path = Path::new(
                args.get(3)
                    .ok_or_else(|| anyhow!("provide capture output path"))?,
            );
            let c = capture(cfg.clone(), cfg.num_ticks).await?;
            fs::write(path, serde_json::to_vec_pretty(&c)?)?;
            println!("{}", path.display());
        },
        Some("check") => {
            let fixture: Capture = serde_json::from_slice(&fs::read(
                args.get(2).ok_or_else(|| anyhow!("provide fixture file"))?,
            )?)?;
            ensure!(
                fixture.initial_state == "fresh-cortex/no-external-embeddings/v1"
                    && fixture.scenario == fixture.config.name,
                "unsupported capture provenance"
            );
            let target = fixture
                .ticks
                .last()
                .ok_or_else(|| anyhow!("empty prefix"))?;
            let expected = target
                .expected
                .ok_or_else(|| anyhow!("target needs expected label"))?;
            ensure!(
                fixture.ticks.len() <= fixture.config.num_ticks,
                "prefix exceeds configured run"
            );
            for (i, t) in fixture.ticks.iter().enumerate() {
                ensure!(
                    i == t.tick
                        && fixture.config.input_sequences.get(i) == Some(&t.input)
                        && fixture.config.reward_schedule.get(&i).copied() == t.reward,
                    "invalid prefix at tick {i}"
                );
            }
            let actual = capture(fixture.config, fixture.ticks.len()).await?;
            let observed = actual.ticks.last().and_then(|t| t.observed);
            println!(
                "tick {}: captured {:?}, replayed {:?}, expected {}",
                target.tick, target.observed, observed, expected
            );
            ensure!(observed == Some(expected), "regression expectation failed");
        },
        _ => anyhow::bail!("usage: behavior demo DIRECTORY | check FIXTURE"),
    }
    Ok(())
}
