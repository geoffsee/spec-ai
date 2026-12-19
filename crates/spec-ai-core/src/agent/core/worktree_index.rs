//! Whole-worktree `W_decl` Stage-1 lexical + semantic shortlist for `[Repo Graph]`.
//!
//! Enumerates repository files (via `git ls-files -z --cached --others --exclude-standard`
//! with a `walkdir` fallback),
//! filters out oversized (`> 512 KB`) and binary (NUL-byte) files, extracts up to
//! 24 top-level declarations from the first `64 KB` of each source file, and caches
//! per-file `W_decl` summaries + optional embeddings keyed by `(rel_path, mtime, size)`.
//!
//! Stage-1 produces a deterministic shortlist of at most `limit` (default `64`) files:
//! - When embeddings are available: `Top-32 BM25 ∪ Top-32 blink-code-16M` (cosine
//!   similarity), padded if needed and ordered deterministically by Reciprocal Rank
//!   Fusion (`1/(60 + rank_bm25) + 1/(60 + rank_blink)`).
//! - When embeddings are unavailable: BM25-only top-`limit`.
//!
//! **Important:** RRF is used **only** for Stage-1 union/ordering of the `<= 64`-file
//! shortlist, **not** for final top-6 `[Repo Graph]` ranking (which happens in Stage-2).

#![allow(dead_code)] // Wired into `[Repo Graph]` recall in Wave 2.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime};

use regex::Regex;
use spec_ai_otel::KeyValue;
use tracing::warn;
use walkdir::WalkDir;

use super::bm25::{SparseDoc, TermInterner, score_bm25_pool, tokenize_code};
use crate::embeddings::EmbeddingsClient;

/// Maximum file size eligible for worktree indexing (512 KB).
pub(crate) const MAX_FILE_BYTES: u64 = 512 * 1024;
/// Number of leading bytes probed for a NUL (`0x00`) byte to reject binary files (8 KB).
pub(crate) const BINARY_PROBE_BYTES: usize = 8 * 1024;
/// Maximum prefix scanned per file when extracting `W_decl` declarations (64 KB).
pub(crate) const W_DECL_SCAN_BYTES: usize = 64 * 1024;
/// Maximum number of declarations extracted per file.
pub(crate) const MAX_DECLARATIONS: usize = 24;
/// Default Stage-1 shortlist size cap.
pub(crate) const DEFAULT_SHORTLIST_LIMIT: usize = 64;

const PATH_BM25_WEIGHT: u16 = 3;
const PATH_MAX_TOKENS: usize = 256;
const DECL_MAX_TOKENS: usize = 1_024;
const RRF_K: f32 = 60.0;
const EMBED_BATCH_CHUNK: usize = 128;

const WALKDIR_SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv", "dist", "build"];

/// Return `true` only for local in-process embedding backends (`model2vec`, `ort`)
/// that can embed repository source files locally without sending workspace code
/// over the network to a remote API.
pub(crate) fn is_local_worktree_embedding_provider(client: &EmbeddingsClient) -> bool {
    matches!(client.provider_name(), "model2vec" | "ort")
}

/// Open a workspace-relative source file strictly confined inside `workspace_root`.
///
/// Rejects empty, absolute, or `..`-traversing paths, symlinks anywhere beneath
/// `workspace_root`, paths whose canonical target escapes `canonical_root`,
/// non-regular files, and files larger than [`MAX_FILE_BYTES`], while keeping
/// ordinary files inside symlinked system tempdirs (e.g. macOS `/var` -> `/private/var`)
/// working seamlessly.
pub(crate) fn open_confined_worktree_file(
    workspace_root: &Path,
    rel_path: &str,
) -> Option<(File, std::fs::Metadata)> {
    let canonical_root = workspace_root.canonicalize().ok()?;
    let (canonical_target, pre_meta) = confined_regular_metadata(&canonical_root, rel_path)?;
    if pre_meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let file = File::open(&canonical_target).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    Some((file, meta))
}

fn confined_regular_metadata(
    canonical_root: &Path,
    rel_path: &str,
) -> Option<(PathBuf, std::fs::Metadata)> {
    use std::path::Component;

    if rel_path.is_empty() {
        return None;
    }
    let rel = Path::new(rel_path);
    if rel.is_absolute() {
        return None;
    }

    let mut cur = canonical_root.to_path_buf();
    let mut saw_normal = false;
    let mut last_meta = None;
    for comp in rel.components() {
        match comp {
            Component::CurDir => {},
            Component::Normal(part) => {
                saw_normal = true;
                cur.push(part);
                let sym_meta = std::fs::symlink_metadata(&cur).ok()?;
                if sym_meta.file_type().is_symlink() {
                    return None;
                }
                last_meta = Some(sym_meta);
            },
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return None;
            },
        }
    }
    if !saw_normal {
        return None;
    }
    let meta = last_meta?;
    if !meta.is_file() {
        return None;
    }
    let canonical_target = cur.canonicalize().ok()?;
    if !canonical_target.starts_with(canonical_root) {
        return None;
    }
    Some((canonical_target, meta))
}

/// A Stage-1 candidate file produced by [`WorktreeIndex::shortlist`] or
/// [`WorktreeIndex::shortlist_with_client`].
///
/// Note: `rrf_stage1` is used **only** for Stage-1 union and ordering of the
/// `<= 64`-file shortlist, not for final top-6 `[Repo Graph]` ranking.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ShortlistCandidate {
    pub rel_path: String,
    pub bm25_w_decl: f32,
    pub blink_w_decl: Option<f32>,
    pub rrf_stage1: f32,
    pub declarations: Vec<String>,
}

/// Statistics from the most recent worktree refresh (useful for telemetry and tests).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RefreshStats {
    pub total_enumerated: usize,
    pub indexed_files: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub skipped_files: usize,
    pub used_git: bool,
}

#[derive(Clone, Debug)]
struct FileWDecl {
    declarations: Vec<String>,
    w_decl_text: String,
    bm25_doc: SparseDoc,
    embedding: Option<Vec<f32>>,
}

#[derive(Clone, Debug)]
struct CachedFileEntry {
    mtime: Option<SystemTime>,
    size: u64,
    /// `None` when the file was skipped (`> 512 KB`, binary, non-UTF-8, or unreadable).
    summary: Option<FileWDecl>,
}

/// Reusable whole-worktree `W_decl` index with `(rel_path, mtime, size)` caching.
#[derive(Debug)]
pub(crate) struct WorktreeIndex {
    root: PathBuf,
    interner: TermInterner,
    entries: HashMap<String, CachedFileEntry>,
    last_refresh: RefreshStats,
}

impl WorktreeIndex {
    /// Create an empty worktree index rooted at `root`.
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            interner: TermInterner::default(),
            entries: HashMap::new(),
            last_refresh: RefreshStats::default(),
        }
    }

    /// Root directory of the indexed worktree.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Statistics from the most recent refresh.
    pub(crate) fn last_refresh_stats(&self) -> RefreshStats {
        self.last_refresh
    }

    /// Number of currently cached file entries (including skipped-file sentinels).
    pub(crate) fn cached_len(&self) -> usize {
        self.entries.len()
    }

    /// Refresh the worktree cache, re-reading only files whose `(mtime, size)`
    /// changed since the previous call and pruning deleted files.
    ///
    /// Returns the sorted list of relative paths that currently have an indexed
    /// `W_decl` summary.
    pub(crate) fn refresh(&mut self) -> Vec<String> {
        let Ok(canonical_root) = self.root.canonicalize() else {
            self.entries.clear();
            self.last_refresh = RefreshStats::default();
            return Vec::new();
        };

        let (rel_paths, used_git) = enumerate_worktree_files(&self.root);
        let active_set: HashSet<&str> = rel_paths.iter().map(String::as_str).collect();
        self.entries.retain(|k, _| active_set.contains(k.as_str()));

        let mut stats = RefreshStats {
            total_enumerated: rel_paths.len(),
            used_git,
            ..RefreshStats::default()
        };

        let mut indexed = Vec::with_capacity(rel_paths.len());

        for rel_path in rel_paths {
            let Some((_canonical_target, meta)) =
                confined_regular_metadata(&canonical_root, &rel_path)
            else {
                self.entries.remove(&rel_path);
                stats.skipped_files += 1;
                continue;
            };

            let mtime = meta.modified().ok();
            let size = meta.len();

            if let Some(existing) = self.entries.get(&rel_path)
                && existing.mtime == mtime
                && existing.size == size
            {
                stats.cache_hits += 1;
                if existing.summary.is_some() {
                    indexed.push(rel_path);
                } else {
                    stats.skipped_files += 1;
                }
                continue;
            }

            stats.cache_misses += 1;
            let summary = if size > MAX_FILE_BYTES {
                None
            } else {
                build_file_w_decl(&self.root, &rel_path, &mut self.interner)
            };

            let has_summary = summary.is_some();
            self.entries.insert(
                rel_path.clone(),
                CachedFileEntry {
                    mtime,
                    size,
                    summary,
                },
            );

            if has_summary {
                indexed.push(rel_path);
            } else {
                stats.skipped_files += 1;
            }
        }

        stats.indexed_files = indexed.len();
        self.last_refresh = stats;

        spec_ai_otel::instrument::record_counter(
            "agent.memory.repo_graph_worktree_files",
            stats.indexed_files as u64,
            &[KeyValue::new(
                "source",
                if used_git { "git" } else { "walkdir" },
            )],
        );

        indexed
    }

    /// Compute the Stage-1 `<= limit` (default `64`) shortlist synchronously using
    /// an optional `embed_fn` callback for `W_decl` embeddings.
    ///
    /// - When `query_embedding` is `Some` (non-empty) and embeddings are available
    ///   (either already cached or computed via `embed_fn`), computes
    ///   `Top-32 BM25 ∪ Top-32 blink-code-16M` ordered deterministically by RRF
    ///   (`1/(60 + rank_bm25) + 1/(60 + rank_blink)`).
    /// - Otherwise falls back to BM25-only top-`limit`.
    ///
    /// Note: RRF is **only** for Stage-1 union/ordering, not final top-6 ranking.
    pub(crate) fn shortlist(
        &mut self,
        query: &str,
        query_embedding: Option<&[f32]>,
        embed_fn: Option<&dyn Fn(&str) -> Option<Vec<f32>>>,
        limit: usize,
    ) -> Vec<ShortlistCandidate> {
        let started = Instant::now();
        let limit = if limit == 0 {
            return Vec::new();
        } else {
            limit
        };

        let indexed_paths = self.refresh();
        if indexed_paths.is_empty() {
            record_stage1_telemetry(started, "bm25_only", 0);
            return Vec::new();
        }

        let query_vec = query_embedding.filter(|v| !v.is_empty());
        if let (Some(_), Some(embed)) = (query_vec, embed_fn) {
            for rel_path in &indexed_paths {
                if let Some(entry) = self.entries.get_mut(rel_path)
                    && let Some(summary) = entry.summary.as_mut()
                    && summary.embedding.is_none()
                {
                    summary.embedding = embed(&summary.w_decl_text).filter(|v| !v.is_empty());
                }
            }
        }

        let (candidates, mode) = self.rank_stage1(&indexed_paths, query, query_vec, limit);
        record_stage1_telemetry(started, mode, candidates.len());
        candidates
    }

    /// Async Stage-1 shortlist helper integrated with `spec-ai-core`'s
    /// [`EmbeddingsClient`], batching uncached `W_decl` texts in chunks so
    /// Wave 2 can call it directly from `AgentCore`.
    ///
    /// Falls back gracefully to BM25-only if `embeddings_client` or
    /// `query_embedding` is absent or if batch embedding fails.
    ///
    /// Note: RRF is **only** for Stage-1 union/ordering, not final top-6 ranking.
    pub(crate) async fn shortlist_with_client(
        &mut self,
        query: &str,
        query_embedding: Option<&[f32]>,
        embeddings_client: Option<&EmbeddingsClient>,
        limit: usize,
    ) -> Vec<ShortlistCandidate> {
        let started = Instant::now();
        if limit == 0 {
            return Vec::new();
        }

        let indexed_paths = self.refresh();
        if indexed_paths.is_empty() {
            record_stage1_telemetry(started, "bm25_only", 0);
            return Vec::new();
        }

        let local_client = embeddings_client.filter(|c| is_local_worktree_embedding_provider(c));
        let query_vec = local_client.and(query_embedding.filter(|v| !v.is_empty()));
        if let (Some(_), Some(client)) = (query_vec, local_client) {
            self.populate_embeddings_with_client(&indexed_paths, client)
                .await;
        }

        let (candidates, mode) = self.rank_stage1(&indexed_paths, query, query_vec, limit);
        record_stage1_telemetry(started, mode, candidates.len());
        candidates
    }

    async fn populate_embeddings_with_client(
        &mut self,
        indexed_paths: &[String],
        client: &EmbeddingsClient,
    ) {
        let missing: Vec<(String, String)> = indexed_paths
            .iter()
            .filter_map(|rel_path| {
                let summary = self.entries.get(rel_path)?.summary.as_ref()?;
                summary
                    .embedding
                    .is_none()
                    .then(|| (rel_path.clone(), summary.w_decl_text.clone()))
            })
            .collect();

        for chunk in missing.chunks(EMBED_BATCH_CHUNK) {
            let inputs: Vec<&str> = chunk.iter().map(|(_, text)| text.as_str()).collect();
            let vectors = match client.embed_batch(&inputs).await {
                Ok(vectors) if vectors.len() == chunk.len() => vectors,
                Ok(vectors) => {
                    warn!(
                        expected = chunk.len(),
                        actual = vectors.len(),
                        "Worktree W_decl embed_batch length mismatch; falling back to BM25-only for remaining files"
                    );
                    break;
                },
                Err(error) => {
                    warn!(
                        %error,
                        "Worktree W_decl embed_batch failed; falling back to BM25-only"
                    );
                    break;
                },
            };

            for ((rel_path, _), vec) in chunk.iter().zip(vectors) {
                if !vec.is_empty()
                    && let Some(entry) = self.entries.get_mut(rel_path)
                    && let Some(summary) = entry.summary.as_mut()
                {
                    summary.embedding = Some(vec);
                }
            }
        }
    }

    fn rank_stage1(
        &self,
        indexed_paths: &[String],
        query: &str,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> (Vec<ShortlistCandidate>, &'static str) {
        let n = indexed_paths.len();
        let cap = limit.min(n);

        let mut docs: Vec<&SparseDoc> = Vec::with_capacity(n);
        let mut summaries: Vec<&FileWDecl> = Vec::with_capacity(n);
        for rel_path in indexed_paths {
            let summary = self
                .entries
                .get(rel_path)
                .and_then(|e| e.summary.as_ref())
                .expect("indexed_paths only contains entries with summaries");
            docs.push(&summary.bm25_doc);
            summaries.push(summary);
        }

        let query_terms = self.interner.query_terms(query);
        let bm25_scores = score_bm25_pool(&docs, &query_terms);

        let mut idx_bm: Vec<usize> = (0..n).collect();
        idx_bm.sort_unstable_by(|&a, &b| {
            bm25_scores[b]
                .total_cmp(&bm25_scores[a])
                .then_with(|| indexed_paths[a].cmp(&indexed_paths[b]))
        });

        if let Some(q_vec) = query_embedding {
            let blink_scores: Vec<Option<f32>> = summaries
                .iter()
                .map(|s| {
                    s.embedding
                        .as_deref()
                        .filter(|v| v.len() == q_vec.len())
                        .map(|v| cosine_similarity(q_vec, v))
                })
                .collect();

            let mut idx_bl: Vec<usize> = (0..n).filter(|&i| blink_scores[i].is_some()).collect();

            if !idx_bl.is_empty() {
                let mut rank_bm = vec![0usize; n];
                for (r, &i) in idx_bm.iter().enumerate() {
                    rank_bm[i] = r;
                }

                idx_bl.sort_unstable_by(|&a, &b| {
                    blink_scores[b]
                        .expect("idx_bl filtered to Some")
                        .total_cmp(&blink_scores[a].expect("idx_bl filtered to Some"))
                        .then_with(|| indexed_paths[a].cmp(&indexed_paths[b]))
                });

                let mut rank_bl: Vec<Option<usize>> = vec![None; n];
                for (r, &i) in idx_bl.iter().enumerate() {
                    rank_bl[i] = Some(r);
                }

                let mut rrf_scores = vec![0.0_f32; n];
                for i in 0..n {
                    let bm_term = 1.0 / (RRF_K + (rank_bm[i] + 1) as f32);
                    let bl_term = rank_bl[i].map_or(0.0, |r| 1.0 / (RRF_K + (r + 1) as f32));
                    rrf_scores[i] = bm_term + bl_term;
                }

                // Stage-1 union: Top-(limit/2) BM25 ∪ Top-(limit/2) blink-code-16M
                // (Top-32 ∪ Top-32 for default limit = 64), padded to `cap` by RRF.
                let selected =
                    select_hybrid_shortlist(&idx_bm, &idx_bl, &rrf_scores, indexed_paths, cap);

                let candidates = selected
                    .into_iter()
                    .map(|i| ShortlistCandidate {
                        rel_path: indexed_paths[i].clone(),
                        bm25_w_decl: bm25_scores[i],
                        blink_w_decl: blink_scores[i],
                        rrf_stage1: rrf_scores[i],
                        declarations: summaries[i].declarations.clone(),
                    })
                    .collect();

                return (candidates, "hybrid");
            }
        }

        let candidates = idx_bm
            .into_iter()
            .take(cap)
            .enumerate()
            .map(|(rank, i)| ShortlistCandidate {
                rel_path: indexed_paths[i].clone(),
                bm25_w_decl: bm25_scores[i],
                blink_w_decl: None,
                rrf_stage1: 1.0 / (RRF_K + (rank + 1) as f32),
                declarations: summaries[i].declarations.clone(),
            })
            .collect();

        (candidates, "bm25_only")
    }
}

fn select_hybrid_shortlist(
    idx_bm: &[usize],
    idx_bl: &[usize],
    rrf_scores: &[f32],
    indexed_paths: &[String],
    cap: usize,
) -> Vec<usize> {
    let n = indexed_paths.len();
    let half = (cap / 2).max(1);
    let mut in_short = vec![false; n];
    let mut selected: Vec<usize> = Vec::with_capacity(cap);

    for &i in idx_bm.iter().take(half).chain(idx_bl.iter().take(half)) {
        if selected.len() >= cap {
            break;
        }
        if !in_short[i] {
            in_short[i] = true;
            selected.push(i);
        }
    }

    if selected.len() < cap {
        let mut idx_rrf: Vec<usize> = (0..n).collect();
        idx_rrf.sort_unstable_by(|&a, &b| {
            rrf_scores[b]
                .total_cmp(&rrf_scores[a])
                .then_with(|| indexed_paths[a].cmp(&indexed_paths[b]))
        });
        for i in idx_rrf {
            if selected.len() >= cap {
                break;
            }
            if !in_short[i] {
                in_short[i] = true;
                selected.push(i);
            }
        }
    }

    selected.sort_unstable_by(|&a, &b| {
        rrf_scores[b]
            .total_cmp(&rrf_scores[a])
            .then_with(|| indexed_paths[a].cmp(&indexed_paths[b]))
    });
    selected.truncate(cap);
    selected
}

fn record_stage1_telemetry(started: Instant, mode: &'static str, candidate_count: usize) {
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    spec_ai_otel::instrument::record_histogram(
        "agent.memory.repo_graph_stage1_duration_ms",
        duration_ms,
        &[KeyValue::new("mode", mode)],
    );
    spec_ai_otel::instrument::record_counter(
        "agent.memory.repo_graph_stage1_candidates",
        candidate_count as u64,
        &[KeyValue::new("mode", mode)],
    );
}

/// Enumerate worktree files using `git ls-files -z` with a `walkdir` fallback.
/// Returns `(sorted_relative_paths, used_git)`.
fn enumerate_worktree_files(root: &Path) -> (Vec<String>, bool) {
    if let Some(paths) = enumerate_via_git(root) {
        return (paths, true);
    }
    (enumerate_via_walkdir(root), false)
}

fn enumerate_via_git(root: &Path) -> Option<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let mut paths = Vec::new();
    for entry in output.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(raw) = std::str::from_utf8(entry) else {
            continue;
        };
        let normalized = normalize_rel_path(raw);
        if !normalized.is_empty() {
            paths.push(normalized);
        }
    }
    paths.sort_unstable();
    paths.dedup();
    Some(paths)
}

fn enumerate_via_walkdir(root: &Path) -> Vec<String> {
    let mut paths = Vec::new();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_dir() {
                let name = entry.file_name().to_string_lossy();
                if name.starts_with('.') || WALKDIR_SKIP_DIRS.contains(&name.as_ref()) {
                    return false;
                }
            }
            true
        });

    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let normalized = normalize_rel_path(&rel.to_string_lossy());
        if !normalized.is_empty() {
            paths.push(normalized);
        }
    }

    paths.sort_unstable();
    paths.dedup();
    paths
}

fn normalize_rel_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    replaced.trim_start_matches("./").to_string()
}

fn build_file_w_decl(
    workspace_root: &Path,
    rel_path: &str,
    interner: &mut TermInterner,
) -> Option<FileWDecl> {
    let (mut file, _meta) = open_confined_worktree_file(workspace_root, rel_path)?;
    let mut raw_buf = Vec::with_capacity(BINARY_PROBE_BYTES);
    file.by_ref()
        .take(W_DECL_SCAN_BYTES as u64)
        .read_to_end(&mut raw_buf)
        .ok()?;

    let probe_end = raw_buf.len().min(BINARY_PROBE_BYTES);
    if raw_buf[..probe_end].contains(&0) {
        return None;
    }

    let text_prefix = decode_utf8_prefix(&raw_buf)?;
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let declarations = extract_declarations(text_prefix, &ext);
    let decl_joined = declarations.join(", ");
    let w_decl_text = build_w_decl_text(rel_path, &decl_joined);

    let path_doc = interner.intern_tokens(&tokenize_code(rel_path, PATH_MAX_TOKENS));
    let decl_doc = interner.intern_tokens(&tokenize_code(&decl_joined, DECL_MAX_TOKENS));
    let bm25_doc = TermInterner::merge_weighted(&path_doc, PATH_BM25_WEIGHT, &decl_doc);

    Some(FileWDecl {
        declarations,
        w_decl_text,
        bm25_doc,
        embedding: None,
    })
}

fn decode_utf8_prefix(bytes: &[u8]) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(err) if err.error_len().is_none() => {
            // Multi-byte UTF-8 character truncated at the 64 KB read cap.
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        },
        Err(_) => None,
    }
}

/// Build the `W_decl` summary text with `rel_path` weighted `3x` followed by
/// extracted declarations.
pub(crate) fn build_w_decl_text(rel_path: &str, decl_joined: &str) -> String {
    if decl_joined.is_empty() {
        format!("{rel_path}\n{rel_path}\n{rel_path}")
    } else {
        format!("{rel_path}\n{rel_path}\n{rel_path}\n{decl_joined}")
    }
}

/// Extract up to [`MAX_DECLARATIONS`] (24) unique top-level declarations from the
/// first [`W_DECL_SCAN_BYTES`] (64 KB) of `source` for supported languages:
/// Rust, Python, JS/TS, Go, Java/Kotlin, C/C++, Ruby, and PHP.
pub(crate) fn extract_declarations(source: &str, ext: &str) -> Vec<String> {
    static RUST_RE: OnceLock<Regex> = OnceLock::new();
    static GEN_RE: OnceLock<Regex> = OnceLock::new();
    static C_RE: OnceLock<Regex> = OnceLock::new();

    let cap_end = source.floor_char_boundary(source.len().min(W_DECL_SCAN_BYTES));
    let head = &source[..cap_end];

    let re = if ext == "rs" {
        RUST_RE.get_or_init(|| {
            Regex::new(
                r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(struct|enum|trait|fn|type|const|mod)\s+([A-Za-z_][A-Za-z0-9_]*)",
            )
            .expect("valid Rust declaration regex")
        })
    } else if matches!(ext, "c" | "cc" | "cpp" | "h" | "hpp") {
        C_RE.get_or_init(|| {
            Regex::new(
                r"(?m)^\s*(?:typedef\s+)?(?:static\s+|inline\s+|extern\s+)*(?:struct|enum|class|namespace|[A-Za-z_][A-Za-z0-9_*:\s]{1,32})\s+([A-Za-z_][A-Za-z0-9_]*)\s*[\(\{;]",
            )
            .expect("valid C/C++ declaration regex")
        })
    } else if matches!(
        ext,
        "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "kt" | "java" | "rb" | "php"
    ) {
        GEN_RE.get_or_init(|| {
            Regex::new(
                r"(?m)^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?(?:public\s+|protected\s+|private\s+|static\s+|abstract\s+|final\s+|data\s+|sealed\s+)*(class|interface|type|struct|enum|def|func|function|fun|module|trait)\s+([A-Za-z_][A-Za-z0-9_]*)",
            )
            .expect("valid multi-language declaration regex")
        })
    } else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cap in re.captures_iter(head) {
        let item = if let (Some(k), Some(n)) = (cap.get(1), cap.get(2)) {
            format!("{} {}", k.as_str(), n.as_str())
        } else if let Some(n) = cap.get(1) {
            n.as_str().to_string()
        } else {
            continue;
        };
        if seen.insert(item.clone()) {
            out.push(item);
            if out.len() >= MAX_DECLARATIONS {
                break;
            }
        }
    }
    out
}

pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0_f32;
    let mut na = 0.0_f32;
    let mut nb = 0.0_f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom > 1e-12 && denom.is_finite() {
        dot / denom
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    fn write_file(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write test file");
    }

    #[test]
    fn filters_binary_nul_files_and_oversized_files() {
        let dir = TempDir::new().unwrap();
        write_file(
            dir.path(),
            "src/good.rs",
            b"pub struct GoodConfig {}\npub fn load_config() {}\n",
        );
        // Binary file with NUL byte inside the first 8 KB.
        let mut bin = vec![b'a'; 256];
        bin[128] = 0;
        write_file(dir.path(), "assets/blob.bin", &bin);

        // Oversized file (> 512 KB).
        let huge = vec![b'x'; (MAX_FILE_BYTES as usize) + 1024];
        write_file(dir.path(), "data/huge.txt", &huge);

        let mut index = WorktreeIndex::new(dir.path());
        let indexed = index.refresh();

        assert_eq!(indexed, vec!["src/good.rs".to_string()]);
        let stats = index.last_refresh_stats();
        assert!(!stats.used_git);
        assert_eq!(stats.indexed_files, 1);
        assert_eq!(stats.skipped_files, 2);
    }

    #[test]
    fn walkdir_fallback_skips_ignored_and_hidden_directories() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "src/lib.rs", b"pub fn entry() {}\n");
        write_file(dir.path(), "target/debug/out.rs", b"pub fn ignored() {}\n");
        write_file(
            dir.path(),
            "node_modules/pkg/index.js",
            b"function ignored() {}\n",
        );
        write_file(dir.path(), ".venv/lib/site.py", b"def ignored(): pass\n");
        write_file(dir.path(), "dist/bundle.js", b"function ignored() {}\n");
        write_file(dir.path(), "build/gen.rs", b"pub fn ignored() {}\n");
        write_file(dir.path(), ".hidden/secret.rs", b"pub fn ignored() {}\n");

        let mut index = WorktreeIndex::new(dir.path());
        let indexed = index.refresh();

        assert_eq!(indexed, vec!["src/lib.rs".to_string()]);
        assert!(!index.last_refresh_stats().used_git);
    }

    #[test]
    fn git_ls_files_enumerates_tracked_and_untracked_non_ignored_files() {
        let dir = TempDir::new().unwrap();
        let init = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status();
        if !matches!(init, Ok(s) if s.success()) {
            // Skip if git is unavailable in the test environment.
            return;
        }

        write_file(
            dir.path(),
            ".gitignore",
            b".gitignore\nignored_dir/\n*.ignored.rs\n",
        );
        write_file(dir.path(), "src/tracked.rs", b"pub fn tracked_fn() {}\n");
        write_file(
            dir.path(),
            "src/untracked.rs",
            b"pub fn untracked_fn() {}\n",
        );
        write_file(
            dir.path(),
            "ignored_dir/skip.rs",
            b"pub fn ignored_dir_fn() {}\n",
        );
        write_file(
            dir.path(),
            "src/secret.ignored.rs",
            b"pub fn ignored_glob_fn() {}\n",
        );

        // Even before staging anything, a fresh `git init` repo indexes untracked non-ignored files.
        let mut fresh_index = WorktreeIndex::new(dir.path());
        let fresh_indexed = fresh_index.refresh();
        assert!(fresh_index.last_refresh_stats().used_git);
        assert_eq!(
            fresh_indexed,
            vec!["src/tracked.rs".to_string(), "src/untracked.rs".to_string()]
        );

        let add = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "src/tracked.rs"])
            .status()
            .unwrap();
        assert!(add.success());

        let mut index = WorktreeIndex::new(dir.path());
        let indexed = index.refresh();

        assert!(index.last_refresh_stats().used_git);
        assert_eq!(
            indexed,
            vec!["src/tracked.rs".to_string(), "src/untracked.rs".to_string()]
        );
    }

    #[test]
    fn extracts_declarations_across_languages_and_caps_at_24() {
        let rs = extract_declarations(
            "pub struct Alpha {}\nasync fn beta() {}\nconst GAMMA: u32 = 1;\n",
            "rs",
        );
        assert_eq!(rs, vec!["struct Alpha", "fn beta", "const GAMMA"]);

        let py = extract_declarations(
            "class Parser:\n    pass\ndef parse_file():\n    pass\n",
            "py",
        );
        assert_eq!(py, vec!["class Parser", "def parse_file"]);

        let ts = extract_declarations(
            "export interface Router {}\nexport async function dispatchRoute() {}\n",
            "ts",
        );
        assert_eq!(ts, vec!["interface Router", "function dispatchRoute"]);

        let go = extract_declarations("type Server struct {}\nfunc StartServer() {}\n", "go");
        assert_eq!(go, vec!["type Server", "func StartServer"]);

        let cpp = extract_declarations("class Engine {\n};\nint compute_hash(int x);\n", "cpp");
        assert!(cpp.contains(&"Engine".to_string()));
        assert!(cpp.contains(&"compute_hash".to_string()));

        let rb = extract_declarations("module Auth\nclass TokenVerifier\ndef verify\nend\n", "rb");
        assert_eq!(rb, vec!["module Auth", "class TokenVerifier", "def verify"]);

        let php = extract_declarations("class Controller {}\npublic function handle() {}\n", "php");
        assert_eq!(php, vec!["class Controller", "function handle"]);

        let mut many_fns = String::new();
        for i in 0..40 {
            many_fns.push_str(&format!("pub fn func_{i}() {{}}\n"));
        }
        let capped = extract_declarations(&many_fns, "rs");
        assert_eq!(capped.len(), MAX_DECLARATIONS);
    }

    #[test]
    fn cache_hits_on_unchanged_files_and_invalidates_on_edit() {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), "src/a.rs", b"pub fn alpha_one() {}\n");
        write_file(dir.path(), "src/b.rs", b"pub fn beta_two() {}\n");

        let embed_calls = AtomicUsize::new(0);
        let embed_fn = |text: &str| -> Option<Vec<f32>> {
            embed_calls.fetch_add(1, Ordering::SeqCst);
            Some(vec![text.len() as f32, 1.0])
        };

        let mut index = WorktreeIndex::new(dir.path());
        let first = index.shortlist("alpha", Some(&[1.0, 0.0]), Some(&embed_fn), 64);
        assert_eq!(first.len(), 2);
        assert_eq!(index.last_refresh_stats().cache_misses, 2);
        assert_eq!(index.last_refresh_stats().cache_hits, 0);
        assert_eq!(embed_calls.load(Ordering::SeqCst), 2);

        // Second call without edits: 100% cache hit, zero extra embed calls.
        let _second = index.shortlist("alpha", Some(&[1.0, 0.0]), Some(&embed_fn), 64);
        assert_eq!(index.last_refresh_stats().cache_hits, 2);
        assert_eq!(index.last_refresh_stats().cache_misses, 0);
        assert_eq!(embed_calls.load(Ordering::SeqCst), 2);

        // Edit src/a.rs (change size so (mtime, size) is guaranteed to differ even
        // on coarse filesystem clocks).
        write_file(
            dir.path(),
            "src/a.rs",
            b"pub fn alpha_one() {}\npub fn alpha_updated_declaration() {}\n",
        );

        let third = index.shortlist("alpha_updated", Some(&[1.0, 0.0]), Some(&embed_fn), 64);
        assert_eq!(index.last_refresh_stats().cache_hits, 1);
        assert_eq!(index.last_refresh_stats().cache_misses, 1);
        assert_eq!(embed_calls.load(Ordering::SeqCst), 3);

        let a_cand = third.iter().find(|c| c.rel_path == "src/a.rs").unwrap();
        assert!(
            a_cand
                .declarations
                .contains(&"fn alpha_updated_declaration".to_string())
        );
    }

    #[test]
    fn shortlist_without_embeddings_uses_bm25_only() {
        let dir = TempDir::new().unwrap();
        write_file(
            dir.path(),
            "src/auth/jwt_verifier.rs",
            b"pub struct JwtVerifier {}\npub fn verify_jwt_signature() {}\n",
        );
        write_file(
            dir.path(),
            "src/storage/sqlite.rs",
            b"pub struct SqliteStore {}\npub fn open_database() {}\n",
        );

        let mut index = WorktreeIndex::new(dir.path());
        let candidates = index.shortlist("verify jwt signature", None, None, 64);

        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].rel_path, "src/auth/jwt_verifier.rs");
        assert!(candidates[0].bm25_w_decl > candidates[1].bm25_w_decl);
        assert_eq!(candidates[0].blink_w_decl, None);
        assert!(candidates[0].rrf_stage1 > candidates[1].rrf_stage1);
    }

    #[test]
    fn shortlist_with_embeddings_unions_top32_bm25_and_top32_blink() {
        let dir = TempDir::new().unwrap();

        // Create 80 files:
        // - 00..40 match BM25 query ("lexical_needle") with low semantic similarity.
        // - 40..79 are neutral on BM25 and semantic.
        // - 79 ("src/f79_semantic_hero.rs") has zero BM25 overlap with "lexical_needle"
        //   but perfect 1.0 cosine similarity with the query embedding!
        for i in 0..80 {
            let rel = if i == 79 {
                "src/f79_semantic_hero.rs".to_string()
            } else {
                format!("src/f{i:02}_module.rs")
            };
            let body = if i < 40 {
                format!("pub fn lexical_needle_{i}() {{}}\npub struct LexicalNeedle {{}}\n")
            } else {
                format!("pub fn unrelated_helper_{i}() {{}}\n")
            };
            write_file(dir.path(), &rel, body.as_bytes());
        }

        let query_vec = [1.0_f32, 0.0_f32];
        let embed_fn = |w_decl: &str| -> Option<Vec<f32>> {
            if w_decl.contains("f79_semantic_hero") {
                Some(vec![1.0, 0.0]) // cosine = 1.0 (rank #1 in blink)
            } else {
                Some(vec![0.0, 1.0]) // cosine = 0.0
            }
        };

        let mut index = WorktreeIndex::new(dir.path());
        let candidates = index.shortlist(
            "lexical_needle",
            Some(&query_vec),
            Some(&embed_fn),
            DEFAULT_SHORTLIST_LIMIT,
        );

        assert_eq!(candidates.len(), DEFAULT_SHORTLIST_LIMIT);

        // The semantic-only hero must be pulled into the Stage-1 shortlist via the
        // Top-32 blink union despite having 0.0 BM25 score!
        let hero = candidates
            .iter()
            .find(|c| c.rel_path == "src/f79_semantic_hero.rs")
            .expect("semantic-only file must be included via Top-32 blink union");
        assert_eq!(hero.bm25_w_decl, 0.0);
        assert!((hero.blink_w_decl.unwrap() - 1.0).abs() < 1e-6);

        // Verify deterministic RRF ordering (non-increasing rrf_stage1, path ascending on ties).
        for pair in candidates.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            assert!(
                a.rrf_stage1 > b.rrf_stage1
                    || ((a.rrf_stage1 - b.rrf_stage1).abs() < 1e-7 && a.rel_path < b.rel_path),
                "candidates not deterministically ordered: {:?} vs {:?}",
                a,
                b
            );
        }
    }

    #[tokio::test]
    async fn shortlist_with_client_batches_uncached_embeddings_and_reuses_cache() {
        use crate::embeddings::EmbeddingsService;
        use anyhow::Result;
        use async_trait::async_trait;
        use std::sync::Arc;

        struct MockEmbedService {
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl EmbeddingsService for MockEmbedService {
            async fn create_embeddings(
                &self,
                _model: &str,
                inputs: Vec<String>,
            ) -> Result<Vec<Vec<f32>>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(inputs
                    .into_iter()
                    .map(|text| {
                        if text.contains("semantic_target") {
                            vec![1.0, 0.0]
                        } else {
                            vec![0.0, 1.0]
                        }
                    })
                    .collect())
            }

            fn provider_name(&self) -> &str {
                "model2vec"
            }
        }

        let dir = TempDir::new().unwrap();
        write_file(
            dir.path(),
            "src/semantic_target.rs",
            b"pub fn hidden_gem() {}\n",
        );
        write_file(dir.path(), "src/other.rs", b"pub fn noise() {}\n");

        let calls = Arc::new(AtomicUsize::new(0));
        let client = EmbeddingsClient::with_service(
            "mock-blink",
            Arc::new(MockEmbedService {
                calls: Arc::clone(&calls),
            }),
        );

        let mut index = WorktreeIndex::new(dir.path());
        let first = index
            .shortlist_with_client("unrelated query", Some(&[1.0, 0.0]), Some(&client), 64)
            .await;
        assert_eq!(first.len(), 2);
        let target = first
            .iter()
            .find(|c| c.rel_path == "src/semantic_target.rs")
            .unwrap();
        let other = first.iter().find(|c| c.rel_path == "src/other.rs").unwrap();
        assert!((target.blink_w_decl.unwrap() - 1.0).abs() < 1e-6);
        assert!(other.blink_w_decl.unwrap().abs() < 1e-6);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Second call hits cache: zero additional batch embedding requests.
        let second = index
            .shortlist_with_client("unrelated query", Some(&[1.0, 0.0]), Some(&client), 64)
            .await;
        assert_eq!(second.len(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn partial_or_mismatched_embeddings_do_not_outrank_negative_cosines_or_get_some_zero() {
        let dir = TempDir::new().unwrap();
        // Two embedded files with negative cosine similarity (-0.8 and -0.6), zero BM25 overlap.
        write_file(dir.path(), "src/neg_best.rs", b"pub fn alpha_fn() {}\n");
        write_file(dir.path(), "src/neg_second.rs", b"pub fn beta_fn() {}\n");
        // One unembedded file (simulated partial failure) with strong BM25 match.
        write_file(
            dir.path(),
            "src/unembedded_bm25.rs",
            b"pub fn lexical_target() {}\n",
        );
        // Two unembedded/mismatched files with zero BM25 overlap.
        write_file(
            dir.path(),
            "src/unembedded_noise.rs",
            b"pub fn gamma_fn() {}\n",
        );
        write_file(dir.path(), "src/dim_mismatch.rs", b"pub fn delta_fn() {}\n");

        let query_vec = [1.0_f32, 0.0_f32];
        let embed_fn = |w_decl: &str| -> Option<Vec<f32>> {
            if w_decl.contains("neg_best.rs") {
                Some(vec![-0.8, 0.6]) // cosine = -0.8
            } else if w_decl.contains("neg_second.rs") {
                Some(vec![-0.96, 0.28]) // cosine = -0.96
            } else if w_decl.contains("dim_mismatch.rs") {
                Some(vec![1.0, 0.0, 0.0]) // incompatible 3-d vector vs 2-d query_vec
            } else {
                None // partial embedding failure
            }
        };

        // Limit = 2 -> half = 1: Top-1 BM25 (`src/unembedded_bm25.rs`) ∪ Top-1 semantic (`src/neg_best.rs`).
        // Neither `src/unembedded_noise.rs` nor `src/dim_mismatch.rs` may steal the semantic slot with `0.0 > -0.8`!
        let mut index = WorktreeIndex::new(dir.path());
        let shortlist = index.shortlist("lexical_target", Some(&query_vec), Some(&embed_fn), 2);
        assert_eq!(shortlist.len(), 2);

        let bm25_winner = shortlist
            .iter()
            .find(|c| c.rel_path == "src/unembedded_bm25.rs")
            .expect("unembedded BM25 winner must remain eligible via idx_bm");
        assert_eq!(bm25_winner.blink_w_decl, None);

        let semantic_winner = shortlist
            .iter()
            .find(|c| c.rel_path == "src/neg_best.rs")
            .expect(
                "negative-cosine embedded file must win idx_bl over unembedded/mismatched files",
            );
        assert!((semantic_winner.blink_w_decl.unwrap() - (-0.8)).abs() < 1e-5);

        // If ZERO files have compatible embeddings, rank_stage1 falls back cleanly to bm25_only.
        let mut mismatch_index = WorktreeIndex::new(dir.path());
        let only_bad_dims = |_w_decl: &str| -> Option<Vec<f32>> { Some(vec![1.0, 2.0, 3.0]) };
        let fallback =
            mismatch_index.shortlist("lexical_target", Some(&query_vec), Some(&only_bad_dims), 5);
        assert_eq!(fallback.len(), 5);
        assert!(fallback.iter().all(|c| c.blink_w_decl.is_none()));
        assert_eq!(fallback[0].rel_path, "src/unembedded_bm25.rs");
    }

    #[cfg(unix)]
    #[test]
    fn open_confined_worktree_file_rejects_escaping_symlinks_and_parent_traversal() {
        use std::os::unix::fs::symlink;

        let outside = TempDir::new().unwrap();
        let secret_path = outside.path().join("outside_secret.rs");
        fs::write(&secret_path, b"pub fn leaked_outside_secret() {}\n").unwrap();

        let repo = TempDir::new().unwrap();
        write_file(repo.path(), "src/inside.rs", b"pub fn safe_inside() {}\n");
        symlink(&secret_path, repo.path().join("src/escape_link.rs")).unwrap();
        symlink(outside.path(), repo.path().join("escaped_dir")).unwrap();

        // Ordinary workspace file (even inside macOS /var -> /private/var TempDir) succeeds.
        assert!(open_confined_worktree_file(repo.path(), "src/inside.rs").is_some());

        // Leaf symlink, directory symlink, parent traversal, and absolute path all fail.
        assert!(open_confined_worktree_file(repo.path(), "src/escape_link.rs").is_none());
        assert!(
            open_confined_worktree_file(repo.path(), "escaped_dir/outside_secret.rs").is_none()
        );
        assert!(open_confined_worktree_file(repo.path(), "../outside_secret.rs").is_none());
        assert!(open_confined_worktree_file(repo.path(), secret_path.to_str().unwrap()).is_none());

        // Even in a git repo where a symlink is tracked by git, refresh skips it without reading outside_secret.rs.
        if Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["init", "-q"])
            .status()
            .is_ok_and(|s| s.success())
        {
            let _ = Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(["add", "src/inside.rs", "src/escape_link.rs"])
                .status();
            let mut index = WorktreeIndex::new(repo.path());
            let indexed = index.refresh();
            assert_eq!(indexed, vec!["src/inside.rs".to_string()]);
        }
    }
}
