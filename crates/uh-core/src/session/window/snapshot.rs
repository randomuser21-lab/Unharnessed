//! Test-only helpers over the retained window's rows.

use uh_types::session::FileEntry;

/// Test-only oracle for the retained wire lines. Production no longer keeps
/// a second `Vec<String>` copy of every retained row — the JSONL file is the
/// durable raw copy — so the parity tests derive their expected raw lines
/// from the parsed entries here instead. The header is skipped, matching the
/// old `raw_entries()` contract.
#[cfg(test)]
pub(super) fn test_raw_lines(entries: &[FileEntry]) -> Vec<String> {
    entries
        .iter()
        .skip(1)
        .map(|entry| serde_json::to_string(entry).expect("retained entry serializes"))
        .collect()
}
