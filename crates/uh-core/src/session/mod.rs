//! Session entry parsing, migration, context reconstruction, and tree.
pub mod discovery;
pub mod manager;
pub mod manager_ext;
pub mod window;
mod window_cache;

use std::collections::HashMap;

use uh_types::session::{
    AgentMessage, CompactionSummaryMessage, CustomMessage, CustomMessageEntry, FileEntry,
};
use uh_types::JsonMap;

/// Current on-disk session format version.
pub const CURRENT_SESSION_VERSION: u32 = 3;

/// Entry types that can represent user intent (vs. daemon bookkeeping).
pub const CONTENT_ENTRY_TYPES: [&str; 9] = [
    "message",
    "custom_message",
    "custom",
    "model_change",
    "thinking_level_change",
    "service_tier_change",
    "session_info",
    "label",
    "compaction",
];

/// ISO-8601 timestamp -> unix milliseconds (best effort, UTC assumed).
#[must_use]
pub fn timestamp_to_millis(timestamp: &str) -> u64 {
    // Accept common forms: with/without fractional seconds and Z/offset.
    timeparse(timestamp).unwrap_or(0)
}

fn timeparse(timestamp: &str) -> Option<u64> {
    // Minimal ISO-8601 parser for the formats the product writes:
    // YYYY-MM-DDTHH:MM:SS(.fff)?(Z|+HH:MM|+HHMM)?
    let bytes = timestamp.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[from..to]).ok()?.parse().ok()
    };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // days from civil epoch
    let days = civil_days(year, month, day)?;
    let mut millis = ((days * 86_400) + hour * 3_600 + minute * 60 + second) * 1_000;
    let mut rest = &timestamp[19..];
    if rest.starts_with('.') {
        let fraction_end = rest[1..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(rest.len(), |idx| idx + 1);
        let fraction = &rest[1..fraction_end];
        let millis_part: u64 = fraction
            .chars()
            .take(3)
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        millis += millis_part as i64;
        rest = &rest[fraction_end..];
    }
    if let Some(offset) = rest.strip_prefix('+') {
        let (h, m) = parse_offset(offset)?;
        millis -= h * 3_600_000 + m * 60_000;
    } else if let Some(offset) = rest.strip_prefix('-') {
        let (h, m) = parse_offset(offset)?;
        millis += h * 3_600_000 + m * 60_000;
    }
    Some(millis.max(0) as u64)
}

fn parse_offset(offset: &str) -> Option<(i64, i64)> {
    let offset = offset.trim_end_matches('Z').trim_end_matches('Z');
    let offset = offset.trim();
    if offset.is_empty() {
        return Some((0, 0));
    }
    let (h, m) = offset.split_once(':').unwrap_or((offset, "0"));
    Some((h.parse().ok()?, m.parse().ok()?))
}

fn civil_days(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Parse a session file body into entries; malformed lines are skipped.
#[must_use]
pub fn parse_session_entries(content: &str) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    for line in content.trim().lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<FileEntry>(line) {
            entries.push(entry);
        }
    }
    apply_child_usage_attributions(&mut entries);
    entries
}

/// Fold `child_usage_attributed` aggregates into their target assistant
/// messages so replayed sessions see the same usage the live turn did.
fn apply_child_usage_attributions(entries: &mut [FileEntry]) {
    let mut assistant_index: HashMap<String, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let FileEntry::Message {
            message: AgentMessage::Assistant(_assistant),
            ..
        } = entry
        {
            if let Some(id) = entry.id().map(str::to_string) {
                assistant_index.insert(id, index);
            }
        }
    }
    let mut updates: Vec<(usize, uh_types::ai::Usage)> = Vec::new();
    for entry in entries.iter() {
        if let FileEntry::ChildUsageAttributed { payload, .. } = entry {
            if let Some(&target_index) =
                Some(payload.target_id.as_str()).and_then(|id| assistant_index.get(id))
            {
                updates.push((target_index, payload.aggregate_usage));
            }
        }
    }
    for (index, usage) in updates {
        if let FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        } = &mut entries[index]
        {
            assistant.usage = usage;
        }
    }
}

/// `customType` of the entry-ordinal watermark row (see
/// [`seq_watermark_through`] and `SessionManager::next_base`).
///
/// Design from billion-context (MIT, github.com/ranxianglei/billion-context
/// @935d3ae), extended: the ref is a persisted ordinal, so the ordinal the
/// writer already spent has to survive a crash repair that drops the rows
/// carrying it — otherwise a resumed session re-issues a ref the file (or a
/// summary quoting it) already used.
pub const SEQ_WATERMARK: &str = "seq_watermark";

/// The ordinal high-water mark a [`SEQ_WATERMARK`] row claims: every entry
/// ordinal up to and including it was handed out by a writer, whether or not
/// the row that carried that ordinal still parses after crash repair.
#[must_use]
pub fn seq_watermark_through(entry: &FileEntry) -> Option<u64> {
    let FileEntry::Custom { payload, .. } = entry else {
        return None;
    };
    if payload.custom_type != SEQ_WATERMARK {
        return None;
    }
    payload.data.as_ref()?.get("through")?.as_u64()
}

/// v3 renamed the `hookMessage` role to `custom`.
fn migrate_v2_to_v3(entries: &mut [FileEntry]) {
    for entry in entries.iter_mut() {
        if let FileEntry::Header { header } = entry {
            header.version = Some(3);
        }
        // hookMessage -> custom: AgentMessage deserializes unknown roles into
        // Unknown variant, where the rewrite happens through raw JSON. The
        // Unknown arm is intentionally empty here; the payload-level rewrite
        // happens in migrate hooks upstream. See v2->v3 in the TS port:
    }
}

/// Refuse a session whose rows predate the entry-ref format.
///
/// Design from billion-context (MIT, github.com/ranxianglei/billion-context
/// @935d3ae): the ref is persisted with the row, so coverage and annotation
/// survive every rebuild. This build keeps no compatibility with the
/// pre-ref format.
///
/// Every non-header row carries a persisted `seq` (the `mNNNNN` ref a
/// compression block covers and the rebuild annotates). There is no
/// migration: a session written before the ref format, or one hand-edited
/// into missing one, is refused with the offending entry id so the operator
/// can delete it and start again — never silently loaded with invented refs.
///
/// # Errors
///
/// Returns the human-readable refusal naming the first entry without a `seq`.
pub fn validate_entry_refs(entries: &[FileEntry]) -> Result<(), String> {
    for entry in entries {
        if matches!(entry, FileEntry::Header { .. }) {
            continue;
        }
        if entry.seq().is_none() {
            let id = entry.id().unwrap_or("<no id>");
            return Err(format!(
                "session entry {id} has no seq: this session was written before the \
                 mNNNNN entry-ref format and this build does not load older sessions \
                 (delete the session file and start a new session)"
            ));
        }
    }
    Ok(())
}

/// Migrate entries to the current version; true when a rewrite happened.
pub fn migrate_to_current_version(entries: &mut [FileEntry]) -> bool {
    let version = entries
        .iter()
        .find_map(|entry| match entry {
            FileEntry::Header { header } => Some(header.version.unwrap_or(1)),
            _ => None,
        })
        .unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return false;
    }
    // There is no v1 migration on purpose. A v1 file carries no entry `seq`,
    // and minting ids for it would invalidate every block coverage and every
    // ref a summary quotes; `validate_entry_refs` has already refused such a
    // file before any caller gets here (see its documentation).
    if version < 3 {
        migrate_v2_to_v3(entries);
    }
    true
}

/// Reconstructed conversation state at a leaf.
#[derive(Debug, Clone)]
pub struct SessionContext {
    /// The model-visible messages, in served order.
    pub messages: Vec<AgentMessage>,
    /// The identity of every message above: `rows[i]` names the served row
    /// `messages[i]` came from. The two vectors are produced by ONE walk and
    /// always have the same length and the same order, so a ref can never
    /// drift by one row against the message it names.
    ///
    /// This is the single addressable space of the session: the `<acp>` tags,
    /// the tool-result pointers and the `compress` index space all consume it
    /// (see [`ContextRow`]). Nothing renumbers per request: `reference` is the
    /// row's persisted `seq`, so the same session state renders the same refs
    /// before and after a restart.
    pub rows: Vec<ContextRow>,
    /// The rows an ACTIVE block hides from the served view, in branch order.
    ///
    /// They are not served (so they are not in [`Self::rows`] and cannot drift
    /// its pairing), but they keep their persisted ref and they stay
    /// addressable: `compress` resolves its ranges against the served rows
    /// **plus** these, which is what lets a resubmitted range be the documented
    /// success no-op (`Nothing failed and nothing needed redoing`) and a range
    /// straddling a block be refused by block name instead of reported as an
    /// unknown ref.
    pub folded: Vec<FoldedRow>,
    pub thinking_level: String,
    pub service_tier: Option<uh_types::ai::ServiceTier>,
    pub model: Option<(String, String)>,
}

/// One row hidden from the served view by an active compression block.
#[derive(Debug, Clone)]
pub struct FoldedRow {
    /// The row's persisted ref, `mNNNNN` (same shape as [`ContextRow`]).
    pub reference: Option<String>,
    /// Entry id of the row (what a block's `coverage` names).
    pub entry_id: String,
    /// The block whose coverage hides this row.
    pub block_id: String,
    /// The message the row would serve if it were visible.
    pub message: AgentMessage,
    /// Where the row sits in the branch walk (the same ordinal a served
    /// [`ContextRow`] carries), so a caller can merge the two lists back into
    /// branch order without walking the session again.
    pub position: usize,
}
/// One served row of the model context: its stable ref, the entry id it came
/// from, and where its message sits in [`SessionContext::messages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRow {
    /// The persisted `seq` as `mNNNNN`, or `None` for a row that is not a
    /// session entry: the compaction boundary summary and the inline
    /// `<context-fold>` line are renderings, and folding them again would
    /// mean folding a summary into itself.
    pub reference: Option<String>,
    /// Entry id of the row (the block row's own id for a fold line).
    pub entry_id: String,
    /// Index of this row's message in [`SessionContext::messages`].
    pub message_index: usize,
    /// Ordinal of this row in the branch walk (root-first). A row hidden by an
    /// active block keeps its ordinal in [`FoldedRow::position`], so the two
    /// lists interleave back into journal order.
    pub position: usize,
}

impl SessionContext {
    /// The `(ref, message)` couples of the served context, in model order:
    /// exactly what the boundary pass annotates.
    pub fn refs_and_messages(
        &self,
    ) -> impl Iterator<Item = (Option<&str>, &AgentMessage)> + '_ {
        self.rows.iter().map(|row| {
            (
                row.reference.as_deref(),
                &self.messages[row.message_index],
            )
        })
    }
}

/// The masking state of one served branch: which rows an active block hides,
/// and the one inline line each active block serves at its own position.
struct BlockMasks {
    /// Covered entry id -> the block that covers it.
    covered: HashMap<String, String>,
    folds: HashMap<String, String>,
}

impl BlockMasks {
    /// No masking: no block journal, or a journal this build refuses to fold.
    fn none() -> Self {
        Self {
            covered: HashMap::new(),
            folds: HashMap::new(),
        }
    }

    /// Fold the journal of `entries` onto the branch at `path`.
    ///
    /// A block masks only when it is active (neither `expanded` nor
    /// `retired`), its own row is on the branch (that is where its fold line
    /// is served) and its whole coverage is on the branch (masking a hole
    /// would hide rows the model still needs).
    ///
    /// A journal with a duplicated block id is not foldable at all: the fold
    /// would have to pick one of the two rows for every transition. The
    /// rebuild then serves the **unmasked** context (every original visible, a
    /// louder but never lossy rendering) and logs the refusal, because a
    /// served context is by contract infallible.
    fn for_branch(entries: &[FileEntry], branch: &[&FileEntry]) -> Self {
        let journal = match crate::context::BlockJournal::scan(entries) {
            Ok(journal) => journal,
            Err(error) => {
                tracing::error!(
                    event = "session_block_journal_invalid",
                    block_id = %error.block_id,
                    "{error}: serving the context unmasked"
                );
                return Self::none();
            }
        };
        if journal.is_empty() {
            return Self::none();
        }
        let ids: std::collections::HashSet<&str> = crate::context::branch_ids(branch);
        let ordinals: HashMap<&str, u64> = branch
            .iter()
            .filter_map(|entry| Some((entry.id()?, entry.seq()?)))
            .collect();
        let mut masks = Self::none();
        for block in journal.active_on(&ids) {
            // The coverage refs, ascending, as the header must name them.
            let mut coverage: Vec<u64> = block
                .block
                .coverage
                .iter()
                .filter_map(|id| ordinals.get(id.as_str()).copied())
                .collect();
            coverage.sort_unstable();
            let coverage_refs: Vec<String> = coverage
                .into_iter()
                .map(uh_types::session::entry_ref)
                .collect();
            let header = crate::context::fold_header(&block.block.block_id, &coverage_refs);
            masks.folds.insert(
                block.entry_id.clone(),
                format!("{header}\n\n{}", block.block.summary),
            );
            for id in &block.block.coverage {
                masks.covered.insert(id.clone(), block.block.block_id.clone());
            }
        }
        masks
    }
}

/// Walk the parent chain from the leaf, reconstructing the model context
/// (summary-first when a compaction is on the path).
#[must_use]
pub fn build_session_context(entries: &[FileEntry], leaf_id: Option<&str>) -> SessionContext {
    let by_id: HashMap<String, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.id().map(|id| (id.to_string(), index)))
        .collect();

    let leaf_index: Option<usize> = match leaf_id {
        Some("") | None => entries.len().checked_sub(1),
        Some(id) => by_id.get(id).copied(),
    };
    let Some(leaf_index) = leaf_index else {
        return empty_context();
    };

    // Path from root to leaf. A corrupt file can hold a parent cycle;
    // the walk must terminate anyway.
    let mut path: Vec<usize> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut current = Some(leaf_index);
    while let Some(index) = current {
        if !visited.insert(index) {
            break;
        }
        path.push(index);
        current = entries[index]
            .parent_id()
            .and_then(|parent_id| by_id.get(parent_id).copied());
    }
    path.reverse();

    let mut thinking_level = "off".to_string();
    let mut service_tier = None;
    let mut model: Option<(String, String)> = None;
    let mut compaction: Option<usize> = None;
    for &index in &path {
        match &entries[index] {
            FileEntry::ThinkingLevelChange { payload, .. } => {
                thinking_level.clone_from(&payload.thinking_level);
            }
            FileEntry::ServiceTierChange { payload, .. } => {
                service_tier = payload.service_tier;
            }
            FileEntry::ModelChange { payload, .. } => {
                model = Some((payload.provider.clone(), payload.model_id.clone()));
            }
            FileEntry::Message {
                message: AgentMessage::Assistant(assistant),
                ..
            } => {
                model = Some((assistant.provider.clone(), assistant.model.clone()));
            }
            FileEntry::Compaction { .. } => compaction = Some(index),
            _ => {}
        }
    }

    let branch: Vec<&FileEntry> = path.iter().map(|&index| &entries[index]).collect();
    let masks = BlockMasks::for_branch(entries, &branch);
    let mut messages: Vec<AgentMessage> = Vec::new();
    let mut rows: Vec<ContextRow> = Vec::new();
    let mut folded: Vec<FoldedRow> = Vec::new();
    let mut walk = 0usize;

    if let Some(compaction_index) = compaction {
        let payload = match &entries[compaction_index] {
            FileEntry::Compaction { payload, .. } => payload.clone(),
            _ => unreachable!("compaction index checked above"),
        };
        let first_kept_id = payload.first_kept_entry_id.clone();
        let mut retained_messages: Vec<AgentMessage> = Vec::new();
        let mut retained_rows: Vec<ContextRow> = Vec::new();
        let mut found_first_kept = false;
        for &index in &path[..path.partition_point(|&i| i < compaction_index)] {
            if Some(entries[index].id().unwrap_or_default().to_string())
                == Some(first_kept_id.clone())
            {
                found_first_kept = true;
            }
            if found_first_kept {
                push_context_row(
                    &entries[index],
                    &masks,
                    &mut retained_messages,
                    &mut retained_rows,
                    &mut folded,
                    &mut walk,
                );
            }
        }
        // The boundary summary is a rendering of the compaction row: it
        // carries no ref, so it can never be folded into itself.
        messages.push(AgentMessage::CompactionSummary(CompactionSummaryMessage {
            summary: payload.summary,
            tokens_before: payload.tokens_before,
            retained_message_count: Some(retained_messages.len() as u64),
            custom_instructions: payload.custom_instructions,
            harness_digest: None,
            harness_state_fingerprint: None,
            timestamp: timestamp_to_millis(entries[compaction_index].timestamp()),
        }));
        rows.push(ContextRow {
            reference: None,
            entry_id: entries[compaction_index]
                .id()
                .unwrap_or_default()
                .to_string(),
            message_index: messages.len() - 1,
            position: walk,
        });
        walk += 1;
        let retained_offset = messages.len();
        messages.extend(retained_messages);
        rows.extend(retained_rows.into_iter().map(|mut row| {
            row.message_index += retained_offset;
            row
        }));
        for &index in &path[path.partition_point(|&i| i <= compaction_index)..] {
            push_context_row(
                &entries[index],
                &masks,
                &mut messages,
                &mut rows,
                &mut folded,
                &mut walk,
            );
        }
    } else {
        for &index in &path {
            push_context_row(
                &entries[index],
                &masks,
                &mut messages,
                &mut rows,
                &mut folded,
                &mut walk,
            );
        }
    }

    debug_assert_eq!(rows.len(), messages.len());
    debug_assert!(rows
        .iter()
        .enumerate()
        .all(|(index, row)| row.message_index == index));
    SessionContext {
        messages,
        rows,
        folded,
        thinking_level,
        service_tier,
        model,
    }
}

/// Serve one branch row into the context: masked rows are dropped, an active
/// block's own row becomes the single inline fold line, and every other row
/// appends its message plus the row's identity.
fn push_context_row(
    entry: &FileEntry,
    masks: &BlockMasks,
    messages: &mut Vec<AgentMessage>,
    rows: &mut Vec<ContextRow>,
    folded: &mut Vec<FoldedRow>,
    walk: &mut usize,
) {
    let position = *walk;
    *walk += 1;
    let entry_id = entry.id().unwrap_or_default();
    if let Some(fold) = masks.folds.get(entry_id) {
        messages.push(AgentMessage::Custom(CustomMessage {
            custom_type: crate::context::CONTEXT_FOLD.to_string(),
            content: uh_types::ai::UserContent::Text(fold.clone()),
            display: false,
            details: None,
            timestamp: timestamp_to_millis(entry.timestamp()),
            rest: JsonMap::new(),
        }));
        rows.push(ContextRow {
            reference: None,
            entry_id: entry_id.to_string(),
            message_index: messages.len() - 1,
            position,
        });
        return;
    }
    if let Some(block_id) = masks.covered.get(entry_id) {
        // Hidden, not gone: the row stays addressable so a `compress` range
        // that names it is answered by block name (`AlreadyFolded`) or as the
        // documented success no-op, never as an unknown ref.
        if let Some(message) = served_message(entry) {
            folded.push(FoldedRow {
                reference: entry.ref_id(),
                entry_id: entry_id.to_string(),
                block_id: block_id.clone(),
                message,
                position,
            });
        }
        return;
    }
    let Some(message) = served_message(entry) else {
        return;
    };
    messages.push(message);
    rows.push(ContextRow {
        reference: entry.ref_id(),
        entry_id: entry_id.to_string(),
        message_index: messages.len() - 1,
        position,
    });
}

pub(crate) fn create_custom_message(
    payload: &CustomMessageEntry,
    entry: &FileEntry,
) -> CustomMessage {
    CustomMessage {
        custom_type: payload.custom_type.clone(),
        content: payload.content.clone(),
        display: payload.display,
        details: payload.details.clone(),
        timestamp: timestamp_to_millis(entry.timestamp()),
        rest: JsonMap::new(),
    }
}

/// The session message one row serves, or `None` for a row that is not a
/// message (a settings change, a block row, ...).
fn served_message(entry: &FileEntry) -> Option<AgentMessage> {
    match entry {
        FileEntry::Message { message, .. } => Some(message.clone()),
        FileEntry::CustomMessage { payload, .. } => {
            Some(AgentMessage::Custom(create_custom_message(payload, entry)))
        }
        _ => None,
    }
}

fn empty_context() -> SessionContext {
    SessionContext {
        messages: Vec::new(),
        rows: Vec::new(),
        folded: Vec::new(),
        thinking_level: "off".to_string(),
        service_tier: None,
        model: None,
    }
}

#[cfg(test)]
mod context_tests {
    use super::build_session_context;
    use super::parse_session_entries;
    use uh_types::session::AgentMessage;

    fn assistant_json(id: &str, parent: &str, model: &str, usage_in: u64) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": if parent == "null" { serde_json::Value::Null } else { serde_json::json!(parent) },
            "timestamp": "2024-01-01T00:00:00.000Z",
            "message": {
                "role": "assistant",
                "content": [],
                "api": "openai-completions",
                "provider": "openai",
                "model": model,
                "usage": {
                    "input": usage_in,
                    "output": 1,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": usage_in,
                    "cost": { "input": usage_in, "output": 1, "cacheRead": 0, "cacheWrite": 0, "total": usage_in }
                },
                "stopReason": "stop",
                "timestamp": 0
            }
        })
        .to_string()
    }

    #[test]
    fn context_walks_parent_chain() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"hi"}}],"timestamp":0}}}}
{assistant_json}
{{"type":"thinking_level_change","id":"t1","parentId":"a1","timestamp":"2024-01-01T00:00:03.000Z","thinkingLevel":"high"}}
{{"type":"model_change","id":"m1","parentId":"t1","timestamp":"2024-01-01T00:00:04.000Z","provider":"openai","modelId":"gpt-x"}}
"#,
            assistant_json = assistant_json("a1", "u1", "claude-x", 10),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        assert_eq!(session_context.thinking_level, "high");
        assert_eq!(
            session_context.model,
            Some(("openai".to_string(), "gpt-x".to_string()))
        );
        assert_eq!(session_context.messages.len(), 2);
        assert!(matches!(session_context.messages[0], AgentMessage::User(_)));
        assert!(matches!(
            session_context.messages[1],
            AgentMessage::Assistant(_)
        ));
    }

    #[test]
    fn compaction_rebuilds_summary_first() {
        let content = String::from(
            r#"
{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}
{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{"role":"user","content":"old","timestamp":0}}
{"type":"message","id":"u2","parentId":"u1","timestamp":"2024-01-01T00:00:02.000Z","message":{"role":"user","content":"kept","timestamp":0}}
{"type":"compaction","id":"c1","parentId":"u2","timestamp":"2024-01-01T00:00:03.000Z","summary":"the story so far","firstKeptEntryId":"u2","tokensBefore":1234}
{"type":"message","id":"u3","parentId":"c1","timestamp":"2024-01-01T00:00:04.000Z","message":{"role":"user","content":"after","timestamp":0}}
"#,
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // Summary message, then kept message, then post-compaction message.
        assert_eq!(session_context.messages.len(), 3);
        match &session_context.messages[0] {
            AgentMessage::CompactionSummary(summary) => {
                assert_eq!(summary.summary, "the story so far");
                assert_eq!(summary.tokens_before, 1234);
                assert_eq!(summary.retained_message_count, Some(1));
            }
            _ => panic!("expected compaction summary first"),
        }
        match &session_context.messages[2] {
            AgentMessage::User(user) => {
                assert_eq!(user.content.text(), "after");
            }
            _ => panic!("expected final user message"),
        }
        // The retained pre-compaction message follows the summary.
        match &session_context.messages[1] {
            AgentMessage::User(user) => assert_eq!(user.content.text(), "kept"),
            _ => panic!("expected retained user message"),
        }
    }

    #[test]
    fn child_usage_attribution_folds_into_assistant() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{assistant}
{{"type":"child_usage_attributed","id":"c1","parentId":"a1","timestamp":"2024-01-01T00:00:02.000Z","targetId":"a1","origin":"spawn_task","childUsage":{{"input":50,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":55,"cost":{{"input":50,"output":5,"cacheRead":0,"cacheWrite":0,"total":55}}}},"aggregateUsage":{{"input":100,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":110,"cost":{{"input":100,"output":10,"cacheRead":0,"cacheWrite":0,"total":110}}}}}}
"#,
            assistant = assistant_json("a1", "null", "m", 10),
        );
        let entries = parse_session_entries(&content);
        // The folded usage replaces the stored one on replay.
        if let Some(uh_types::session::FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        }) = entries.iter().find(|entry| entry.id() == Some("a1"))
        {
            assert_eq!(assistant.usage.input, 100);
        } else {
            panic!("assistant entry missing");
        }
    }
}

#[cfg(test)]
mod rebuild_tests {
    //! The C3/C6 battery: one rebuild, masking, stable refs.
    //!
    //! Failure list these cases come from (written before the implementation):
    //!
    //! (1) covered rows are still served (masking not applied) — context grows
    //!     instead of shrinking;
    //! (2) the fold line is served once per covered row, or at the wrong
    //!     position, instead of once at the block's own row;
    //! (3) an inactive block (expanded / retired) still masks;
    //! (4) a block whose own row is off the branch (a rewind past it) masks
    //!     anyway — the summary would vanish with no position to sit at;
    //! (5) a partly-covered block masks the surviving rows and hides the hole;
    //! (6) a sparse coverage claims a contiguous `mNNNNN–mNNNNN` span it
    //!     cannot back;
    //! (7) the summary / fold line gets a ref, so the model can fold its own
    //!     summary;
    //! (8) two restarts (two parses of the same file) renumber a ref;
    //! (9) the same session state renders different bytes on a second build;
    //! (10) a duplicated block id is silently resolved to one of the two rows.
    use super::{build_session_context, parse_session_entries, SessionContext};
    use serde_json::Value;
    use uh_types::session::AgentMessage;

    const HEADER: &str =
        r#"{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}"#;

    fn file(rows: &[Value]) -> Vec<uh_types::session::FileEntry> {
        let mut body = String::from(HEADER);
        for row in rows {
            body.push('\n');
            body.push_str(&row.to_string());
        }
        parse_session_entries(&body)
    }

    fn row(id: &str, parent: Option<&str>, seq: u64, rest: &Value) -> Value {
        let mut value = serde_json::json!({
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:00.000Z",
            "seq": seq,
        });
        let object = value.as_object_mut().expect("object");
        for (key, value) in rest.as_object().expect("object") {
            object.insert(key.clone(), value.clone());
        }
        value
    }

    fn user(id: &str, parent: Option<&str>, seq: u64, text: &str) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "message",
                "message": {"role": "user", "content": text, "timestamp": 0},
            }),
        )
    }

    fn assistant(id: &str, parent: Option<&str>, seq: u64, text: &str) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": text}],
                    "api": "openai-completions",
                    "provider": "openai",
                    "model": "m",
                    "usage": {
                        "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                        "totalTokens": 2,
                        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
                    },
                    "stopReason": "stop",
                    "timestamp": 0
                },
            }),
        )
    }

    fn block(
        id: &str,
        parent: Option<&str>,
        seq: u64,
        block_id: &str,
        coverage: &[&str],
        summary: &str,
    ) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "custom",
                "customType": "compression_block",
                "data": {
                    "blockId": block_id,
                    "runId": "r1",
                    "tier": 0,
                    "topic": "setup",
                    "summary": summary,
                    "coverage": coverage,
                    "compressedTokens": 6000,
                    "createdAt": "2026-01-01T00:00:00.000Z",
                },
            }),
        )
    }

    fn state(id: &str, parent: Option<&str>, seq: u64, block_id: &str, expanded: bool) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "custom",
                "customType": "compression_block_state",
                "data": {"blockId": block_id, "expanded": expanded},
            }),
        )
    }

    /// The text of every served message, in order.
    fn served(context: &SessionContext) -> Vec<String> {
        context
            .messages
            .iter()
            .map(|message| serde_json::to_string(message).expect("message serializes"))
            .collect()
    }

    fn text_of(message: &AgentMessage) -> String {
        match message {
            AgentMessage::User(user) => user.content.text(),
            AgentMessage::Custom(custom) => custom.content.text(),
            AgentMessage::Assistant(assistant) => assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    uh_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            other => serde_json::to_string(other).expect("message serializes"),
        }
    }

    /// (1)(2)(7): one active block replaces its whole coverage with ONE inline
    /// line at its own position, carries no ref, and leaves the originals in
    /// the file.
    #[test]
    fn an_active_block_serves_exactly_one_fold_line() {
        let rows = vec![
            user("u1", None, 1, "please look at the logs"),
            assistant("a1", Some("u1"), 2, "reading them now"),
            user("u2", Some("a1"), 3, "and the second file"),
            block(
                "b1row",
                Some("u2"),
                4,
                "b1",
                &["u1", "a1"],
                "The user asked for the logs; the assistant read them.",
            ),
            user("u3", Some("b1row"), 5, "after the fold"),
        ];
        let entries = file(&rows);
        let context = build_session_context(&entries, None);

        let folds: Vec<&AgentMessage> = context
            .messages
            .iter()
            .filter(|message| matches!(message, AgentMessage::Custom(custom) if custom.custom_type == crate::context::CONTEXT_FOLD))
            .collect();
        assert_eq!(folds.len(), 1, "exactly one fold line");
        let fold = text_of(folds[0]);
        assert!(
            fold.starts_with("<context-fold b1 m00001\u{2013}m00002>\n\n"),
            "header names the covered span: {fold}"
        );
        assert!(
            fold.contains("The user asked for the logs"),
            "the summary is served: {fold}"
        );
        // The covered bodies are masked ...
        let all = served(&context).join("\n");
        assert!(!all.contains("please look at the logs"), "{all}");
        assert!(!all.contains("reading them now"), "{all}");
        // ... the rows after the block are not.
        assert!(all.contains("and the second file"), "{all}");
        assert!(all.contains("after the fold"), "{all}");
        // The fold row and the covered rows are not addressable; the surviving
        // rows keep their persisted refs.
        let refs: Vec<Option<&str>> = context
            .refs_and_messages()
            .map(|(reference, _)| reference)
            .collect();
        // u2 sits between the covered span and the block row; the fold takes
        // the block row's own position, right after it.
        assert_eq!(refs, vec![Some("m00003"), None, Some("m00005")]);
        // Nothing was removed from the input (masking is a rendering).
        assert_eq!(entries.len(), 6);
    }

    /// (3): an expanded block stops masking, and re-compressing it re-masks.
    #[test]
    fn an_expanded_block_stops_masking() {
        let rows = vec![
            user("u1", None, 1, "covered body"),
            block("b1row", Some("u1"), 2, "b1", &["u1"], "summary one"),
            state("s1", Some("b1row"), 3, "b1", true),
        ];
        let context = build_session_context(&file(&rows), None);
        let all = served(&context).join("\n");
        assert!(all.contains("covered body"), "{all}");
        assert!(!all.contains("<context-fold"), "{all}");

        let mut remasked = rows;
        remasked.push(state("s2", Some("s1"), 4, "b1", false));
        let context = build_session_context(&file(&remasked), None);
        let all = served(&context).join("\n");
        assert!(!all.contains("covered body"), "{all}");
        assert!(all.contains("<context-fold b1 m00001>"), "{all}");
    }

    /// (4)(5): a rewind past the block row leaves the coverage visible — the
    /// fold line has no position on that branch, so masking would drop the
    /// summary silently. A coverage with a hole on the branch does the same.
    #[test]
    fn a_block_off_the_branch_or_with_a_hole_does_not_mask() {
        let rows = vec![
            user("u1", None, 1, "first body"),
            user("u2", Some("u1"), 2, "second body"),
            block("b1row", Some("u2"), 3, "b1", &["u1", "u2"], "summary"),
        ];
        // Rewound to u1: the block row (and u2) are off the branch.
        let context = build_session_context(&file(&rows), Some("u1"));
        let all = served(&context).join("\n");
        assert!(all.contains("first body"), "{all}");
        assert!(!all.contains("<context-fold"), "{all}");
        // Coverage intact but the block row itself off-branch: a sibling
        // appended after the rewind is the served leaf.
        let mut extended = rows;
        extended.push(user("u3", Some("u1"), 4, "third body"));
        let context = build_session_context(&file(&extended), Some("u3"));
        let all = served(&context).join("\n");
        assert!(!all.contains("<context-fold"), "{all}");
        assert!(all.contains("third body"), "{all}");
        // A coverage with one row on another branch is a hole: masking it
        // would hide the rows it still covers, so nothing masks and the fold
        // line is not served either.
        let holed = vec![
            user("u1", None, 1, "first body"),
            user("side", Some("u1"), 2, "side branch body"),
            block("b1row", Some("u1"), 3, "b1", &["u1", "side"], "summary"),
        ];
        let context = build_session_context(&file(&holed), Some("b1row"));
        let all = served(&context).join("\n");
        assert!(!all.contains("<context-fold"), "{all}");
        assert!(all.contains("first body"), "{all}");
    }

    /// (6): a coverage whose refs are not consecutive names every real span
    /// and never a first–last bound it cannot back.
    #[test]
    fn a_sparse_coverage_lists_its_real_spans() {
        let rows = vec![
            user("u1", None, 1, "one"),
            user("u2", Some("u1"), 2, "two"),
            // seq 3 is the tool result the block does not cover.
            user("u3", Some("u2"), 3, "three"),
            user("u4", Some("u3"), 4, "four"),
            block("b1row", Some("u4"), 5, "b7", &["u1", "u2", "u4"], "summary"),
        ];
        let context = build_session_context(&file(&rows), None);
        let all = served(&context).join("\n");
        assert!(
            all.contains("<context-fold b7 m00001\u{2013}m00002,m00004>"),
            "the hole is named, not papered over: {all}"
        );
        assert!(!all.contains("one"), "covered body masked: {all}");
        assert!(all.contains("three"), "the hole stays visible: {all}");
        assert!(!all.contains("four"), "covered body masked: {all}");
    }

    /// (8)(9): the same session file renders the same bytes, refs included,
    /// on every rebuild — and a second parse of the same bytes (a restart) is
    /// that same rebuild.
    #[test]
    fn a_rebuild_is_byte_identical_across_restarts() {
        let rows = vec![
            user("u1", None, 1, "first"),
            assistant("a1", Some("u1"), 2, "answer"),
            block("b1row", Some("a1"), 3, "b1", &["u1"], "summary of the first"),
            user("u2", Some("b1row"), 4, "second"),
        ];
        let first = build_session_context(&file(&rows), None);
        let second = build_session_context(&file(&rows), None);
        assert_eq!(served(&first), served(&second));
        let refs = |context: &SessionContext| {
            context
                .refs_and_messages()
                .map(|(reference, _)| reference.map(str::to_string))
                .collect::<Vec<_>>()
        };
        assert_eq!(refs(&first), refs(&second));
        assert_eq!(
            refs(&first),
            vec![Some("m00002".to_string()), None, Some("m00004".to_string())]
        );
    }

    /// (10): two rows claiming one block id are refused, and the rebuild then
    /// serves every original instead of guessing one of the two.
    #[test]
    fn a_duplicated_block_id_never_masks() {
        let rows = vec![
            user("u1", None, 1, "body one"),
            user("u2", Some("u1"), 2, "body two"),
            block("b1row", Some("u2"), 3, "b1", &["u1"], "first summary"),
            block("b1row-2", Some("b1row"), 4, "b1", &["u2"], "second summary"),
        ];
        let context = build_session_context(&file(&rows), None);
        let all = served(&context).join("\n");
        assert!(all.contains("body one"), "{all}");
        assert!(all.contains("body two"), "{all}");
        assert!(!all.contains("<context-fold"), "{all}");
    }

    /// A fold line is a rendering: it never enters the served rows' ref space,
    /// so the model's own summary cannot be folded into itself, and the rows
    /// after it keep the refs the file gave them.
    #[test]
    fn a_fold_line_is_never_addressable() {
        let rows = vec![
            user("u1", None, 1, "covered"),
            block("b1row", Some("u1"), 2, "b1", &["u1"], "summary"),
            user("u2", Some("b1row"), 3, "after"),
        ];
        let entries = file(&rows);
        let context = build_session_context(&entries, None);
        let fold_row = context
            .rows
            .iter()
            .find(|row| row.entry_id == "b1row")
            .expect("the block row serves a fold line");
        assert!(fold_row.reference.is_none(), "a fold line carries no ref");
        assert!(
            matches!(
                &context.messages[fold_row.message_index],
                AgentMessage::Custom(custom) if custom.custom_type == crate::context::CONTEXT_FOLD
            ),
            "the block row serves the fold rendering"
        );
        assert_eq!(
            context.rows.last().expect("last row").reference.as_deref(),
            Some("m00003")
        );
    }
}
