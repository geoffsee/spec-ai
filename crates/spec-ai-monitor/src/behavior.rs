use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::model::AppState;

pub const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BehaviorTick {
    pub tick: i64,
    pub input: Value,
    pub observed: Value,
    pub expected: Value,
    pub reward: Value,
    pub confidence: Value,
    pub evidence: Value,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BehaviorCapture {
    pub scenario: Value,
    pub run_id: Value,
    pub config: Map<String, Value>,
    #[serde(default)]
    pub initial_state: Value,
    pub ticks: Vec<BehaviorTick>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
pub struct ConfigChange {
    pub path: String,
    pub baseline: Value,
    pub candidate: Value,
}

#[derive(Debug, Clone)]
pub struct ComparisonRow {
    pub base: Option<BehaviorTick>,
    pub candidate: Option<BehaviorTick>,
}

#[derive(Debug, Clone)]
pub struct BehaviorComparison {
    pub config: Vec<ConfigChange>,
    pub warnings: Vec<String>,
    pub divergence: Option<i64>,
    pub mismatch: Option<i64>,
    pub confidence_change: Option<i64>,
    pub rows: BTreeMap<i64, ComparisonRow>,
    pub ticks: Vec<i64>,
}

pub fn validate(raw: &Value) -> Result<BehaviorCapture, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "Not a behavior capture".to_string())?;
    let has_truthy = |key: &str| match obj.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(false)) => false,
        Some(Value::String(s)) if s.is_empty() => false,
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => false,
        _ => true,
    };
    if !has_truthy("scenario")
        || !has_truthy("run_id")
        || !obj.get("config").is_some_and(Value::is_object)
        || !obj.get("ticks").is_some_and(Value::is_array)
    {
        return Err("Not a behavior capture".to_string());
    }

    let ticks_val = obj.get("ticks").and_then(Value::as_array).unwrap();
    let mut last: i64 = -1;
    let required = [
        "input",
        "observed",
        "expected",
        "reward",
        "confidence",
        "evidence",
    ];
    for item in ticks_val {
        let tick_obj = item
            .as_object()
            .ok_or_else(|| "Invalid or unordered tick".to_string())?;
        let tick_num = tick_obj
            .get("tick")
            .and_then(Value::as_i64)
            .ok_or_else(|| "Invalid or unordered tick".to_string())?;
        if tick_num <= last || !required.iter().all(|k| tick_obj.contains_key(*k)) {
            return Err("Invalid or unordered tick".to_string());
        }
        last = tick_num;
    }

    serde_json::from_value::<BehaviorCapture>(raw.clone())
        .map_err(|e| format!("Not a behavior capture: {e}"))
}

fn diff_values(a: &Value, b: &Value, path: &str, out: &mut Vec<ConfigChange>) {
    if a == b {
        return;
    }
    match (a, b) {
        (Value::Object(ma), Value::Object(mb)) => {
            let keys: BTreeSet<&String> = ma.keys().chain(mb.keys()).collect();
            for k in keys {
                let va = ma.get(k).unwrap_or(&Value::Null);
                let vb = mb.get(k).unwrap_or(&Value::Null);
                diff_values(va, vb, &format!("{path}/{k}"), out);
            }
        },
        (Value::Array(aa), Value::Array(ab)) => {
            let len = aa.len().max(ab.len());
            for idx in 0..len {
                let va = aa.get(idx).unwrap_or(&Value::Null);
                let vb = ab.get(idx).unwrap_or(&Value::Null);
                diff_values(va, vb, &format!("{path}/{idx}"), out);
            }
        },
        _ => out.push(ConfigChange {
            path: path.to_string(),
            baseline: a.clone(),
            candidate: b.clone(),
        }),
    }
}

pub fn compare(base: Option<&BehaviorCapture>, candidate: &BehaviorCapture) -> BehaviorComparison {
    let mut rows: BTreeMap<i64, ComparisonRow> = BTreeMap::new();
    let mut warnings = Vec::new();

    if let Some(b) = base {
        for t in &b.ticks {
            rows.insert(
                t.tick,
                ComparisonRow {
                    base: Some(t.clone()),
                    candidate: None,
                },
            );
        }
    }
    for t in &candidate.ticks {
        rows.entry(t.tick)
            .and_modify(|r| r.candidate = Some(t.clone()))
            .or_insert(ComparisonRow {
                base: None,
                candidate: Some(t.clone()),
            });
    }

    let mut config = Vec::new();
    if let Some(b) = base {
        diff_values(
            &Value::Object(b.config.clone()),
            &Value::Object(candidate.config.clone()),
            "",
            &mut config,
        );
        config.retain(|d| !d.path.starts_with("/output_dir"));

        if b.scenario != candidate.scenario {
            warnings.push("scenario differs".to_string());
        }
        if b.config.get("seed") != candidate.config.get("seed") {
            warnings.push("seed differs".to_string());
        }
        if b.initial_state != candidate.initial_state {
            warnings.push("initial state differs".to_string());
        }
    }

    let mut divergence = None;
    let mut mismatch = None;
    let mut confidence_change = None;
    let ticks: Vec<i64> = rows.keys().copied().collect();

    for &i in &ticks {
        let row = &rows[&i];
        if base.is_some() && (row.base.is_none() || row.candidate.is_none()) {
            warnings.push(format!("Tick {i}: missing from one run"));
        }
        if let (Some(a), Some(b)) = (&row.base, &row.candidate) {
            if a.input != b.input {
                warnings.push(format!("Tick {i}: input differs"));
            }
            if a.reward != b.reward {
                warnings.push(format!("Tick {i}: reward differs"));
            }
            if a.expected != b.expected {
                warnings.push(format!("Tick {i}: expected differs"));
            }
        }
        if base.is_some() && divergence.is_none() {
            let differs = match (&row.base, &row.candidate) {
                (Some(a), Some(b)) => a.observed != b.observed,
                _ => true,
            };
            if differs {
                divergence = Some(i);
            }
        }
        if confidence_change.is_none()
            && let (Some(a), Some(b)) = (&row.base, &row.candidate)
            && a.confidence != b.confidence
        {
            confidence_change = Some(i);
        }
        if mismatch.is_none()
            && let Some(b) = &row.candidate
            && !b.expected.is_null()
            && !b.observed.is_null()
            && b.expected != b.observed
        {
            mismatch = Some(i);
        }
    }

    BehaviorComparison {
        config,
        warnings,
        divergence,
        mismatch,
        confidence_change,
        rows,
        ticks,
    }
}

pub fn fixture(
    candidate: &BehaviorCapture,
    tick: i64,
    expected: i64,
) -> Result<BehaviorCapture, String> {
    let idx = candidate
        .ticks
        .iter()
        .position(|t| t.tick == tick)
        .ok_or_else(|| "Select a tick and confirm an expectation".to_string())?;
    let mut out = candidate.clone();
    let mut prefix = candidate.ticks[..idx].to_vec();
    let mut last = candidate.ticks[idx].clone();
    last.expected = Value::Number(expected.into());
    prefix.push(last);
    out.ticks = prefix;
    Ok(out)
}

pub fn spawn_capture_watcher(dir: PathBuf, state: AppState) {
    tokio::spawn(async move {
        let mut seen: BTreeMap<String, (u128, u64)> = BTreeMap::new();
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
                continue;
            };
            let mut candidates = Vec::new();
            let mut present = BTreeSet::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".behavior.json") {
                    continue;
                }
                let Ok(meta) = entry.metadata().await else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                present.insert(name.clone());
                let size = meta.len();
                if size as usize > MAX_CAPTURE_BYTES {
                    continue;
                }
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                candidates.push((mtime_ms, size, name, entry.path()));
            }
            candidates.sort_by_key(|(mtime, _, _, _)| *mtime);
            for (mtime_ms, size, name, path) in candidates {
                if seen.get(&name) == Some(&(mtime_ms, size)) {
                    continue;
                }
                let Ok(bytes) = tokio::fs::read(&path).await else {
                    continue;
                };
                let Ok(raw) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                let Ok(capture) = validate(&raw) else {
                    continue;
                };
                seen.insert(name, (mtime_ms, size));
                state.ingest_behavior_capture(capture);
            }
            seen.retain(|name, _| present.contains(name));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_capture(run_id: &str, stdp: bool, tick1_obs: i64, seed: i64) -> Value {
        json!({
            "scenario": "seq-learn",
            "run_id": run_id,
            "config": { "seed": seed, "stdp": stdp, "output_dir": format!("/tmp/{run_id}") },
            "initial_state": { "w": 1 },
            "ticks": [
                { "tick": 0, "input": 1, "observed": 1, "expected": 1, "reward": 1, "confidence": 0.9, "evidence": { "a": 1 } },
                { "tick": 1, "input": 2, "observed": tick1_obs, "expected": 2, "reward": 1, "confidence": 0.5, "evidence": { "a": 2 } }
            ]
        })
    }

    #[test]
    fn validate_rejects_malformed_and_unordered_captures() {
        assert!(validate(&json!(123)).is_err());
        assert!(
            validate(&json!({ "scenario": "", "run_id": "r", "config": {}, "ticks": [] })).is_err()
        );
        assert!(
            validate(&json!({ "scenario": "s", "run_id": "r", "config": [], "ticks": [] }))
                .is_err()
        );
        // Duplicate/unordered tick
        let bad_order = json!({
            "scenario": "s",
            "run_id": "r",
            "config": {},
            "ticks": [
                { "tick": 1, "input": 0, "observed": 0, "expected": 0, "reward": 0, "confidence": 1, "evidence": {} },
                { "tick": 1, "input": 0, "observed": 0, "expected": 0, "reward": 0, "confidence": 1, "evidence": {} }
            ]
        });
        assert!(validate(&bad_order).is_err());
        // Missing required key `evidence`
        let missing_key = json!({
            "scenario": "s",
            "run_id": "r",
            "config": {},
            "ticks": [
                { "tick": 0, "input": 0, "observed": 0, "expected": 0, "reward": 0, "confidence": 1 }
            ]
        });
        assert!(validate(&missing_key).is_err());
    }

    #[test]
    fn compare_ignores_output_dir_and_flags_condition_warnings() {
        let base = validate(&sample_capture("base", true, 2, 42)).unwrap();
        let cand = validate(&sample_capture("cand", false, 0, 99)).unwrap();
        let diff = compare(Some(&base), &cand);

        assert!(
            diff.config
                .iter()
                .all(|c| !c.path.starts_with("/output_dir"))
        );
        assert!(diff.config.iter().any(|c| c.path == "/stdp"));
        assert!(diff.warnings.iter().any(|w| w == "seed differs"));
        assert_eq!(diff.divergence, Some(1));
        assert_eq!(diff.mismatch, Some(1));
    }

    #[test]
    fn fixture_truncates_prefix_and_rejects_missing_tick() {
        let cand = validate(&sample_capture("cand", false, 0, 42)).unwrap();
        let fx = fixture(&cand, 0, 3).unwrap();
        assert_eq!(fx.ticks.len(), 1);
        assert_eq!(fx.ticks[0].expected, json!(3));
        assert!(fixture(&cand, 99, 1).is_err());
    }

    #[tokio::test]
    async fn capture_watcher_ingests_behavior_json_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new("tcp://127.0.0.1:47111".into());
        spawn_capture_watcher(dir.path().to_path_buf(), state.clone());

        // Non-behavior file and invalid JSON should be ignored.
        std::fs::write(dir.path().join("other.json"), b"{}").unwrap();
        std::fs::write(dir.path().join("broken.behavior.json"), b"not json").unwrap();
        std::fs::write(
            dir.path().join("run1.behavior.json"),
            serde_json::to_vec(&sample_capture("run1", true, 2, 42)).unwrap(),
        )
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while state.latest_capture().is_none() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let cap = state.latest_capture().expect("watcher should ingest run1");
        assert_eq!(cap.run_id, json!("run1"));
    }
}
