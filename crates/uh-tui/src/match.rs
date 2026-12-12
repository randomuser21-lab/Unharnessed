//! Matching what the user typed against the names on offer: the models, the
//! files a mention names and the commands, each keeping its own order but
//! asking the same three questions of a name.

/// Whether every character of `query` shows up in `name` from `at` on, in that
/// order, and where the last of them was found, past it: a query that only adds
/// letters asks from where the shorter one left off, rather than from the start.
pub(crate) fn subsequence_at(name: &str, at: usize, query: &str) -> Option<usize> {
    let mut wanted = query.chars().peekable();
    let mut end = at;
    for (offset, ch) in name.get(at..)?.char_indices() {
        if wanted.peek() == Some(&ch) {
            wanted.next();
            end = at + offset + ch.len_utf8();
        }
    }
    wanted.peek().is_none().then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_asked_prefix_then_contains_then_in_order() {
        assert!("main.rs".starts_with("ma"));
        assert!(!"main.rs".starts_with("in"));
        assert!("main.rs".contains("in"));
        assert!(!"main.rs".contains("zz"));
        assert!(subsequence_at("main.rs", 0, "mnr").is_some());
        assert!(subsequence_at("main.rs", 0, "mrn").is_none());
        assert_eq!(subsequence_at("main.rs", 0, ""), Some(0));
        // Asked from where the shorter word left off: the letters before that
        // are not looked for again, and none is found twice.
        assert_eq!(subsequence_at("main.rs", 3, "nr"), Some(6));
        assert!(subsequence_at("main.rs", 3, "mn").is_none());
    }
}
