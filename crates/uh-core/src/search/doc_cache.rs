//! Per-document derived features, memoized across calls.
//!
//! Design from billion-context (MIT, @935d3ae) `kernel/src/search/doc-cache.ts`;
//! no code is ported.
//!
//! The corpus a `search_context` call scans is the compressed history: block
//! summaries and folded originals. Those rows never change once written, so
//! their features (term frequencies, length, lowercased text, bigram set) are
//! computed once and reused by every later call. Without this, each search
//! re-tokenizes the whole corpus — the same seconds-per-call cost the reference
//! documents for a multi-megabyte session.
//!
//! The cache is process-global, keyed by the document TEXT, and bounded by
//! total source characters. The reference evicts least-recently-used; this
//! build clears the whole cache when the bound is crossed — simpler, and the
//! only workload that notices is one whose corpus does not fit, which then
//! re-tokenizes on every call exactly like the reference's own "below the cap"
//! case. `/tmp`-sized summaries do not come near the default 8 MiB.

use super::tokenizer::{char_bigrams, tf_map};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

/// Source characters the cache may hold (reference `DEFAULT_CAP_CHARS`).
const CAP_CHARS: usize = 8 * 1024 * 1024;

/// What one document contributes to each channel.
pub struct Features {
    /// Stemmed term frequencies (BM25).
    pub tf: HashMap<String, usize>,
    /// Total term count (BM25 length normalization).
    pub len: usize,
    /// Lowercased text (substring channel).
    pub lower: String,
    /// Distinct character bigrams (fuzzy channel).
    pub grams: HashSet<String>,
}

impl Features {
    fn build(text: &str) -> Self {
        let lower = text.to_lowercase();
        let tf = tf_map(text, true);
        let len = tf.values().sum::<usize>();
        Self {
            tf,
            len,
            grams: char_bigrams(&lower).into_iter().collect(),
            lower,
        }
    }
}

struct Cache {
    entries: HashMap<String, Arc<Features>>,
    chars: usize,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

/// The features of `text`, computed at most once per distinct body.
pub fn features(text: &str) -> Arc<Features> {
    let cache = CACHE.get_or_init(|| {
        Mutex::new(Cache {
            entries: HashMap::new(),
            chars: 0,
        })
    });
    let size = text.chars().count();
    // A body larger than the whole cache is never stored, and crucially never
    // EVICTS what is stored: one 10 MB folded tool result used to clear the
    // corpus on every call, so every later search re-tokenized everything.
    // (The reference refuses to cache an oversize doc for the same reason.)
    if size > CAP_CHARS {
        return Arc::new(Features::build(text));
    }
    if let Ok(cache) = cache.lock() {
        if let Some(hit) = cache.entries.get(text) {
            return Arc::clone(hit);
        }
    }
    // Build OUTSIDE the lock: a panic while building must not poison the cache
    // for the whole process (every later call would then re-tokenize the
    // corpus with no signal).
    let built = Arc::new(Features::build(text));
    let Ok(mut cache) = cache.lock() else {
        return built;
    };
    if let Some(hit) = cache.entries.get(text) {
        return Arc::clone(hit);
    }
    if cache.chars.saturating_add(size) > CAP_CHARS {
        cache.entries.clear();
        cache.chars = 0;
    }
    cache.chars = cache.chars.saturating_add(size);
    cache.entries.insert(text.to_string(), Arc::clone(&built));
    built
}

#[cfg(test)]
mod tests {
    use super::features;

    #[test]
    fn features_are_computed_once_and_shared() {
        let first = features("token cache token");
        let second = features("token cache token");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(first.len, 3);
        assert_eq!(first.tf.get("token"), Some(&2));
        // Distinct text gets its own entry.
        assert!(!std::sync::Arc::ptr_eq(&first, &features("another body")));
    }
}
