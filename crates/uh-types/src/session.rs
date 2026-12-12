//! Session JSONL entry format, ported from
//! `packages/coding-agent/src/core/session-manager.ts` (entries) and
//! `packages/coding-agent/src/core/messages.ts` (coding-agent message roles).
//!
//! Session files are append-only JSONL: the first line is a [`FileEntry::Header`]
//! (session header), every following line is one [`FileEntry`] entry. Entry
//! timestamps are ISO-8601 strings; message timestamps are Unix milliseconds.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ai::{
    AssistantMessage, ServiceTier, ToolResultMessage, Usage, UserContent, UserMessage,
};
use crate::JsonMap;

// ---------------------------------------------------------------------------
// Git context
// ---------------------------------------------------------------------------

/// Git repository identity captured alongside session headers and `git_state` entries.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

// ---------------------------------------------------------------------------
// Session header
// ---------------------------------------------------------------------------

/// First line of a session file (`type: "session"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    /// Session format version; v1 sessions have no `version` field.
    ///
    /// Field order is the TS `SessionHeader` declaration order
    /// (`type` tag, `version`, `id`, `timestamp`, `cwd`, `parentSession`,
    /// `rlmDepth`, `git`); the serialized line must byte-match the TS
    /// session file's first line, and the JSON map preserves this order
    /// (the workspace's `serde_json` runs with `preserve_order`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    pub id: String,
    /// ISO-8601 creation timestamp.
    pub timestamp: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rlm_depth: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitContext>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

// ---------------------------------------------------------------------------
// Coding-agent message roles (JSONL `message` entries)
// ---------------------------------------------------------------------------

/// `role: "bashExecution"`: a `!`-command execution, rendered as a user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashExecutionMessage {
    pub command: String,
    pub output: String,
    /// Exit status; absent while the command is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// True excludes this message from LLM context (`!!` prefix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_from_context: Option<bool>,
}

/// `role: "custom"`: bookkeeping message with a `customType` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub custom_type: String,
    pub content: UserContent,
    pub display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// `role: "compactionSummary"`: compaction result presented as a user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSummaryMessage {
    pub summary: String,
    pub tokens_before: u64,
    /// Retained messages that precede this summary in transcript presentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_message_count: Option<u64>,
    /// User instructions that guided the summary (`/compact <instructions>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    /// Harness digest snapshot written by earlier builds (the removed
    /// continual harness); carried verbatim so rewriting an older session
    /// file stays lossless. Never read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_digest: Option<String>,
    /// Fingerprint paired with `harness_digest` by earlier builds; carried
    /// verbatim like it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_state_fingerprint: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
}

/// Conversation message stored in `message` entries: the provider-facing
/// messages from [`crate::ai`] plus the coding-agent-only roles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum AgentMessage {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
    BashExecution(BashExecutionMessage),
    Custom(CustomMessage),
    CompactionSummary(CompactionSummaryMessage),
}

// ---------------------------------------------------------------------------
// Session entries
// ---------------------------------------------------------------------------

/// `type: "thinking_level_change"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingLevelChangeEntry {
    pub thinking_level: String,
}

/// `type: "service_tier_change"`; `serviceTier` may be an explicit null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceTierChangeEntry {
    pub service_tier: Option<ServiceTier>,
}

/// `type: "model_change"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChangeEntry {
    pub provider: String,
    pub model_id: String,
}

/// `type: "compaction"`: compaction performed at this point in the tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEntry {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Harness digest snapshot written by earlier builds (the removed
    /// continual harness); carried verbatim so rewriting an older session
    /// file stays lossless. Never read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_digest: Option<String>,
    /// Fingerprint paired with `harness_digest` by earlier builds; carried
    /// verbatim like it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_state_fingerprint: Option<String>,
}

/// `type: "custom"`: opaque custom data with a `customType` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEntry {
    pub custom_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Origin of a child-usage attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildUsageOrigin {
    SpawnTask,
    AgentMessage,
    DirectUser,
}

/// `type: "child_usage_attributed"`: RLM child usage folded into a parent
/// assistant message, kept separately for audit/UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildUsageAttributionEntry {
    pub target_id: String,
    pub child_usage: Usage,
    pub aggregate_usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ChildUsageOrigin>,
}

/// `type: "label"`: a tree-node label set from the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelEntry {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// `type: "session_info"`: session display name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `type: "session_state"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    pub status: SessionStateStatus,
}

/// Lifecycle status of a session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStateStatus {
    Active,
    Archived,
    Crash,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStateEntry {
    pub state: SessionState,
}

/// `type: "git_state"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStateEntry {
    pub git: GitContext,
}

/// `type: "custom_message"`: a custom message preserved verbatim for replay
/// (content/details/display round-trip through session restore).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessageEntry {
    pub custom_type: String,
    pub content: UserContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub display: bool,
    #[serde(flatten)]
    pub rest: JsonMap,
}

// ---------------------------------------------------------------------------
// File entry
// ---------------------------------------------------------------------------

/// One line of a session JSONL file: the header on line one, then tree entries.
///
/// Every entry shares `id`, `parentId` (null at the root), and an ISO-8601
/// `timestamp`; the `type` tag selects the payload.
///
/// Deserialization is catch-all like the TS loader (`JSON.parse` per line):
/// an entry whose `type` is not a known kind - written by a newer build, or a
/// different JSONL file in the sessions tree - is preserved verbatim as
/// [`FileEntry::Unknown`] instead of failing the whole session load. A known
/// kind that fails its own payload validation also degrades to `Unknown`
/// (lossless: the original JSON is kept), so a corrupt line can never block
/// a resume.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum FileEntry {
    #[serde(rename = "session")]
    Header {
        #[serde(flatten)]
        header: SessionHeader,
    },
    Message {
        message: AgentMessage,
        #[serde(flatten)]
        base: EntryBase,
    },
    ThinkingLevelChange {
        #[serde(flatten)]
        payload: ThinkingLevelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ServiceTierChange {
        #[serde(flatten)]
        payload: ServiceTierChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ModelChange {
        #[serde(flatten)]
        payload: ModelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Compaction {
        #[serde(flatten)]
        payload: CompactionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Custom {
        #[serde(flatten)]
        payload: CustomEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ChildUsageAttributed {
        #[serde(flatten)]
        payload: ChildUsageAttributionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Label {
        #[serde(flatten)]
        payload: LabelEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionInfo {
        #[serde(flatten)]
        payload: SessionInfoEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionState {
        #[serde(flatten)]
        payload: SessionStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    GitState {
        #[serde(flatten)]
        payload: GitStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    CustomMessage {
        #[serde(flatten)]
        payload: CustomMessageEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    /// An entry this version does not model (unknown `type` tag, or a known
    /// tag whose payload failed validation); preserved verbatim.
    Unknown {
        #[serde(flatten)]
        rest: JsonMap,
    },
}

/// Derived internally-tagged deserialization form of [`FileEntry`] over the
/// known entry types; [`FileEntry`] falls back to [`FileEntry::Unknown`] for
/// anything else (see [`FileEntry`] docs).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum KnownFileEntry {
    #[serde(rename = "session")]
    Header {
        #[serde(flatten)]
        header: SessionHeader,
    },
    Message {
        message: AgentMessage,
        #[serde(flatten)]
        base: EntryBase,
    },
    ThinkingLevelChange {
        #[serde(flatten)]
        payload: ThinkingLevelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ServiceTierChange {
        #[serde(flatten)]
        payload: ServiceTierChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ModelChange {
        #[serde(flatten)]
        payload: ModelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Compaction {
        #[serde(flatten)]
        payload: CompactionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Custom {
        #[serde(flatten)]
        payload: CustomEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ChildUsageAttributed {
        #[serde(flatten)]
        payload: ChildUsageAttributionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Label {
        #[serde(flatten)]
        payload: LabelEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionInfo {
        #[serde(flatten)]
        payload: SessionInfoEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionState {
        #[serde(flatten)]
        payload: SessionStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    GitState {
        #[serde(flatten)]
        payload: GitStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    CustomMessage {
        #[serde(flatten)]
        payload: CustomMessageEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
}

impl From<KnownFileEntry> for FileEntry {
    fn from(entry: KnownFileEntry) -> Self {
        match entry {
            KnownFileEntry::Header { header } => Self::Header { header },
            KnownFileEntry::Message { message, base } => Self::Message { message, base },
            KnownFileEntry::ThinkingLevelChange { payload, base } => {
                Self::ThinkingLevelChange { payload, base }
            }
            KnownFileEntry::ServiceTierChange { payload, base } => {
                Self::ServiceTierChange { payload, base }
            }
            KnownFileEntry::ModelChange { payload, base } => Self::ModelChange { payload, base },
            KnownFileEntry::Compaction { payload, base } => Self::Compaction { payload, base },
            KnownFileEntry::Custom { payload, base } => Self::Custom { payload, base },
            KnownFileEntry::ChildUsageAttributed { payload, base } => {
                Self::ChildUsageAttributed { payload, base }
            }
            KnownFileEntry::Label { payload, base } => Self::Label { payload, base },
            KnownFileEntry::SessionInfo { payload, base } => Self::SessionInfo { payload, base },
            KnownFileEntry::SessionState { payload, base } => Self::SessionState { payload, base },
            KnownFileEntry::GitState { payload, base } => Self::GitState { payload, base },
            KnownFileEntry::CustomMessage { payload, base } => {
                Self::CustomMessage { payload, base }
            }
        }
    }
}

impl<'de> Deserialize<'de> for FileEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        // Known kinds parse through the tagged mirror; anything else degrades
        // to the verbatim `Unknown` entry instead of failing the load.
        match KnownFileEntry::deserialize(&value) {
            Ok(entry) => Ok(FileEntry::from(entry)),
            Err(_) => match value {
                Value::Object(rest) => Ok(FileEntry::Unknown { rest }),
                other => Err(<D::Error as serde::de::Error>::custom(format!(
                    "session entry must be a JSON object, got {other}"
                ))),
            },
        }
    }
}

impl FileEntry {
    /// Fields shared by every non-header entry; `None` for the header and for
    /// the verbatim `Unknown` entry, which carry their own field access.
    fn base(&self) -> Option<&EntryBase> {
        match self {
            FileEntry::Header { .. } | FileEntry::Unknown { .. } => None,
            FileEntry::Message { base, .. }
            | FileEntry::ThinkingLevelChange { base, .. }
            | FileEntry::ServiceTierChange { base, .. }
            | FileEntry::ModelChange { base, .. }
            | FileEntry::Compaction { base, .. }
            | FileEntry::Custom { base, .. }
            | FileEntry::ChildUsageAttributed { base, .. }
            | FileEntry::Label { base, .. }
            | FileEntry::SessionInfo { base, .. }
            | FileEntry::SessionState { base, .. }
            | FileEntry::GitState { base, .. }
            | FileEntry::CustomMessage { base, .. } => Some(base),
        }
    }

    #[must_use]
    pub fn id(&self) -> Option<&str> {
        match self {
            FileEntry::Header { header } => Some(&header.id),
            FileEntry::Unknown { rest } => rest.get("id").and_then(Value::as_str),
            _ => self.base()?.id.as_deref(),
        }
    }

    /// Parent entry id (None for the header / roots with no parent).
    #[must_use]
    pub fn parent_id(&self) -> Option<&str> {
        match self {
            FileEntry::Header { .. } => None,
            FileEntry::Unknown { rest } => rest.get("parentId").and_then(Value::as_str),
            _ => self.base()?.parent_id.as_deref(),
        }
    }

    /// The persisted entry ordinal, when this entry carries one.
    #[must_use]
    pub fn seq(&self) -> Option<u64> {
        match self {
            FileEntry::Header { .. } => None,
            FileEntry::Unknown { rest } => rest.get("seq").and_then(Value::as_u64),
            _ => self.base()?.seq,
        }
    }

    /// The ref token (`m00012`) of this entry, when it carries a `seq`.
    #[must_use]
    pub fn ref_id(&self) -> Option<String> {
        self.seq().map(entry_ref)
    }

    /// ISO-8601 entry timestamp; empty string when absent (older v1 lines).
    #[must_use]
    pub fn timestamp(&self) -> &str {
        match self {
            FileEntry::Header { header } => header.timestamp.as_str(),
            FileEntry::Unknown { rest } => rest
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            _ => self
                .base()
                .and_then(|base| base.timestamp.as_deref())
                .unwrap_or_default(),
        }
    }
}

/// Fields shared by every non-header entry.
///
/// Serialized after the payload fields, so a rewritten entry keeps the
/// `type` tag first and these fields last: value-equal to the TS line, not
/// byte-equal (the TS declaration order interleaves them).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryBase {
    pub id: Option<String>,
    /// Parent entry id; null at the root of the session tree.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// ISO-8601 timestamp.
    #[serde(default)]
    pub timestamp: Option<String>,
    /// Persisted entry ordinal: monotone, never reused, assigned once by the
    /// writer's single append point (design from billion-context, MIT,
    /// github.com/ranxianglei/billion-context @935d3ae: stable refs instead
    /// of per-request renumbering). It is the stable `mNNNNN` ref that
    /// compression blocks cover and that the context rebuild annotates, so
    /// the ref survives compaction, decompression and every later rebuild.
    /// Absent on sessions written before the ref format; the loader refuses
    /// those (no migration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// The last entry ordinal a ref can name.
///
/// A ref is the model's only handle on a row: `compress` resolves its ranges
/// with the fixed five-digit shape `mNNNNN` (see `uh-core`'s
/// `tools/compress/range.rs`, which accepts exactly five digits), so a row past
/// this ordinal renders `m100000` — a ref that is readable in a fold header and
/// that no tool can ever target again. The writer therefore refuses to hand out
/// an ordinal above this one (the append fails loudly) instead of minting a row
/// the model can see and never address.
pub const MAX_ENTRY_SEQ: u64 = 99_999;

/// Stable ref token for a persisted entry ordinal (`m00012`).
///
/// Renders whatever ordinal it is given, including one past
/// [`MAX_ENTRY_SEQ`]: a hand-edited or foreign row must keep its own ref when it
/// is displayed, and refusing to render would hide the row instead of naming it.
/// The writer is what refuses the end of the space (see [`MAX_ENTRY_SEQ`]).
#[must_use]
pub fn entry_ref(seq: u64) -> String {
    format!("m{seq:05}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(json: &str) -> FileEntry {
        serde_json::from_str(json).expect("deserialize entry")
    }

    fn assert_roundtrips(json: &str) {
        let original: Value = serde_json::from_str(json).unwrap();
        let out = serde_json::to_string(&entry(json)).expect("serialize entry");
        let reparsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(original, reparsed, "round trip changed the value: {out}");
    }

    #[test]
    fn unknown_entry_type_is_preserved_verbatim() {
        // Live shape from a daemon semantic-edge stream: an entry kind this
        // version does not model must not fail the load.
        let json = r#"{"type":"request_started","request_id":"r","session_id":"s"}"#;
        let FileEntry::Unknown { rest } = entry(json) else {
            panic!("expected an Unknown entry");
        };
        assert_eq!(rest.get("request_id").and_then(Value::as_str), Some("r"));
        assert_roundtrips(json);
    }

    #[test]
    fn unknown_entry_keeps_tree_fields() {
        let json = r#"{"type":"future_kind","id":"f1","parentId":"p1","timestamp":"2026-01-01T00:00:00.000Z"}"#;
        let parsed = entry(json);
        assert_eq!(parsed.id(), Some("f1"));
        assert_eq!(parsed.parent_id(), Some("p1"));
        assert_eq!(parsed.timestamp(), "2026-01-01T00:00:00.000Z");
        assert_roundtrips(json);
    }

    #[test]
    fn malformed_known_entry_degrades_to_unknown_verbatim() {
        // A known tag with an invalid payload must not fail the whole session
        // load; the line is preserved exactly as written.
        let json = r#"{"type":"model_change","id":"m1","provider":123,"modelId":null}"#;
        let FileEntry::Unknown { rest } = entry(json) else {
            panic!("expected an Unknown entry");
        };
        assert_eq!(
            rest.get("type").and_then(Value::as_str),
            Some("model_change")
        );
        assert_roundtrips(json);
    }

    #[test]
    fn non_object_entry_is_rejected() {
        assert!(serde_json::from_str::<FileEntry>(r#""not an entry""#).is_err());
    }

    #[test]
    fn entry_key_order_is_payload_then_base() {
        // Documented divergence from the TS line order (see `EntryBase`):
        // the `type` tag, then the payload fields, then the base fields.
        let line = r#"{"type":"model_change","id":"m1","provider":"p","modelId":"m"}"#;
        let out = serde_json::to_string(&entry(line)).expect("serialize entry");
        let reparsed: Value = serde_json::from_str(&out).expect("reparse entry");
        let keys: Vec<&str> = reparsed
            .as_object()
            .expect("entry object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["type", "provider", "modelId", "id", "parentId", "timestamp"]
        );
    }
}
