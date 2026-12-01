//! Offline prequential novelty benchmark; no providers or model downloads.

use super::routing_experiment::{DIM, Example, Rng, SEEDS, dataset, embed, hash, mean_std};
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde_json::{Value, json};
use spec_ai_core::neocortex::{CortexObserver, ObserverConfig};
use std::{collections::BTreeMap, path::PathBuf, time::Instant};

const PARAPHRASES: &str = include_str!("../../../tests/data/novelty/paraphrases.json");
const SEEN: usize = 100;
const SEEN_PARAPHRASES: usize = 40;
const NOVEL: usize = 100;
const EXPOSURES: usize = 3;
const NAMES: [&str; 3] = ["cortex", "nearest-neighbor", "random"];
const METRICS: [&str; 11] = [
    "auc_all",
    "auc_repeats_vs_novel",
    "auc_paraphrases_vs_novel",
    "novel_precision_at_high",
    "novel_recall_at_high",
    "novel_precision_at_low",
    "novel_recall_at_low",
    "familiar_precision_at_low",
    "familiar_recall_at_low",
    "healthy_fraction",
    "mean_observe_latency_ms",
];

/// Run the fixed offline novelty-driven recall control experiment.
#[derive(Debug, Args)]
pub struct NoveltyArgs {
    /// Markdown output; JSON is written beside it with extension .json.
    #[arg(long, default_value = "target/novelty-experiment.md")]
    out: PathBuf,
    /// Recall more memory when novelty is at least this threshold.
    #[arg(long, default_value_t = 0.7)]
    novelty_high: f32,
    /// Familiarity boundary; recall can remain small at or below this value.
    #[arg(long, default_value_t = 0.3)]
    novelty_low: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Repeat,
    Paraphrase,
    Novel,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Repeat => "repeat",
            Self::Paraphrase => "paraphrase",
            Self::Novel => "novel",
        }
    }
}

#[derive(Debug, PartialEq)]
struct Item {
    source: usize,
    kind: Kind,
    vector: Vec<f32>,
}

#[derive(Debug, PartialEq)]
struct Stream {
    seen: Vec<usize>,
    warmup: Vec<usize>,
    test: Vec<Item>,
}

fn paraphrases(data: &[Example]) -> Result<BTreeMap<usize, String>> {
    let mapping: BTreeMap<String, String> = serde_json::from_str(PARAPHRASES)?;
    ensure!(mapping.len() == 60, "expected 60 handwritten paraphrases");
    let mut unique = std::collections::HashSet::new();
    mapping
        .into_iter()
        .map(|(id, text)| {
            let index = data
                .iter()
                .position(|e| e.id == id)
                .context("unknown paraphrase id")?;
            ensure!(!text.trim().is_empty(), "empty paraphrase {id}");
            ensure!(unique.insert(text.clone()), "duplicate paraphrase {id}");
            ensure!(
                !data.iter().any(|e| e.prompt == text),
                "paraphrase duplicates dataset {id}"
            );
            Ok((index, text))
        })
        .collect()
}

fn stream(data: &[Example], paraphrases: &BTreeMap<usize, String>, seed: u64) -> Stream {
    let mut rng = Rng(seed);
    let mut mapped: Vec<_> = paraphrases.keys().copied().collect();
    rng.shuffle(&mut mapped);
    let mut seen = mapped[..SEEN_PARAPHRASES].to_vec();
    let mut other: Vec<_> = (0..data.len())
        .filter(|i| !paraphrases.contains_key(i))
        .collect();
    rng.shuffle(&mut other);
    seen.extend_from_slice(&other[..SEEN - SEEN_PARAPHRASES]);
    rng.shuffle(&mut seen);
    let mut warmup = Vec::new();
    for _ in 0..EXPOSURES {
        let mut epoch = seen.clone();
        rng.shuffle(&mut epoch);
        warmup.extend(epoch);
    }
    let mut test: Vec<_> = seen
        .iter()
        .map(|&source| Item {
            source,
            kind: Kind::Repeat,
            vector: data[source].vector.clone(),
        })
        .collect();
    for &source in &seen {
        if let Some(text) = paraphrases.get(&source) {
            test.push(Item {
                source,
                kind: Kind::Paraphrase,
                vector: embed(text),
            });
        }
    }
    let mut heldout: Vec<_> = (0..data.len()).filter(|i| !seen.contains(i)).collect();
    rng.shuffle(&mut heldout);
    test.extend(heldout[..NOVEL].iter().map(|&source| Item {
        source,
        kind: Kind::Novel,
        vector: data[source].vector.clone(),
    }));
    rng.shuffle(&mut test);
    Stream { seen, warmup, test }
}

#[derive(Default)]
struct NearestNeighbor {
    previous: Vec<Vec<f32>>,
}

impl NearestNeighbor {
    // Vectors from the shared embedder are L2-normalized, so dot = cosine.
    // Score BEFORE insertion, including for items in the mixed evaluation stream.
    fn observe(&mut self, vector: &[f32]) -> f32 {
        let score = self
            .previous
            .iter()
            .map(|old| old.iter().zip(vector).map(|(a, b)| a * b).sum::<f32>())
            .max_by(f32::total_cmp)
            .map_or(1.0, |similarity| 1.0 - similarity.clamp(-1.0, 1.0));
        self.previous.push(vector.to_vec());
        score
    }
}

struct Observation {
    kind: Kind,
    scores: [f32; 3],
    healthy: bool,
    latency_ms: f64,
    source: usize,
}

// Mann-Whitney form: fraction of positive/negative pairs correctly ordered.
// A tie earns half credit. Positive label is novel throughout.
fn auc(points: &[(f32, bool)]) -> f64 {
    let positive: Vec<_> = points.iter().filter(|p| p.1).map(|p| p.0).collect();
    let negative: Vec<_> = points.iter().filter(|p| !p.1).map(|p| p.0).collect();
    assert!(!positive.is_empty() && !negative.is_empty());
    let wins: f64 = positive
        .iter()
        .flat_map(|a| {
            negative.iter().map(move |b| match a.total_cmp(b) {
                std::cmp::Ordering::Greater => 1.0,
                std::cmp::Ordering::Equal => 0.5,
                std::cmp::Ordering::Less => 0.0,
            })
        })
        .sum();
    wins / (positive.len() * negative.len()) as f64
}

fn precision_recall(points: &[(f32, bool)], threshold: f32, familiar: bool) -> (f64, f64) {
    let mut predicted = 0;
    let mut actual = 0;
    let mut correct = 0;
    for &(score, novel) in points {
        let prediction = if familiar {
            score <= threshold
        } else {
            score >= threshold
        };
        let truth = if familiar { !novel } else { novel };
        predicted += usize::from(prediction);
        actual += usize::from(truth);
        correct += usize::from(prediction && truth);
    }
    // Undefined precision (no predictions) is reported as zero, explicitly.
    (
        correct as f64 / predicted.max(1) as f64,
        correct as f64 / actual.max(1) as f64,
    )
}

fn metrics(rows: &[Observation], scorer: usize, high: f32, low: f32) -> [f64; 11] {
    let points: Vec<_> = rows
        .iter()
        .map(|r| (r.scores[scorer], r.kind == Kind::Novel))
        .collect();
    let subset = |excluded| {
        rows.iter()
            .filter(|r| r.kind != excluded)
            .map(|r| (r.scores[scorer], r.kind == Kind::Novel))
            .collect::<Vec<_>>()
    };
    let (ph, rh) = precision_recall(&points, high, false);
    let (pl, rl) = precision_recall(&points, low, false);
    let (pf, rf) = precision_recall(&points, low, true);
    [
        auc(&points),
        auc(&subset(Kind::Paraphrase)),
        auc(&subset(Kind::Repeat)),
        ph,
        rh,
        pl,
        rl,
        pf,
        rf,
        rows.iter().filter(|r| r.healthy).count() as f64 / rows.len() as f64,
        rows.iter().map(|r| r.latency_ms).sum::<f64>() / rows.len() as f64,
    ]
}

fn run_seed(data: &[Example], stream: &Stream, seed: u64) -> Result<Vec<Observation>> {
    let mut cortex = CortexObserver::new(ObserverConfig {
        seed,
        ..ObserverConfig::default()
    })?;
    let mut neighbor = NearestNeighbor::default();
    let mut random = Rng(seed ^ 0xd1b54a32d192ed03);
    for &index in &stream.warmup {
        cortex.observe(&data[index].vector);
        neighbor.observe(&data[index].vector);
    }
    stream
        .test
        .iter()
        .map(|item| {
            let started = Instant::now();
            let signal = cortex.observe(&item.vector);
            let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
            ensure!(
                signal.novelty.is_finite() && (0.0..=1.0).contains(&signal.novelty),
                "invalid cortex novelty for {}",
                data[item.source].id
            );
            Ok(Observation {
                kind: item.kind,
                source: item.source,
                healthy: signal.healthy,
                latency_ms,
                scores: [
                    signal.novelty,
                    neighbor.observe(&item.vector),
                    ((random.next() >> 40) as f32) / 16777216.0,
                ],
            })
        })
        .collect()
}

fn aggregate_json(values: &[(f64, f64); 11], cortex: bool) -> Value {
    let mut map = serde_json::Map::new();
    for (i, name) in METRICS.iter().enumerate() {
        map.insert(
            (*name).into(),
            if i >= 9 && !cortex {
                Value::Null
            } else {
                json!({"mean":values[i].0,"std":values[i].1})
            },
        );
    }
    Value::Object(map)
}

/// Execute and write both benchmark artifacts.
pub fn run(args: NoveltyArgs) -> Result<()> {
    ensure!(
        args.out.extension().and_then(|e| e.to_str()) != Some("json"),
        "--out must be a markdown path, not .json"
    );
    ensure!(
        args.novelty_low.is_finite()
            && args.novelty_high.is_finite()
            && 0.0 <= args.novelty_low
            && args.novelty_low < args.novelty_high
            && args.novelty_high <= 1.0,
        "require 0 <= novelty-low < novelty-high <= 1"
    );
    let data = dataset()?;
    let mapping = paraphrases(&data)?;
    let mut runs = Vec::new();
    let mut per_seed = Vec::new();
    for seed in SEEDS {
        println!("Novelty experiment seed {seed}...");
        let stream = stream(&data, &mapping, seed);
        let rows = run_seed(&data, &stream, seed)?;
        let values: Vec<_> = (0..3)
            .map(|i| metrics(&rows, i, args.novelty_high, args.novelty_low))
            .collect();
        runs.push(json!({
            "seed":seed,
            "seen_ids":stream.seen.iter().map(|i| &data[*i].id).collect::<Vec<_>>(),
            "warmup_ids":stream.warmup.iter().map(|i| &data[*i].id).collect::<Vec<_>>(),
            "metrics":NAMES.iter().enumerate().map(|(i,n)| json!({"scorer":n,
                "values":METRICS.iter().enumerate().map(|(j,key)| ((*key).to_owned(),
                    if j >= 9 && i != 0 { Value::Null } else { json!(values[i][j]) }))
                    .collect::<serde_json::Map<_,_>>()})).collect::<Vec<_>>(),
            "observations":rows.iter().map(|r| json!({
                "id":data[r.source].id, "kind":r.kind.name(), "novel":r.kind == Kind::Novel,
                "cortex":r.scores[0],"nearest_neighbor":r.scores[1],"random":r.scores[2],
                "healthy":r.healthy,"observe_latency_ms":r.latency_ms
            })).collect::<Vec<_>>()
        }));
        per_seed.push(values);
    }
    let aggregate: Vec<[(f64, f64); 11]> = (0..3)
        .map(|scorer| {
            std::array::from_fn(|metric| {
                mean_std(
                    &per_seed
                        .iter()
                        .map(|s| s[scorer][metric])
                        .collect::<Vec<_>>(),
                )
            })
        })
        .collect();
    let useful =
        aggregate[0][2].0 >= 0.7 && aggregate[0][2].0 >= aggregate[1][2].0 - aggregate[1][2].1;
    let mut table = "| Scorer | AUC all | AUC repeats | AUC paraphrases | Novel P/R high | Novel P/R low | Familiar P/R low | Healthy | Observe ms |\n|---|---:|---:|---:|---|---|---|---:|---:|\n".to_owned();
    let fmt = |v: (f64, f64)| format!("{:.3} ± {:.3}", v.0, v.1);
    for (i, name) in NAMES.iter().enumerate() {
        let m = &aggregate[i];
        table.push_str(&format!(
            "| {name} | {} | {} | {} | {} / {} | {} / {} | {} / {} | {} | {} |\n",
            fmt(m[0]),
            fmt(m[1]),
            fmt(m[2]),
            fmt(m[3]),
            fmt(m[4]),
            fmt(m[5]),
            fmt(m[6]),
            fmt(m[7]),
            fmt(m[8]),
            if i == 0 { fmt(m[9]) } else { "—".into() },
            if i == 0 { fmt(m[10]) } else { "—".into() }
        ));
    }
    let decision = format!(
        "Decision rule: cortex novelty is useful if mean paraphrases-vs-novel AUC ≥ 0.7 AND ≥ nearest-neighbor mean AUC minus one nearest-neighbor sample std. Result: **{}**.",
        if useful { "USEFUL" } else { "NOT USEFUL" }
    );
    let report = format!(
        "# Offline novelty-driven recall experiment\n\n\
        Dataset: {} unchanged routing prompts; 60 handwritten paraphrases. Per seed: {SEEN} seen \
        prompts (random 40 of the paraphrase sources and random 60 of the other 240 prompts), \
        {EXPOSURES} shuffled warmup passes (300 observations), then 240 shuffled test items: \
        100 exact repeats + 40 paraphrases (familiar), and 100 distinct held-out prompts (novel). \
        Held-out means prompt identity, not an unseen topic. Every paraphrase's original was in warmup.\n\n\
        Seeds: {SEEDS:?}; fresh ObserverConfig defaults except seed. Same normalized {DIM}-dimensional \
        signed FNV-1a word unigram/bigram and character-trigram features as routing. No route labels, \
        rewards, providers, or downloads. All scorers evaluate the identical ordered stream. Cortex \
        observe learns online; nearest-neighbor scores 1 − max cosine over ALL prior vectors, then \
        inserts the current vector. Random is uniform [0,1), independent of stream shuffling. \
        Cosine dissimilarity ranges [0,2], unlike cortex [0,1]. No test label is used for learning.\n\n\
        Novel is the positive class for AUC and novel P/R; predictions are score ≥ threshold. \
        Familiar P/R predicts familiar at score ≤ low. High={:.3}, low={:.3} (agent defaults 0.7/0.3). \
        No predicted positives gives precision zero. AUC ties receive half credit. ± denotes sample \
        std across five overlapping seeds, not a confidence interval. Health and actual wall-call \
        latency cover test observations only, excluding warmup, embeddings, and baseline scoring. \
        Raw cortex scores are evaluated even when unhealthy; production must ignore unhealthy signals.\n\n\
        {table}\n{decision}\n\n\
        ## Limits\n\n\
        This tests a novelty proxy for recall, NOT memory retrieval quality or a fixed-token-budget \
        recall policy. Hashed lexical features are not semantic embeddings; genuine rewordings can \
        look dissimilar and unrelated prompts can share templates. Identity-held-out examples can \
        cover already-seen topics. The mapped-source sampling constraint and small paraphrase bank \
        limit generalization. Sequential learners see evaluation vectors but never labels; test \
        order affects their state. The decision is the requested AUC gate only, not a health or \
        latency gate or permission to enable advise. Timing depends on machine load.\n",
        data.len(),
        args.novelty_high,
        args.novelty_low
    );
    let output = json!({
        "protocol":{"seeds":SEEDS,"seen":SEEN,"seen_paraphrases":SEEN_PARAPHRASES,
            "warmup_exposures":EXPOSURES,"test_counts":{"repeat":SEEN,"paraphrase":SEEN_PARAPHRASES,"novel":NOVEL},
            "novelty_high":args.novelty_high,"novelty_low":args.novelty_low,
            "embedding_dim":DIM,"observer_config":ObserverConfig::default(),
            "paraphrase_fingerprint_fnv1a":format!("{:016x}",hash(PARAPHRASES.as_bytes())),
            "positive_label":"novel","undefined_precision":0,"std":"sample; ddof=1"},
        "decision":{"useful":useful,"rule":decision},
        "summary":NAMES.iter().enumerate().map(|(i,n)| json!({
            "scorer":n,"metrics":aggregate_json(&aggregate[i],i == 0)})).collect::<Vec<_>>(),
        "runs":runs
    });
    if let Some(parent) = args.out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&args.out, report)?;
    let json_path = args.out.with_extension("json");
    std::fs::write(&json_path, serde_json::to_string_pretty(&output)? + "\n")?;
    println!(
        "\n{table}\n{decision}\nMarkdown: {}\nJSON: {}",
        args.out.display(),
        json_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auc_matches_hand_computed_order_and_ties() {
        // Positives .8,.4; negatives .4,.1: wins 2 + 1.5 out of 4.
        assert_eq!(
            auc(&[(0.8, true), (0.4, true), (0.4, false), (0.1, false)]),
            0.875
        );
        assert_eq!(auc(&[(0.5, true), (0.5, false)]), 0.5);
        assert_eq!(auc(&[(0.1, true), (0.9, false)]), 0.0);
    }

    #[test]
    fn nearest_neighbor_scores_before_learning_and_uses_all_history() {
        let mut scorer = NearestNeighbor::default();
        assert_eq!(scorer.observe(&[1.0, 0.0]), 1.0);
        assert_eq!(scorer.observe(&[1.0, 0.0]), 0.0);
        assert_eq!(scorer.observe(&[0.0, 1.0]), 1.0);
        assert!((scorer.observe(&[0.6, 0.8]) - 0.2).abs() < 1e-6);
        assert_eq!(scorer.observe(&[-1.0, 0.0]), 1.0);
    }

    #[test]
    fn stream_is_deterministic_with_correct_labels_and_disjoint_holdout() {
        let data = dataset().unwrap();
        let mapping = paraphrases(&data).unwrap();
        let s = stream(&data, &mapping, 42);
        assert_eq!(s, stream(&data, &mapping, 42));
        assert_ne!(s, stream(&data, &mapping, 137));
        assert_eq!(s.seen.len(), 100);
        assert_eq!(s.warmup.len(), 300);
        assert_eq!(s.test.len(), 240);
        for (kind, count) in [
            (Kind::Repeat, 100),
            (Kind::Paraphrase, 40),
            (Kind::Novel, 100),
        ] {
            assert_eq!(s.test.iter().filter(|i| i.kind == kind).count(), count);
        }
        for &index in &s.seen {
            assert_eq!(s.warmup.iter().filter(|i| **i == index).count(), 3);
        }
        for item in &s.test {
            assert_eq!(s.seen.contains(&item.source), item.kind != Kind::Novel);
        }
        let novel: std::collections::HashSet<_> = s
            .test
            .iter()
            .filter(|i| i.kind == Kind::Novel)
            .map(|i| i.source)
            .collect();
        assert_eq!(novel.len(), 100);
    }

    #[test]
    fn threshold_precision_recall_has_explicit_positive_class() {
        let points = [(0.9, true), (0.8, false), (0.2, false), (0.4, true)];
        assert_eq!(precision_recall(&points, 0.7, false), (0.5, 0.5));
        assert_eq!(precision_recall(&points, 0.3, true), (1.0, 0.5));
        assert_eq!(precision_recall(&points, 1.0, false), (0.0, 0.0));
    }
}
