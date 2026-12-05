//! Matching what the user typed against the names on offer: the models, the
//! files a mention names and the commands, each keeping its own order but
//! asking the same three questions of a name.

/// Whether `name` starts with `query`.
pub(crate) fn prefix(name: &str, query: &str) -> bool {
    name.starts_with(query)
}

/// Whether `name` holds `query` further in.
pub(crate) fn contains(name: &str, query: &str) -> bool {
    name.contains(query)
}

/// Whether every character of `query` shows up in `name`, in that order.
pub(crate) fn subsequence(name: &str, query: &str) -> bool {
    let mut wanted = query.chars().peekable();
    for ch in name.chars() {
        if wanted.peek() == Some(&ch) {
            wanted.next();
        }
    }
    wanted.peek().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_asked_prefix_then_contains_then_in_order() {
        assert!(prefix("main.rs", "ma"));
        assert!(!prefix("main.rs", "in"));
        assert!(contains("main.rs", "in"));
        assert!(!contains("main.rs", "zz"));
        assert!(subsequence("main.rs", "mnr"));
        assert!(!subsequence("main.rs", "mrn"));
        assert!(subsequence("main.rs", ""));
    }
}
