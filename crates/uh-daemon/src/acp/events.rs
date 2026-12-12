//! Translate agent-loop events into ACP `session/update` payloads.
//!
//! Pure mapping: one loop event fans out to zero or more updates. The
//! mapping state correlates streamed chunks with their owning assistant
//! message, exactly like the TS event adapter.

use serde_json::{json, Value};

use uh_core::session_engine::messages::CompactionOutcomeKind;

use super::meta::UnharnessedSessionMeta;
use super::types::{AcpSessionUpdate, TextBlock, ToolCallContent};
use super::types::{AcpToolKind, AcpToolStatus};

/// The model-facing Python REPL tool.
pub const IPYTHON_TOOL_NAME: &str = "ipython";

/// Correlates streamed assistant chunks with their owning message.
#[derive(Debug, Default)]
pub struct MappingState {
    next_assistant_message_sequence: u64,
    active_assistant_message_id: Option<String>,
    /// Reasoning blocks open in the streaming message. A provider may stream
    /// its reasoning text and its `reasoning_details` as two overlapping
    /// blocks; the client sees one reasoning while any is open.
    open_thinking_blocks: u32,
}

impl MappingState {
    fn start_assistant_message(&mut self) -> String {
        self.next_assistant_message_sequence += 1;
        let id = format!(
            "unharnessed-assistant-{}",
            self.next_assistant_message_sequence
        );
        self.active_assistant_message_id = Some(id.clone());
        self.open_thinking_blocks = 0;
        id
    }

    /// The owning message id for a streamed chunk, allocating one lazily if
    /// the stream began without a `message_start` (the TS adapter does the
    /// same, so a missed start never crashes the stream).
    fn message_started(&mut self) -> &str {
        if self.active_assistant_message_id.is_none() {
            self.start_assistant_message();
        }
        self.active_assistant_message_id
            .as_deref()
            .expect("a started message id exists")
    }
}

/// The event kinds the ACP adapter consumes from the agent loop.
///
/// A thin projection of the loop's `AgentEvent`: only the discriminants the
/// adapter maps to ACP updates, with the fields the mapping reads. Keeping
/// it as a value enum makes the mapping testable without a live agent.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpEngineEvent {
    MessageStart {
        role: String,
    },
    /// One streaming assistant delta: reasoning or visible text.
    AssistantDelta {
        thinking: bool,
        delta: String,
    },
    /// A reasoning block opened (`started`) or closed in the streaming
    /// assistant message, whether or not the provider sends its text.
    Thinking {
        started: bool,
    },
    MessageEnd {
        role: String,
    },
    /// The provider cut the response at the output limit, and the agent
    /// goes on.
    OutputLimit,
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: Value,
        is_error: bool,
    },
    /// A compaction ended (session `/compact` or an auto-compaction cut): what
    /// ran, or which way it did not.
    CompactionEnd {
        /// The result, present only when `outcome` is `Ran`.
        tokens_before: Option<u64>,
        summary: Option<String>,
        /// How it ended. Without it, a failed auto-compaction, a skipped one
        /// and a cancelled one published one indistinguishable frame.
        outcome: CompactionEndOutcome,
        /// Why an unsuccessful run ended that way (the same text the durable
        /// `compaction_outcome` row carries), so the client can show it.
        error: Option<String>,
    },
    /// One compression block was journaled (the dynamic compaction's fold).
    ContextFold {
        block_id: String,
        /// The tool call id that journaled the block (its `runId`): two folds
        /// in one turn are otherwise indistinguishable on the wire.
        run_id: String,
        refs: Vec<String>,
        tokens_before: u64,
        tokens_after: u64,
        gain: u64,
    },
    /// A context nudge was armed for the next request.
    ContextNudge {
        band: u64,
        text: String,
    },
    /// The forced compaction turn was admitted.
    ContextCompactionRequest {
        band: Option<u64>,
        escalation: bool,
    },
}

/// Which way a `compaction_end` ended.
///
/// The vocabulary is the durable `compaction_outcome` row's
/// ([`CompactionOutcomeKind::wire`]): `skipped` / `cancelled` / `failed`, plus
/// `ran` for the one case that carries the compaction's own result. Three of
/// those used to render the SAME `compaction_end` payload
/// (`{tokensBefore: null, summary: null}`), so a client could not tell "nothing
/// to do" from "the summarizer failed" — and the reason lived only in a
/// `stderr` line that a restart erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionEndOutcome {
    Ran,
    Skipped,
    Cancelled,
    Failed,
}

impl CompactionEndOutcome {
    /// The wire string (`_meta.unharnessed.compaction.outcome`).
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Self::Ran => "ran",
            Self::Skipped => CompactionOutcomeKind::Skipped.wire(),
            Self::Cancelled => CompactionOutcomeKind::Cancelled.wire(),
            Self::Failed => CompactionOutcomeKind::Failed.wire(),
        }
    }

    /// The outcome of a run that did not happen.
    #[must_use]
    pub fn of_kind(kind: CompactionOutcomeKind) -> Self {
        match kind {
            CompactionOutcomeKind::Skipped => Self::Skipped,
            CompactionOutcomeKind::Cancelled => Self::Cancelled,
            CompactionOutcomeKind::Failed => Self::Failed,
        }
    }
}

impl AcpEngineEvent {
    /// The event's kind name for the diagnostic log (`acp_event`): the
    /// streaming deltas share one kind and are never logged per delta.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::MessageStart { .. } => "message_start",
            Self::AssistantDelta { .. } => "assistant_delta",
            Self::Thinking { .. } => "thinking",
            Self::MessageEnd { .. } => "message_end",
            Self::OutputLimit => "output_limit",
            Self::ToolExecutionStart { .. } => "tool_start",
            Self::ToolExecutionEnd { .. } => "tool_end",
            Self::CompactionEnd { .. } => "compaction_end",
            Self::ContextFold { .. } => "context_fold",
            Self::ContextNudge { .. } => "context_nudge",
            Self::ContextCompactionRequest { .. } => "context_compaction_request",
        }
    }
}

/// Map one loop event to zero or more ACP updates.
///
/// - Assistant reasoning deltas become `agent_thought_chunk` and visible
///   text deltas become `agent_message_chunk`, so a client can render or
///   hide them separately.
/// - A reasoning block's start and end become a `session_info_update`
///   (`_meta.unharnessed.thinking`): a provider can reason for a long
///   while before it sends any of the text, or send none.
/// - Tool calls become `tool_call` / `tool_call_update` pairs keyed by the
///   loop's tool-call id.
/// - Everything else has no ACP representation and maps to nothing.
pub fn acp_updates_for_event(
    event: &AcpEngineEvent,
    state: &mut MappingState,
) -> Vec<AcpSessionUpdate> {
    match event {
        AcpEngineEvent::MessageStart { role } if role == "assistant" => {
            state.start_assistant_message();
            Vec::new()
        }
        AcpEngineEvent::AssistantDelta {
            thinking: true,
            delta,
        } if !delta.is_empty() => {
            vec![AcpSessionUpdate::AgentThoughtChunk {
                message_id: state.message_started().to_string(),
                content: TextBlock::new(delta.clone()),
            }]
        }
        AcpEngineEvent::AssistantDelta {
            thinking: false,
            delta,
        } if !delta.is_empty() => {
            vec![AcpSessionUpdate::AgentMessageChunk {
                message_id: state.message_started().to_string(),
                content: TextBlock::new(delta.clone()),
            }]
        }
        AcpEngineEvent::Thinking { started } => {
            let was_open = state.open_thinking_blocks > 0;
            state.open_thinking_blocks = if *started {
                state.open_thinking_blocks + 1
            } else {
                state.open_thinking_blocks.saturating_sub(1)
            };
            if was_open == (state.open_thinking_blocks > 0) {
                return Vec::new();
            }
            vec![session_info_update(&UnharnessedSessionMeta {
                thinking: Some(super::meta::UnharnessedThinkingMeta {
                    state: if *started { "start" } else { "end" }.to_string(),
                    message_id: state.message_started().to_string(),
                }),
                ..Default::default()
            })]
        }
        AcpEngineEvent::MessageEnd { role } if role == "assistant" => {
            state.active_assistant_message_id = None;
            state.open_thinking_blocks = 0;
            Vec::new()
        }
        AcpEngineEvent::OutputLimit => vec![session_info_update(&UnharnessedSessionMeta {
            output_limit: Some(true),
            ..Default::default()
        })],
        AcpEngineEvent::MessageStart { .. }
        | AcpEngineEvent::AssistantDelta { .. }
        | AcpEngineEvent::MessageEnd { .. } => Vec::new(),
        AcpEngineEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => {
            let cell = if tool_name == IPYTHON_TOOL_NAME {
                args.get("code").and_then(Value::as_str)
            } else {
                None
            };
            let title = if tool_name == IPYTHON_TOOL_NAME {
                "Python cell"
            } else {
                tool_name
            };
            vec![AcpSessionUpdate::ToolCall {
                tool_call_id: tool_call_id.clone(),
                title: title.to_string(),
                kind: AcpToolKind::of_tool(tool_name),
                status: AcpToolStatus::InProgress,
                raw_input: match cell {
                    Some(code) => json!({ "code": code }),
                    None => args.clone(),
                },
            }]
        }
        AcpEngineEvent::CompactionEnd {
            tokens_before,
            summary,
            outcome,
            error,
        } => {
            vec![session_info_update(&UnharnessedSessionMeta {
                compaction: Some(super::meta::UnharnessedCompactionMeta {
                    outcome: Some(outcome.wire().to_string()),
                    tokens_before: *tokens_before,
                    summary: summary.clone(),
                    error: error.clone(),
                }),
                ..Default::default()
            })]
        }
        AcpEngineEvent::ContextFold {
            block_id,
            run_id,
            refs,
            tokens_before,
            tokens_after,
            gain,
        } => {
            vec![session_info_update(&UnharnessedSessionMeta {
                context_fold: Some(super::meta::UnharnessedContextFoldMeta {
                    block_id: block_id.clone(),
                    run_id: run_id.clone(),
                    refs: refs.clone(),
                    tokens_before: *tokens_before,
                    tokens_after: *tokens_after,
                    gain: *gain,
                }),
                ..Default::default()
            })]
        }
        AcpEngineEvent::ContextNudge { band, text } => {
            vec![session_info_update(&UnharnessedSessionMeta {
                context_nudge: Some(super::meta::UnharnessedContextNudgeMeta {
                    band: *band,
                    text: text.clone(),
                }),
                ..Default::default()
            })]
        }
        AcpEngineEvent::ContextCompactionRequest { band, escalation } => {
            vec![session_info_update(&UnharnessedSessionMeta {
                context_compaction_request: Some(
                    super::meta::UnharnessedContextCompactionRequestMeta {
                        band: *band,
                        escalation: *escalation,
                    },
                ),
                ..Default::default()
            })]
        }

        AcpEngineEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
        } => {
            let text = tool_result_text(result);
            let rich = if tool_name == IPYTHON_TOOL_NAME {
                ipython_rich_output(result)
            } else {
                None
            };
            vec![AcpSessionUpdate::ToolCallUpdate {
                tool_call_id: tool_call_id.clone(),
                status: Some(if *is_error {
                    AcpToolStatus::Failed
                } else {
                    AcpToolStatus::Completed
                }),
                content: text.map(|text| vec![ToolCallContent::new(text)]),
                meta: rich.map(|rich| {
                    super::meta::unharnessed_meta(&super::meta::UnharnessedSessionMeta {
                        ipython: Some(rich),
                        ..Default::default()
                    })
                }),
            }]
        }
    }
}

/// A `session_info_update` carrying one namespaced payload.
fn session_info_update(meta: &UnharnessedSessionMeta) -> AcpSessionUpdate {
    AcpSessionUpdate::SessionInfoUpdate {
        meta: super::meta::unharnessed_meta(meta),
    }
}

/// Extract the text of a tool result: a plain string, an `output` field, or
/// joined text blocks of a `content` array. Rich media has no text form and
/// yields `None`.
fn tool_result_text(result: &Value) -> Option<String> {
    if let Some(text) = result.as_str() {
        return Some(text.to_string());
    }
    let object = result.as_object()?;
    if let Some(output) = object.get("output").and_then(Value::as_str) {
        return Some(output.to_string());
    }
    let content = object.get("content")?.as_array()?;
    let parts: Vec<&str> = content
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Rich kernel output that ACP has no content type for: media the cell loaded
/// into context plus the number of diffs it displayed, reported under the
/// `_meta` namespace. Attachment payloads are never inlined (ACP already
/// carries images as content blocks); the decoded byte length is reported
/// instead of a `bytes` field the kernel never sends.
fn ipython_rich_output(result: &Value) -> Option<Value> {
    let details = result.get("details")?.as_object()?;
    let attachments = details
        .get("attachments")
        .and_then(Value::as_array)
        .map_or_default(|attachments| {
            attachments
                .iter()
                .map(|attachment| {
                    let mut meta = serde_json::Map::new();
                    if let Some(mime_type) = attachment.get("mimeType").and_then(Value::as_str) {
                        meta.insert("mimeType".to_string(), json!(mime_type));
                    }
                    if let Some(path) = attachment.get("path").and_then(Value::as_str) {
                        meta.insert("path".to_string(), json!(path));
                    }
                    if let Some(data) = attachment.get("data").and_then(Value::as_str) {
                        meta.insert("bytes".to_string(), json!(base64_byte_length(data)));
                    }
                    Value::Object(meta)
                })
                .collect::<Vec<_>>()
        });
    let diff_count = details
        .get("diffs")
        .and_then(Value::as_array)
        .map(std::vec::Vec::len);
    // The exception a failed cell raised, for the panel to name it.
    let error_ename = details.get("errorEname").and_then(Value::as_str);
    if attachments.is_empty() && diff_count.is_none() && error_ename.is_none() {
        return None;
    }
    let mut rich = serde_json::Map::new();
    if !attachments.is_empty() {
        rich.insert("attachments".to_string(), Value::Array(attachments));
    }
    if let Some(diff_count) = diff_count {
        rich.insert("diffCount".to_string(), json!(diff_count));
    }
    if let Some(error_ename) = error_ename {
        rich.insert("errorEname".to_string(), json!(error_ename));
    }
    Some(Value::Object(rich))
}

/// Decoded byte length of a base64 payload.
fn base64_byte_length(data: &str) -> usize {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_or(0, |decoded| decoded.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update_values(event: &AcpEngineEvent) -> Vec<Value> {
        let mut state = MappingState::default();
        acp_updates_for_event(event, &mut state)
            .iter()
            .map(AcpSessionUpdate::to_bare_value)
            .collect()
    }

    fn full_turn() -> Vec<Value> {
        let mut state = MappingState::default();
        let events = [
            AcpEngineEvent::MessageStart {
                role: "assistant".into(),
            },
            AcpEngineEvent::AssistantDelta {
                thinking: true,
                delta: "hmm".into(),
            },
            AcpEngineEvent::AssistantDelta {
                thinking: false,
                delta: "hello".into(),
            },
            AcpEngineEvent::ToolExecutionStart {
                tool_call_id: "t1".into(),
                tool_name: "ipython".into(),
                args: json!({ "code": "1+1" }),
            },
            AcpEngineEvent::ToolExecutionEnd {
                tool_call_id: "t1".into(),
                tool_name: "ipython".into(),
                result: json!({ "output": "2" }),
                is_error: false,
            },
            AcpEngineEvent::MessageEnd {
                role: "assistant".into(),
            },
        ];
        events
            .iter()
            .flat_map(|event| {
                acp_updates_for_event(event, &mut state)
                    .iter()
                    .map(AcpSessionUpdate::to_bare_value)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn assistant_deltas_map_to_distinct_chunk_kinds() {
        let values = update_values(&AcpEngineEvent::AssistantDelta {
            thinking: true,
            delta: "think".into(),
        });
        assert_eq!(values[0]["sessionUpdate"], "agent_thought_chunk");
        let values = update_values(&AcpEngineEvent::AssistantDelta {
            thinking: false,
            delta: "say".into(),
        });
        assert_eq!(values[0]["sessionUpdate"], "agent_message_chunk");
    }

    #[test]
    fn empty_deltas_map_to_nothing() {
        let mut state = MappingState::default();
        state.start_assistant_message();
        let updates = acp_updates_for_event(
            &AcpEngineEvent::AssistantDelta {
                thinking: false,
                delta: String::new(),
            },
            &mut state,
        );
        assert_eq!(updates.len(), 0);
    }

    #[test]
    fn one_turn_yields_the_ts_frame_sequence() {
        let values = full_turn();
        let tags: Vec<&str> = values
            .iter()
            .map(|value| value["sessionUpdate"].as_str().expect("tagged"))
            .collect();
        assert_eq!(
            tags,
            vec![
                "agent_thought_chunk",
                "agent_message_chunk",
                "tool_call",
                "tool_call_update"
            ]
        );
        // The thought and the message share the turn's assistant message id.
        assert_eq!(values[0]["messageId"], "unharnessed-assistant-1");
        assert_eq!(values[1]["messageId"], "unharnessed-assistant-1");
        assert_eq!(values[2]["title"], "Python cell");
        assert_eq!(values[2]["rawInput"], json!({ "code": "1+1" }));
        assert_eq!(values[3]["status"], "completed");
        assert_eq!(values[3]["content"][0]["content"]["text"], "2");
    }

    #[test]
    fn second_turn_allocates_a_new_message_id() {
        let mut state = MappingState::default();
        for event in [
            AcpEngineEvent::MessageStart {
                role: "assistant".into(),
            },
            AcpEngineEvent::MessageEnd {
                role: "assistant".into(),
            },
            AcpEngineEvent::MessageStart {
                role: "assistant".into(),
            },
        ] {
            acp_updates_for_event(&event, &mut state);
        }
        assert_eq!(
            state.active_assistant_message_id.as_deref(),
            Some("unharnessed-assistant-2")
        );
    }

    #[test]
    fn failed_tool_result_reports_failed_status() {
        let mut state = MappingState::default();
        let updates = acp_updates_for_event(
            &AcpEngineEvent::ToolExecutionEnd {
                tool_call_id: "t9".into(),
                tool_name: "bash".into(),
                result: json!("boom"),
                is_error: true,
            },
            &mut state,
        );
        let value = updates[0].to_bare_value();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["status"], "failed");
        assert_eq!(value["content"][0]["content"]["text"], "boom");
    }

    #[test]
    fn ipython_rich_output_rides_under_the_namespace() {
        let mut state = MappingState::default();
        let result = json!({
            "output": "42",
            "details": {
                "attachments": [ { "mimeType": "image/png", "data": "QUJD" } ],
                "diffs": [ {}, {} ],
            },
        });
        let updates = acp_updates_for_event(
            &AcpEngineEvent::ToolExecutionEnd {
                tool_call_id: "t2".into(),
                tool_name: "ipython".into(),
                result,
                is_error: false,
            },
            &mut state,
        );
        let value = updates[0].to_bare_value();
        let meta = &value["_meta"]["unharnessed"]["ipython"];
        assert_eq!(meta["diffCount"], 2);
        assert_eq!(meta["attachments"][0]["mimeType"], "image/png");
        // "QUJD" decodes to 3 bytes ("ABC").
        assert_eq!(meta["attachments"][0]["bytes"], 3);
        assert!(meta["attachments"][0].get("data").is_none());
    }

    fn meta_of(value: &Value) -> Value {
        value["_meta"]["unharnessed"].clone()
    }

    #[test]
    fn compaction_maps_to_namespaced_meta() {
        let mut state = MappingState::default();
        let updates = acp_updates_for_event(
            &AcpEngineEvent::CompactionEnd {
                tokens_before: Some(1234),
                summary: Some("a summary".into()),
                outcome: CompactionEndOutcome::Ran,
                error: None,
            },
            &mut state,
        );
        let value = updates[0].to_bare_value();
        assert_eq!(value["sessionUpdate"], "session_info_update");
        assert_eq!(
            meta_of(&value)["compaction"],
            json!({ "outcome": "ran", "tokensBefore": 1234, "summary": "a summary" })
        );
        // A skipped compaction publishes its own outcome (this test used to
        // assert the bare `{}` — it pinned the very frame errors C3 is about,
        // where skipped, cancelled and failed were indistinguishable).
        let updates = acp_updates_for_event(
            &AcpEngineEvent::CompactionEnd {
                tokens_before: None,
                summary: None,
                outcome: CompactionEndOutcome::Skipped,
                error: Some("Auto-compaction skipped: nothing to summarize".into()),
            },
            &mut state,
        );
        assert_eq!(
            meta_of(&updates[0].to_bare_value())["compaction"],
            json!({
                "outcome": "skipped",
                "error": "Auto-compaction skipped: nothing to summarize",
            })
        );
    }

    /// errors C3, the frame half: a FAILED auto-compaction and a SKIPPED one
    /// are two different frames, and the failure carries its reason.
    ///
    /// Failure list (before the code):
    ///  1. the two payloads are byte-identical (`{tokensBefore: null,
    ///     summary: null}`), so no client can tell them apart — the state at
    ///     HEAD;
    ///  2. the failure's reason exists only in the durable outcome row and a
    ///     `stderr` line, so the frame says "something ended" and nothing else;
    ///  3. a `ran` compaction loses its result fields (the discriminator
    ///     replaces them instead of joining them);
    ///  4. `cancelled` collides with either of the other two.
    #[test]
    fn a_failed_compaction_is_distinguishable_from_a_skipped_one() {
        let mut state = MappingState::default();
        let failed = acp_updates_for_event(
            &AcpEngineEvent::CompactionEnd {
                tokens_before: None,
                summary: None,
                outcome: CompactionEndOutcome::Failed,
                error: Some("Auto-compaction failed: HTTP 429".into()),
            },
            &mut state,
        );
        let skipped = acp_updates_for_event(
            &AcpEngineEvent::CompactionEnd {
                tokens_before: None,
                summary: None,
                outcome: CompactionEndOutcome::Skipped,
                error: Some("Auto-compaction skipped: nothing to do".into()),
            },
            &mut state,
        );
        let cancelled = acp_updates_for_event(
            &AcpEngineEvent::CompactionEnd {
                tokens_before: None,
                summary: None,
                outcome: CompactionEndOutcome::Cancelled,
                error: Some("Compaction cancelled".into()),
            },
            &mut state,
        );
        let failed = meta_of(&failed[0].to_bare_value())["compaction"].clone();
        let skipped = meta_of(&skipped[0].to_bare_value())["compaction"].clone();
        let cancelled = meta_of(&cancelled[0].to_bare_value())["compaction"].clone();
        assert_ne!(failed, skipped, "a failure still renders a skip: {failed}");
        assert_ne!(
            failed, cancelled,
            "a failure still renders a cancel: {failed}"
        );
        assert_ne!(skipped, cancelled, "{skipped} vs {cancelled}");
        assert_eq!(failed["outcome"], "failed", "{failed}");
        assert_eq!(
            failed["error"], "Auto-compaction failed: HTTP 429",
            "{failed}"
        );
        assert_eq!(skipped["outcome"], "skipped", "{skipped}");
        assert_eq!(cancelled["outcome"], "cancelled", "{cancelled}");
        // 3: a ran compaction keeps its result AND its outcome.
        let ran = acp_updates_for_event(
            &AcpEngineEvent::CompactionEnd {
                tokens_before: Some(9),
                summary: Some("s".into()),
                outcome: CompactionEndOutcome::Ran,
                error: None,
            },
            &mut state,
        );
        let ran = meta_of(&ran[0].to_bare_value())["compaction"].clone();
        assert_eq!(ran["outcome"], "ran", "{ran}");
        assert_eq!(ran["tokensBefore"], 9, "{ran}");
        assert_eq!(ran["summary"], "s", "{ran}");
        assert!(ran.get("error").is_none(), "{ran}");
    }

    // D2a: the three dynamic-compaction events, once each, with their fields
    // under the namespace (failure list E1–E6 of the tranche).
    #[test]
    fn a_journaled_fold_maps_to_one_context_fold_update() {
        let values = update_values(&AcpEngineEvent::ContextFold {
            block_id: "b3".into(),
            run_id: "call_42".into(),
            refs: vec!["m00012".into(), "m00019".into()],
            tokens_before: 9_000,
            tokens_after: 400,
            gain: 8_600,
        });
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["sessionUpdate"], "session_info_update");
        assert_eq!(
            meta_of(&values[0])["context_fold"],
            json!({
                "blockId": "b3",
                // errors C5: the tool call id that produced the block, so two
                // folds in one turn are not two indistinguishable events.
                "runId": "call_42",
                "refs": ["m00012", "m00019"],
                "tokensBefore": 9_000,
                "tokensAfter": 400,
                "gain": 8_600,
            })
        );
        // No summary, no entry text: an event carries ids and counts only.
        let payload = meta_of(&values[0])["context_fold"].clone();
        assert_eq!(payload.as_object().map(serde_json::Map::len), Some(6));
    }

    #[test]
    fn a_nudge_maps_to_the_band_and_the_exact_text_only() {
        let values = update_values(&AcpEngineEvent::ContextNudge {
            band: 75,
            text: "the rendered nudge".into(),
        });
        assert_eq!(
            meta_of(&values[0])["context_nudge"],
            json!({ "band": 75, "text": "the rendered nudge" })
        );
    }

    #[test]
    fn the_forced_turn_event_distinguishes_an_escalation_from_a_command() {
        let escalation = update_values(&AcpEngineEvent::ContextCompactionRequest {
            band: Some(45),
            escalation: true,
        });
        assert_eq!(
            meta_of(&escalation[0])["context_compaction_request"],
            json!({ "band": 45, "escalation": true })
        );
        // A `/compact` below every band names no band at all.
        let command = update_values(&AcpEngineEvent::ContextCompactionRequest {
            band: None,
            escalation: false,
        });
        assert_eq!(
            meta_of(&command[0])["context_compaction_request"],
            json!({ "escalation": false })
        );
    }

    #[test]
    fn non_assistant_roles_map_to_nothing() {
        let values = update_values(&AcpEngineEvent::MessageStart {
            role: "user".into(),
        });
        assert_eq!(values.len(), 0);
    }
}
