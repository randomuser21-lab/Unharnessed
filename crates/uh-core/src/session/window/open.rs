//! Cold and warm constructors for a windowed session store.
//!
//! The persisted-ref rule this reader enforces (`seq` on every entry, no
//! migration, an older session declined) follows the design of billion-context
//! (MIT, github.com/ranxianglei/billion-context @935d3ae); no code is ported.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::path::Path;

use super::window_cache::{self, Generation, Snapshot};
use uh_types::session::{FileEntry, SessionHeader};

use super::{
    entries::{
        apply_attributions, entry_assistant_model, entry_custom_type, entry_kind,
        entry_message_is_user, fold_older_message,
    },
    older_path::{OlderPathUsage, WindowStats},
    read_stats::WindowReadStats,
    reverse_lines::ReverseLines,
    SessionContext, WindowedSessionStore, MAX_WINDOW_BYTES,
};

impl WindowedSessionStore {
    /// Return `None` for old schemas, torn rows, or ambiguous ancestry so callers
    /// can use their ordinary full reader. No size or message-count admission cap.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the session file cannot be
    /// opened or read, or when a retained metadata row cannot be re-parsed.
    /// Old schemas, torn rows, and ambiguous ancestry yield `Ok(None)`, not
    /// an error.
    ///
    /// # Panics
    ///
    /// Two internal `expect`s cannot fire: retained window rows reach their
    /// push only after a successful parse (an unparsable row returns
    /// `Ok(None)` first), and the header `expect` runs only after the
    /// deconstruction above proved it present.
    pub fn open(path: &Path) -> io::Result<Option<Self>> {
        // The generation certificate anchors on unix inode identity; a
        // same-length replace is indistinguishable under the weak non-unix
        // metadata, so windows never serves a windowed open — and must not
        // pay the reverse scan first either: bail out before any reads.
        if !cfg!(unix) {
            return Ok(None);
        }
        let mut file = std::fs::File::open(path)?;
        let generation = Generation::of(&file.metadata()?);
        let size = file.metadata()?.len();
        let mut reads = WindowReadStats::default();
        if let Some(snapshot) = window_cache::load(path, &file, &mut reads) {
            if let Some(store) = Self::from_snapshot(path, &mut file, snapshot, reads.clone())? {
                tracing::debug!(
                    event = "session_window",
                    path = %path.display(),
                    entries = store.entries.len(),
                    cache_hit = true,
                );
                return Ok(Some(store));
            }
        }
        if size == 0 {
            return Ok(None);
        }
        // Appending to an unterminated row would merge two JSON records.
        // Let the ordinary repair/rewrite path handle this file instead.
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            return Ok(None);
        }
        reads.jsonl_bytes += 1;
        reads.jsonl_ranges.push((size - 1, 1));
        let mut reader = ReverseLines {
            file,
            position: size,
            pending: Vec::new(),
            scratch: Vec::new(),
            pool: Vec::new(),
            line_start: 0,
            reads,
        };
        let mut retained = Vec::new();
        let mut metadata_entries = Vec::new();
        let mut message_count = 0;
        let mut older_path_stats = WindowStats::default();
        let mut older_usage: Vec<(String, OlderPathUsage)> = Vec::new();
        let mut older_aggregates: HashMap<String, OlderPathUsage> = HashMap::new();
        let mut first_user_line = None;
        let mut expected: Option<String> = None;
        let mut leaf_id = None;
        let mut first_kept = None;
        let mut found_boundary = false;
        let mut retained_start = 0;
        let mut compaction_count = 0;
        let mut non_bootstrap = false;
        let mut todo = None;
        let mut ledger = None;
        let mut window_done = false;
        let mut seen = HashSet::new();
        let mut thinking = None;
        let mut tier = None;
        let mut model = None;
        let mut header = None;
        while reader.next()? {
            let line = &reader.scratch;
            // Parse each row into a `FileEntry` exactly once and derive
            // kind/id/parent/role from it: the previous build parsed a cheap
            // `Envelope` for the tree walk and then re-parsed the same bytes
            // as a `FileEntry` for every retained/settings row.
            let Ok(entry) = serde_json::from_slice::<FileEntry>(line) else {
                return Ok(None);
            };
            // A row without a string `type` is not a session entry; the old
            // `Envelope` parse rejected it here, so keep falling back to the
            // ordinary full reader instead of treating it as `Unknown`.
            if let FileEntry::Unknown { rest } = &entry {
                if rest
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_none()
                {
                    return Ok(None);
                }
            }
            let kind = entry_kind(&entry);
            // A row without a persisted `seq` belongs to a session written
            // before the entry-ref format. This reader does not serve such a
            // session: decline here so the full reader answers with its
            // explicit refusal instead of a window of unref'd rows.
            if kind != "session" && entry.seq().is_none() {
                return Ok(None);
            }
            if kind == "session" {
                if reader.position != 0
                    || reader
                        .pending
                        .iter()
                        .any(|byte| !byte.is_ascii_whitespace())
                {
                    return Ok(None);
                }
                header = Some(entry);
                break;
            }
            if !matches!(
                kind,
                "model_change" | "thinking_level_change" | "service_tier_change"
            ) {
                non_bootstrap = true;
            }
            if kind == "compaction" {
                compaction_count += 1;
            }
            if kind == "message" {
                message_count += 1;
                if entry_message_is_user(&entry) {
                    first_user_line = Some(reader.scratch.clone());
                }
            } else if window_done
                && (matches!(
                    kind,
                    "session_info"
                        | "session_state"
                        | "agent_status"
                        | "git_state"
                        | "child_usage_attributed"
                ) || matches!(
                    (kind, entry_custom_type(&entry)),
                    (
                        "custom",
                        Some(
                            "provider_quota_park"
                                | "provider_quota_resume"
                                | crate::todos::TODO_STATE_CUSTOM_TYPE
                                | crate::ledger::LEDGER_STATE_CUSTOM_TYPE
                        )
                    )
                ))
            {
                metadata_entries.push(
                    String::from_utf8(reader.scratch.clone())
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
                );
            }
            if kind == "child_usage_attributed" {
                // Capture the aggregate wherever the row sits (retained or
                // discarded region): an attribution targeting an older-path
                // assistant is dropped from the retained metadata (its target
                // never loads), and only this capture keeps the older stats
                // from losing the attributed spend. The walk runs
                // newest-first, so the FIRST aggregate seen per target is the
                // last in file order — the cumulative aggregate the TS fold
                // ends with. A malformed aggregate (null, a scalar) must not
                // replace a valid row usage with zeros, so only an object
                // aggregate is captured (the typed variant always carries
                // one; a degraded `Unknown` row keeps the raw check).
                let (target, aggregate) = match &entry {
                    FileEntry::ChildUsageAttributed { payload, .. } => (
                        Some(payload.target_id.as_str()),
                        Some(OlderPathUsage::from_usage_struct(&payload.aggregate_usage)),
                    ),
                    FileEntry::Unknown { rest } => {
                        let target = rest.get("targetId").and_then(serde_json::Value::as_str);
                        let aggregate = rest
                            .get("aggregateUsage")
                            .filter(|aggregate| aggregate.is_object())
                            .map(OlderPathUsage::from_usage);
                        (target, aggregate)
                    }
                    _ => (None, None),
                };
                if let (Some(target), Some(aggregate)) = (target, aggregate) {
                    older_aggregates
                        .entry(target.to_owned())
                        .or_insert(aggregate);
                }
            }
            let Some(id) = entry.id() else {
                return Ok(None);
            };
            if !seen.insert(id.to_owned()) {
                return Ok(None);
            }
            if leaf_id.is_none() {
                leaf_id = Some(id.to_owned());
                expected.clone_from(&leaf_id);
            }
            let on_path = expected.as_deref() == Some(id);
            if on_path {
                if window_done && kind == "message" {
                    fold_older_message(&entry, id, &mut older_path_stats, &mut older_usage);
                }
                expected = entry.parent_id().map(str::to_owned);
                if model.is_none() {
                    if let Some(candidate) = entry_assistant_model(&entry) {
                        model = Some(candidate);
                    }
                }
            }
            // The retained typed row is already parsed; the sparse setting /
            // todo / ledger / warning records on the active path fold
            // from it directly (each extractor is variant-checked and guarded
            // by its own `is_none`, so a non-matching row is a no-op).
            if on_path {
                if todo.is_none() {
                    todo = crate::todos::persisted_todo_state(&entry);
                }
                if ledger.is_none() {
                    ledger = crate::ledger::persisted_ledger_state(&entry);
                }
                match &entry {
                    FileEntry::ThinkingLevelChange { payload, .. } if thinking.is_none() => {
                        thinking = Some(payload.thinking_level.clone());
                    }
                    FileEntry::ServiceTierChange { payload, .. } if tier.is_none() => {
                        tier = Some(payload.service_tier);
                    }
                    FileEntry::ModelChange { payload, .. } => {
                        if model.is_none() {
                            model = Some((payload.provider.clone(), payload.model_id.clone()));
                        }
                    }
                    FileEntry::Compaction { payload, .. } if first_kept.is_none() => {
                        first_kept = Some(payload.first_kept_entry_id.clone());
                    }
                    _ => {}
                }
                if first_kept.as_deref() == Some(id) {
                    found_boundary = true;
                }
            }
            if !window_done {
                retained_start = reader.line_start;
                retained.push(entry);
                window_done = found_boundary;
            }
        }
        let Some(FileEntry::Header {
            header: SessionHeader {
                version: Some(3), ..
            },
        }) = &header
        else {
            return Ok(None);
        };
        if expected.is_some() {
            return Ok(None);
        }
        retained.push(header.expect("header checked"));
        retained.reverse();
        metadata_entries.reverse();
        let retained_ids: HashSet<&str> = retained.iter().filter_map(FileEntry::id).collect();
        let mut latest = std::collections::HashMap::new();
        let mut keep = HashSet::new();
        for (index, row) in metadata_entries.iter().enumerate() {
            let value: serde_json::Value = serde_json::from_str(row)?;
            let kind = value["type"].as_str().unwrap_or("");
            match kind {
                "session_info" | "session_state" | "git_state" => {
                    latest.insert(kind.to_owned(), index);
                }
                "child_usage_attributed"
                    if value["targetId"]
                        .as_str()
                        .is_some_and(|id| retained_ids.contains(id)) =>
                {
                    latest.insert(format!("attribution:{}", value["targetId"]), index);
                }
                // The quota-park chain is scanned newest-first with resume
                // entries ending episodes, so every park/resume row must
                // survive the keep filter (not just the newest of a kind).
                "custom"
                    if matches!(
                        value["customType"].as_str(),
                        Some("provider_quota_park" | "provider_quota_resume")
                    ) =>
                {
                    keep.insert(index);
                }
                // Only the newest todo row matters: keep one, not the whole
                // mutation history, so compaction cannot bloat the metadata.
                "custom"
                    if value["customType"].as_str()
                        == Some(crate::todos::TODO_STATE_CUSTOM_TYPE) =>
                {
                    latest.insert("custom:todo".to_owned(), index);
                }
                _ => {}
            }
        }
        keep.extend(latest.into_values());
        metadata_entries = metadata_entries
            .into_iter()
            .enumerate()
            .filter_map(|(index, row)| keep.contains(&index).then_some(row))
            .collect();
        // Fold the older path before summing, oldest-first (the cost sum's
        // float order matches the pre-fold walk): an attributed assistant
        // reports its cumulative aggregate — the same fold the retained
        // window applies at load — so the windowed stats carry the child
        // spend attributed to pre-window assistants instead of losing it
        // (`get_session_stats` sums these rows with the in-window walk).
        for (id, usage) in older_usage.iter().rev() {
            let folded = older_aggregates.get(id).unwrap_or(usage);
            older_path_stats.input += folded.input;
            older_path_stats.output += folded.output;
            older_path_stats.cache_read += folded.cache_read;
            older_path_stats.cache_write += folded.cache_write;
            older_path_stats.cost += folded.cost;
        }
        let first_user_message = first_user_line
            .and_then(|line| serde_json::from_slice::<serde_json::Value>(&line).ok())
            .and_then(|row| row.get("message").cloned());
        let thinking_present = thinking.is_some();
        let tier_present = tier.is_some();
        let Some(leaf_id) = leaf_id else {
            return Ok(None);
        };
        let snapshot = Snapshot {
            version: window_cache::SNAPSHOT_VERSION,
            generation: generation.clone(),
            header: serde_json::to_string(&retained[0])?,
            start: retained_start,
            leaf: leaf_id.clone(),
            thinking: thinking.clone().unwrap_or_else(|| "off".to_owned()),
            thinking_present,
            tier: tier.flatten(),
            tier_present,
            model: model.clone(),
            metadata: metadata_entries.clone(),
            message_count,
            compaction_count,
            stats: older_path_stats.clone(),
            first_user: first_user_message.clone(),
            todo,
            ledger,
            non_bootstrap,
        };
        if !generation.valid(&reader.file, path)? {
            return Ok(None);
        }
        // A disposable sidecar failure must never prevent opening the source.
        let _ = window_cache::save(path, &snapshot);
        apply_attributions(&mut retained, &metadata_entries);
        super::super::apply_child_usage_attributions(&mut retained);
        tracing::debug!(
            event = "session_window",
            path = %path.display(),
            entries = retained.len(),
            cache_hit = false,
        );
        Ok(Some(Self {
            path: path.to_owned(),
            entries: retained,
            metadata_entries,
            message_count,
            first_user_message,
            leaf_id,
            settings: SessionContext {
                messages: Vec::new(),
                rows: Vec::new(),
                folded: Vec::new(),
                thinking_level: thinking.unwrap_or_else(|| "off".to_owned()),
                service_tier: tier.flatten(),
                model,
            },
            full: false,
            snapshot,
            reads: reader.reads,
            detached: false,
        }))
    }

    fn from_snapshot(
        path: &Path,
        file: &mut std::fs::File,
        snapshot: Snapshot,
        mut reads: WindowReadStats,
    ) -> io::Result<Option<Self>> {
        file.seek(SeekFrom::Start(0))?;
        // Read the canonical header line through a buffered reader (one
        // `read_until` over an 8KiB buffer) instead of a byte-at-a-time
        // `read` loop. The clone shares the open file description, so the
        // original `file` is seeked to the retained suffix afterwards.
        let mut header = Vec::new();
        {
            let mut header_reader = std::io::BufReader::new(file.try_clone()?);
            header_reader.read_until(b'\n', &mut header)?;
        }
        reads.jsonl_bytes += header.len() as u64;
        reads.jsonl_ranges.push((0, header.len() as u64));
        let Ok(canonical) = serde_json::from_slice::<FileEntry>(&header) else {
            return Ok(None);
        };
        let file_len = file.metadata()?.len();
        if serde_json::to_string(&canonical)? != snapshot.header
            || snapshot.start < header.len() as u64
            || snapshot.start > file_len
        {
            return Ok(None);
        }
        // Bound the warm read: a retained suffix larger than the cap would
        // make this open allocate O(session size) in one `read_to_string`,
        // defeating the window contract. Fall back to the reverse-scan `open`
        // path, which streams the file in bounded chunks.
        if file_len - snapshot.start > MAX_WINDOW_BYTES {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(snapshot.start))?;
        let mut suffix = String::new();
        file.read_to_string(&mut suffix)?;
        reads.jsonl_bytes += suffix.len() as u64;
        reads
            .jsonl_ranges
            .push((snapshot.start, suffix.len() as u64));
        let mut entries = vec![canonical];
        for line in suffix.lines().filter(|line| !line.is_empty()) {
            let Ok(entry) = serde_json::from_str::<FileEntry>(line) else {
                return Ok(None);
            };
            entries.push(entry);
        }
        if entries.last().and_then(FileEntry::id) != Some(snapshot.leaf.as_str())
            || !snapshot.generation.valid(file, path)?
        {
            return Ok(None);
        }
        // A cached snapshot can never describe a pre-ref session, but the
        // window contract is the same either way: rows without a `seq` go to
        // the full reader, which refuses them explicitly.
        if entries
            .iter()
            .any(|entry| !matches!(entry, FileEntry::Header { .. }) && entry.seq().is_none())
        {
            return Ok(None);
        }
        apply_attributions(&mut entries, &snapshot.metadata);
        super::super::apply_child_usage_attributions(&mut entries);
        reads.cache_hit = true;
        Ok(Some(Self {
            path: path.to_owned(),
            entries,
            metadata_entries: snapshot.metadata.clone(),
            message_count: snapshot.message_count,
            first_user_message: snapshot.first_user.clone(),
            leaf_id: snapshot.leaf.clone(),
            settings: SessionContext {
                messages: Vec::new(),
                rows: Vec::new(),
                folded: Vec::new(),
                thinking_level: snapshot.thinking.clone(),
                service_tier: snapshot.tier,
                model: snapshot.model.clone(),
            },
            full: false,
            snapshot,
            reads,
            detached: false,
        }))
    }
}
