//! Tokenization for the BM25 channel, plus the character bigrams the fuzzy
//! channel compares.
//!
//! Design from billion-context (MIT, @935d3ae) `kernel/src/search/tokenizer.ts`;
//! no code is ported.
//!
//! Latin is split on non-word boundaries and terms shorter than two characters
//! are dropped ("to", "of" are noise, and the reference freezes that rule).
//!
//! CJK has no spaces, so the reference segments it with the `Intl.Segmenter`
//! dictionary and falls back to **overlapping bigrams plus single characters**
//! for out-of-vocabulary text (`cjkRunTokens`). Rust has no ICU dictionary in
//! this build, so every CJK run takes that fallback — the recall floor the
//! reference already documents: "身份验证" still scores against "身份验证流程", and
//! a one-character query still matches. Words the dictionary would have kept
//! whole are therefore also matched by their bigrams; that can only ADD
//! recall, never drop a doc the reference would find.

use super::stemmer::stem;
use std::collections::HashMap;

/// True for the character classes the reference treats as non-Latin script:
/// CJK ideographs (incl. compatibility), kana, and hangul.
#[must_use]
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// True when the text holds at least one CJK character.
#[must_use]
pub fn has_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

/// Split mixed Latin/CJK text into terms.
///
/// `stem` applies the English stemmer to the Latin terms (the BM25 channel
/// wants it; the substring channel matches literals and must not).
#[must_use]
pub fn tokenize(text: &str, stem_terms: bool) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut tokens: Vec<String> = Vec::new();

    // Latin: one run of [a-z0-9_], cut to the reference's `LATIN_WORD`
    // (`[a-z][a-z0-9_]*[a-z0-9]`: a term STARTS on a letter and ENDS on an
    // alphanumeric), kept when it has at least two characters.
    let mut word = String::new();
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            word.push(ch);
            continue;
        }
        push_latin(&mut tokens, &mut word, stem_terms);
    }
    push_latin(&mut tokens, &mut word, stem_terms);

    // CJK: overlapping bigrams plus single characters, per contiguous run.
    let mut run = String::new();
    for ch in lower.chars() {
        if is_cjk(ch) {
            run.push(ch);
        } else if !run.is_empty() {
            push_cjk_run(&mut tokens, &run);
            run.clear();
        }
    }
    if !run.is_empty() {
        push_cjk_run(&mut tokens, &run);
    }
    tokens
}

/// Keep one finished Latin run as a term (two characters or more).
///
/// The reference's `LATIN_WORD` is `[a-z][a-z0-9_]*[a-z0-9]`, so a run is
/// TRIMMED to start on its first ASCII letter and end on its last
/// alphanumeric: `foo_` is `foo`, `8080port` is `port`, `2fa` is `fa`, and a
/// run with no letter at all (`100`) contributes nothing (the regex's
/// single-character alternative matches, then the `length >= 2` filter drops
/// it). Keeping the raw run instead made `config_` unmatchable by `config` and
/// turned every numeric column of a log into a term.
fn push_latin(tokens: &mut Vec<String>, word: &mut String, stem_terms: bool) {
    let bytes = word.as_bytes();
    let start = bytes.iter().position(u8::is_ascii_alphabetic);
    let end = bytes.iter().rposition(u8::is_ascii_alphanumeric);
    if let (Some(start), Some(end)) = (start, end) {
        if end > start {
            let term = &word[start..=end];
            tokens.push(if stem_terms {
                stem(term)
            } else {
                term.to_string()
            });
        }
    }
    word.clear();
}

/// The documented out-of-vocabulary fallback: every overlapping bigram, and a
/// single character only when the run IS one character.
///
/// The reference's fallback (`cjkRunTokens`) also pushes every single
/// character, but only for runs the dictionary found no word in. Without a
/// dictionary every run takes that path, and the singles then let a query
/// `验证` match the doc `试验证明` through the unrelated characters `验`/`证` —
/// the exact cross-word false positive the dictionary exists to prevent. So
/// the fallback here stops at the bigrams: `身份验证` still matches
/// `身份验证流程` (the `身份`/`验证` bigrams), and a one-character query still
/// resolves.
fn push_cjk_run(tokens: &mut Vec<String>, run: &str) {
    let chars: Vec<char> = run.chars().collect();
    if chars.len() == 1 {
        tokens.push(run.to_string());
        return;
    }
    for pair in chars.windows(2) {
        tokens.push(pair.iter().collect());
    }
}

/// Overlapping character bigrams over arbitrary text; pairs containing
/// whitespace are skipped (reference `charBigrams`).
#[must_use]
pub fn char_bigrams(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut grams = Vec::new();
    for pair in chars.windows(2) {
        if pair.iter().any(|ch| ch.is_whitespace()) {
            continue;
        }
        grams.push(pair.iter().collect());
    }
    grams
}

/// Term-frequency map over a document, with stemming.
#[must_use]
pub fn tf_map(text: &str, stem_terms: bool) -> HashMap<String, usize> {
    let mut map: HashMap<String, usize> = HashMap::new();
    for token in tokenize(text, stem_terms) {
        *map.entry(token).or_insert(0) += 1;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::{char_bigrams, has_cjk, tokenize};

    #[test]
    fn latin_is_split_and_short_terms_dropped() {
        // Two characters is the reference's floor (`w.length >= 2`), so a
        // stop word like "to" stays a term — BM25's IDF is what defuses it.
        assert_eq!(
            tokenize("The Token to the cache_v2", false),
            [
                "the".to_string(),
                "token".to_string(),
                "to".to_string(),
                "the".to_string(),
                "cache_v2".to_string()
            ]
        );
        // The reference's `LATIN_WORD` trims each run to its first letter and
        // its last alphanumeric: identifiers and digit-led tokens behave.
        assert_eq!(
            tokenize("foo_ bar", false),
            ["foo".to_string(), "bar".to_string()]
        );
        assert_eq!(
            tokenize("8080port 2fa", false),
            ["port".to_string(), "fa".to_string()]
        );
        assert_eq!(tokenize("100 tokens", false), ["tokens".to_string()]);
        // Stems only when asked: the substring channel matches literals.
        assert_eq!(tokenize("compressed", true), ["compress".to_string()]);
        assert_eq!(tokenize("compressed", false), ["compressed".to_string()]);
    }

    #[test]
    fn cjk_runs_fall_back_to_bigrams_and_single_chars() {
        // "身份验证" -> its 3 overlapping bigrams, no single characters (see
        // `push_cjk_run`: the singles are what made 验证 match 试验证明).
        let tokens = tokenize("身份验证", false);
        assert_eq!(
            tokens,
            ["身份".to_string(), "份验".to_string(), "验证".to_string()]
        );
        // One character is its own token.
        assert_eq!(tokenize("验", false), ["验".to_string()]);
        // A query mixes scripts without splitting a CJK run.
        assert!(has_cjk("abc验证"));
        assert!(!has_cjk("abc"));
    }

    #[test]
    fn bigrams_skip_whitespace_pairs() {
        assert_eq!(char_bigrams("ab c"), ["ab".to_string()]);
        assert!(char_bigrams("a").is_empty());
    }
}
