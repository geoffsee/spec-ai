//! CLI commands for running neocortex experiments

#[path = "routing_experiment.rs"]
mod routing_experiment;

#[path = "novelty_experiment.rs"]
mod novelty_experiment;

use anyhow::Result;
use clap::{Args, Subcommand};
use spec_ai_core::embeddings::EmbeddingsClient;
use spec_ai_core::neocortex::experiments::{ExperimentConfig, ExperimentRunner, ExperimentSuite};
use spec_ai_core::neocortex::{CorticalConfiguration, EmbeddingProvider, MechanismSwitches};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::fs;

#[derive(Debug, Subcommand)]
pub enum ExperimentCommands {
    /// Run a single experiment from config file
    Run(RunExperimentArgs),
    /// Run configuration comparison (all 4 configs)
    Compare(CompareConfigsArgs),
    /// Run ablation study
    Ablate(AblationArgs),
    /// Run sequence learning experiment
    Sequence(SequenceLearningArgs),
    /// Run anomaly detection experiment
    Anomaly(AnomalyDetectionArgs),
    /// Run reward learning experiment
    Reward(RewardLearningArgs),
    /// Compare fast/main routers offline without LLMs or network access
    Routing(routing_experiment::RoutingArgs),
    /// Compare online novelty signals offline for memory recall decisions
    Novelty(novelty_experiment::NoveltyArgs),
    /// List available experiment types
    List,
}

#[derive(Debug, Args)]
pub struct RunExperimentArgs {
    /// Path to experiment config file (TOML/JSON)
    #[arg(short, long)]
    config: PathBuf,

    /// Override output directory
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Embeddings model to use
    #[arg(long)]
    embeddings: Option<String>,
}

#[derive(Debug, Args)]
pub struct CompareConfigsArgs {
    /// Input sequences (one per line from file, or comma-separated)
    #[arg(short, long)]
    inputs: String,

    /// Number of ticks
    #[arg(short, long, default_value = "100")]
    ticks: usize,

    /// Output directory
    #[arg(short, long, default_value = "experiment_results/comparison")]
    output: PathBuf,

    /// Random seed
    #[arg(long, default_value = "42")]
    seed: u64,
}

#[derive(Debug, Args)]
pub struct AblationArgs {
    /// Base configuration to ablate
    #[arg(short, long, default_value = "hybrid")]
    config: String,

    /// Input sequences
    #[arg(short, long)]
    inputs: String,

    /// Number of ticks
    #[arg(short, long, default_value = "50")]
    ticks: usize,

    /// Output directory
    #[arg(short, long, default_value = "experiment_results/ablation")]
    output: PathBuf,

    /// Random seed
    #[arg(long, default_value = "42")]
    seed: u64,
}

#[derive(Debug, Args)]
pub struct SequenceLearningArgs {
    /// Sequence to repeat (comma-separated)
    #[arg(short, long)]
    sequence: String,

    /// Number of repetitions
    #[arg(short, long, default_value = "10")]
    repetitions: usize,

    /// Output directory
    #[arg(short, long, default_value = "experiment_results/sequence")]
    output: PathBuf,

    /// Random seed
    #[arg(long, default_value = "42")]
    seed: u64,
}

#[derive(Debug, Args)]
pub struct AnomalyDetectionArgs {
    /// Normal sequence (comma-separated)
    #[arg(short, long)]
    normal: String,

    /// Anomalous input
    #[arg(short, long)]
    anomaly: String,

    /// Number of normal repetitions
    #[arg(long, default_value = "20")]
    normal_count: usize,

    /// Output directory
    #[arg(short, long, default_value = "experiment_results/anomaly")]
    output: PathBuf,

    /// Random seed
    #[arg(long, default_value = "42")]
    seed: u64,
}

#[derive(Debug, Args)]
pub struct RewardLearningArgs {
    /// Input sequences (comma-separated)
    #[arg(short, long)]
    inputs: String,

    /// Reward schedule as JSON (tick:reward)
    #[arg(short, long)]
    rewards: String,

    /// Output directory
    #[arg(short, long, default_value = "experiment_results/reward")]
    output: PathBuf,

    /// Random seed
    #[arg(long, default_value = "42")]
    seed: u64,
}

pub async fn handle_experiment_command(cmd: ExperimentCommands) -> Result<()> {
    match cmd {
        ExperimentCommands::Run(args) => run_experiment(args).await,
        ExperimentCommands::Compare(args) => compare_configs(args).await,
        ExperimentCommands::Ablate(args) => run_ablation(args).await,
        ExperimentCommands::Sequence(args) => run_sequence_learning(args).await,
        ExperimentCommands::Anomaly(args) => run_anomaly_detection(args).await,
        ExperimentCommands::Reward(args) => run_reward_learning(args).await,
        ExperimentCommands::Routing(args) => routing_experiment::run(args),
        ExperimentCommands::Novelty(args) => novelty_experiment::run(args),
        ExperimentCommands::List => list_experiments(),
    }
}

async fn run_experiment(args: RunExperimentArgs) -> Result<()> {
    let config_content = fs::read_to_string(&args.config).await?;

    // Try TOML first, then JSON
    let mut config: ExperimentConfig =
        if args.config.extension().and_then(|s| s.to_str()) == Some("toml") {
            toml::from_str(&config_content)?
        } else {
            serde_json::from_str(&config_content)?
        };

    if let Some(output) = args.output {
        config.output_dir = output.to_string_lossy().to_string();
    }

    let embeddings = args.embeddings.map(EmbeddingsClient::new);

    let mut runner = ExperimentRunner::new(config)?;
    let result = runner
        .run(
            embeddings
                .as_ref()
                .map(|client| client as &dyn EmbeddingProvider),
        )
        .await?;

    println!("Experiment completed:");
    println!("  Name: {}", result.experiment_name);
    println!("  Configuration: {}", result.configuration);
    println!("  Duration: {}ms", result.duration_ms);
    println!("  Final anomaly: {:.3}", result.final_anomaly);
    println!(
        "  Mean population rate: {:.1}Hz",
        result.mean_population_rate
    );
    println!("  Mean Kuramoto R: {:.3}", result.mean_kuramoto_r);
    println!("  State transitions: {}", result.state_transitions);
    if let Some(csv) = result.telemetry_csv {
        println!("  Telemetry CSV: {}", csv);
    }
    if let Some(jsonl) = result.telemetry_jsonl {
        println!("  Telemetry JSONL: {}", jsonl);
    }

    Ok(())
}

async fn compare_configs(args: CompareConfigsArgs) -> Result<()> {
    let inputs = parse_inputs(&args.inputs)?;

    let experiments = ExperimentSuite::configuration_comparison(
        inputs,
        args.ticks,
        args.output.to_string_lossy().to_string(),
        args.seed,
    );

    println!(
        "Running configuration comparison ({} experiments)...",
        experiments.len()
    );

    for exp_config in experiments {
        println!("\n--- Running: {} ---", exp_config.name);
        let mut runner = ExperimentRunner::new(exp_config)?;
        let result = runner.run(None).await?;

        println!("  Final anomaly: {:.3}", result.final_anomaly);
        println!(
            "  Mean population rate: {:.1}Hz",
            result.mean_population_rate
        );
        println!("  Mean Kuramoto R: {:.3}", result.mean_kuramoto_r);
    }

    Ok(())
}

async fn run_ablation(args: AblationArgs) -> Result<()> {
    let config = parse_configuration(&args.config)?;
    let inputs = parse_inputs(&args.inputs)?;

    let experiments = ExperimentSuite::ablation_study(
        config,
        inputs,
        args.ticks,
        args.output.to_string_lossy().to_string(),
        args.seed,
    );

    println!(
        "Running ablation study ({} experiments)...",
        experiments.len()
    );

    for exp_config in experiments {
        println!("\n--- Running: {} ---", exp_config.name);
        let mut runner = ExperimentRunner::new(exp_config)?;
        let result = runner.run(None).await?;

        println!("  Final anomaly: {:.3}", result.final_anomaly);
        println!(
            "  Mean population rate: {:.1}Hz",
            result.mean_population_rate
        );
        println!("  Mean Kuramoto R: {:.3}", result.mean_kuramoto_r);
    }

    Ok(())
}

async fn run_sequence_learning(args: SequenceLearningArgs) -> Result<()> {
    let sequence = parse_inputs(&args.sequence)?;

    let config = ExperimentSuite::sequence_learning(
        sequence,
        args.repetitions,
        args.output.to_string_lossy().to_string(),
        args.seed,
    );

    println!("Running sequence learning experiment...");
    let mut runner = ExperimentRunner::new(config)?;
    let result = runner.run(None).await?;

    println!("  Final anomaly: {:.3}", result.final_anomaly);
    println!(
        "  Mean population rate: {:.1}Hz",
        result.mean_population_rate
    );
    println!("  Mean Kuramoto R: {:.3}", result.mean_kuramoto_r);
    println!("  State transitions: {}", result.state_transitions);

    Ok(())
}

async fn run_anomaly_detection(args: AnomalyDetectionArgs) -> Result<()> {
    let normal = parse_inputs(&args.normal)?;

    let config = ExperimentSuite::anomaly_detection(
        normal,
        args.anomaly,
        args.normal_count,
        args.output.to_string_lossy().to_string(),
        args.seed,
    );

    println!("Running anomaly detection experiment...");
    let mut runner = ExperimentRunner::new(config)?;
    let result = runner.run(None).await?;

    println!("  Final anomaly: {:.3}", result.final_anomaly);
    println!(
        "  Mean population rate: {:.1}Hz",
        result.mean_population_rate
    );
    println!("  Mean Kuramoto R: {:.3}", result.mean_kuramoto_r);
    println!("  State transitions: {}", result.state_transitions);

    Ok(())
}

async fn run_reward_learning(args: RewardLearningArgs) -> Result<()> {
    let inputs = parse_inputs(&args.inputs)?;
    let rewards: HashMap<usize, f32> = serde_json::from_str(&args.rewards)?;

    let config = ExperimentSuite::reward_learning(
        inputs,
        rewards,
        args.output.to_string_lossy().to_string(),
        args.seed,
    );

    println!("Running reward learning experiment...");
    let mut runner = ExperimentRunner::new(config)?;
    let result = runner.run(None).await?;

    println!("  Final anomaly: {:.3}", result.final_anomaly);
    println!(
        "  Mean population rate: {:.1}Hz",
        result.mean_population_rate
    );
    println!("  Mean Kuramoto R: {:.3}", result.mean_kuramoto_r);
    if let Some(acc) = result.decoder_accuracy {
        println!("  Decoder accuracy: {:.2}%", acc * 100.0);
    }

    Ok(())
}

fn list_experiments() -> Result<()> {
    println!("Available experiment types:");
    println!("  compare    - Configuration comparison (all 4 configs)");
    println!("  ablate     - Ablation study (disable each mechanism)");
    println!("  sequence   - Sequence learning with repeating patterns");
    println!("  anomaly    - Anomaly detection (normal then anomalous)");
    println!("  reward     - Reward-modulated learning");
    println!("  routing    - Offline fast/main routing control experiment");
    println!("  novelty    - Offline novelty-driven recall control experiment");
    println!("  run        - Run from config file");
    Ok(())
}

fn parse_inputs(input_str: &str) -> Result<Vec<String>> {
    // Try to read from file first
    if PathBuf::from(input_str).exists() {
        let content = std::fs::read_to_string(input_str)?;
        return Ok(content
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect());
    }

    // Otherwise parse as comma-separated
    Ok(input_str
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

fn parse_configuration(config_str: &str) -> Result<CorticalConfiguration> {
    match config_str.to_lowercase().as_str() {
        "discrete" => Ok(CorticalConfiguration::Discrete),
        "laminar" => Ok(CorticalConfiguration::Laminar),
        "multiscale" => Ok(CorticalConfiguration::Multiscale),
        "hybrid" => Ok(CorticalConfiguration::Hybrid),
        _ => anyhow::bail!("Unknown configuration: {}", config_str),
    }
}
