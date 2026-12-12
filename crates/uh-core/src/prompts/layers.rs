//! The static system-prompt layers, in two files: `prelude.md` (the rules,
//! the role, the guidance) and `contract.md` (the harness description and the
//! full programmatic-tool API surface — one tool, `ipython`; everything else
//! lives in the REPL). Together they lead the cache-stable prefix of the
//! prompt.
//!
//! The layer file must never contain session-specific values: the cached
//! prefix ends where the dynamic tail (`system_prompt.rs`) begins, and the
//! cache-safety guard test pins that boundary.

/// The REPL's machine interface: what the tool is called, how a cell is
/// passed, what the handles return. It always ships, because a session whose
/// model does not know this cannot act at all.
pub const CONTRACT_LAYER: &str = include_str!("layers/contract.md");

/// The behavioural preamble: the rules, the role, and the guidance tags. This
/// is the half `--system-prompt` replaces.
pub const PRELUDE_LAYER: &str = include_str!("layers/prelude.md");

/// The default static prefix, byte-identical to the single layer it was split
/// from: the preamble, a blank line, then the contract.
pub const CORE_LAYER: &str = concat!(
    include_str!("layers/prelude.md"),
    "\n",
    include_str!("layers/contract.md")
);

/// Source file of the core layer (breakdown provenance).
pub const CORE_LAYER_SOURCE: &str = "prompts/layers/prelude.md+contract.md";

/// A short, stable hash of the core layer, for the `prompt_hash` log field:
/// a prompt-version change is visible in the JSONL without shipping the
/// prompt itself. Hashes a `&'static str` (no allocation).
#[must_use]
pub fn core_hash() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    CORE_LAYER.hash(&mut hasher);
    hasher.finish()
}

/// The layered static prefix: the core layer. The model's instructions
/// (settings `modelInstructions`) follow it inside the cached prefix.
#[must_use]
pub fn static_prefix() -> String {
    CORE_LAYER.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_prefix_is_layer_composition() {
        let prefix = static_prefix();
        assert!(prefix.starts_with("# Unharnessed"));
        assert!(prefix.contains("## Rules"));
    }
}
