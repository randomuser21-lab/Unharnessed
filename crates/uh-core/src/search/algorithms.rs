//! The four ranking strategies.
//!
//! Design from billion-context (MIT, @935d3ae)
//! `kernel/src/search/algorithms/{substring,bm25,fuzzy,hybrid}.ts`; no code is
//! ported.
//!
//! Every strategy returns one score per doc, in doc order. Normalization,
//! role weighting, the score floor and the order/limit cut happen in
//! [`super::index`], so a strategy never sorts.

use super::doc_cache::features;
use super::tokenizer::{char_bigrams, has_cjk, tokenize};
use super::types::{Algorithm, SearchDoc};
use std::collections::{HashMap, HashSet};

/// BM25 saturation and length-normalization constants (reference values).
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

/// The hybrid mix: the reference measured this ratio as robust in 0.6–0.8.
const W_BM25: f64 = 0.7;
const W_FUZZY: f64 = 0.3;

/// Score every doc with one strategy.
#[must_use]
pub fn score(docs: &[SearchDoc], query: &str, algorithm: Algorithm) -> Vec<f64> {
    match algorithm {
        Algorithm::Substring => substring(docs, query),
        Algorithm::Bm25 => bm25(docs, query),
        Algorithm::Fuzzy => fuzzy(docs, query),
        Algorithm::Hybrid => hybrid(docs, query),
    }
}

/// The query's whitespace-separated terms, lowercased.
#[must_use]
pub fn terms(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .map(str::to_string)
        .collect()
}

/// Exact lowercased substring counts, summed over the query's terms.
///
/// This is the OR the reference's `substring` algorithm performs
/// (`algorithms/substring.ts:17-30`): a doc holding ONE query term scores, which
/// is what makes a multi-word `search_context` query find anything at all.
#[must_use]
pub fn substring(docs: &[SearchDoc], query: &str) -> Vec<f64> {
    let terms = terms(query);
    if terms.is_empty() {
        return vec![0.0; docs.len()];
    }
    docs.iter()
        .map(|doc| {
            // The memoized lowercase form, BORROWED: the cache exists so the
            // corpus is lowered once, and cloning it per call would pay the
            // full copy anyway (reference `docFeatures(d.text).lower`).
            let features = features(&doc.text);
            terms
                .iter()
                .map(|term| count_occurrences(&features.lower, term) as f64)
                .sum()
        })
        .collect()
}

/// Occurrences of `needle` in `haystack` (non-overlapping, like the reference's
/// `split(needle).length - 1`).
fn count_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack.matches(needle).count()
}

/// BM25 with stemming, IDF, and length normalization.
#[must_use]
pub fn bm25(docs: &[SearchDoc], query: &str) -> Vec<f64> {
    let query_terms = tokenize(query, true);
    if query_terms.is_empty() {
        return vec![0.0; docs.len()];
    }
    let features: Vec<_> = docs.iter().map(|doc| features(&doc.text)).collect();
    let count = docs.len().max(1) as f64;
    let total_len: usize = features.iter().map(|feature| feature.len).sum();
    let average_len = total_len as f64 / count;
    let mut idf: HashMap<&str, f64> = HashMap::new();
    for term in &query_terms {
        if idf.contains_key(term.as_str()) {
            continue;
        }
        let doc_freq = features
            .iter()
            .filter(|feature| feature.tf.contains_key(term))
            .count() as f64;
        idf.insert(
            term,
            (1.0 + (count - doc_freq + 0.5) / (doc_freq + 0.5)).ln(),
        );
    }
    features
        .iter()
        .map(|feature| {
            let length = feature.len as f64;
            query_terms
                .iter()
                .filter_map(|term| {
                    let frequency = *feature.tf.get(term)? as f64;
                    let weight = idf.get(term.as_str()).copied().unwrap_or(0.0);
                    let denominator =
                        frequency + BM25_K1 * (1.0 - BM25_B + BM25_B * length / (average_len));
                    Some(weight * frequency * (BM25_K1 + 1.0) / denominator)
                })
                .sum()
        })
        .collect()
}

/// Character-bigram overlap (Jaccard-style): typos, partials, cross-script.
///
/// The query-token gate is the reference's (`algorithms/fuzzy.ts:31-40`): a
/// token needs four characters, except a CJK token which needs two — CJK words
/// are mostly two-character units, and a Latin-style gate would lock the whole
/// CJK query space out of this recall channel.
#[must_use]
pub fn fuzzy(docs: &[SearchDoc], query: &str) -> Vec<f64> {
    let lowered = query.to_lowercase();
    // The reference splits on `/\s,+/`: every Unicode whitespace separates
    // terms. A hand-written list left NBSP and U+3000 INSIDE a token, so
    // "to\u{a0}of" became one 5-character token that passed the gate the
    // stop-word rule exists to apply.
    let query_terms: Vec<&str> = lowered
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .filter(|term| {
            let count = term.chars().count();
            count >= 4 || (count >= 2 && has_cjk(term))
        })
        .collect();
    if query_terms.is_empty() {
        return vec![0.0; docs.len()];
    }
    let mut grams: HashSet<String> = HashSet::new();
    for term in &query_terms {
        grams.extend(char_bigrams(term));
    }
    if grams.is_empty() {
        return vec![0.0; docs.len()];
    }
    docs.iter()
        .map(|doc| {
            let features = features(&doc.text);
            let hits = grams
                .iter()
                .filter(|gram| features.grams.contains(*gram))
                .count();
            hits as f64 / grams.len() as f64
        })
        .collect()
}

/// `0.7 * bm25 + 0.3 * fuzzy`, each component max-normalized to `[0, 1]` so the
/// two scales are comparable whatever the corpus size.
#[must_use]
pub fn hybrid(docs: &[SearchDoc], query: &str) -> Vec<f64> {
    let lexical = bm25(docs, query);
    let approximate = fuzzy(docs, query);
    let max_lexical = lexical.iter().copied().fold(1e-9, f64::max);
    let max_approximate = approximate.iter().copied().fold(1e-9, f64::max);
    lexical
        .iter()
        .zip(&approximate)
        .map(|(lexical, approximate)| {
            W_BM25 * (lexical / max_lexical) + W_FUZZY * (approximate / max_approximate)
        })
        .collect()
}
