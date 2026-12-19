//! Code-aware Okapi BM25 tokenizer and inverted-index scorer.
//!
//! Splits identifiers on punctuation, `snake_case`, and `camelCase` / `PascalCase`
//! / acronym transitions while also retaining lowercase compound symbols so both
//! exact identifier queries (`parsePatchFiles`, `HTTPServer`) and natural-language
//! queries (`patch file parser`, `http server`) score accurately.

#![allow(dead_code)] // Wired into `[Repo Graph]` recall in Wave 2.

use std::cmp::Ordering;
use std::collections::HashMap;

/// Okapi BM25 term-frequency saturation parameter.
pub(crate) const BM25_K1: f32 = 1.2;
/// Okapi BM25 document-length normalization parameter.
pub(crate) const BM25_B: f32 = 0.75;

const DEFAULT_DOC_MAX_TOKENS: usize = 65_536;
const DEFAULT_QUERY_MAX_TOKENS: usize = 4_096;

fn is_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "the"
            | "and"
            | "for"
            | "that"
            | "this"
            | "with"
            | "from"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "had"
            | "not"
            | "but"
            | "when"
            | "where"
            | "which"
            | "will"
            | "would"
            | "should"
            | "could"
            | "can"
            | "into"
            | "than"
            | "then"
            | "also"
            | "some"
            | "such"
            | "only"
            | "does"
            | "did"
            | "use"
            | "using"
            | "used"
    )
}

fn is_pure_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn split_identifier_parts(trimmed: &str) -> Vec<String> {
    let has_underscore = trimmed.contains('_');
    let mut parts = Vec::new();
    for seg in trimmed.split('_') {
        if seg.len() < 2 {
            continue;
        }
        let sb = seg.as_bytes();
        let mut s0 = 0;
        for j in 1..sb.len() {
            let prev = sb[j - 1];
            let curr = sb[j];
            let next_lower = j + 1 < sb.len() && sb[j + 1].is_ascii_lowercase();
            let split_here = (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
                || (prev.is_ascii_digit() && curr.is_ascii_alphabetic())
                || (prev.is_ascii_uppercase() && curr.is_ascii_uppercase() && next_lower);
            if !split_here {
                continue;
            }
            let part = seg[s0..j].to_ascii_lowercase();
            if part.len() >= 2 && !is_pure_digits(&part) && !is_stopword(&part) {
                parts.push(part);
            }
            s0 = j;
        }
        let tail = seg[s0..].to_ascii_lowercase();
        if tail.len() >= 2
            && !is_pure_digits(&tail)
            && !is_stopword(&tail)
            && (s0 > 0 || has_underscore)
        {
            parts.push(tail);
        }
    }
    parts
}

/// Tokenize code or natural-language query text into normalized identifier and
/// sub-word tokens.
///
/// - Splits on punctuation/whitespace, `snake_case`, and `camelCase` /
///   `PascalCase` / acronym boundaries (`HTTPServer` -> `httpserver`, `http`,
///   `server`).
/// - Retains the lowercase compound token whenever a split produces more than
///   one part (or for single-segment identifiers).
/// - Filters tokens shorter than 2 characters, pure decimal digits, and a small
///   English stopword set.
/// - `max_tokens` bounds work on very large files.
pub(crate) fn tokenize_code(text: &str, max_tokens: usize) -> Vec<String> {
    if max_tokens == 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() && out.len() < max_tokens {
        if !bytes[i].is_ascii_alphanumeric() && bytes[i] != b'_' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let raw = &text[start..i];
        let trimmed = raw.trim_matches('_');
        if trimmed.len() < 2 || trimmed.len() > 64 || is_pure_digits(trimmed) {
            continue;
        }

        let lower_compound = trimmed.to_ascii_lowercase();
        let has_sep = trimmed.contains('_')
            || (trimmed.bytes().any(|b| b.is_ascii_uppercase())
                && trimmed.bytes().any(|b| b.is_ascii_lowercase()));

        if has_sep {
            let parts = split_identifier_parts(trimmed);
            if !is_stopword(&lower_compound)
                && (parts.len() > 1 || (parts.is_empty() && lower_compound.len() >= 2))
            {
                out.push(lower_compound);
            }
            for part in parts {
                if out.len() >= max_tokens {
                    break;
                }
                out.push(part);
            }
        } else if !is_stopword(&lower_compound) {
            out.push(lower_compound);
        }
    }

    out.truncate(max_tokens);
    out
}

/// Compact per-document sparse term-frequency summary using interned `u32` term IDs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SparseDoc {
    pub doc_len: u32,
    /// Sorted `(term_id, tf)` pairs for O(log M) binary-search scoring.
    pub terms: Vec<(u32, u16)>,
}

/// Shared term dictionary for compact BM25 scoring across a repository.
#[derive(Default, Debug)]
pub(crate) struct TermInterner {
    map: HashMap<String, u32>,
}

impl TermInterner {
    /// Intern a token stream into a compact [`SparseDoc`].
    pub(crate) fn intern_tokens(&mut self, tokens: &[String]) -> SparseDoc {
        let mut counts: HashMap<u32, u16> = HashMap::with_capacity(tokens.len().min(256));
        for tok in tokens {
            let next_id = self.map.len() as u32;
            let id = *self.map.entry(tok.clone()).or_insert(next_id);
            let entry = counts.entry(id).or_insert(0);
            *entry = entry.saturating_add(1);
        }
        let mut terms: Vec<(u32, u16)> = counts.into_iter().collect();
        terms.sort_unstable_by_key(|&(id, _)| id);
        SparseDoc {
            doc_len: tokens.len() as u32,
            terms,
        }
    }

    /// Tokenize a query and return sorted `(term_id, query_weight)` pairs for
    /// terms present in the dictionary, using mild saturating weighting
    /// `1 + ln(qtf)`.
    pub(crate) fn query_terms(&self, query: &str) -> Vec<(u32, f32)> {
        let toks = tokenize_code(query, DEFAULT_QUERY_MAX_TOKENS);
        let mut qtf: HashMap<u32, u32> = HashMap::new();
        for tok in toks {
            if let Some(&id) = self.map.get(&tok) {
                *qtf.entry(id).or_insert(0) += 1;
            }
        }
        let mut out: Vec<(u32, f32)> = qtf
            .into_iter()
            .map(|(id, c)| (id, 1.0 + (c as f32).ln()))
            .collect();
        out.sort_unstable_by_key(|&(id, _)| id);
        out
    }

    /// Merge two sparse documents (e.g., `3x` path boost + `1x` declarations)
    /// without re-tokenizing.
    pub(crate) fn merge_weighted(
        path_doc: &SparseDoc,
        path_mult: u16,
        body_doc: &SparseDoc,
    ) -> SparseDoc {
        let mut merged = Vec::with_capacity(path_doc.terms.len() + body_doc.terms.len());
        let (mut i, mut j) = (0, 0);
        let a = &path_doc.terms;
        let b = &body_doc.terms;

        while i < a.len() && j < b.len() {
            match a[i].0.cmp(&b[j].0) {
                Ordering::Less => {
                    merged.push((a[i].0, a[i].1.saturating_mul(path_mult)));
                    i += 1;
                },
                Ordering::Greater => {
                    merged.push(b[j]);
                    j += 1;
                },
                Ordering::Equal => {
                    merged.push((
                        a[i].0,
                        a[i].1.saturating_mul(path_mult).saturating_add(b[j].1),
                    ));
                    i += 1;
                    j += 1;
                },
            }
        }
        while i < a.len() {
            merged.push((a[i].0, a[i].1.saturating_mul(path_mult)));
            i += 1;
        }
        while j < b.len() {
            merged.push(b[j]);
            j += 1;
        }

        SparseDoc {
            doc_len: path_doc
                .doc_len
                .saturating_mul(u32::from(path_mult))
                .saturating_add(body_doc.doc_len),
            terms: merged,
        }
    }
}

/// Score a slice of sparse documents against `query_terms` using Okapi BM25
/// (`k1 = 1.2`, `b = 0.75`).
pub(crate) fn score_bm25_pool(docs: &[&SparseDoc], query_terms: &[(u32, f32)]) -> Vec<f32> {
    let n = docs.len();
    if n == 0 || query_terms.is_empty() {
        return vec![0.0; n];
    }

    let avgdl =
        (docs.iter().map(|d| u64::from(d.doc_len)).sum::<u64>() as f32 / (n as f32)).max(1.0);

    let mut dfs = vec![0u32; query_terms.len()];
    for doc in docs {
        for (qi, &(qid, _)) in query_terms.iter().enumerate() {
            if doc.terms.binary_search_by_key(&qid, |&(id, _)| id).is_ok() {
                dfs[qi] += 1;
            }
        }
    }

    let n_f = n as f32;
    let idfs: Vec<f32> = dfs
        .iter()
        .map(|&df| {
            let df_f = df as f32;
            ((n_f - df_f + 0.5) / (df_f + 0.5) + 1.0).ln()
        })
        .collect();

    let mut scores = vec![0.0_f32; n];
    for (di, doc) in docs.iter().enumerate() {
        let dl_norm = BM25_K1 * (1.0 - BM25_B + BM25_B * (doc.doc_len as f32) / avgdl);
        let mut s = 0.0_f32;
        for (qi, &(qid, qw)) in query_terms.iter().enumerate() {
            if dfs[qi] == 0 {
                continue;
            }
            if let Ok(pos) = doc.terms.binary_search_by_key(&qid, |&(id, _)| id) {
                let tf = doc.terms[pos].1 as f32;
                s += qw * idfs[qi] * (tf * (BM25_K1 + 1.0)) / (tf + dl_norm);
            }
        }
        scores[di] = s;
    }
    scores
}

/// Self-contained Okapi BM25 index over `(path, weighted_text)` documents.
#[derive(Debug, Default)]
pub(crate) struct Bm25Index {
    interner: TermInterner,
    paths: Vec<String>,
    docs: Vec<SparseDoc>,
}

impl Bm25Index {
    /// Build an Okapi BM25 index over a slice of `(path, weighted_text)` pairs.
    pub(crate) fn build<P, T>(documents: &[(P, T)]) -> Self
    where
        P: AsRef<str>,
        T: AsRef<str>,
    {
        let mut interner = TermInterner::default();
        let mut paths = Vec::with_capacity(documents.len());
        let mut docs = Vec::with_capacity(documents.len());

        for (path, text) in documents {
            let tokens = tokenize_code(text.as_ref(), DEFAULT_DOC_MAX_TOKENS);
            docs.push(interner.intern_tokens(&tokens));
            paths.push(path.as_ref().to_string());
        }

        Self {
            interner,
            paths,
            docs,
        }
    }

    /// Number of indexed documents.
    pub(crate) fn len(&self) -> usize {
        self.docs.len()
    }

    /// Returns `true` if the index contains no documents.
    pub(crate) fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Score all indexed documents against `query` deterministically:
    /// sorted by BM25 score descending, tie-breaking by `path` ascending.
    pub(crate) fn score(&self, query: &str) -> Vec<(String, f32)> {
        if self.docs.is_empty() {
            return Vec::new();
        }
        let query_terms = self.interner.query_terms(query);
        let doc_refs: Vec<&SparseDoc> = self.docs.iter().collect();
        let scores = score_bm25_pool(&doc_refs, &query_terms);

        let mut ranked: Vec<(String, f32)> = self.paths.iter().cloned().zip(scores).collect();
        ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_snake_camel_pascal_and_acronym_identifiers() {
        let toks = tokenize_code("fn parsePatchFiles_v2(HTTPServer, getUserID)", 128);
        assert!(toks.contains(&"parsepatchfiles_v2".to_string()));
        assert!(toks.contains(&"parse".to_string()));
        assert!(toks.contains(&"patch".to_string()));
        assert!(toks.contains(&"files".to_string()));
        assert!(toks.contains(&"v2".to_string()));
        assert!(toks.contains(&"httpserver".to_string()));
        assert!(toks.contains(&"http".to_string()));
        assert!(toks.contains(&"server".to_string()));
        assert!(toks.contains(&"getuserid".to_string()));
        assert!(toks.contains(&"get".to_string()));
        assert!(toks.contains(&"user".to_string()));
        assert!(toks.contains(&"id".to_string()));
    }

    #[test]
    fn filters_short_pure_digits_and_stopwords() {
        let toks = tokenize_code("a x 42 12345 the and for with from valid_token_99", 128);
        assert!(!toks.contains(&"a".to_string()));
        assert!(!toks.contains(&"x".to_string()));
        assert!(!toks.contains(&"42".to_string()));
        assert!(!toks.contains(&"12345".to_string()));
        assert!(!toks.contains(&"the".to_string()));
        assert!(!toks.contains(&"and".to_string()));
        assert!(!toks.contains(&"99".to_string()));
        assert!(toks.contains(&"valid_token_99".to_string()));
        assert!(toks.contains(&"valid".to_string()));
        assert!(toks.contains(&"token".to_string()));
    }

    #[test]
    fn respects_max_tokens_cap() {
        let toks = tokenize_code("alpha beta gamma delta epsilon zeta", 3);
        assert_eq!(toks.len(), 3);
    }

    #[test]
    fn bm25_ranks_matching_code_file_first() {
        let index = Bm25Index::build(&[
            (
                "src/auth/jwt_verifier.rs",
                "src/auth/jwt_verifier.rs fn verify_jwt_token struct JwtClaims",
            ),
            (
                "src/db/connection_pool.rs",
                "src/db/connection_pool.rs fn open_sqlite struct ConnectionPool",
            ),
            ("tests/readme.md", "tests/readme.md general overview"),
        ]);

        let ranked = index.score("JWT token verification fails on expired signature");
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].0, "src/auth/jwt_verifier.rs");
        assert!(ranked[0].1 > ranked[1].1);
        assert!(ranked[0].1 > ranked[2].1);
    }

    #[test]
    fn bm25_tie_breaks_deterministically_by_path_ascending() {
        let index = Bm25Index::build(&[
            ("z/handler.rs", "fn handle_request"),
            ("a/handler.rs", "fn handle_request"),
            ("m/handler.rs", "fn handle_request"),
        ]);

        let ranked = index.score("handle_request");
        let paths: Vec<&str> = ranked.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, vec!["a/handler.rs", "m/handler.rs", "z/handler.rs"]);
        assert!((ranked[0].1 - ranked[1].1).abs() < f32::EPSILON);
        assert!((ranked[1].1 - ranked[2].1).abs() < f32::EPSILON);
    }

    #[test]
    fn merge_weighted_boosts_path_terms() {
        let mut interner = TermInterner::default();
        let path_doc = interner.intern_tokens(&tokenize_code("src/router.rs", 64));
        let body_doc = interner.intern_tokens(&tokenize_code("fn dispatch_route", 64));
        let merged = TermInterner::merge_weighted(&path_doc, 3, &body_doc);

        assert_eq!(merged.doc_len, path_doc.doc_len * 3 + body_doc.doc_len);
        let q = interner.query_terms("router");
        let s_merged = score_bm25_pool(&[&merged, &body_doc], &q);
        assert!(s_merged[0] > s_merged[1]);
    }
}
