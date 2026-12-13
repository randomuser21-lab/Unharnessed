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
    // `truncate(0)` is safe and means "no hits": the reference's
    // `.slice(0, 0)` answers the same, so a limit of 0 must not become 1.
    ranked.truncate(opts.limit);
    ranked
}

/// A short window of `text` around the FIRST query term it holds (in query
/// order), or its head when no term appears. Character-safe: a window never
/// splits a character.
#[must_use]
pub fn preview(text: &str, query: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    // The match is located on the ORIGINAL characters, compared case-folded.
    // Searching a `to_lowercase()` copy instead and reusing its index drifts:
    // `İ` lowers to two characters, so the index can land past the end of the
    // original and the window comes back EMPTY for a doc that does contain the
    // term (`snippet_around` in `acp.rs` maps offsets for the same reason).
    let mut start = 0;
    for term in algorithms::terms(query) {
        let needle: Vec<char> = term.chars().collect();
        if needle.len() < 2 {
            continue;
        }
        if let Some(found) = find_folded(&chars, &needle) {
            start = found.saturating_sub(max_chars / 4);
            break;
        }
    }
    chars
        .iter()
        .skip(start)
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The first index where `needle` occurs in `haystack`, comparing characters
/// through their lowercase form (one character at a time, so offsets cannot
/// drift).
fn find_folded(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&at| {
        needle.iter().enumerate().all(|(offset, wanted)| {
            haystack[at + offset]
                .to_lowercase()
                .eq(wanted.to_lowercase())
        })
    })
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
