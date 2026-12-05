//! Offline mode (`UNHARNESSED_OFFLINE`): no network at all, serve cache/bundled/compiled.
//!
//! Ported from `isCatalogOffline` in `model-catalog-cache.ts`: the value
//! matches `^(1|true|yes)$` case-insensitively; unset or anything else
//! keeps the network enabled.

/// Whether the catalog subsystem must avoid every network request.
#[must_use]
pub fn is_catalog_offline() -> bool {
    std::env::var("UNHARNESSED_OFFLINE")
        .ok()
        .is_some_and(|raw| parse_offline(&raw))
}

/// The flag's value rule: `^(1|true|yes)$` case-insensitively, surrounding
/// whitespace ignored; unset or anything else keeps the network enabled.
fn parse_offline(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pure rule: no process-global env mutation (racy across the test
    // binary, and unsafe in Rust 2024).
    #[test]
    fn parses_offline_values() {
        assert!(parse_offline("1"));
        assert!(parse_offline("true"));
        assert!(parse_offline("YES"));
        assert!(parse_offline(" Yes "));
        assert!(!parse_offline("0"));
        assert!(!parse_offline("no"));
        assert!(!parse_offline("maybe"));
        assert!(!parse_offline(""));
    }
}
