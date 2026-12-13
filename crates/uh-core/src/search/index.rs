//! One ranked answer: score, role-weight, floor, order, cut.
//!
//! Design from billion-context (MIT, @935d3ae) `kernel/src/search/index.ts`
//! (`searchBlocks`, `blockDocs`, `messageDocs`, `applyRoleWeight`); no code is
//! ported.
//!
//! The order is a total order and the answer is deterministic: score
//! descending, then the doc's insertion order, so two calls over the same docs
//! answer the same list (the reference relies on the same tie-break).

use super::algorithms;
use super::types::{role_weight, Hit, Options, SearchDoc};

/// Rank `docs` against `query`.
///
/// `opts.min_score` is a FLOOR on the weighted score: a doc must beat it to be
/// returned. `search_context` passes `1e-9`, so a single literal occurrence is
/// a hit and a zero-score doc never is (the #2158 / #2751 contract).
#[must_use]
pub fn search_hits(docs: &[SearchDoc], query: &str, opts: Options) -> Vec<Hit> {
    if query.trim().is_empty() || docs.is_empty() {
        return Vec::new();
    }
    let scores = algorithms::score(docs, query, opts.algorithm);
    let mut ranked: Vec<Hit> = docs
        .iter()
        .zip(scores)
        .map(|(doc, score)| Hit {
            reference: doc.reference.clone(),
            score: score * role_weight(doc),
            kind: doc.kind,
            block_id: doc.block_id.clone(),
            tokens: doc.tokens,
            order: doc.order,
        })
        .filter(|hit| hit.score >= opts.min_score)
        .collect();
    ranked.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(left.order.cmp(&right.order))
    });
    ranked.truncate(opts.limit.max(1));
    ranked
}

/// A short window of `text` around the first query term it holds, or its head
/// when no term appears. Character-safe: a window never splits a character.
#[must_use]
pub fn preview(text: &str, query: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let lower: Vec<char> = text.to_lowercase().chars().collect();
    let start = algorithms::terms(query)
        .iter()
        .filter_map(|term| {
            let needle: Vec<char> = term.chars().collect();
            if needle.is_empty() || needle.len() > lower.len() {
                return None;
            }
            lower
                .windows(needle.len())
                .position(|window| window == needle.as_slice())
        })
        .min()
        .map_or(0, |at| at.saturating_sub(max_chars / 4));
    chars
        .iter()
        .skip(start)
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::preview;

    #[test]
    fn preview_starts_near_the_first_hit_and_never_splits_a_char() {
        let body = format!("{}NEEDLE{}", "a".repeat(100), "b".repeat(100));
        let window = preview(&body, "needle", 40);
        assert!(window.contains("NEEDLE"), "{window}");
        assert!(window.chars().count() <= 40);
        // Short bodies come back whole.
        assert_eq!(preview("short body", "needle", 40), "short body");
        // Multi-byte characters survive the window whole.
        let cjk = "压缩".repeat(50);
        assert!(preview(&cjk, "不存在的词", 20).chars().count() <= 20);
    }
}
