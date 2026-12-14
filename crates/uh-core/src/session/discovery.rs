//! Session discovery: header-only session scans and the `--resume` selector
//! resolver. Port of `session-resolver.ts` plus the header scanning from
//! `session-manager.ts` (`findMostRecentSessionForCwd`): the CLI turns a
//! user selector into a concrete session file path, or a typed selector
//! error the caller renders.

use std::path::{Path, PathBuf};

use super::manager::read_session_header;
use super::CURRENT_SESSION_VERSION;
use uh_types::session::FileEntry;

/// The minimum normalized length before a "did you mean" suggestion is offered.
const SUGGESTION_MIN_LENGTH: usize = 4;

/// One line of a session header, as the resolver needs it.
#[derive(Debug, Clone)]
pub struct SessionHeaderInfo {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
}

/// Where a `--resume` selector resolved to, mirroring `ResolvedSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedSession {
    /// The selector was path-like and is used as-is.
    Path(PathBuf),
    /// A saved session whose cwd matches the current one.
    Local(PathBuf),
    /// A saved session belonging to a different project.
    Global { path: PathBuf, cwd: PathBuf },
}

/// A `--resume` selector failure, mirroring `SessionSelectorError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSelectorError {
    /// No session matched; may carry a "did you mean" suggestion.
    NotFound {
        selector: String,
        suggestion: Option<String>,
    },
    /// More than one session matched.
    Ambiguous {
        selector: String,
        matches: Vec<String>,
    },
    /// The selector was path-like and the file it names cannot be a session.
    NotASession {
        selector: String,
        reason: &'static str,
    },
}

impl SessionSelectorError {
    /// The error message body, matching the TS constructor text.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            SessionSelectorError::NotFound { selector, .. } => {
                format!("No session found matching '{selector}'")
            }
            SessionSelectorError::Ambiguous { selector, matches } => {
                format!(
                    "Ambiguous saved session \"{selector}\": matches {}",
                    matches.join(", ")
                )
            }
            SessionSelectorError::NotASession { selector, reason } => {
                format!("Not a session file: '{selector}' ({reason})")
            }
        }
    }

    /// The suggestion sentence main appends to a not-found error.
    #[must_use]
    pub fn suggestion(&self) -> Option<String> {
        match self {
            SessionSelectorError::NotFound {
                suggestion: Some(suggestion),
                ..
            } => Some(format!(" Did you mean '{suggestion}'?")),
            _ => None,
        }
    }
}

impl std::fmt::Display for SessionSelectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for SessionSelectorError {}

/// `normalizeSessionId`: strip id separators and lowercase.
fn normalize_session_id(id: &str) -> String {
    id.replace('-', "").to_lowercase()
}

/// Hex session ids normalize to bare alphanumeric; other ids stay text.
fn normalize_hex_session_id(id: &str) -> Option<String> {
    let normalized = normalize_session_id(id);
    (!normalized.is_empty() && normalized.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(normalized)
}

/// `looksLikeSessionPath`: separators or a `.jsonl` suffix mean a path.
#[must_use]
pub fn looks_like_session_path(selector: &str) -> bool {
    selector.contains('/')
        || selector.contains('\\')
        || selector
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("jsonl"))
}

/// `normalizeCwd`: an absolute path without symlink resolution.
fn normalize_cwd(cwd: &Path) -> PathBuf {
    std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// True when a session header's cwd matches the given cwd.
fn header_matches_cwd(header: &SessionHeaderInfo, cwd: &Path) -> bool {
    !header.cwd.is_empty() && normalize_cwd(Path::new(&header.cwd)) == normalize_cwd(cwd)
}

/// Scan a session directory for valid session headers (invalid files skip).
#[must_use]
pub fn scan_session_headers(session_dir: &Path) -> Vec<SessionHeaderInfo> {
    let mut headers = Vec::new();
    let Ok(entries) = std::fs::read_dir(session_dir) else {
        return headers;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        // A FIFO named `*.jsonl` would block the header read forever and a
        // symlink would follow the scan outside the session dir: only
        // regular files that are not symlinks are read (the same guard the
        // path-like selector applies, reused here where the scan is blind).
        match entry.file_type() {
            Ok(kind) if kind.is_file() && !kind.is_symlink() => {}
            _ => continue,
        }
        if let Some(header) = read_session_header(&path) {
            if header.id.is_empty() || header.cwd.is_empty() {
                continue;
            }
            headers.push(SessionHeaderInfo {
                path,
                id: header.id,
                cwd: header.cwd,
            });
        }
    }
    tracing::debug!(event = "session_listed", count = headers.len(), dir = %session_dir.display());
    headers
}

/// Whether the file starts like a session this build loads: its header carries
/// the current format version, and its first row carries the entry `seq` that
/// [`super::validate_entry_refs`] requires of every row.
///
/// A file written before the entry-ref format has a v3 header over rows with no
/// `seq` at all, so its first row already answers the question; reading two
/// lines costs what a full load of the whole session would not.
///
/// The answer is one-sided, and the callers rely on exactly that: `false`
/// proves this build refuses the file, while `true` only means the first row did
/// not settle it (a later row still can, and the open then reports the refusal).
#[must_use]
pub fn session_file_loadable(path: &Path) -> bool {
    let Some(header) = read_session_header(path) else {
        return false;
    };
    if header.version.unwrap_or(1) < CURRENT_SESSION_VERSION {
        return false;
    }
    first_entry_line(path).is_none_or(|line| {
        serde_json::from_str::<FileEntry>(&line).is_ok_and(|entry| entry.seq().is_some())
    })
}

/// The first row after the header that carries JSON; `None` for a session
/// nothing was written to yet (or a tail this read cannot reach, which leaves
/// the question to the open).
fn first_entry_line(path: &Path) -> Option<String> {
    use std::io::{BufRead, Read};
    // Same non-regular guard as the scan: opening a FIFO here would block.
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    // Bounded line reads: a huge second line must not allocate without
    // limit just to answer "does this file carry a seq".
    const MAX_LINE_BYTES: u64 = 1024 * 1024;
    let mut line = Vec::new();
    // Skip the header line (bounded the same way).
    reader
        .by_ref()
        .take(MAX_LINE_BYTES + 1)
        .read_until(b'\n', &mut line)
        .ok()?;
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)
            .ok()?;
        if read == 0 || line.len() as u64 > MAX_LINE_BYTES {
            return None;
        }
        let text = String::from_utf8_lossy(&line);
        if !text.trim().is_empty() {
            return Some(text.into_owned());
        }
    }
}

/// The sessions started in `cwd`, the newest first.
fn sessions_for_cwd_newest_first(session_dir: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = scan_session_headers(session_dir)
        .into_iter()
        .filter(|header| header_matches_cwd(header, cwd))
        .filter_map(|header| {
            std::fs::metadata(&header.path)
                .and_then(|meta| meta.modified())
                .map(|modified| (modified, header.path))
                .ok()
        })
        .collect();
    candidates.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    candidates.into_iter().map(|(_, path)| path).collect()
}

/// `findMostRecentSessionForCwd`: the newest session file in `session_dir`
/// whose header cwd matches, or None.
#[must_use]
pub fn find_most_recent_session_for_cwd(session_dir: &Path, cwd: &Path) -> Option<PathBuf> {
    sessions_for_cwd_newest_first(session_dir, cwd)
        .into_iter()
        .next()
}

/// The `--continue` candidates: the sessions started in `cwd`, the newest
/// first, minus the files this build refuses to load.
///
/// mtime alone is not an order the load can honour: a folder that predates the
/// entry-ref format holds sessions an older build wrote (a v3 header over rows
/// without `seq`), and the newest of those is usually the one the operator's
/// last run touched. Taking it made `--continue` fail on a folder that holds
/// loadable sessions further down.
#[must_use]
pub fn loadable_sessions_for_cwd(session_dir: &Path, cwd: &Path) -> Vec<PathBuf> {
    sessions_for_cwd_newest_first(session_dir, cwd)
        .into_iter()
        .filter(|path| session_file_loadable(path))
        .collect()
}

/// `matchesSavedSessionSelector`: hex ids match by prefix or suffix; plain
/// ids match by prefix only.
fn matches_saved_session_selector(candidate: &str, selector: &str) -> bool {
    let normalized_candidate = normalize_hex_session_id(candidate);
    let normalized_selector = normalize_hex_session_id(selector);
    if let (Some(candidate), Some(selector)) = (normalized_candidate, normalized_selector) {
        return candidate.starts_with(&selector) || candidate.ends_with(&selector);
    }
    candidate.starts_with(selector)
}

/// Resolve one resolved session among the matching tier, erroring on ties
/// like `resolveUniqueMatch`.
fn resolve_unique_match(
    selector: &str,
    matches: Vec<SessionHeaderInfo>,
) -> Result<Option<SessionHeaderInfo>, SessionSelectorError> {
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => Err(SessionSelectorError::Ambiguous {
            selector: selector.to_string(),
            matches: matches.iter().map(|header| header.id.clone()).collect(),
        }),
    }
}

/// Resolve a `--resume` selector against the session directory, mirroring
/// `resolveSessionPath`: path-like selectors pass through, then exact and
/// partial matches are tried local-first, global second.
///
/// # Errors
///
/// Returns [`SessionSelectorError::Ambiguous`] when a match tier contains
/// several sessions, and [`SessionSelectorError::NotFound`] when no session
/// matches the selector.
pub fn resolve_session_path(
    selector: &str,
    cwd: &Path,
    session_dir: &Path,
) -> Result<ResolvedSession, SessionSelectorError> {
    if looks_like_session_path(selector) {
        let path = PathBuf::from(selector);
        // A path-like selector is used as-is, and opening a session file
        // re-terminates and repairs it. An arbitrary text file named on the
        // command line would therefore be rewritten (truncated, then given a
        // session header), and a FIFO would block the open forever: both are
        // refused before the file is touched.
        match std::fs::metadata(&path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(SessionSelectorError::NotASession {
                    selector: selector.to_string(),
                    reason: "not a regular file",
                })
            }
            Ok(metadata) if metadata.len() > 0 && read_session_header(&path).is_none() => {
                return Err(SessionSelectorError::NotASession {
                    selector: selector.to_string(),
                    reason: "it does not start with a session header",
                });
            }
            // Absent (a fork target is created) or empty: nothing to refuse.
            _ => {}
        }
        return Ok(ResolvedSession::Path(path));
    }

    let headers = scan_session_headers(session_dir);
    let local: Vec<SessionHeaderInfo> = headers
        .iter()
        .filter(|header| header_matches_cwd(header, cwd))
        .cloned()
        .collect();

    // Exact local, then exact global.
    let normalized_selector = normalize_session_id(selector);
    let exact_local = local
        .iter()
        .filter(|header| normalize_session_id(&header.id) == normalized_selector)
        .cloned()
        .collect::<Vec<_>>();
    let exact_global = headers
        .iter()
        .filter(|header| normalize_session_id(&header.id) == normalized_selector)
        .cloned()
        .collect::<Vec<_>>();

    if let Some(header) = resolve_unique_match(selector, exact_local)? {
        return Ok(ResolvedSession::Local(header.path));
    }
    if let Some(header) = resolve_unique_match(selector, exact_global)? {
        return Ok(ResolvedSession::Global {
            path: header.path,
            cwd: PathBuf::from(header.cwd),
        });
    }

    // Partial local, then partial global.
    let partial_local = local
        .iter()
        .filter(|header| matches_saved_session_selector(&header.id, selector))
        .cloned()
        .collect::<Vec<_>>();
    let partial_global = headers
        .iter()
        .filter(|header| matches_saved_session_selector(&header.id, selector))
        .cloned()
        .collect::<Vec<_>>();

    if let Some(header) = resolve_unique_match(selector, partial_local)? {
        return Ok(ResolvedSession::Local(header.path));
    }
    if let Some(header) = resolve_unique_match(selector, partial_global)? {
        return Ok(ResolvedSession::Global {
            path: header.path,
            cwd: PathBuf::from(header.cwd),
        });
    }

    tracing::debug!(
        event = "session_window",
        count = headers.len(),
        local = local.len(),
        selector = %selector,
    );
    Err(SessionSelectorError::NotFound {
        selector: selector.to_string(),
        suggestion: find_closest_session_id(selector, &local, &headers),
    })
}

/// `findClosestSessionId`: the unique closest id within the tolerance, if any.
fn find_closest_session_id(
    selector: &str,
    local: &[SessionHeaderInfo],
    all: &[SessionHeaderInfo],
) -> Option<String> {
    let normalized_selector = normalize_session_id(selector);
    if normalized_selector.len() < SUGGESTION_MIN_LENGTH {
        return None;
    }

    let mut unique_ids: Vec<String> = local
        .iter()
        .chain(all)
        .map(|header| header.id.clone())
        .collect();
    unique_ids.sort();
    unique_ids.dedup();

    let normalized_selector: Vec<char> = normalized_selector.chars().collect();
    let maximum_distance = (normalized_selector.len() / 5).max(1);
    let mut closest: Option<(String, usize)> = None;
    let mut tied = false;
    // Cap the work: an uncapped scan directory could hold unbounded ids,
    // each costing two Levenshtein passes over the selector length.
    const MAX_SUGGESTION_CANDIDATES: usize = 1024;
    for id in unique_ids.into_iter().take(MAX_SUGGESTION_CANDIDATES) {
        let normalized_id = normalize_session_id(&id);
        // Lower bound: the compared slices are `min(selector, id)` chars
        // long, so a much shorter id cannot come within tolerance.
        let id_chars = normalized_id.chars().count();
        if normalized_selector.len().saturating_sub(id_chars) > maximum_distance {
            continue;
        }
        let length = normalized_selector.len().min(id_chars);
        let prefix: Vec<char> = normalized_id.chars().take(length).collect();
        let suffix: Vec<char> = normalized_id
            .chars()
            .rev()
            .take(length)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let prefix_distance = strsim::generic_levenshtein(&normalized_selector, &prefix);
        let suffix_distance = strsim::generic_levenshtein(&normalized_selector, &suffix);
        let distance = prefix_distance.min(suffix_distance);
        match closest {
            Some((_, best)) if distance > best => {}
            Some((_, best)) if distance == best => tied = true,
            _ => {
                closest = Some((id, distance));
                tied = false;
            }
        }
    }

    match closest {
        Some((id, distance)) if !tied && distance <= maximum_distance => Some(id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uh_types::session::FileEntry;

    fn write_session(dir: &Path, id: &str, cwd: &str) -> PathBuf {
        let path = dir.join(format!("{id}.jsonl"));
        let header = FileEntry::Header {
            header: uh_types::session::SessionHeader {
                id: id.to_string(),
                version: Some(3),
                timestamp: "2026-01-01T00:00:00.000Z".to_string(),
                cwd: cwd.to_string(),
                parent_session: None,
                rlm_depth: Some(0),
                git: None,
                rest: serde_json::Map::default(),
            },
        };
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&header).unwrap()),
        )
        .unwrap();
        path
    }

    /// Append one `message` row to a session file; `seq` is what the current
    /// format stamps on every row and what an older build did not write.
    fn push_message_row(path: &Path, id: &str, seq: Option<u64>) {
        let mut row = serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": null,
            "timestamp": "2026-01-01T00:00:00.000Z",
            "message": { "role": "user", "content": "hello", "timestamp": 0 },
        });
        if let Some(seq) = seq {
            row["seq"] = serde_json::json!(seq);
        }
        let mut body = std::fs::read_to_string(path).unwrap();
        body.push_str(&row.to_string());
        body.push('\n');
        std::fs::write(path, body).unwrap();
    }

    fn write_session_version(dir: &Path, id: &str, version: Option<u32>) -> PathBuf {
        let path = write_session(dir, id, "/work");
        if version != Some(3) {
            let mut header: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            match version {
                Some(version) => header["version"] = serde_json::json!(version),
                None => {
                    header.as_object_mut().unwrap().remove("version");
                }
            }
            std::fs::write(&path, format!("{header}\n")).unwrap();
        }
        path
    }

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn path_like_selectors_pass_through() {
        assert!(looks_like_session_path("./a.jsonl"));
        assert!(looks_like_session_path("dir/session"));
        assert!(!looks_like_session_path("01a0ab79"));
        let resolved =
            resolve_session_path("some/file.jsonl", Path::new("/w"), Path::new("/s")).unwrap();
        assert_eq!(
            resolved,
            ResolvedSession::Path(PathBuf::from("some/file.jsonl"))
        );
    }

    #[test]
    fn exact_local_match_resolves_by_normalized_id() {
        let dir = temp_dir();
        let path = write_session(dir.path(), "01a0ab79-503d-768f-bfe5-19a937ded438", "/work");
        let resolved =
            resolve_session_path("01A0AB79-503D", Path::new("/work"), dir.path()).unwrap();
        assert_eq!(resolved, ResolvedSession::Local(path));
    }

    #[test]
    fn global_match_reports_the_session_cwd() {
        let dir = temp_dir();
        let path = write_session(dir.path(), "abcdef12", "/other/project");
        let resolved = resolve_session_path("abcdef12", Path::new("/work"), dir.path()).unwrap();
        assert_eq!(
            resolved,
            ResolvedSession::Global {
                path,
                cwd: PathBuf::from("/other/project")
            }
        );
    }

    #[test]
    fn ambiguous_matches_error_with_ids() {
        let dir = temp_dir();
        write_session(dir.path(), "aaaa0001", "/work");
        write_session(dir.path(), "aaaa0002", "/work");
        let error = resolve_session_path("aaaa", Path::new("/work"), dir.path()).unwrap_err();
        // Directory scan order is filesystem-dependent (TS readdir is too):
        // compare the match set, not its order.
        match &error {
            SessionSelectorError::Ambiguous { selector, matches } => {
                assert_eq!(selector, "aaaa");
                let mut sorted = matches.clone();
                sorted.sort();
                assert_eq!(sorted, vec!["aaaa0001".to_string(), "aaaa0002".to_string()]);
            }
            other @ (SessionSelectorError::NotFound { .. }
            | SessionSelectorError::NotASession { .. }) => {
                panic!("expected an ambiguous error, got {other:?}")
            }
        }
        // The rendered message lists matches in scan order; only the shape is
        // order-independent to assert here.
        let message = error.message();
        assert!(message.starts_with("Ambiguous saved session \"aaaa\": matches "));
        assert!(message.contains("aaaa0001"));
        assert!(message.contains("aaaa0002"));
    }

    #[test]
    fn not_found_offers_a_close_suggestion() {
        let dir = temp_dir();
        write_session(dir.path(), "01a0ab79-503d-768f-bfe5-19a937ded438", "/work");
        let error = resolve_session_path(
            "01a0ab79-503d-768f-bfee5-19a937ded438",
            Path::new("/work"),
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(
            error.suggestion().unwrap(),
            " Did you mean '01a0ab79-503d-768f-bfe5-19a937ded438'?"
        );
        match &error {
            SessionSelectorError::NotFound {
                suggestion: Some(suggestion),
                ..
            } => assert_eq!(suggestion, "01a0ab79-503d-768f-bfe5-19a937ded438"),
            other => panic!("expected a suggestion, got {other:?}"),
        }
    }

    // The failure list the session folder shows: a v3 header over rows written
    // before the entry-ref format (150 of 208 local sessions), an older header
    // version over rows that do carry refs, a session nothing was asked in, and
    // a row kind this build does not model. The shallow probe and the load it
    // stands in for must agree on every one of them, in the one direction the
    // selection relies on: a file the probe refuses is a file the load refuses.
    #[test]
    fn the_shallow_probe_agrees_with_the_load_on_every_known_shape() {
        let dir = temp_dir();
        let cases: Vec<(&str, PathBuf, bool)> = vec![
            (
                "current",
                write_session_version(dir.path(), "current", Some(3)),
                true,
            ),
            (
                "older header",
                write_session_version(dir.path(), "v2", Some(2)),
                false,
            ),
            (
                "no version",
                write_session_version(dir.path(), "v1", None),
                false,
            ),
            (
                "header only",
                write_session_version(dir.path(), "empty", Some(3)),
                true,
            ),
        ];
        push_message_row(&cases[0].1, "m1", Some(1));
        push_message_row(&cases[1].1, "m1", Some(1));
        push_message_row(&cases[2].1, "m1", Some(1));
        // The measured old build: a v3 header, rows with no `seq` at all.
        let no_seq = write_session_version(dir.path(), "no-seq", Some(3));
        push_message_row(&no_seq, "m1", None);
        // A row kind written by a newer build keeps its own `seq`.
        let unknown = write_session_version(dir.path(), "unknown", Some(3));
        let mut body = std::fs::read_to_string(&unknown).unwrap();
        body.push_str("{\"type\":\"future_kind\",\"id\":\"x1\",\"seq\":1}\n");
        std::fs::write(&unknown, body).unwrap();

        for (label, path, expected) in cases
            .into_iter()
            .chain([("no seq", no_seq, false), ("unknown row", unknown, true)])
        {
            let loaded = crate::session::manager::load_entries_from_file(&path, false).is_ok();
            assert_eq!(
                loaded, expected,
                "{label}: the load's own answer is the expectation"
            );
            assert_eq!(
                session_file_loadable(&path),
                loaded,
                "{label}: the probe must not disagree with the load"
            );
        }
    }

    // `--continue` used to take the newest file by mtime and die on it, leaving
    // the loadable sessions below untouched.
    #[test]
    fn the_continue_candidates_skip_the_files_this_build_refuses() {
        let dir = temp_dir();
        let loadable = write_session_version(dir.path(), "loadable", Some(3));
        push_message_row(&loadable, "m1", Some(1));
        let unloadable = write_session_version(dir.path(), "old", Some(3));
        push_message_row(&unloadable, "m1", None);
        // The refused file is the most recent one: exactly the folder that
        // made `--continue` fail.
        let future = std::time::SystemTime::now() + std::time::Duration::from_mins(1);
        std::fs::File::options()
            .append(true)
            .open(&unloadable)
            .unwrap()
            .set_modified(future)
            .unwrap();

        assert_eq!(
            find_most_recent_session_for_cwd(dir.path(), Path::new("/work")),
            Some(unloadable),
            "the most recent file is the one this build refuses"
        );
        assert_eq!(
            loadable_sessions_for_cwd(dir.path(), Path::new("/work")),
            vec![loadable]
        );
    }

    #[test]
    fn most_recent_session_for_cwd_prefers_newest_mtime() {
        let dir = temp_dir();
        let older = write_session(dir.path(), "older", "/work");
        let newer = write_session(dir.path(), "newer", "/work");
        // Same mtime granularity: nudge the newer file forward in time.
        let future = std::time::SystemTime::now() + std::time::Duration::from_mins(1);
        let file = std::fs::File::options().append(true).open(&newer).unwrap();
        file.set_modified(future).unwrap();
        assert_eq!(
            find_most_recent_session_for_cwd(dir.path(), Path::new("/work")),
            Some(newer)
        );
        assert_ne!(
            find_most_recent_session_for_cwd(dir.path(), Path::new("/work")),
            Some(older)
        );
    }

    #[test]
    fn most_recent_ignores_other_cwds() {
        let dir = temp_dir();
        write_session(dir.path(), "session", "/elsewhere");
        assert_eq!(
            find_most_recent_session_for_cwd(dir.path(), Path::new("/work")),
            None
        );
    }
}
