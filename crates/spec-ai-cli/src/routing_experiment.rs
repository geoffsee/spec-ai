//! Offline routing control experiment. No providers, network, or model downloads.

use anyhow::{Context, Result, ensure};
use clap::Args;
use serde_json::{Value, json};
use spec_ai_core::neocortex::{
    CortexObserver, CortexSignals, ObserverConfig, RouteHeadConfig, RouteHeadKind,
    TinymindRouteHead,
};
use std::path::PathBuf;
use std::time::Instant;

pub(super) const DIM: usize = 256;
pub(super) const SEEDS: [u64; 5] = [42, 137, 2025, 8675309, 314159];
const EPOCHS: usize = 10;
const WINDOW: usize = 50;
const DATA: &str = include_str!("../../../tests/data/routing/prompts.json");

/// Run the fixed, offline fast/main routing benchmark.
#[derive(Debug, Args)]
pub struct RoutingArgs {
    /// Markdown output; JSON is written beside it with extension .json.
    #[arg(long, default_value = "target/routing-experiment.md")]
    out: PathBuf,
}

#[derive(Debug)]
pub(super) struct Example {
    pub(super) id: String,
    pub(super) prompt: String,
    // Observer label convention: fast=0, main=1.
    route: usize,
    pub(super) vector: Vec<f32>,
}

pub(super) fn dataset() -> Result<Vec<Example>> {
    let data: Value = serde_json::from_str(DATA)?;
    let rows = data.as_array().context("dataset must be an array")?;
    let mut ids = std::collections::HashSet::new();
    let mut prompts = std::collections::HashSet::new();
    rows.iter()
        .map(|row| {
            let id = row["id"].as_str().context("missing id")?.to_owned();
            let prompt = row["prompt"].as_str().context("missing prompt")?.to_owned();
            ensure!(!prompt.trim().is_empty(), "empty prompt");
            ensure!(ids.insert(id.clone()), "duplicate id {id}");
            ensure!(prompts.insert(prompt.clone()), "duplicate prompt {id}");
            let route = match row["label"].as_str() {
                Some("fast_ok") => 0,
                Some("main_needed") => 1,
                _ => anyhow::bail!("unknown label for {id}"),
            };
            Ok(Example {
                vector: embed(&prompt),
                id,
                prompt,
                route,
            })
        })
        .collect()
}

// Explicit FNV-1a, rather than DefaultHasher whose algorithm is not stable.
pub(super) fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

fn add_feature(vector: &mut [f32], feature: &str) {
    let h = hash(feature.as_bytes());
    vector[(h % DIM as u64) as usize] += if h >> 63 == 0 { 1.0 } else { -1.0 };
}

pub(super) fn embed(prompt: &str) -> Vec<f32> {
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

/// Faithful formula from spec-ai-core/src/agent/core/goals.rs:107-116.
fn complexity(input: &str) -> f32 {
    let words = input.split_whitespace().count() as f32;
    let clauses = input.matches(" and ").count() as f32 + input.matches(" then ").count() as f32;
    let newlines = input.matches('\n').count() as f32;
    (0.6 * (words / 120.0).min(1.0)
        + 0.3 * (clauses / 4.0).min(1.0)
        + 0.1 * (newlines / 5.0).min(1.0))
    .clamp(0.0, 1.0)
}

// goals.rs:76-104,492-517; default_fast_tasks in config/agent.rs:196-203.
// Assume fast_reasoning=true and a fast provider exists (otherwise always-main).
// Summarization is detected by core, but NOT in its default allowlist.
fn heuristic(input: &str) -> usize {
    let lower = input.to_lowercase();
    let candidates: [(&str, &[&str]); 6] = [
        ("entity_extraction", &["entity", "extract", "named"]),
        ("decision_routing", &["classify", "categorize", "route"]),
        (
            "tool_selection",
            &["which tool", "use which tool", "tool should"],
        ),
        ("confidence_scoring", &["confidence", "certainty"]),
        ("summarization", &["summarize", "summary"]),
        ("graph_analysis", &["graph", "connection", "relationships"]),
    ];
    let allowed = [
        "entity_extraction",
        "graph_analysis",
        "decision_routing",
        "tool_selection",
        "confidence_scoring",
    ];
    let detected = candidates.iter().any(|(task, keywords)| {
        allowed.contains(task) && keywords.iter().any(|kw| lower.contains(kw))
    });
    usize::from(!(detected && complexity(input) <= 0.6))
}

pub(super) struct Rng(pub(super) u64);

impl Rng {
    pub(super) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    pub(super) fn shuffle<T>(&mut self, items: &mut [T]) {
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

struct Logistic {
    weights: Vec<f32>,
    bias: f32,
}

impl Logistic {
    fn new(dim: usize) -> Self {
        Self {
            weights: vec![0.0; dim],
            bias: 0.0,
        }
    }

    fn probability_main(&self, vector: &[f32]) -> f32 {
        let score = self.bias
            + self
                .weights
                .iter()
                .zip(vector)
                .map(|(w, x)| w * x)
                .sum::<f32>();
        1.0 / (1.0 + (-score.clamp(-30.0, 30.0)).exp())
    }

    fn predict(&self, vector: &[f32]) -> usize {
        usize::from(self.probability_main(vector) >= 0.5)
    }

    fn train(&mut self, vector: &[f32], route: usize) {
        let error = self.probability_main(vector) - route as f32;
        for (weight, x) in self.weights.iter_mut().zip(vector) {
            *weight -= 0.3 * (error * x + 0.001 * *weight);
        }
        self.bias -= 0.3 * error;
    }
}

#[derive(Default, Clone, Debug)]
struct Metrics {
    count: usize,
    correct: usize,
    wrong_fast: usize,
    main_needed: usize,
    fast: usize,
    cost: usize,
    healthy: usize,
    latency_ms: f64,
}

impl Metrics {
    fn record(&mut self, prediction: usize, truth: usize, signal: Option<(bool, f64)>) {
        self.count += 1;
        self.correct += usize::from(prediction == truth);
        self.main_needed += usize::from(truth == 1);
        self.fast += usize::from(prediction == 0);
        let wrong_fast = prediction == 0 && truth == 1;
        self.wrong_fast += usize::from(wrong_fast);
        self.cost += if prediction == 1 {
            10
        } else if wrong_fast {
            11
        } else {
            1
        };
        if let Some((healthy, latency)) = signal {
            self.healthy += usize::from(healthy);
            self.latency_ms += latency;
        }
    }

    fn values(&self) -> [f64; 6] {
        let n = self.count.max(1) as f64;
        [
            self.correct as f64 / n,
            self.wrong_fast as f64 / n,
            self.fast as f64 / n,
            self.cost as f64 / n,
            self.healthy as f64 / n,
            self.latency_ms / n,
        ]
    }

    fn json(&self, cortex: bool) -> Value {
        let v = self.values();
        json!({
            "count":self.count, "correct":self.correct, "wrong_fast":self.wrong_fast,
            "main_needed":self.main_needed, "predicted_fast":self.fast, "total_cost":self.cost,
            "accuracy":v[0], "wrong_fast_rate":v[1], "fast_rate":v[2],
            "cost_per_acceptable_answer":v[3],
            "wrong_fast_given_main":self.wrong_fast as f64 / self.main_needed.max(1) as f64,
            "healthy_fraction":if cortex {Some(v[4])} else {None},
            "mean_observe_latency_ms":if cortex {Some(v[5])} else {None}
        })
    }
}

fn cortex_prediction(signal: &CortexSignals) -> usize {
    // Unhealthy, malformed, nonfinite, or tied readouts safely choose main.
    if signal.healthy
        && signal.route_probs.len() == 2
        && signal
            .route_probs
            .iter()
            .all(|p| p.is_finite() && *p >= 0.0 && *p <= 1.0)
        && (signal.route_probs.iter().sum::<f32>() - 1.0).abs() < 0.001
        && signal.route_probs[0] > signal.route_probs[1]
    {
        0
    } else {
        1
    }
}

fn observer(seed: u64) -> Result<CortexObserver> {
    CortexObserver::new(ObserverConfig {
        seed,
        num_routes: 2,
        ..ObserverConfig::default()
    })
}

fn observe(cortex: &mut CortexObserver, example: &Example) -> (CortexSignals, usize, f64) {
    let started = Instant::now();
    let signal = cortex.observe(&example.vector);
    // Measure actual call wall time, even when the stub reports latency_ms=0.
    let latency = started.elapsed().as_secs_f64() * 1000.0;
    let pred = cortex_prediction(&signal);
    (signal, pred, latency)
}

fn build_tinymind_heads(seed: u64) -> [TinymindRouteHead; 3] {
    [
        TinymindRouteHead::new(
            RouteHeadConfig {
                kind: RouteHeadKind::TinymindDense,
                learning_rate: 0.3,
                weight_decay: 0.001,
                class_weights: [1.0, 1.0],
                main_threshold: 0.5,
                ..Default::default()
            },
            seed,
        ),
        TinymindRouteHead::new(
            RouteHeadConfig {
                kind: RouteHeadKind::TinymindDense,
                learning_rate: 0.3,
                weight_decay: 0.001,
                class_weights: [1.5, 1.0],
                main_threshold: 0.65,
                ..Default::default()
            },
            seed,
        ),
        TinymindRouteHead::new(
            RouteHeadConfig {
                kind: RouteHeadKind::TinymindPrototype,
                prototype_ema_cap: 0,
                ..Default::default()
            },
            seed,
        ),
    ]
}

fn predict_tinymind(
    head: &TinymindRouteHead,
    example: &Example,
    signal: &CortexSignals,
) -> (usize, bool, f64) {
    let started = Instant::now();
    let feats = head.encode_features(
        &example.vector,
        signal.novelty,
        signal.population_rate_hz,
        signal.active_fraction,
    );
    let pred = if signal.healthy {
        head.predict(&feats)
    } else {
        1
    };
    let latency = started.elapsed().as_secs_f64() * 1000.0;
    (pred, signal.healthy, latency)
}

struct SeedResult {
    seed: u64,
    offline: Vec<Metrics>,
    online: Vec<Metrics>,
    windows: Vec<Vec<Metrics>>,
    train_ids: Vec<String>,
    test_ids: Vec<String>,
}

fn run_seed(data: &[Example], seed: u64) -> Result<SeedResult> {
    let (mut train, test) = split(data, seed);
    let train_ids = train.iter().map(|i| data[*i].id.clone()).collect();
    let test_ids = test.iter().map(|i| data[*i].id.clone()).collect();
    let mut rng = Rng(seed ^ 0x12345678);
    let mut logistic = Logistic::new(DIM);
    let mut cortex = observer(seed)?;
    let mut tm_heads = build_tinymind_heads(seed);
    for epoch in 0..EPOCHS {
        rng.shuffle(&mut train);
        for i in &train {
            let example = &data[*i];
            logistic.train(&example.vector, example.route);
            let sig = cortex.observe(&example.vector);
            cortex.train_route(example.route);
            for head in &mut tm_heads {
                // PrototypeHead is one-pass; avoid over-counting across epochs.
                if head.config().kind == RouteHeadKind::TinymindPrototype && epoch > 0 {
                    continue;
                }
                let feats = head.encode_features(
                    &example.vector,
                    sig.novelty,
                    sig.population_rate_hz,
                    sig.active_fraction,
                );
                head.train(&feats, example.route);
            }
        }
    }
    let mut offline = vec![Metrics::default(); 7];
    for i in &test {
        let example = &data[*i];
        offline[0].record(heuristic(&example.prompt), example.route, None);
        offline[1].record(1, example.route, None);
        offline[2].record(logistic.predict(&example.vector), example.route, None);
        let (sig, route, latency) = observe(&mut cortex, example);
        offline[3].record(route, example.route, Some((sig.healthy, latency)));
        for (idx, head) in tm_heads.iter().enumerate() {
            let (pred, healthy, tm_lat) = predict_tinymind(head, example, &sig);
            offline[4 + idx].record(pred, example.route, Some((healthy, latency + tm_lat)));
        }
    }
    // Fresh learners: predict before training, all 300 examples in stored order.
    let mut logistic = Logistic::new(DIM);
    let mut cortex = observer(seed)?;
    let mut tm_online = build_tinymind_heads(seed);
    let mut online = vec![Metrics::default(); 5];
    let mut windows = vec![vec![Metrics::default(); 5]; data.len().div_ceil(WINDOW)];
    for (i, example) in data.iter().enumerate() {
        let (sig, cortex_route, cortex_lat) = observe(&mut cortex, example);
        let mut predictions = vec![
            (logistic.predict(&example.vector), None),
            (cortex_route, Some((sig.healthy, cortex_lat))),
        ];
        for head in &tm_online {
            let (pred, healthy, tm_lat) = predict_tinymind(head, example, &sig);
            predictions.push((pred, Some((healthy, cortex_lat + tm_lat))));
        }
        for (router, (route, signal)) in predictions.into_iter().enumerate() {
            online[router].record(route, example.route, signal);
            windows[i / WINDOW][router].record(route, example.route, signal);
        }
        logistic.train(&example.vector, example.route);
        cortex.train_route(example.route);
        for head in &mut tm_online {
            let feats = head.encode_features(
                &example.vector,
                sig.novelty,
                sig.population_rate_hz,
                sig.active_fraction,
            );
            head.train(&feats, example.route);
        }
    }
    Ok(SeedResult {
        seed,
        offline,
        online,
        windows,
        train_ids,
        test_ids,
    })
}

pub(super) fn mean_std(values: &[f64]) -> (f64, f64) {
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values.iter().map(|x| (x - mean).powi(2)).sum::<f64>()
        / values.len().saturating_sub(1).max(1) as f64;
    (mean, variance.sqrt())
}

fn aggregate(metrics: &[&Metrics]) -> [(f64, f64); 6] {
    std::array::from_fn(|i| mean_std(&metrics.iter().map(|m| m.values()[i]).collect::<Vec<_>>()))
}

fn aggregate_json(values: &[(f64, f64); 6], cortex: bool) -> Value {
    let names = [
        "accuracy",
        "wrong_fast_rate",
        "fast_rate",
        "cost_per_acceptable_answer",
        "healthy_fraction",
        "mean_observe_latency_ms",
    ];
    let mut result = serde_json::Map::new();
    for (i, name) in names.iter().enumerate() {
        result.insert(
            (*name).to_owned(),
            if i >= 4 && !cortex {
                Value::Null
            } else {
                json!({"mean":values[i].0, "std":values[i].1})
            },
        );
    }
    Value::Object(result)
}

fn table_row(name: &str, metrics: &[(f64, f64); 6], cortex: bool) -> String {
    let mut columns = vec![name.to_owned()];
    for (i, (mean, std)) in metrics.iter().enumerate() {
        columns.push(if i >= 4 && !cortex {
            "—".to_owned()
        } else if i == 3 || i == 5 {
            format!("{mean:.3} ± {std:.3}")
        } else {
            format!("{:.2}% ± {:.2}%", mean * 100.0, std * 100.0)
        });
    }
    format!("| {} |\n", columns.join(" | "))
}

pub fn run(args: RoutingArgs) -> Result<()> {
    ensure!(
        args.out.extension().and_then(|e| e.to_str()) != Some("json"),
        "--out must be a markdown path, not .json"
    );
    let data = dataset()?;
    let fast = data.iter().filter(|e| e.route == 0).count();
    ensure!(
        fast > 0 && fast < data.len(),
        "dataset requires both labels"
    );
    let mut results = Vec::new();
    for seed in SEEDS {
        println!("Routing experiment seed {seed}...");
        results.push(run_seed(&data, seed)?);
    }
    let names = [
        "heuristic",
        "always-main",
        "logistic offline",
        "cortex offline",
        "tinymind-dense (CE) offline",
        "tinymind-dense (cost) offline",
        "tinymind-proto offline",
    ];
    let online_names = [
        "logistic online",
        "cortex online",
        "tinymind-dense (CE) online",
        "tinymind-dense (cost) online",
        "tinymind-proto online",
    ];
    let offline: Vec<_> = (0..names.len())
        .map(|i| aggregate(&results.iter().map(|r| &r.offline[i]).collect::<Vec<_>>()))
        .collect();
    let online: Vec<_> = (0..online_names.len())
        .map(|i| aggregate(&results.iter().map(|r| &r.online[i]).collect::<Vec<_>>()))
        .collect();
    let win_ceiling = offline[2][3].0 + offline[2][3].1;
    let wins = offline[3][3].0 < offline[0][3].0 && offline[3][3].0 <= win_ceiling;
    let tinymind_wins = (4..names.len())
        .any(|i| offline[i][3].0 < offline[0][3].0 && offline[i][3].0 <= win_ceiling);
    let header = "| Router | Accuracy | Wrong-fast/all | Fast rate | Cost/acceptable | Healthy | Observe ms |\n\
                  |---|---:|---:|---:|---:|---:|---:|\n";
    let mut table = header.to_owned();
    for (i, name) in names.iter().enumerate() {
        table.push_str(&table_row(name, &offline[i], i >= 3));
    }
    for (i, name) in online_names.iter().enumerate() {
        table.push_str(&table_row(name, &online[i], i >= 1));
    }
    let mut report = format!(
        "# Offline routing experiment\n\n\
         Dataset: {} prompts ({fast} fast_ok, {} main_needed); FNV-1a fingerprint `{:016x}`.\n\n\
         Labels are author/rubric-assigned, NOT model-judged. No actual LLM answers were evaluated.\n\
         Input: 256-dimensional signed FNV-1a feature hashing of lowercase word unigrams, \
         word bigrams, and Unicode character trigrams; L2 normalized. Same vectors for both \
         learned routers. The repository embedder is an API client, not an offline model.\n\n\
         Protocol: seeds {SEEDS:?}, stratified 70/30 split (210 train / 90 test), fresh learners \
         per seed, {EPOCHS} shuffled training epochs for both offline learners. Logistic SGD: \
         learning rate 0.3, L2=0.001, unregularized bias, zero initialization. Cortex uses \
         ObserverConfig defaults except seed and two routes. No reward modulation: supervised \
         labels alone. No test labels train either offline learner. \
         Online learners start fresh and predict then train once in fixed dataset order. \
         Reported ± is sample standard deviation across five seeds (not a confidence interval); \
         online logistic is deterministic, so its std is zero. All ties choose main.\n\n\
         Heuristic faithfully mirrors goals.rs:76-116,492-517 with the default five-task \
         allowlist (summarization excluded), fast provider assumed present and fast reasoning enabled, \
         threshold 0.6. Complexity = 0.6 min(words/120,1) + 0.3 min((and+then clauses)/4,1) \
         + 0.1 min(newlines/5,1), with case-sensitive clause matching.\n\n\
         Cost model: fast=1; main=10; wrong-fast=11 including a main retry. Assume main always \
         produces an acceptable answer, so every prompt is acceptable after any retry; \
         cost/acceptable = total cost / prompts. Wrong-fast rate divides by ALL prompts; \
         conditional wrong-fast/main and confusion counts are in JSON. Accuracy measures agreement \
         with the rubric, not answer quality. Health and call wall latency cover evaluation \
         observations only, excluding training and embedding. Non-cortex health/latency is N/A.\n\n\
         {table}\n\
         Decision rule: cortex **wins routing** only if its offline mean cost/acceptable is \
         strictly lower than the heuristic AND no greater than logistic's mean cost plus \
         one logistic cost std. Result: **{}**.\n\n",
        data.len(),
        data.len() - fast,
        hash(DATA.as_bytes()),
        if wins { "WIN" } else { "NO WIN" }
    );
    if offline[3][4].0 == 0.0 {
        report.push_str("Cortex was unhealthy on every held-out observation: all predictions fell back to main. \
            This is compatible with the observer stub, not evidence of learned routing. Rerun after Track A lands.\n\n");
    } else {
        report.push_str("Cortex was healthy for the fraction shown above; unhealthy observations fell back to main.\n\n");
    }
    report.push_str(
        "## Prequential accuracy by fixed 50-prompt window\n\n\
        | Prompts | Logistic online | Cortex online | Dense (CE) online | Dense (cost) online | Proto online |\n\
        |---|---:|---:|---:|---:|---:|\n",
    );
    let mut window_json = Vec::new();
    for window in 0..results[0].windows.len() {
        let metrics: Vec<_> = (0..online_names.len())
            .map(|i| {
                aggregate(
                    &results
                        .iter()
                        .map(|r| &r.windows[window][i])
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let first = window * WINDOW + 1;
        let last = ((window + 1) * WINDOW).min(data.len());
        report.push_str(&format!(
            "| {first}–{last} | {:.2}% ± {:.2}% | {:.2}% ± {:.2}% | {:.2}% ± {:.2}% | {:.2}% ± {:.2}% | {:.2}% ± {:.2}% |\n",
            metrics[0][0].0 * 100.0,
            metrics[0][0].1 * 100.0,
            metrics[1][0].0 * 100.0,
            metrics[1][0].1 * 100.0,
            metrics[2][0].0 * 100.0,
            metrics[2][0].1 * 100.0,
            metrics[3][0].0 * 100.0,
            metrics[3][0].1 * 100.0,
            metrics[4][0].0 * 100.0,
            metrics[4][0].1 * 100.0,
        ));
        window_json.push(json!({"first":first,"last":last,
            "logistic":aggregate_json(&metrics[0],false),
            "cortex":aggregate_json(&metrics[1],true),
            "tinymind_dense_ce":aggregate_json(&metrics[2],true),
            "tinymind_dense_cost":aggregate_json(&metrics[3],true),
            "tinymind_proto":aggregate_json(&metrics[4],true)}));
    }
    report.push_str("\n## Limits\n\n\
        This synthetic, balanced author-labeled dataset only tests learning the written rubric. \
        It cannot establish production answer quality, actual model costs, safety, or the Phase 1 \
        latency gate. Lexical similarity across prompts may favor hashed features; there is no \
        domain-held-out or template-grouped split. No hyperparameters were tuned on test labels. \
        The five held-out sets overlap, and the online stream is the same across seeds; std is \
        descriptive rather than independent statistical evidence. Main's assumed quality ceiling \
        is a cost-model assumption, not a measured claim. Cortex observes mutate its temporal state \
        during evaluation, but receive no test labels. Timings vary by machine and load.\n");
    let json = json!({
        "dataset":{"count":data.len(),"fast_ok":fast,"main_needed":data.len()-fast,
            "fingerprint_fnv1a":format!("{:016x}",hash(DATA.as_bytes())),
            "label_source":"author-assigned rubric, not model-judged"},
        "protocol":{"seeds":SEEDS,"train_fraction":0.7,"epochs":EPOCHS,
            "embedding_dim":DIM,"embedding":"signed FNV-1a unigrams+bigrams+char-trigrams L2",
            "online_order":"stored dataset order; fresh learners; predict before train",
            "logistic_learning_rate":0.3,"logistic_l2":0.001,
            "cortex_config":ObserverConfig::default()},
        "decision":{"wins_routing":wins,"tinymind_wins_routing":tinymind_wins,"win_ceiling":win_ceiling,
            "rule":"offline mean cost < heuristic mean cost AND <= logistic mean cost + logistic sample std"},
        "offline": names.iter().enumerate().map(|(i,name)| json!({
            "router":name,"metrics":aggregate_json(&offline[i],i>=3)})).collect::<Vec<_>>(),
        "online":{"logistic":aggregate_json(&online[0],false),
            "cortex":aggregate_json(&online[1],true),
            "tinymind_dense_ce":aggregate_json(&online[2],true),
            "tinymind_dense_cost":aggregate_json(&online[3],true),
            "tinymind_proto":aggregate_json(&online[4],true)},
        "online_windows":window_json,
        "runs":results.iter().map(|r| json!({
            "seed":r.seed,"train_ids":r.train_ids,"test_ids":r.test_ids,
            "offline":r.offline.iter().enumerate().map(|(i,m)|json!({
                "router":names[i],"metrics":m.json(i>=3)})).collect::<Vec<_>>(),
            "online":{"logistic":r.online[0].json(false),"cortex":r.online[1].json(true),
                "tinymind_dense_ce":r.online[2].json(true),
                "tinymind_dense_cost":r.online[3].json(true),
                "tinymind_proto":r.online[4].json(true)},
            "windows":r.windows.iter().map(|w|json!({
                "logistic":w[0].json(false),"cortex":w[1].json(true),
                "tinymind_dense_ce":w[2].json(true),
                "tinymind_dense_cost":w[3].json(true),
                "tinymind_proto":w[4].json(true)})).collect::<Vec<_>>()
        })).collect::<Vec<_>>()
    });
    if let Some(parent) = args.out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&args.out, report)?;
    let json_path = args.out.with_extension("json");
    std::fs::write(&json_path, serde_json::to_string_pretty(&json)? + "\n")?;
    println!(
        "\n{table}\nDecision rule: wins only if offline mean cost < heuristic mean cost \
        AND <= logistic mean cost + one logistic cost std ({win_ceiling:.3}).\n\
        SNN Cortex wins routing: {wins}\nTinymind wins routing: {tinymind_wins}\nMarkdown: {}\nJSON: {}",
        args.out.display(),
        json_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heuristic_formula_and_default_allowlist_are_pinned() {
        let input = "classify a and b then c\n";
        let expected = 0.6 * (6.0 / 120.0) + 0.3 * (2.0 / 4.0) + 0.1 / 5.0;
        assert!((complexity(input) - expected).abs() < 1e-6);
        assert_eq!(complexity(&"word ".repeat(120)), 0.6);
        assert_eq!(
            complexity(&format!("{}\n\n\n\n\n", "a and b then ".repeat(60))),
            1.0
        );
        assert_eq!(heuristic("classify a robin"), 0);
        assert_eq!(heuristic("Summarize this sentence"), 1);
        assert_eq!(heuristic("explain a noun"), 1);
        assert_eq!(heuristic(&format!("classify {}", "word ".repeat(119))), 0);
        assert_eq!(
            heuristic(&format!("classify {} and x", "word ".repeat(119))),
            1
        );
        assert_eq!(complexity("a AND b THEN c"), 0.6 * (5.0 / 120.0));
    }

    #[test]
    fn logistic_learns_linearly_separable_toy_set() {
        let mut model = Logistic::new(2);
        let points = [
            ([-1.0, -0.5], 0),
            ([-0.5, -1.0], 0),
            ([1.0, 0.5], 1),
            ([0.5, 1.0], 1),
        ];
        for _ in 0..50 {
            for (x, y) in points {
                model.train(&x, y);
            }
        }
        for (x, y) in points {
            assert_eq!(model.predict(&x), y);
        }
    }

    #[test]
    fn metric_cost_matches_hand_computation() {
        let mut m = Metrics::default();
        for (prediction, truth) in [(0, 0), (0, 1), (1, 1), (1, 0)] {
            m.record(prediction, truth, None);
        }
        assert_eq!(m.values()[..4], [0.5, 0.25, 0.5, 8.0]);
        assert_eq!(m.cost, 1 + 11 + 10 + 10);
        assert_eq!(m.json(false)["wrong_fast_given_main"], 0.5);
    }

    #[test]
    fn dataset_is_balanced_and_nonempty() {
        let data = dataset().unwrap();
        assert_eq!(data.len(), 300);
        let fraction = data.iter().filter(|e| e.route == 0).count() as f32 / data.len() as f32;
        assert!((0.4..=0.6).contains(&fraction));
        assert!(
            data.iter()
                .all(|e| e.vector.len() == DIM && !e.prompt.is_empty())
        );
    }

    #[test]
    fn stratified_split_is_deterministic_disjoint_and_complete() {
        let data = dataset().unwrap();
        let (train, test) = split(&data, 42);
        assert_eq!((train.clone(), test.clone()), split(&data, 42));
        assert_ne!((train.clone(), test.clone()), split(&data, 137));
        assert_eq!((train.len(), test.len()), (210, 90));
        for label in 0..2 {
            assert_eq!(
                train.iter().filter(|i| data[**i].route == label).count(),
                105
            );
            assert_eq!(test.iter().filter(|i| data[**i].route == label).count(), 45);
        }
        let unique: std::collections::HashSet<_> = train.iter().chain(&test).collect();
        assert_eq!(unique.len(), data.len());
    }

    #[test]
    fn hashing_is_deterministic_and_normalized() {
        assert_eq!(embed("Hello World"), embed("hello world"));
        assert_ne!(embed("graph node"), embed("apple pie"));
        let v = embed("a nonempty test input");
        assert!((v.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 1e-5);
        assert!(embed("").iter().all(|x| *x == 0.0));
    }

    #[test]
    fn unhealthy_and_invalid_cortex_signals_fall_back_to_main() {
        let mut signal = CortexSignals::unhealthy(2);
        signal.route_probs = vec![0.9, 0.1];
        assert_eq!(cortex_prediction(&signal), 1);
        signal.healthy = true;
        assert_eq!(cortex_prediction(&signal), 0);
        signal.route_probs = vec![f32::NAN, 0.1];
        assert_eq!(cortex_prediction(&signal), 1);
        signal.route_probs = vec![0.5, 0.5];
        assert_eq!(cortex_prediction(&signal), 1);
        signal.route_probs = vec![0.9, 0.9];
        assert_eq!(cortex_prediction(&signal), 1);
    }
}
