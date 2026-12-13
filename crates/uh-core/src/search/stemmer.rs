//! Lightweight English stemmer (suffix stripping, Porter-inspired).
//!
//! Design from billion-context (MIT, @935d3ae) `kernel/src/search/stemmer.ts`;
//! no code is ported, the suffix table is the reference's, in its order.
//!
//! Deliberately not a full Porter stemmer: it only has to collapse the
//! morphology an IR query shares with the text it came from
//! (compress / compressed / compression → compress). CJK is untouched — it is
//! handled by bigram tokenization, not by stemming.

/// Collapse an English word to its term stem.
#[must_use]
pub fn stem(word: &str) -> String {
    let mut w = word.to_string();
    if w.chars().count() <= 3 {
        return w;
    }
    if let Some(stripped) = w.strip_suffix("ies") {
        w = format!("{stripped}y");
    } else if w.ends_with("ses") || w.ends_with("xes") || w.ends_with("zes") {
        w.truncate(w.len() - 2);
    } else if w.ends_with("ches") || w.ends_with("shes") {
        w.truncate(w.len() - 2);
    } else if w.ends_with('s') && !w.ends_with("ss") {
        w.truncate(w.len() - 1);
    }
    if w.ends_with("ing") && w.len() > 5 {
        w.truncate(w.len() - 3);
    }
    if w.ends_with("ed") && w.len() > 4 {
        w.truncate(w.len() - 2);
    }
    if w.ends_with("ation") && w.len() > 6 {
        w.truncate(w.len() - 3);
    } else if w.ends_with("tion") && w.len() > 5 {
        // `slice(0, -4) + "t"`: "action" -> "act", not "actt". Stripping only
        // the "ion" and appending "t" leaves the ghost stem "actt", which no
        // other word in the corpus shares.
        w.truncate(w.len() - 4);
        w.push('t');
    } else if w.ends_with("ion") && w.len() > 4 {
        w.truncate(w.len() - 3);
    }
    if w.ends_with("ment") && w.len() > 6 {
        w.truncate(w.len() - 4);
    }
    if w.ends_with("ness") && w.len() > 6 {
        w.truncate(w.len() - 4);
    }
    if w.ends_with("ly") && w.len() > 4 {
        w.truncate(w.len() - 2);
    }
    w
}

#[cfg(test)]
mod tests {
    use super::stem;

    /// The reference's own examples (`stemmer.ts:1-7`), one per rule.
    #[test]
    fn suffix_table_matches_the_reference_examples() {
        assert_eq!(stem("tokens"), "token");
        assert_eq!(stem("running"), "runn");
        assert_eq!(stem("compressed"), "compress");
        // The reference's own header says "authentication → authentic", but
        // its code strips only "ion" from "ation" (`slice(0, -3)`), which
        // yields "authenticat". The CODE is the contract, and a query and the
        // text it came from stem identically either way.
        assert_eq!(stem("authentication"), "authenticat");
        assert_eq!(stem("compression"), "compress");
        // `-tion` keeps the letter before the suffix: "action" -> "act"
        // (the reference slices 4, then appends "t"), never "actt".
        assert_eq!(stem("action"), "act");
        assert_eq!(stem("function"), "funct");
        assert_eq!(stem("connection"), "connect");
        assert_eq!(stem("subagents"), "subagent");
        // Short words are left alone, and "ss" is never treated as a plural.
        assert_eq!(stem("ion"), "ion");
        assert_eq!(stem("class"), "class");
        assert_eq!(stem(""), "");
    }
}
