//! Thread task ledger: durable decisions, constraints and exact strings for
//! long tasks.
//!
//! The kernel sees only the `snake_case` response of the `ledger.*` host
//! requests; the state itself lives in `thread_ledger_state` custom rows of
//! the session, like `thread_goal_state` and `thread_todo_state` do. Every
//! mutation is appended and flushed before the in-memory state adopts it, so
//! a failed write leaves the previous ledger intact.
//!
//! Unlike the conversation summary, this state is NOT left to a summarizer:
//! [`ledger_block`] is spliced into the committed summary verbatim, and
//! [`compaction_instructions`] guides the summarizer's own copy. What the
//! model wrote here therefore survives every compaction and resume even when
//! the summarizer would have paraphrased or dropped it.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uh_types::ai::UserContent;
use uh_types::session::{CustomMessage, FileEntry};

use crate::session::manager::SessionManager;

/// Custom entry type persisting the ledger in the session JSONL.
pub const LEDGER_STATE_CUSTOM_TYPE: &str = "thread_ledger_state";
/// Bound on entries, so the block injected after compaction stays compact.
pub const MAX_LEDGER_ENTRIES: usize = 24;
/// Bound on each entry's text (characters, not bytes).
pub const MAX_LEDGER_TEXT_CHARS: usize = 300;
/// Bound on `next_id` so the session-lifetime id counter cannot grow
/// unboundedly. The ledger itself is capped at [`MAX_LEDGER_ENTRIES`] live
/// entries, but `next_id` increments on every `add` and is never reset. A
/// session that churns through millions of entries would otherwise exhaust
/// `u64` or produce excessively large ids in the persisted state. This cap
/// is far above any realistic workload while still providing a hard bound.
pub const MAX_LEDGER_NEXT_ID: u64 = 1_000_000;
/// The notice's `customType` when a resumed session revives its ledger.
pub const LEDGER_RESTORED_CUSTOM_TYPE: &str = "task_ledger_restored";
/// The header of the verbatim block spliced into summaries and notices.
pub const LEDGER_BLOCK_HEADER: &str = "[task-ledger]";

/// The kinds of durable note the ledger holds. `RuledOut` and `ExactString`
/// are the two that pay off most on long tasks: they stop regressive
/// exploration and preserve strings a paraphrase would corrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerKind {
    Goal,
    Constraint,
    Decision,
    RuledOut,
    ExactString,
    OpenQuestion,
    Artifact,
}

impl LedgerKind {
    /// The exact wire vocabulary (no trimming, no aliases).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Goal => "goal",
            Self::Constraint => "constraint",
            Self::Decision => "decision",
            Self::RuledOut => "ruled_out",
            Self::ExactString => "exact_string",
            Self::OpenQuestion => "open_question",
            Self::Artifact => "artifact",
        }
    }

    /// Parse the exact wire vocabulary.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "goal" => Some(Self::Goal),
            "constraint" => Some(Self::Constraint),
            "decision" => Some(Self::Decision),
            "ruled_out" => Some(Self::RuledOut),
            "exact_string" => Some(Self::ExactString),
            "open_question" => Some(Self::OpenQuestion),
            "artifact" => Some(Self::Artifact),
            _ => None,
        }
    }
}

/// One durable note. Ids are never reused after removal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct LedgerEntry {
    pub id: u64,
    pub kind: LedgerKind,
    pub text: String,
}

/// The persisted ledger. `next_id` keeps ids unique for the session's life,
/// across `clear`, compaction and resume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct LedgerState {
    pub entries: Vec<LedgerEntry>,
    pub next_id: u64,
}

/// Reply payload for `ledger.*` host requests from the Python kernel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct LedgerHostResponse {
    pub entries: Vec<LedgerEntry>,
}

/// Validate and normalize entry text.
///
/// # Errors
///
/// Returns an error when the text is empty after trimming or longer than
/// [`MAX_LEDGER_TEXT_CHARS`] characters.
pub fn validate_ledger_text(value: &str) -> anyhow::Result<String> {
    let text = value.trim();
    if text.is_empty() {
        anyhow::bail!("ledger text must not be empty");
    }
    if text.chars().count() > MAX_LEDGER_TEXT_CHARS {
        anyhow::bail!("ledger text must be at most {MAX_LEDGER_TEXT_CHARS} characters");
    }
    Ok(text.to_string())
}

/// Whether persisted `data` is a usable ledger state (corrupt rows are
/// ignored by the branch scan and by the window walk).
#[must_use]
pub fn is_persisted_ledger_state(data: &Value) -> bool {
    let Some(entries) = data.get("entries").and_then(Value::as_array) else {
        return false;
    };
    entries.len() <= MAX_LEDGER_ENTRIES
        && entries.iter().all(|entry| {
            entry
                .get("id")
                .and_then(Value::as_u64)
                .is_some_and(|id| id > 0)
                && entry
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(LedgerKind::parse)
                    .is_some()
                && entry
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| {
                        !text.trim().is_empty() && text.chars().count() <= MAX_LEDGER_TEXT_CHARS
                    })
        })
}

/// Backfill monotone ids in rows written before `next_id` existed, and clamp
/// an out-of-range row to the entry limit.
#[must_use]
pub fn normalize_ledger_state(mut state: LedgerState) -> LedgerState {
    let max_id = state
        .entries
        .iter()
        .map(|entry| entry.id)
        .max()
        .unwrap_or_default();
    if state.next_id <= max_id {
        state.next_id = max_id.saturating_add(1);
    }
    if state.entries.len() > MAX_LEDGER_ENTRIES {
        state.entries.truncate(MAX_LEDGER_ENTRIES);
    }
    if state.next_id > MAX_LEDGER_NEXT_ID {
        state.next_id = MAX_LEDGER_NEXT_ID;
    }
    state
}

/// The host-side owner of the ledger. All state transitions persist before
/// they are adopted in memory.
pub struct LedgerDriver {
    state: LedgerState,
}

impl Default for LedgerDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl LedgerDriver {
    /// An empty ledger (no persisted state).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: LedgerState {
                entries: Vec::new(),
                next_id: 1,
            },
        }
    }

    /// Rehydrate the ledger from the session's active branch.
    #[must_use]
    pub fn load_persisted(session: &SessionManager) -> Self {
        let state = session
            .active_ledger_state()
            .map_or_else(|| Self::new().state, normalize_ledger_state);
        Self { state }
    }

    /// Adopt the ledger of the session's current branch after a rewind: the
    /// abandoned branch's notes must not survive the branch cut.
    pub fn reload_from_branch(&mut self, session: &SessionManager) {
        self.state = session
            .active_ledger_state()
            .map_or_else(|| Self::new().state, normalize_ledger_state);
    }

    /// The current state.
    #[must_use]
    pub const fn state(&self) -> &LedgerState {
        &self.state
    }

    /// Append one durable note.
    ///
    /// # Errors
    ///
    /// Returns an error when the kind or text is invalid, the ledger is
    /// full, or the new state cannot be persisted.
    pub fn add(
        &mut self,
        session: &mut SessionManager,
        kind: LedgerKind,
        text: &str,
    ) -> anyhow::Result<LedgerEntry> {
        let text = validate_ledger_text(text)?;
        if self.state.entries.len() >= MAX_LEDGER_ENTRIES {
            anyhow::bail!("ledger is full (at most {MAX_LEDGER_ENTRIES} entries)");
        }
        if self.state.next_id >= MAX_LEDGER_NEXT_ID {
            anyhow::bail!("ledger next_id cap reached (at most {MAX_LEDGER_NEXT_ID} entries over session lifetime)");
        }
        let entry = LedgerEntry {
            id: self.state.next_id,
            kind,
            text,
        };
        let mut next = self.state.clone();
        next.next_id = self.state.next_id.saturating_add(1);
        next.entries.push(entry.clone());
        self.set_state(session, next)?;
        Ok(entry)
    }

    /// Remove a note by id. Ids of removed notes are never reused.
    ///
    /// # Errors
    ///
    /// Returns an error when the id is unknown or the persist fails.
    pub fn remove(&mut self, session: &mut SessionManager, id: u64) -> anyhow::Result<()> {
        let index = self.index_of(id)?;
        let mut next = self.state.clone();
        next.entries.remove(index);
        self.set_state(session, next)
    }

    /// Drop every note, keeping the id counter.
    ///
    /// # Errors
    ///
    /// Returns an error when the cleared state cannot be persisted.
    pub fn clear(&mut self, session: &mut SessionManager) -> anyhow::Result<()> {
        let mut next = self.state.clone();
        next.entries.clear();
        self.set_state(session, next)
    }

    fn index_of(&self, id: u64) -> anyhow::Result<usize> {
        self.state
            .entries
            .iter()
            .position(|entry| entry.id == id)
            .ok_or_else(|| anyhow::anyhow!("no ledger entry with id {id}"))
    }

    fn set_state(&mut self, session: &mut SessionManager, next: LedgerState) -> anyhow::Result<()> {
        let next = normalize_ledger_state(next);
        let value = serde_json::to_value(&next)?;
        session.append_custom_entry(LEDGER_STATE_CUSTOM_TYPE, Some(value))?;
        session.flush_now()?;
        self.state = next;
        tracing::info!(
            event = "ledger_append",
            session_id = %session.get_session_id(),
            count = self.state.entries.len(),
        );
        Ok(())
    }
}

/// Whether a session file entry carries a usable ledger state.
#[must_use]
pub fn persisted_ledger_state(entry: &FileEntry) -> Option<LedgerState> {
    let FileEntry::Custom { payload, .. } = entry else {
        return None;
    };
    let data = payload.data.as_ref()?;
    if payload.custom_type != LEDGER_STATE_CUSTOM_TYPE || !is_persisted_ledger_state(data) {
        return None;
    }
    serde_json::from_value(data.clone())
        .ok()
        .map(normalize_ledger_state)
}

/// The verbatim block spliced into a compaction summary and shown after a
/// resume. `None` for an empty ledger, so sessions that never wrote a note
/// keep byte-identical compaction behaviour.
#[must_use]
pub fn ledger_block(state: Option<&LedgerState>) -> Option<String> {
    let state = state?;
    if state.entries.is_empty() {
        return None;
    }
    let mut lines = vec![
        LEDGER_BLOCK_HEADER.to_string(),
        "The following task-ledger notes are preserved verbatim. They were written by the agent from tool evidence; keep them authoritative and do not paraphrase them.".to_string(),
        String::new(),
    ];
    // Group by kind in a fixed order so the block is stable across
    // compactions and doesn't churn the prompt cache more than necessary.
    for kind in [
        LedgerKind::Goal,
        LedgerKind::Constraint,
        LedgerKind::Decision,
        LedgerKind::RuledOut,
        LedgerKind::ExactString,
        LedgerKind::OpenQuestion,
        LedgerKind::Artifact,
    ] {
        let selected: Vec<&LedgerEntry> = state
            .entries
            .iter()
            .filter(|entry| entry.kind == kind)
            .collect();
        if selected.is_empty() {
            continue;
        }
        lines.push(format!("## {}", kind.as_str()));
        for entry in selected {
            lines.push(format!("- ({}) {}", entry.id, entry.text));
        }
        lines.push(String::new());
    }
    let block = lines.join("\n").trim_end().to_string();
    tracing::debug!(
        event = "ledger_summarized",
        count = state.entries.len(),
        chars = block.chars().count(),
    );
    Some(block)
}

/// Guidance passed to the summarizer so its own text agrees with the ledger.
/// The block itself is spliced mechanically after the call, so this only has
/// to stop the summarizer from rewriting or contradicting the notes.
#[must_use]
pub fn compaction_instructions(state: &LedgerState) -> Option<String> {
    ledger_block(Some(state)).map(|block| {
        format!(
            "A task ledger exists for this session. Preserve every note below verbatim, with its id, kind and wording. Do not rewrite, merge, omit or contradict any of them. If a note is now false, say so explicitly in the summary under 'Open questions' instead of changing it.\n\n{block}"
        )
    })
}

/// The next-turn row a resumed session receives when it revives a ledger.
#[must_use]
pub fn restored_notice(state: &LedgerState) -> Option<CustomMessage> {
    let block = ledger_block(Some(state))?;
    let content = format!(
        "[task-ledger-restored]\n\nYour task ledger was restored from the previous session. Read `await ledger.list()` for the authoritative list; the notes below are preserved verbatim.\n\n{block}"
    );
    Some(CustomMessage {
        custom_type: LEDGER_RESTORED_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content),
        display: true,
        details: Some(serde_json::json!({
            "entries": state.entries.len(),
        })),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64),
        rest: serde_json::Map::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, kind: LedgerKind, text: &str) -> LedgerEntry {
        LedgerEntry {
            id,
            kind,
            text: text.to_string(),
        }
    }

    /// Failure cases for validation, enumerated before the code: empty text,
    /// whitespace-only text, overlong text (chars, not bytes), unknown kind,
    /// zero id, negative id, over-cap list, stale `next_id`.
    #[test]
    fn validation_rejects_the_enumerated_bad_inputs() {
        assert!(validate_ledger_text("").is_err());
        assert!(validate_ledger_text("   \n ").is_err());
        assert!(validate_ledger_text(&"é".repeat(MAX_LEDGER_TEXT_CHARS + 1)).is_err());
        assert!(validate_ledger_text(&"é".repeat(MAX_LEDGER_TEXT_CHARS)).is_ok());
        assert_eq!(LedgerKind::parse("ruled_out"), Some(LedgerKind::RuledOut));
        assert_eq!(LedgerKind::parse("ruled-out"), None);
        assert_eq!(LedgerKind::parse(""), None);
        let value = serde_json::json!({
            "entries": [{"id": 0, "kind": "decision", "text": "x"}],
            "next_id": 1,
        });
        assert!(!is_persisted_ledger_state(&value));
        let value = serde_json::json!({
            "entries": [{"id": 1, "kind": "nope", "text": "x"}],
            "next_id": 2,
        });
        assert!(!is_persisted_ledger_state(&value));
        let over_cap: Vec<_> = (1..=MAX_LEDGER_ENTRIES + 1)
            .map(|id| serde_json::json!({"id": id, "kind": "decision", "text": "x"}))
            .collect();
        assert!(!is_persisted_ledger_state(&serde_json::json!({
            "entries": over_cap, "next_id": 100,
        })));
        let state = normalize_ledger_state(LedgerState {
            entries: vec![entry(7, LedgerKind::Decision, "x")],
            next_id: 1,
        });
        assert_eq!(state.next_id, 8);
    }

    #[test]
    fn block_is_verbatim_grouped_and_stable() {
        let state = LedgerState {
            entries: vec![
                entry(2, LedgerKind::Decision, "use the api v2"),
                entry(1, LedgerKind::RuledOut, "json round-trip loses Decimal"),
                entry(
                    3,
                    LedgerKind::ExactString,
                    "normalize_sku raises ValueError",
                ),
            ],
            next_id: 4,
        };
        let block = ledger_block(Some(&state)).expect("non-empty ledger");
        assert!(block.starts_with(LEDGER_BLOCK_HEADER));
        assert!(block.find("use the api v2").unwrap() < block.find("json round-trip").unwrap());
        assert!(block.contains("- (3) normalize_sku raises ValueError"));
        assert_eq!(block, ledger_block(Some(&state)).expect("same block"));
        assert!(ledger_block(Some(&LedgerState::default())).is_none());
        assert!(ledger_block(None).is_none());
        assert!(compaction_instructions(&state)
            .expect("instructions")
            .contains("use the api v2"));
        let notice = restored_notice(&state).expect("notice");
        assert_eq!(notice.custom_type, LEDGER_RESTORED_CUSTOM_TYPE);
    }

    /// A notice persisted in the JSONL is useless if the provider never
    /// sees it. Custom rows go through `convert_to_llm`: the harness rows
    /// are filtered, but a ledger notice must come back as user text.
    #[test]
    fn restored_notice_reaches_the_provider_as_user_text() {
        let state = LedgerState {
            entries: vec![entry(1, LedgerKind::Decision, "use the api v2")],
            next_id: 2,
        };
        let notice = restored_notice(&state).expect("notice");
        let converted = crate::session_engine::messages::convert_to_llm(&[
            uh_types::session::AgentMessage::Custom(notice),
        ]);
        assert_eq!(converted.len(), 1, "the notice survives conversion");
        let uh_types::session::AgentMessage::User(user) = &converted[0] else {
            panic!("the notice must be a user message, not a harness row");
        };
        let text = user.content.text();
        assert!(text.contains("[task-ledger-restored]"));
        assert!(text.contains("use the api v2"));
    }
}
