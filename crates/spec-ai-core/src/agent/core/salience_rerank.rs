//! Stage-2 `W_full` feature extraction and 10d `GraphSalienceHead` reranking
//! for `[Repo Graph]` recall.
//!
//! Takes the `<= 64`-file Stage-1 shortlist from [`super::worktree_index::WorktreeIndex`],
//! reads `W_full` (`<= 512 KB`) for each shortlisted file, computes the 10-feature
//! vector calibrated across 53 repositories, and scores with `GraphSalienceHead`:
//!
//! 0. `bm25_z`: z-score of `W_full` BM25 score across the shortlist
//! 1. `blink_glob_z`: z-score of global `blink-code-16M` cosine similarity (`0.0` if unavailable)
//! 2. `blink_chunk_z`: z-score of max chunk `blink-code-16M` cosine similarity (`0.0` if unavailable)
//! 3. `rrf_local`: pool-local RRF score normalized to `[0.0, 1.0]`
//! 4. `exact_path_hit`: `1.0` if exact relative path appears in query, else `0.0`
//! 5. `basename_hit`: `1.0` if file basename / meaningful stem appears in query, else `0.0`
//! 6. `touch_norm`: normalized git touch count from bounded `git log -n 80` (`0.0` if non-git)
//! 7. `recency_decay`: exponential recency decay from bounded `git log -n 80` (`0.0` if non-git)
//! 8. `path_depth`: normalized slash depth `clamp(slashes / 8.0, 0.0, 1.0)`
//! 9. `test_mismatch`: `1.0` if test file and query doesn't mention test/spec/assert, else `0.0`

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

use spec_ai_otel::KeyValue;
use tracing::warn;

use super::bm25::{SparseDoc, TermInterner, score_bm25_pool, tokenize_code};
use super::graph_extract::canonical_entity_key;
use super::worktree_index::{
    BINARY_PROBE_BYTES, MAX_FILE_BYTES, ShortlistCandidate, cosine_similarity,
    is_local_worktree_embedding_provider, open_confined_worktree_file,
};
use crate::embeddings::EmbeddingsClient;
use crate::neocortex::{GraphSalienceHead, SALIENCE_DIM};
use crate::persistence::GraphNode;

const PATH_BM25_WEIGHT: u16 = 3;
const PATH_MAX_TOKENS: usize = 256;
const BODY_MAX_TOKENS: usize = 65_536;
const GLOBAL_EMBED_MAX_BYTES: usize = 32 * 1024;
const CHUNK_BYTES: usize = 2 * 1024;
const MAX_CHUNKS_PER_FILE: usize = 16;
const EMBED_BATCH_CHUNK: usize = 128;
const RRF_K: f32 = 60.0;
const GIT_LOG_COMMIT_LIMIT: &str = "80";

/// Cached bounded git-log touch and recency statistics for a repository `HEAD`.
#[derive(Debug, Clone)]
pub(crate) struct GitHistoryStats {
    pub root: PathBuf,
    pub head_sha: String,
    pub touch_counts: HashMap<String, u64>,
    pub min_commits_ago: HashMap<String, usize>,
}

impl GitHistoryStats {
    /// Load bounded `git log -n 80 --name-only` stats for `root`, reusing the
    /// cached entry when `(root, HEAD)` is unchanged. Returns `None` for non-git
    /// directories or unborn repositories.
    pub(crate) fn load_or_cached(
        cache: &Mutex<Option<GitHistoryStats>>,
        root: &Path,
    ) -> Option<Self> {
        let started = Instant::now();
        let head_sha = git_head_sha(root)?;

        if let Ok(guard) = cache.lock()
            && let Some(existing) = guard.as_ref()
            && existing.root == root
            && existing.head_sha == head_sha
        {
            spec_ai_otel::instrument::record_histogram(
                "agent.memory.repo_graph_git_history_duration_ms",
                started.elapsed().as_secs_f64() * 1000.0,
                &[KeyValue::new("cache", "hit")],
            );
            return Some(existing.clone());
        }

        let stats = compute_git_history_stats(root, head_sha)?;
        if let Ok(mut guard) = cache.lock() {
            *guard = Some(stats.clone());
        }
        spec_ai_otel::instrument::record_histogram(
            "agent.memory.repo_graph_git_history_duration_ms",
            started.elapsed().as_secs_f64() * 1000.0,
            &[KeyValue::new("cache", "miss")],
        );
        Some(stats)
    }

    pub(crate) fn touch_count(&self, rel_path: &str) -> u64 {
        self.touch_counts.get(rel_path).copied().unwrap_or(0)
    }

    pub(crate) fn touch_norm(&self, rel_path: &str) -> f32 {
        let touches = self.touch_count(rel_path);
        if touches > 0 {
            ((touches as f32).ln_1p() / 4.0).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    pub(crate) fn recency_decay(&self, rel_path: &str) -> f32 {
        self.min_commits_ago
            .get(rel_path)
            .map_or(0.0, |&commits_ago| {
                (-(commits_ago as f32) / 20.0).exp().clamp(0.0, 1.0)
            })
    }
}

/// Scored Stage-2 worktree file candidate.
#[derive(Debug, Clone)]
pub(crate) struct Stage2WorktreeCandidate {
    pub rel_path: String,
    pub canonical_key: String,
    pub score: f32,
    pub features: [f32; SALIENCE_DIM],
    pub declarations: Vec<String>,
    pub line_count: Option<u64>,
    pub git_touches: u64,
}

/// Compute z-scores across `values`, clamping non-finite inputs to `0.0`,
/// returning all `0.0` for single-candidate or zero-variance pools, and
/// clamping finite outputs to `[-3.0, 6.0]`.
pub(crate) fn z_scores(values: &[f32]) -> Vec<f32> {
    let n = values.len();
    if n <= 1 {
        return vec![0.0; n];
    }
    let clean: Vec<f32> = values
        .iter()
        .map(|&v| if v.is_finite() { v } else { 0.0 })
        .collect();
    let n_f = n as f32;
    let mean = clean.iter().sum::<f32>() / n_f;
    let var = clean
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum::<f32>()
        / n_f;
    let std = var.sqrt();
    if !std.is_finite() || std < 1e-5 {
        return vec![0.0; n];
    }
    clean
        .into_iter()
        .map(|v| {
            let z = (v - mean) / std;
            if z.is_finite() {
                z.clamp(-3.0, 6.0)
            } else {
                0.0
            }
        })
        .collect()
}

/// Rank a Stage-1 worktree shortlist (`<= 64` files) using Stage-2 `W_full`
/// 10-feature extraction and `GraphSalienceHead`.
///
/// Results are sorted deterministically by score descending, tie-broken by
/// relative path ascending.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn rank_stage2_worktree_shortlist(
    workspace_root: &Path,
    query: &str,
    query_embedding: Option<&[f32]>,
    embeddings_client: Option<&EmbeddingsClient>,
    shortlist: &[ShortlistCandidate],
    mentioned_paths: &HashSet<String>,
    git_history: Option<&GitHistoryStats>,
    head: &Mutex<GraphSalienceHead>,
) -> Vec<Stage2WorktreeCandidate> {
    let started = Instant::now();
    let n = shortlist.len();
    if n == 0 {
        return Vec::new();
    }

    let mut bodies: Vec<Option<String>> = Vec::with_capacity(n);
    let mut line_counts: Vec<Option<u64>> = Vec::with_capacity(n);
    let mut interner = TermInterner::default();
    let mut full_docs: Vec<SparseDoc> = Vec::with_capacity(n);

    for cand in shortlist {
        let body = read_w_full_utf8(workspace_root, &cand.rel_path);
        let lines = body.as_deref().map(|text| text.lines().count() as u64);
        let path_doc = interner.intern_tokens(&tokenize_code(&cand.rel_path, PATH_MAX_TOKENS));
        let body_doc = match body.as_deref() {
            Some(text) => interner.intern_tokens(&tokenize_code(text, BODY_MAX_TOKENS)),
            None => SparseDoc::default(),
        };
        full_docs.push(TermInterner::merge_weighted(
            &path_doc,
            PATH_BM25_WEIGHT,
            &body_doc,
        ));
        bodies.push(body);
        line_counts.push(lines);
    }

    let doc_refs: Vec<&SparseDoc> = full_docs.iter().collect();
    let q_terms = interner.query_terms(query);
    let bm25_full = score_bm25_pool(&doc_refs, &q_terms);
    let bm25_z = z_scores(&bm25_full);

    let local_client = embeddings_client.filter(|c| is_local_worktree_embedding_provider(c));
    let query_vec = local_client.and(query_embedding.filter(|v| !v.is_empty()));
    let (blink_glob_raw, blink_chunk_raw, has_blink) =
        if let (Some(q_vec), Some(client)) = (query_vec, local_client) {
            compute_w_full_blink_scores(shortlist, &bodies, q_vec, client).await
        } else {
            (vec![0.0; n], vec![0.0; n], false)
        };

    let blink_glob_z = if has_blink {
        z_scores(&blink_glob_raw)
    } else {
        vec![0.0; n]
    };
    let blink_chunk_z = if has_blink {
        z_scores(&blink_chunk_raw)
    } else {
        vec![0.0; n]
    };

    let rel_paths: Vec<&str> = shortlist.iter().map(|c| c.rel_path.as_str()).collect();
    let rrf_local = compute_pool_rrf_local(
        &bm25_full,
        has_blink.then_some((&blink_glob_raw, &blink_chunk_raw)),
        &rel_paths,
    );

    let query_tokens: HashSet<String> = tokenize_code(query, 8_192).into_iter().collect();
    let query_has_test = query_mentions_test(&query_tokens);

    let head_guard = head.lock().unwrap_or_else(|e| e.into_inner());
    let mut scored = Vec::with_capacity(n);
    for (i, cand) in shortlist.iter().enumerate() {
        let exact_path_hit = if mentioned_paths.contains(&cand.rel_path)
            || (!cand.rel_path.is_empty() && query.contains(&cand.rel_path))
        {
            1.0
        } else {
            0.0
        };
        let basename_hit = compute_basename_hit(&cand.rel_path, query, &query_tokens);
        let (touch_norm, recency_decay, git_touches) = match git_history {
            Some(stats) => (
                stats.touch_norm(&cand.rel_path),
                stats.recency_decay(&cand.rel_path),
                stats.touch_count(&cand.rel_path),
            ),
            None => (0.0, 0.0, 0),
        };
        let path_depth = compute_path_depth(&cand.rel_path);
        let test_mismatch =
            if is_test_like_path(&cand.rel_path) && exact_path_hit == 0.0 && !query_has_test {
                1.0
            } else {
                0.0
            };

        let features: [f32; SALIENCE_DIM] = [
            bm25_z[i],
            blink_glob_z[i],
            blink_chunk_z[i],
            rrf_local[i],
            exact_path_hit,
            basename_hit,
            touch_norm,
            recency_decay,
            path_depth,
            test_mismatch,
        ];
        let score = head_guard.score(&features);
        scored.push(Stage2WorktreeCandidate {
            rel_path: cand.rel_path.clone(),
            canonical_key: canonical_entity_key("File", &cand.rel_path),
            score,
            features,
            declarations: cand.declarations.clone(),
            line_count: line_counts[i],
            git_touches,
        });
    }
    drop(head_guard);

    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    let mode = if has_blink { "hybrid" } else { "bm25_only" };
    spec_ai_otel::instrument::record_histogram(
        "agent.memory.repo_graph_stage2_duration_ms",
        started.elapsed().as_secs_f64() * 1000.0,
        &[KeyValue::new("mode", mode)],
    );
    scored
}

/// Input candidate from `project.db` (entity hub or semantic-neighbor `Fact`/`Concept`/`Entity`).
#[derive(Debug, Clone)]
pub(crate) struct DbCandidateInput {
    pub key: String,
    pub node: GraphNode,
    pub matched: bool,
    pub from_semantic_neighbor: bool,
    pub hop: usize,
    pub edge_weight: f32,
}

/// Scored `project.db` graph candidate with 10d `GraphSalienceHead` features.
#[derive(Debug, Clone)]
pub(crate) struct ScoredDbCandidate {
    pub score: f32,
    pub matched: bool,
    pub from_semantic_neighbor: bool,
    pub has_lexical_hit: bool,
    pub key: String,
    pub node: GraphNode,
    pub features: [f32; SALIENCE_DIM],
}

/// Score `project.db` entity and semantic-neighbor candidates using 10d salience features.
pub(crate) fn score_db_candidates(
    query: &str,
    candidates: Vec<DbCandidateInput>,
    head: &GraphSalienceHead,
) -> Vec<ScoredDbCandidate> {
    let n = candidates.len();
    if n == 0 {
        return Vec::new();
    }

    let mut interner = TermInterner::default();
    let mut docs: Vec<SparseDoc> = Vec::with_capacity(n);
    let mut names: Vec<String> = Vec::with_capacity(n);

    for item in &candidates {
        let node = &item.node;
        let name = node
            .properties
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(&node.label)
            .to_string();
        let mut extra_parts: Vec<&str> = node
            .properties
            .get("symbols")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        for prop_key in ["summary", "content", "description", "text"] {
            if let Some(val) = node.properties.get(prop_key).and_then(|v| v.as_str())
                && !val.is_empty()
            {
                extra_parts.push(val);
            }
        }
        let extra_text = extra_parts.join(" ");
        let path_doc = interner.intern_tokens(&tokenize_code(&name, PATH_MAX_TOKENS));
        let sym_doc = interner.intern_tokens(&tokenize_code(&extra_text, 1_024));
        docs.push(TermInterner::merge_weighted(
            &path_doc,
            PATH_BM25_WEIGHT,
            &sym_doc,
        ));
        names.push(name);
    }

    let doc_refs: Vec<&SparseDoc> = docs.iter().collect();
    let q_terms = interner.query_terms(query);
    let bm25_raw = score_bm25_pool(&doc_refs, &q_terms);
    let bm25_z = z_scores(&bm25_raw);
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let rrf_local = compute_pool_rrf_local(&bm25_raw, None, &name_refs);

    let query_tokens: HashSet<String> = tokenize_code(query, 8_192).into_iter().collect();
    let query_has_test = query_mentions_test(&query_tokens);

    let mut scored: Vec<ScoredDbCandidate> = candidates
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            let name = &names[i];
            let exact_path_hit =
                if item.matched || (!name.is_empty() && query.contains(name.as_str())) {
                    1.0
                } else {
                    0.0
                };
            let basename_hit = compute_basename_hit(name, query, &query_tokens);
            let default_touches = u64::from(item.from_semantic_neighbor);
            let touches = item
                .node
                .properties
                .get("touch_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(default_touches);
            let touch_norm = if touches > 0 {
                ((touches as f32).ln_1p() / 4.0).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let (blink_glob_z, recency_decay) = if item.from_semantic_neighbor {
                let w = if item.edge_weight.is_finite() {
                    item.edge_weight.clamp(0.0, 1.0)
                } else {
                    0.7
                };
                let hop_factor = 1.0 / (item.hop.max(1) as f32);
                (
                    (2.0 * w * hop_factor).clamp(0.0, 2.0),
                    (w * hop_factor).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0)
            };
            let path_depth = compute_path_depth(name);
            let test_mismatch =
                if is_test_like_path(name) && exact_path_hit == 0.0 && !query_has_test {
                    1.0
                } else {
                    0.0
                };
            let bm25_feat = if bm25_raw[i] > 0.0 {
                bm25_z[i].max(0.0)
            } else {
                bm25_z[i]
            };
            let features: [f32; SALIENCE_DIM] = [
                bm25_feat,
                blink_glob_z,
                0.0, // blink_chunk_z unavailable without W_full
                rrf_local[i],
                exact_path_hit,
                basename_hit,
                touch_norm,
                recency_decay,
                path_depth,
                test_mismatch,
            ];
            let score = head.score(&features);
            let has_lexical_hit = bm25_raw[i] > 0.0 || exact_path_hit > 0.0 || basename_hit > 0.0;
            ScoredDbCandidate {
                score,
                matched: item.matched,
                from_semantic_neighbor: item.from_semantic_neighbor,
                has_lexical_hit,
                key: item.key,
                node: item.node,
                features,
            }
        })
        .collect();

    scored.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
    scored
}

/// Build 10d salience features for fallback `project.db` graph nodes when a
/// workspace root is unavailable or empty.
#[cfg(test)]
pub(crate) fn score_fallback_db_candidates(
    query: &str,
    candidates: Vec<(String, GraphNode, bool)>,
    head: &GraphSalienceHead,
) -> Vec<(f32, bool, String, GraphNode, [f32; SALIENCE_DIM])> {
    let inputs = candidates
        .into_iter()
        .map(|(key, node, matched)| DbCandidateInput {
            key,
            node,
            matched,
            from_semantic_neighbor: false,
            hop: 2,
            edge_weight: 0.7,
        })
        .collect();
    score_db_candidates(query, inputs, head)
        .into_iter()
        .map(|c| (c.score, c.matched, c.key, c.node, c.features))
        .collect()
}

async fn compute_w_full_blink_scores(
    shortlist: &[ShortlistCandidate],
    bodies: &[Option<String>],
    query_vec: &[f32],
    client: &EmbeddingsClient,
) -> (Vec<f32>, Vec<f32>, bool) {
    let n = shortlist.len();
    let global_texts: Vec<String> = shortlist
        .iter()
        .zip(bodies.iter())
        .map(|(cand, body)| match body.as_deref() {
            Some(text) if !text.is_empty() => {
                let end = text.floor_char_boundary(text.len().min(GLOBAL_EMBED_MAX_BYTES));
                format!("File {}\n{}", cand.rel_path, &text[..end])
            },
            _ => format!("File {}", cand.rel_path),
        })
        .collect();

    let global_refs: Vec<&str> = global_texts.iter().map(String::as_str).collect();
    let global_vecs = match client.embed_batch(&global_refs).await {
        Ok(vecs) if vecs.len() == n => vecs,
        Ok(vecs) => {
            warn!(
                expected = n,
                actual = vecs.len(),
                "Stage-2 W_full global embed_batch length mismatch; using 0.0 for blink features"
            );
            return (vec![0.0; n], vec![0.0; n], false);
        },
        Err(error) => {
            warn!(
                %error,
                "Stage-2 W_full global embed_batch failed; using 0.0 for blink features"
            );
            return (vec![0.0; n], vec![0.0; n], false);
        },
    };

    let glob_scores: Vec<f32> = global_vecs
        .iter()
        .map(|v| cosine_similarity(query_vec, v))
        .collect();
    let mut chunk_scores = glob_scores.clone();

    // Split larger files into up to 16 2KB chunks and batch-embed them.
    let mut chunk_owners: Vec<usize> = Vec::new();
    let mut chunk_slices: Vec<&str> = Vec::new();
    for (idx, body) in bodies.iter().enumerate() {
        let Some(text) = body.as_deref() else {
            continue;
        };
        if text.len() <= CHUNK_BYTES {
            continue;
        }
        for chunk in split_utf8_chunks(text, CHUNK_BYTES, MAX_CHUNKS_PER_FILE) {
            chunk_owners.push(idx);
            chunk_slices.push(chunk);
        }
    }

    if !chunk_slices.is_empty() {
        let mut offset = 0usize;
        while offset < chunk_slices.len() {
            let end = (offset + EMBED_BATCH_CHUNK).min(chunk_slices.len());
            let batch = &chunk_slices[offset..end];
            match client.embed_batch(batch).await {
                Ok(vecs) if vecs.len() == batch.len() => {
                    for (local_i, vec) in vecs.iter().enumerate() {
                        let owner = chunk_owners[offset + local_i];
                        chunk_scores[owner] =
                            chunk_scores[owner].max(cosine_similarity(query_vec, vec));
                    }
                },
                Ok(_) | Err(_) => {
                    // Keep global cosine fallback for remaining chunks.
                    break;
                },
            }
            offset = end;
        }
    }

    (glob_scores, chunk_scores, true)
}

fn compute_pool_rrf_local(
    bm25: &[f32],
    blink: Option<(&[f32], &[f32])>,
    paths: &[&str],
) -> Vec<f32> {
    let n = bm25.len();
    let mut idx_bm: Vec<usize> = (0..n).collect();
    idx_bm.sort_unstable_by(|&a, &b| {
        bm25[b]
            .total_cmp(&bm25[a])
            .then_with(|| paths[a].cmp(paths[b]))
    });
    let mut rank_bm = vec![0usize; n];
    for (r, &i) in idx_bm.iter().enumerate() {
        rank_bm[i] = r;
    }

    if let Some((blink_glob, blink_chunk)) = blink {
        let hybrid: Vec<f32> = blink_glob
            .iter()
            .zip(blink_chunk.iter())
            .map(|(&g, &c)| 0.5 * g + 0.5 * c)
            .collect();
        let mut idx_bl: Vec<usize> = (0..n).collect();
        idx_bl.sort_unstable_by(|&a, &b| {
            hybrid[b]
                .total_cmp(&hybrid[a])
                .then_with(|| paths[a].cmp(paths[b]))
        });
        let mut rank_bl = vec![0usize; n];
        for (r, &i) in idx_bl.iter().enumerate() {
            rank_bl[i] = r;
        }
        (0..n)
            .map(|i| {
                let raw = 1.0 / (RRF_K + (rank_bm[i] + 1) as f32)
                    + 1.0 / (RRF_K + (rank_bl[i] + 1) as f32);
                (raw * 30.5).clamp(0.0, 1.0)
            })
            .collect()
    } else {
        (0..n)
            .map(|i| {
                let raw = 1.0 / (RRF_K + (rank_bm[i] + 1) as f32);
                (raw * 61.0).clamp(0.0, 1.0)
            })
            .collect()
    }
}

fn read_w_full_utf8(workspace_root: &Path, rel_path: &str) -> Option<String> {
    let (file, meta) = open_confined_worktree_file(workspace_root, rel_path)?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let probe_end = buf.len().min(BINARY_PROBE_BYTES);
    if buf[..probe_end].contains(&0) {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn split_utf8_chunks(text: &str, chunk_bytes: usize, max_chunks: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    if text.is_empty() || chunk_bytes == 0 || max_chunks == 0 {
        return chunks;
    }
    let mut start = 0usize;
    while start < text.len() && chunks.len() < max_chunks {
        let target_end = (start + chunk_bytes).min(text.len());
        let mut end = text.floor_char_boundary(target_end);
        if end <= start {
            end = text.ceil_char_boundary((start + 1).min(text.len()));
        }
        let slice = &text[start..end];
        if !slice.trim().is_empty() {
            chunks.push(slice);
        }
        start = end;
    }
    chunks
}

fn compute_path_depth(path: &str) -> f32 {
    let slashes = path.bytes().filter(|&b| b == b'/').count();
    ((slashes as f32) / 8.0).clamp(0.0, 1.0)
}

fn compute_basename_hit(path: &str, query: &str, query_tokens: &HashSet<String>) -> f32 {
    if let Some(stem) = extract_meaningful_stem(path)
        && query_tokens.contains(&stem)
    {
        return 1.0;
    }
    if let Some(file_name) = Path::new(path).file_name().and_then(|s| s.to_str())
        && file_name.len() >= 5
        && query.contains(file_name)
    {
        return 1.0;
    }
    0.0
}

fn extract_meaningful_stem(path: &str) -> Option<String> {
    let stem = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())?
        .to_ascii_lowercase();
    if stem.len() < 4
        || matches!(
            stem.as_str(),
            "main"
                | "init"
                | "__init__"
                | "index"
                | "mod"
                | "lib"
                | "utils"
                | "util"
                | "common"
                | "base"
                | "types"
                | "config"
                | "error"
                | "errors"
                | "test"
                | "tests"
        )
    {
        None
    } else {
        Some(stem)
    }
}

pub(crate) fn is_test_like_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || lower.contains("/fixtures/")
        || lower.contains("/testdata/")
        || lower.starts_with("test/")
        || lower.starts_with("tests/")
        || lower.ends_with("_test.py")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.rs")
        || lower.ends_with(".test.js")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".spec.js")
        || lower.ends_with(".spec.ts")
        || Path::new(&lower)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|f| f.starts_with("test_"))
}

fn query_mentions_test(query_tokens: &HashSet<String>) -> bool {
    query_tokens.contains("test")
        || query_tokens.contains("tests")
        || query_tokens.contains("pytest")
        || query_tokens.contains("unittest")
        || query_tokens.contains("spec")
        || query_tokens.contains("assert")
        || query_tokens.contains("assertion")
}

fn git_head_sha(root: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn compute_git_history_stats(root: &Path, head_sha: String) -> Option<GitHistoryStats> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "log",
            "-n",
            GIT_LOG_COMMIT_LIMIT,
            "--name-only",
            "--format=format:__SPEC_AI_COMMIT__",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let mut touch_counts: HashMap<String, u64> = HashMap::new();
    let mut min_commits_ago: HashMap<String, usize> = HashMap::new();
    let mut current_commit: Option<usize> = None;
    let mut seen_in_commit: HashSet<String> = HashSet::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "__SPEC_AI_COMMIT__" {
            current_commit = Some(current_commit.map_or(0, |c| c + 1));
            seen_in_commit.clear();
            continue;
        }
        let Some(commits_ago) = current_commit else {
            continue;
        };
        let normalized = line.replace('\\', "/");
        let rel = normalized.trim_start_matches("./").to_string();
        if rel.is_empty() || !seen_in_commit.insert(rel.clone()) {
            continue;
        }
        *touch_counts.entry(rel.clone()).or_insert(0) += 1;
        min_commits_ago.entry(rel).or_insert(commits_ago);
    }

    Some(GitHistoryStats {
        root: root.to_path_buf(),
        head_sha,
        touch_counts,
        min_commits_ago,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neocortex::CALIBRATED_TEST_MISMATCH_WEIGHT;

    #[test]
    fn z_scores_handles_single_candidate_zero_variance_and_non_finite() {
        assert_eq!(z_scores(&[]), Vec::<f32>::new());
        assert_eq!(z_scores(&[42.0]), vec![0.0]);
        assert_eq!(z_scores(&[3.5, 3.5, 3.5]), vec![0.0, 0.0, 0.0]);

        let with_non_finite = z_scores(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 10.0]);
        assert_eq!(with_non_finite.len(), 4);
        assert!(with_non_finite.iter().all(|v| v.is_finite()));
        assert!(with_non_finite[3] > 0.0);
        assert!(with_non_finite[0] < 0.0);

        // Extreme outlier clamped to 6.0
        let mut outlier = vec![0.0f32; 100];
        outlier[0] = 1_000_000.0;
        let zs = z_scores(&outlier);
        assert_eq!(zs[0], 6.0);
        assert!(zs.iter().all(|&z| (-3.0..=6.0).contains(&z)));
    }

    #[tokio::test]
    async fn stage2_ranks_matching_w_full_file_deterministically_and_respects_test_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();

        std::fs::write(
            dir.path().join("src/policy_engine.rs"),
            "pub struct PolicyEngine;\n\
             impl PolicyEngine {\n\
                 pub fn evaluate_allowlist(&self) -> bool { true }\n\
                 pub fn check_policy_engine(&self) -> bool { self.evaluate_allowlist() }\n\
             }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("tests/policy_engine_test.rs"),
            "#[test]\nfn policy_allowlist_case() {\n    // PolicyEngine evaluate_allowlist check\n    let _unused = 12345;\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/unrelated.rs"),
            "pub fn format_timestamp(ts: i64) -> String { ts.to_string() }\n",
        )
        .unwrap();

        let shortlist = vec![
            ShortlistCandidate {
                rel_path: "src/policy_engine.rs".to_string(),
                bm25_w_decl: 2.0,
                blink_w_decl: None,
                rrf_stage1: 0.016,
                declarations: vec![
                    "struct PolicyEngine".to_string(),
                    "fn evaluate_allowlist".to_string(),
                ],
            },
            ShortlistCandidate {
                rel_path: "tests/policy_engine_test.rs".to_string(),
                bm25_w_decl: 1.9,
                blink_w_decl: None,
                rrf_stage1: 0.015,
                declarations: vec!["fn evaluates_allowlist".to_string()],
            },
            ShortlistCandidate {
                rel_path: "src/unrelated.rs".to_string(),
                bm25_w_decl: 0.1,
                blink_w_decl: None,
                rrf_stage1: 0.014,
                declarations: vec!["fn format_timestamp".to_string()],
            },
        ];

        let query = "Fix evaluate_allowlist in PolicyEngine";
        let mentioned = HashSet::new();
        let default_head = Mutex::new(GraphSalienceHead::default());
        let penalized_head = Mutex::new(GraphSalienceHead::with_test_mismatch_weight(
            0.15,
            CALIBRATED_TEST_MISMATCH_WEIGHT,
        ));

        let ranked_default = rank_stage2_worktree_shortlist(
            dir.path(),
            query,
            None,
            None,
            &shortlist,
            &mentioned,
            None,
            &default_head,
        )
        .await;
        let ranked_penalized = rank_stage2_worktree_shortlist(
            dir.path(),
            query,
            None,
            None,
            &shortlist,
            &mentioned,
            None,
            &penalized_head,
        )
        .await;

        assert_eq!(ranked_default[0].rel_path, "src/policy_engine.rs");
        assert_eq!(ranked_penalized[0].rel_path, "src/policy_engine.rs");
        // Non-git repo: recency_decay and touch_norm must be 0.0 (never hardcoded 0.8)
        assert_eq!(ranked_default[0].features[6], 0.0);
        assert_eq!(ranked_default[0].features[7], 0.0);

        let test_score_default = ranked_default
            .iter()
            .find(|c| c.rel_path == "tests/policy_engine_test.rs")
            .unwrap()
            .score;
        let test_score_penalized = ranked_penalized
            .iter()
            .find(|c| c.rel_path == "tests/policy_engine_test.rs")
            .unwrap()
            .score;
        assert!(
            test_score_default > test_score_penalized,
            "calibrated test_mismatch penalty (-1.2185) should reduce test file score ({test_score_default} vs {test_score_penalized})"
        );
    }

    #[test]
    fn git_history_stats_reads_bounded_log_and_caches_by_head() {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git command");
            assert!(
                status.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&status.stderr)
            );
        };

        run(&["init"]);
        std::fs::write(dir.path().join("old.rs"), "pub fn old() {}\n").unwrap();
        run(&["add", "old.rs"]);
        run(&["commit", "-m", "add old"]);

        std::fs::write(dir.path().join("recent.rs"), "pub fn recent() {}\n").unwrap();
        run(&["add", "recent.rs"]);
        run(&["commit", "-m", "add recent"]);

        let cache = Mutex::new(None);
        let stats1 = GitHistoryStats::load_or_cached(&cache, dir.path()).expect("git stats");
        assert_eq!(stats1.touch_count("recent.rs"), 1);
        assert_eq!(stats1.touch_count("old.rs"), 1);
        assert!(
            stats1.recency_decay("recent.rs") > stats1.recency_decay("old.rs"),
            "most recent commit should have higher recency_decay"
        );
        assert_eq!(stats1.recency_decay("never_touched.rs"), 0.0);
        assert_eq!(stats1.touch_norm("never_touched.rs"), 0.0);

        // Second call hits cache with same HEAD
        let stats2 = GitHistoryStats::load_or_cached(&cache, dir.path()).expect("cached stats");
        assert_eq!(stats1.head_sha, stats2.head_sha);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stage2_confines_w_full_reads_to_workspace_root_and_skips_remote_embeddings() {
        use crate::embeddings::EmbeddingsService;
        use anyhow::Result;
        use async_trait::async_trait;
        use std::os::unix::fs::symlink;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RemoteOpenAiMock {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl EmbeddingsService for RemoteOpenAiMock {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![vec![1.0, 0.0]; inputs.len()])
            }

            fn provider_name(&self) -> &str {
                "openai"
            }
        }

        let outside = tempfile::tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("outside_secret.rs");
        std::fs::write(
            &outside_file,
            "pub fn ultra_unique_outside_token() { /* ultra_unique_outside_token */ }\n",
        )
        .unwrap();

        let repo = tempfile::tempdir().expect("repo tempdir");
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(
            repo.path().join("src/legit.rs"),
            "pub fn ordinary_helper() {}\n",
        )
        .unwrap();
        symlink(&outside_file, repo.path().join("src/escaped.rs")).unwrap();

        let shortlist = vec![
            ShortlistCandidate {
                rel_path: "src/escaped.rs".to_string(),
                bm25_w_decl: 1.0,
                blink_w_decl: None,
                rrf_stage1: 0.016,
                declarations: Vec::new(),
            },
            ShortlistCandidate {
                rel_path: "src/legit.rs".to_string(),
                bm25_w_decl: 1.0,
                blink_w_decl: None,
                rrf_stage1: 0.016,
                declarations: Vec::new(),
            },
        ];

        let calls = Arc::new(AtomicUsize::new(0));
        let remote_client = EmbeddingsClient::with_service(
            "text-embedding-3-small",
            Arc::new(RemoteOpenAiMock {
                calls: Arc::clone(&calls),
            }),
        );
        let head = Mutex::new(GraphSalienceHead::default());
        let mentioned = HashSet::new();

        let ranked = rank_stage2_worktree_shortlist(
            repo.path(),
            "ultra_unique_outside_token",
            Some(&[1.0, 0.0]),
            Some(&remote_client),
            &shortlist,
            &mentioned,
            None,
            &head,
        )
        .await;

        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "Stage-2 must never send W_full file contents to a remote 'openai' provider"
        );
        let escaped = ranked
            .iter()
            .find(|c| c.rel_path == "src/escaped.rs")
            .unwrap();
        assert_eq!(
            escaped.line_count, None,
            "Stage-2 must reject symlink escaping workspace_root"
        );
        assert_eq!(
            escaped.features[0], 0.0,
            "escaped symlink body must not be read into W_full BM25"
        );
    }

    #[tokio::test]
    #[ignore = "Manual/release latency benchmark for Issue #93 (set SPEC_AI_LATENCY_REPOS=name=path,...)"]
    async fn benchmark_repo_graph_stage1_and_stage2_latency() {
        use std::sync::Arc;

        use super::super::worktree_index::{DEFAULT_SHORTLIST_LIMIT, WorktreeIndex};
        use crate::embeddings::Model2VecEmbeddingsService;

        fn percentile(sorted: &[f64], p: f64) -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
            sorted[idx.min(sorted.len() - 1)]
        }

        let repos_env = std::env::var("SPEC_AI_LATENCY_REPOS").unwrap_or_default();
        if repos_env.trim().is_empty() {
            return;
        }
        let model_dir = std::env::var("SPEC_AI_BLINK_MODEL_DIR")
            .unwrap_or_else(|_| "minishlab/blink-code-16M".to_string());
        let cache_dir = std::env::var("SPEC_AI_BLINK_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp/spec-ai-models"));

        let service = Arc::new(Model2VecEmbeddingsService::new(&model_dir, cache_dir));
        let client = EmbeddingsClient::with_service(&model_dir, service);
        // Pre-load model weights once before measuring per-turn latency
        let _ = client.embed("warmup query").await.expect("blink warmup");

        let queries = [
            "Fix Turn-1 fresh-session graph recall gate and LIMIT 80 entity dilution",
            "Resolve linker relocation overflow in section layout and symbol resolution",
            "Fix ArrayOfDoublesSketch aggregator null handling during segment merge",
            "Handle invalid UTF-8 byte boundary when reading source declarations",
            "Prevent duplicate tool call retries on empty ripgrep search pattern",
            "Update snapshot restore validation when salience feature dimension changes",
            "Fix concurrent query cancellation leak in segment cache manager",
            "Add C++ and Ruby declaration extraction patterns for repository indexing",
            "Ensure deterministic tie-breaking by relative file path in BM25 shortlist",
            "Fix race condition in background process job status polling",
            "Validate configuration schema defaults for test mismatch penalty weight",
            "Optimize chunked cosine similarity batching over large source files",
            "Fix off-by-one line number calculation in unified diff parser",
            "Handle missing git repository gracefully with walkdir directory fallback",
            "Preserve cached prompt prefix across multi-session ACP resume turns",
            "Fix deadlock when acquiring database connection during graph node upsert",
            "Correct exponential recency decay calculation from bounded git commit log",
            "Reject binary files containing NUL bytes in leading 8 KB probe window",
            "Fix memory vector cosine normalization on zero-norm embedding vectors",
            "Support configurable base_url and reasoning effort on OpenAI provider",
        ];

        let mut report = Vec::new();
        for spec in repos_env.split(';') {
            let Some((label, path_str)) = spec.split_once('=') else {
                continue;
            };
            let root = PathBuf::from(path_str);
            assert!(
                root.exists(),
                "repo path does not exist: {}",
                root.display()
            );

            // 1. Cold BM25-only Stage-1
            let mut idx_bm25 = WorktreeIndex::new(&root);
            let t0 = Instant::now();
            let _ = idx_bm25
                .shortlist_with_client(queries[0], None, None, DEFAULT_SHORTLIST_LIMIT)
                .await;
            let cold_stage1_bm25_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let refresh_stats = idx_bm25.last_refresh_stats();

            // Warm BM25-only Stage-1 across 20 queries
            let mut warm_bm25_ms = Vec::with_capacity(queries.len());
            for q in &queries {
                let t = Instant::now();
                let _ = idx_bm25
                    .shortlist_with_client(q, None, None, DEFAULT_SHORTLIST_LIMIT)
                    .await;
                warm_bm25_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            warm_bm25_ms.sort_by(|a, b| a.total_cmp(b));

            // 2. Cold Hybrid (BM25 + blink-code-16M) Stage-1 + git log + Stage-2
            let mut idx_hybrid = WorktreeIndex::new(&root);
            let git_cache: Mutex<Option<GitHistoryStats>> = Mutex::new(None);
            let head = Mutex::new(GraphSalienceHead::default());
            let mentioned = HashSet::new();

            let q0_vec = client.embed(queries[0]).await.expect("embed q0");
            let t_s1 = Instant::now();
            let short0 = idx_hybrid
                .shortlist_with_client(
                    queries[0],
                    Some(&q0_vec),
                    Some(&client),
                    DEFAULT_SHORTLIST_LIMIT,
                )
                .await;
            let cold_stage1_hybrid_ms = t_s1.elapsed().as_secs_f64() * 1000.0;

            let t_git = Instant::now();
            let git_stats = GitHistoryStats::load_or_cached(&git_cache, &root);
            let cold_git_ms = t_git.elapsed().as_secs_f64() * 1000.0;

            let t_s2 = Instant::now();
            let _ = rank_stage2_worktree_shortlist(
                &root,
                queries[0],
                Some(&q0_vec),
                Some(&client),
                &short0,
                &mentioned,
                git_stats.as_ref(),
                &head,
            )
            .await;
            let cold_stage2_hybrid_ms = t_s2.elapsed().as_secs_f64() * 1000.0;

            // 3. Warm Hybrid (20 queries): Stage-1, cached git, Stage-2, and Total
            let mut warm_s1_hybrid = Vec::with_capacity(queries.len());
            let mut warm_git = Vec::with_capacity(queries.len());
            let mut warm_s2_hybrid = Vec::with_capacity(queries.len());
            let mut warm_s2_bm25 = Vec::with_capacity(queries.len());
            let mut warm_total_hybrid = Vec::with_capacity(queries.len());

            for q in &queries {
                let t_tot = Instant::now();
                let q_vec = client.embed(q).await.expect("embed q");

                let t1 = Instant::now();
                let short = idx_hybrid
                    .shortlist_with_client(q, Some(&q_vec), Some(&client), DEFAULT_SHORTLIST_LIMIT)
                    .await;
                let s1_ms = t1.elapsed().as_secs_f64() * 1000.0;

                let tg = Instant::now();
                let gs = GitHistoryStats::load_or_cached(&git_cache, &root);
                let g_ms = tg.elapsed().as_secs_f64() * 1000.0;

                let t2 = Instant::now();
                let _ = rank_stage2_worktree_shortlist(
                    &root,
                    q,
                    Some(&q_vec),
                    Some(&client),
                    &short,
                    &mentioned,
                    gs.as_ref(),
                    &head,
                )
                .await;
                let s2_ms = t2.elapsed().as_secs_f64() * 1000.0;
                let tot_ms = t_tot.elapsed().as_secs_f64() * 1000.0;

                let t2_bm = Instant::now();
                let _ = rank_stage2_worktree_shortlist(
                    &root,
                    q,
                    None,
                    None,
                    &short,
                    &mentioned,
                    gs.as_ref(),
                    &head,
                )
                .await;
                let s2_bm_ms = t2_bm.elapsed().as_secs_f64() * 1000.0;

                warm_s1_hybrid.push(s1_ms);
                warm_git.push(g_ms);
                warm_s2_hybrid.push(s2_ms);
                warm_s2_bm25.push(s2_bm_ms);
                warm_total_hybrid.push(tot_ms);
            }

            warm_s1_hybrid.sort_by(|a, b| a.total_cmp(b));
            warm_git.sort_by(|a, b| a.total_cmp(b));
            warm_s2_hybrid.sort_by(|a, b| a.total_cmp(b));
            warm_s2_bm25.sort_by(|a, b| a.total_cmp(b));
            warm_total_hybrid.sort_by(|a, b| a.total_cmp(b));

            report.push(serde_json::json!({
                "repo": label,
                "enumerated_files": refresh_stats.total_enumerated,
                "indexed_files": refresh_stats.indexed_files,
                "skipped_files": refresh_stats.skipped_files,
                "cold_stage1_bm25_ms": cold_stage1_bm25_ms,
                "warm_stage1_bm25_p50_ms": percentile(&warm_bm25_ms, 0.50),
                "warm_stage1_bm25_p95_ms": percentile(&warm_bm25_ms, 0.95),
                "cold_stage1_hybrid_ms": cold_stage1_hybrid_ms,
                "warm_stage1_hybrid_p50_ms": percentile(&warm_s1_hybrid, 0.50),
                "warm_stage1_hybrid_p95_ms": percentile(&warm_s1_hybrid, 0.95),
                "cold_git_log80_ms": cold_git_ms,
                "warm_git_log80_p50_ms": percentile(&warm_git, 0.50),
                "cold_stage2_w_full_hybrid_ms": cold_stage2_hybrid_ms,
                "warm_stage2_w_full_hybrid_p50_ms": percentile(&warm_s2_hybrid, 0.50),
                "warm_stage2_w_full_hybrid_p95_ms": percentile(&warm_s2_hybrid, 0.95),
                "warm_stage2_w_full_bm25_p50_ms": percentile(&warm_s2_bm25, 0.50),
                "warm_stage2_w_full_bm25_p95_ms": percentile(&warm_s2_bm25, 0.95),
                "warm_end_to_end_hybrid_p50_ms": percentile(&warm_total_hybrid, 0.50),
                "warm_end_to_end_hybrid_p95_ms": percentile(&warm_total_hybrid, 0.95),
            }));
        }

        println!(
            "REPO_GRAPH_LATENCY_JSON={}",
            serde_json::to_string_pretty(&report).unwrap()
        );
    }
}
