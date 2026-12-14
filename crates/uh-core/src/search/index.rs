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
/// splits a character. The search streams the text character by character
/// (a needle-sized ring buffer), so previewing a large doc allocates no
/// per-doc character vector; the full per-character comparison runs only at
/// positions whose first character already matches.
#[must_use]
pub fn preview(text: &str, query: &str, max_chars: usize) -> String {
    // Byte length bounds char count from above: cheap short-circuit.
    if text.len() <= max_chars || text.chars().count() <= max_chars {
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
        if let Some(found) = find_folded(text, &needle) {
            start = found.saturating_sub(max_chars / 4);
            break;
        }
    }
    let byte_start = text
        .char_indices()
        .nth(start)
        .map_or(text.len(), |(byte, _)| byte);
    text[byte_start..]
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Whether two characters fold equal (one character at a time, so offsets
/// cannot drift when a lowercase mapping expands to several characters).
fn fold_eq(left: char, right: char) -> bool {
    left == right || left.to_lowercase().eq(right.to_lowercase())
}

/// The first character index where `needle` occurs in `text`, comparing
/// characters through their lowercase form. Streams `text` through a
/// needle-sized ring: the ring's first character gates the full comparison,
/// so the common case costs one folded comparison per character instead of
/// a needle-length one, and no copy of `text` is ever built.
fn find_folded(text: &str, needle: &[char]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let mut window: std::collections::VecDeque<char> = std::collections::VecDeque::new();
    for (index, ch) in text.chars().enumerate() {
        window.push_back(ch);
        if window.len() > needle.len() {
            window.pop_front();
        }
        if window.len() == needle.len()
            && fold_eq(window[0], needle[0])
            && needle
                .iter()
                .enumerate()
                .all(|(offset, wanted)| fold_eq(window[offset], *wanted))
        {
            return Some(index + 1 - needle.len());
        }
    }
    None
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
