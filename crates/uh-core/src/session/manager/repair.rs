//! The crash-repair + load concern (moved with its concern): the
//! serialized-entry wire, the bounded damage scan, the torn-tail
//! repair, and the header-validating load.
//!
//! The persisted-ref rule this load enforces (every entry carries its `seq`; a
//! session that predates it is refused instead of migrated) follows the design
//! of billion-context (MIT, github.com/ranxianglei/billion-context @935d3ae);
//! no code is ported.

use super::{atomic_write_durable, validate_entry_refs, FileEntry, Path};
use crate::session::{entry_id_in_raw_line, parse_session_entries_reporting, SkippedLine};

pub(super) fn serialize_entry(entry: &FileEntry) -> String {
    serde_json::to_string(entry).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Crash repair
// ---------------------------------------------------------------------------

const REPAIR_SUSPICION_WINDOW_BYTES: usize = 1024 * 1024;

fn parses_as_json(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line).is_ok()
}

/// A bounded tail read gates the full repair scan: clean opens stay O(window).
fn tail_looks_damaged(target_path: &Path) -> bool {
    use std::io::Read;
    use std::io::Seek;
    let Ok(mut file) = std::fs::File::open(target_path) else {
        return false;
    };
    let Ok(size) = file.metadata().map(|meta| meta.len() as usize) else {
        return true;
    };
    if size == 0 {
        return false;
    }
    let window_bytes = size.min(REPAIR_SUSPICION_WINDOW_BYTES);
    let mut window = vec![0u8; window_bytes];
    if file
        .seek(std::io::SeekFrom::Start((size - window_bytes) as u64))
        .is_err()
    {
        return true;
    }
    if file.read_exact(&mut window).is_err() {
        return true;
    }
    if window.contains(&0) {
        return true;
    }
    if window.last() != Some(&0x0a) {
        return true;
    }
    // A torn row anywhere in the window leaves the file damaged on every
    // open, so the suspicion check must see interior rows too — not just a
    // bad final line. A window that starts mid-file has a partial first
    // slice: skip it, or every large clean file would look damaged.
    let mut lines = window[..window_bytes].split(|byte| *byte == 0x0a);
    if window_bytes < size {
        let _ = lines.next();
    }
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if !parses_as_json(line) {
            return true;
        }
    }
    false
}

/// Repair crash damage (torn tail, zero-filled append) once at open.
///
/// Returns `true` when the file was damaged — a row dropped or the tail
/// re-terminated — because a caller seeding the next entry ordinal has to
/// know that the highest `seq` on disk may no longer be the highest one the
/// file ever carried (see `SessionManager::build_index`).
pub(super) fn repair_jsonl_damage(file_path: &Path) -> bool {
    if !tail_looks_damaged(file_path) {
        return false;
    }
    let Ok(buffer) = std::fs::read(file_path) else {
        return false;
    };
    if buffer.is_empty() {
        return false;
    }
    let mut kept_lines: Vec<&[u8]> = Vec::new();
    let mut dropped_lines: Vec<SkippedLine> = Vec::new();
    let mut repaired_tail = false;
    let mut dirty = false;
    let mut start = 0usize;
    let mut line_number = 0usize;
    // Every dropped line is named, not just counted: the row it carried is what
    // its children's `parent_id` still points at, so the entry id in the log is
    // the only handle an operator has on the hole the branch walk then reports.
    let mut record_drop = |line: &[u8], line_number: usize| {
        dropped_lines.push(SkippedLine {
            line: line_number,
            entry_id: entry_id_in_raw_line(&String::from_utf8_lossy(line)).map(str::to_owned),
            bytes: line.len(),
        });
    };
    while start < buffer.len() {
        line_number += 1;
        let end = match buffer[start..].iter().position(|byte| *byte == 0x0a) {
            Some(offset) => start + offset,
            None => buffer.len(),
        };
        let terminated = end < buffer.len();
        let mut line_start = start;
        while line_start < end && buffer[line_start] == 0 {
            line_start += 1;
        }
        let line = &buffer[line_start..end];
        if line_start > start {
            // Zero-filled prefix: recover what parses, drop the rest.
            dirty = true;
            if !line.is_empty() && parses_as_json(line) {
                kept_lines.push(line);
            } else {
                record_drop(line, line_number);
            }
        } else if !terminated {
            // Unterminated tail merges with the next append: re-terminate.
            dirty = true;
            if !line.is_empty() && parses_as_json(line) {
                kept_lines.push(line);
                repaired_tail = true;
            } else {
                record_drop(line, line_number);
            }
        } else if !line.is_empty() && !parses_as_json(line) {
            // A terminated but torn row has no JSON to recover. Drop it at
            // any position: keeping the bytes verbatim left the window
            // suspicious forever, so every open rewrote the file without
            // ever converging. Every row that still parses is kept here
            // and in the zero-prefix / unterminated-tail arms above.
            dirty = true;
            record_drop(line, line_number);
        } else {
            kept_lines.push(line);
        }
        start = end + 1;
    }
    if !dirty {
        return false;
    }
    let mut content = String::new();
    for (index, line) in kept_lines.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(&String::from_utf8_lossy(line));
    }
    if !content.is_empty() {
        content.push('\n');
    }
    // TS repairs crash damage through `writeFileAtomicSync`: the repaired
    // file lands by rename, never as a torn in-place write. A failed
    // rewrite is surfaced, not swallowed: the damaged file is re-read
    // as-is and the next open retries the repair.
    if let Err(error) = atomic_write_durable(file_path, &content) {
        tracing::warn!(
            event = "session_repair_write_failed",
            path = %file_path.display(),
            "session repair rewrite failed: {error}"
        );
    }
    tracing::warn!(
        event = "session_repair",
        path = %file_path.display(),
        reterminated_tail = repaired_tail,
        dropped = dropped_lines.len(),
        dropped_lines = %dropped_lines
            .iter()
            .map(SkippedLine::describe)
            .collect::<Vec<_>>()
            .join(", "),
        "session crash repair rewrote the file: dropped rows are gone from the tree and \
         their children keep a dead parent_id"
    );
    true
}

/// Load entries from a session file (repairing damage first when persisting).
///
/// An unreadable file is an error, not an empty session: the resume path
/// truncates what it believes is an empty (corrupt) file, so a transient
/// read failure must never be reported as zero entries.
///
/// A session whose rows carry no entry `seq` is refused outright (no
/// migration, see [`validate_entry_refs`]): an invented ref would silently
/// break every block coverage and every annotation that follows.
///
/// # Errors
///
/// Returns the read error when the file exists but cannot be read, and an
/// `InvalidData` error when the session predates the entry-ref format.
pub fn load_entries_from_file(
    file_path: &Path,
    repair: bool,
) -> Result<Vec<FileEntry>, std::io::Error> {
    load_entries_reporting_damage(file_path, repair).map(|(entries, _damaged)| entries)
}

/// [`load_entries_from_file`], also reporting whether the crash repair had to
/// drop anything.
///
/// The resume path needs that fact: the next entry ordinal is seeded from the
/// highest `seq` on disk, which a repair just lowered, so a damaged open must
/// also honour the ordinal reservation the file journaled
/// (`custom/seq_watermark`). A clean open must not — it would skip the unused
/// tail of the last chunk on every resume.
///
/// # Errors
///
/// Same as [`load_entries_from_file`].
pub(crate) fn load_entries_reporting_damage(
    file_path: &Path,
    repair: bool,
) -> Result<(Vec<FileEntry>, bool), std::io::Error> {
    if !file_path.exists() {
        return Ok((Vec::new(), false));
    }
    let damaged = repair && repair_jsonl_damage(file_path);
    let content = std::fs::read_to_string(file_path)?;
    // The parse is the last place a lossy step runs: a row that does not parse
    // here is skipped, and its children's `parent_id` stops resolving. The
    // repair's 1 MiB suspicion window is what can miss a torn row (the next
    // append re-terminates it in place and a large row pushes it past the
    // window), so this is the line that catches that case — and it names it.
    let (entries, skipped) = parse_session_entries_reporting(&content);
    for line in &skipped {
        tracing::warn!(
            event = "session_load_skipped_line",
            path = %file_path.display(),
            line = line.line,
            entry_id = line.entry_id.as_deref().unwrap_or("<no id>"),
            bytes = line.bytes,
            "session row skipped at load: {} — the branch walk loses every row above it",
            line.describe()
        );
    }
    let entries = finalize_loaded_entries(entries).map_err(|message| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{}: {message}", file_path.display()),
        )
    })?;
    validate_entry_refs(&entries).map_err(|message| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{}: {message}", file_path.display()),
        )
    })?;
    Ok((entries, damaged))
}

/// Finalize: entries need a valid header first; attributions fold in.
///
/// # Errors
///
/// Returns a refusal when the file carries parseable rows but its first row
/// is not a header: returning an empty vec there made the resume path treat
/// a real transcription as an empty session and silently rewrite it fresh
/// (losing every row). An actually empty file stays `Ok(empty)`.
fn finalize_loaded_entries(entries: Vec<FileEntry>) -> Result<Vec<FileEntry>, String> {
    if entries.is_empty() {
        return Ok(entries);
    }
    let valid_header = matches!(&entries[0], FileEntry::Header { .. });
    if !valid_header {
        return Err(
            "session file carries rows but its first row is not a session header: \
             refusing to load it as an empty session (restore the header row, or delete \
             the file and start a new session)"
                .to_string(),
        );
    }
    Ok(entries)
}
