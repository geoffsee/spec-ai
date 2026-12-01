//! Development-only train-split cross-validation; never scores the outer test set.
//!
//! Run `cargo run --release -p spec-ai-neocortex --example routing_cv -- live`
//! for decisive CV with a fresh network per fold and a new observation every
//! training epoch. Without `live`, features are cached once for faster,
//! exploratory readout ablations (not a test of long-running network drift).
//! Uses only seed 42's 210 outer-training rows, three stratified folds
//! (140 fitting / 70 validation), ten shuffled epochs, and network seeds
//! 42/137/2025. Hashing and the outer split match the CLI routing harness.
use anyhow::Result;
use serde_json::Value;
use spec_ai_neocortex::decoder::OnlineDecoder;
use spec_ai_neocortex::{CortexObserver, Layer, NeuronType, ObserverConfig};
const DIM: usize = 256;
struct Example {
    vector: Vec<f32>,
    route: usize,
}
// Explicit FNV-1a, rather than DefaultHasher whose algorithm is not stable.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

fn add_feature(vector: &mut [f32], feature: &str) {
    let h = hash(feature.as_bytes());
    vector[(h % DIM as u64) as usize] += if h >> 63 == 0 { 1.0 } else { -1.0 };
}

fn embed(prompt: &str) -> Vec<f32> {
    let lower = prompt.to_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let mut vector = vec![0.0; DIM];
    for word in &words {
        add_feature(&mut vector, &format!("u:{word}"));
    }
    for pair in words.windows(2) {
        add_feature(&mut vector, &format!("b:{} {}", pair[0], pair[1]));
    }
    let chars: Vec<_> = lower.chars().collect();
    for triple in chars.windows(3) {
        add_feature(
            &mut vector,
            &format!("c:{}", triple.iter().collect::<String>()),
        );
    }
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        vector.iter_mut().for_each(|v| *v /= norm);
    }
    vector
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = (self.next() % (i as u64 + 1)) as usize;
            items.swap(i, j);
        }
    }
}

fn split(data: &[Example], seed: u64) -> (Vec<usize>, Vec<usize>) {
    let mut rng = Rng(seed);
    let mut train = Vec::new();
    let mut test = Vec::new();
    for label in 0..2 {
        let mut indices: Vec<_> = (0..data.len())
            .filter(|i| data[*i].route == label)
            .collect();
        rng.shuffle(&mut indices);
        let count = indices.len() * 7 / 10;
        train.extend_from_slice(&indices[..count]);
        test.extend_from_slice(&indices[count..]);
    }
    rng.shuffle(&mut train);
    rng.shuffle(&mut test);
    (train, test)
}

fn normalize(mut x: Vec<f32>) -> Vec<f32> {
    let norm = x.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        for v in &mut x {
            *v *= 8.0 / norm;
        }
    }
    x
}
fn balanced(neurons: &[spec_ai_neocortex::neuron::Neuron], centered: bool) -> Vec<f32> {
    let mut result = Vec::new();
    for layer in [Layer::L4, Layer::L23, Layer::L5] {
        let mut values: Vec<f32> = neurons
            .iter()
            .filter(|n| n.params.neuron_type == NeuronType::Excitatory && n.params.layer == layer)
            .map(|n| n.state.spike_count as f32)
            .collect();
        if centered {
            let mean = values.iter().sum::<f32>() / values.len() as f32;
            for v in &mut values {
                *v -= mean;
            }
        }
        result.extend(normalize(values).into_iter().map(|v| v / 3.0_f32.sqrt()));
    }
    result
}
fn features(cortex: &CortexObserver) -> Vec<Vec<f32>> {
    let neurons = &cortex.network().neurons;
    vec![
        normalize(
            neurons
                .iter()
                .filter(|n| {
                    n.params.neuron_type == NeuronType::Excitatory && n.params.layer == Layer::L5
                })
                .map(|n| n.firing_rate())
                .collect(),
        ),
        balanced(neurons, false),
        balanced(neurons, true),
        normalize(
            neurons
                .iter()
                .filter(|n| n.params.neuron_type == NeuronType::Excitatory)
                .map(|n| n.firing_rate())
                .collect(),
        ),
        normalize(
            neurons
                .iter()
                .filter(|n| n.params.neuron_type == NeuronType::Excitatory)
                .map(|n| n.state.spike_count as f32)
                .collect(),
        ),
        normalize(
            neurons
                .iter()
                .filter(|n| {
                    n.params.neuron_type == NeuronType::Excitatory && n.params.layer == Layer::L4
                })
                .map(|n| n.state.spike_count as f32)
                .collect(),
        ),
        normalize(
            neurons
                .iter()
                .filter(|n| {
                    n.params.neuron_type == NeuronType::Excitatory && n.params.layer == Layer::L5
                })
                .map(|n| n.state.spike_count as f32)
                .collect(),
        ),
    ]
}
fn live_cv(data: &[Example], folds: &[Vec<usize>; 3]) -> Result<()> {
    for (l4, sparsity) in [(64, 0.3), (64, 0.5), (128, 0.3)] {
        for seed in [42, 137, 2025] {
            let names = [
                "original",
                "balanced-count",
                "contrast-count",
                "all-rate",
                "all-count",
                "l4-count",
                "l5-count",
            ];
            let lrs = [0.005, 0.015, 0.05];
            let mut correct = vec![0usize; names.len() * lrs.len()];
            let mut cost = correct.clone();
            for held in 0..3 {
                let mut cortex = CortexObserver::new(ObserverConfig {
                    seed,
                    input_sparsity: sparsity,
                    l4_excitatory: l4,
                    ..Default::default()
                })?;
                let mut fitting: Vec<usize> = folds
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != held)
                    .flat_map(|(_, f)| f.iter().copied())
                    .collect();
                let dummy = features(&cortex);
                let mut decoders: Vec<_> = dummy
                    .iter()
                    .flat_map(|x| {
                        lrs.iter().map(move |&lr| {
                            OnlineDecoder::with_seed(
                                2,
                                (0..x.len()).collect(),
                                lr,
                                0.0,
                                seed ^ 0x8EAD_0001,
                            )
                        })
                    })
                    .collect();
                let mut rng = Rng(seed ^ 0x12345678);
                for _ in 0..10 {
                    rng.shuffle(&mut fitting);
                    for &i in &fitting {
                        cortex.observe(&data[i].vector);
                        let x = features(&cortex);
                        for (j, decoder) in decoders.iter_mut().enumerate() {
                            decoder.update(&x[j / lrs.len()], data[i].route);
                        }
                    }
                }
                for &i in &folds[held] {
                    cortex.observe(&data[i].vector);
                    let x = features(&cortex);
                    for (j, decoder) in decoders.iter().enumerate() {
                        let p = decoder.predict(&x[j / lrs.len()]);
                        correct[j] += usize::from(p == data[i].route);
                        cost[j] += if p == 1 {
                            10
                        } else if data[i].route == 1 {
                            11
                        } else {
                            1
                        };
                    }
                }
            }
            for j in 0..correct.len() {
                println!(
                    "LIVE seed={seed} l4={l4} sparsity={sparsity} mode={} lr={} cv_acc={:.4} cost={:.4}",
                    names[j / lrs.len()],
                    lrs[j % lrs.len()],
                    correct[j] as f32 / 210.0,
                    cost[j] as f32 / 210.0
                );
            }
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data/routing/prompts.json");
    let rows: Value = serde_json::from_str(&std::fs::read_to_string(root)?)?;
    let data: Vec<Example> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| Example {
            vector: embed(r["prompt"].as_str().unwrap()),
            route: usize::from(r["label"].as_str().unwrap() == "main_needed"),
        })
        .collect();
    let (train, _never_score) = split(&data, 42);
    anyhow::ensure!(
        train.len() == 210,
        "expected the fixed 210-row training split"
    );
    let mut folds = [Vec::new(), Vec::new(), Vec::new()];
    for label in 0..2 {
        for (j, i) in train
            .iter()
            .filter(|&&i| data[i].route == label)
            .enumerate()
        {
            folds[j % 3].push(*i);
        }
    }
    anyhow::ensure!(folds.iter().all(|f| f.len() == 70), "unbalanced CV folds");
    if std::env::args().any(|s| s == "live") {
        return live_cv(&data, &folds);
    }
    for (l4, sparsity) in [(64, 0.3), (64, 0.5), (128, 0.3), (128, 0.5)] {
        for seed in [42, 137, 2025] {
            let mut cortex = CortexObserver::new(ObserverConfig {
                seed,
                input_sparsity: sparsity,
                l4_excitatory: l4,
                ..Default::default()
            })?;
            let mut cache = vec![Vec::<Vec<f32>>::new(); data.len()];
            for &i in &train {
                cortex.observe(&data[i].vector);
                cache[i] = features(&cortex);
            }
            for (mode, name) in [
                "original",
                "balanced-count",
                "contrast-count",
                "all-rate",
                "all-count",
                "l4-count",
                "l5-count",
            ]
            .iter()
            .enumerate()
            {
                let dim = cache[train[0]][mode].len();
                let active: f32 = train
                    .iter()
                    .map(|&i| {
                        cache[i][mode].iter().filter(|&&v| v > 0.0).count() as f32 / dim as f32
                    })
                    .sum::<f32>()
                    / train.len() as f32;
                for lr in [0.005, 0.015] {
                    let mut correct = 0;
                    let mut cost = 0;
                    let mut fold_acc = Vec::new();
                    for held in 0..3 {
                        let mut fitting: Vec<usize> = folds
                            .iter()
                            .enumerate()
                            .filter(|(j, _)| *j != held)
                            .flat_map(|(_, f)| f.iter().copied())
                            .collect();
                        let mut decoder = OnlineDecoder::with_seed(
                            2,
                            (0..dim).collect(),
                            lr,
                            0.0,
                            seed ^ 0x8EAD_0001,
                        );
                        let mut rng = Rng(seed ^ 0x12345678);
                        for _ in 0..10 {
                            rng.shuffle(&mut fitting);
                            for &i in &fitting {
                                decoder.update(&cache[i][mode], data[i].route);
                            }
                        }
                        let mut fc = 0;
                        for &i in &folds[held] {
                            let p = decoder.predict(&cache[i][mode]);
                            fc += usize::from(p == data[i].route);
                            cost += if p == 1 {
                                10
                            } else if data[i].route == 1 {
                                11
                            } else {
                                1
                            };
                        }
                        correct += fc;
                        fold_acc.push(fc as f32 / 70.0);
                    }
                    println!(
                        "seed={seed} l4={l4} sparsity={sparsity} mode={name} dim={dim} active={active:.3} lr={lr} cv_acc={:.4} cost={:.4} folds={fold_acc:?}",
                        correct as f32 / 210.0,
                        cost as f32 / 210.0
                    );
                }
            }
        }
    }
    Ok(())
}
