//! The append concern (moved with its concern): the append family -
//! messages, retained variants, changes, compactions, customs,
//! attributions, session info/state - and the leaf/label mutators.
//!
//! `append_compression_block` (the journaled compression-block row) follows the
//! design of billion-context (MIT, github.com/ranxianglei/billion-context
//! @935d3ae); no code is ported.

use super::{
    format_iso_now, generate_id, AgentMessage, ChildUsageOrigin, EntryBase, FileEntry,
    SessionManager,
};

impl SessionManager {
    pub(crate) fn append_entry(&mut self, entry: FileEntry) -> std::io::Result<()> {
        self.invalidate_context_cache();
        let was_assistant = self.has_assistant_entry;
        let was_flushed = self.flushed;
        if matches!(
            entry,
            FileEntry::Message {
                message: AgentMessage::Assistant(_),
                ..
            }
        ) {
            self.has_assistant_entry = true;
        }
        self.file_entries.push(entry);
        let index = self.file_entries.len() - 1;
        if let Err(error) = self.persist_entry(index) {
            self.file_entries.pop();
            self.has_assistant_entry = was_assistant;
            self.flushed = was_flushed;
            return Err(error);
        }
        let entry = &self.file_entries[index];
        if let Some(window) = &mut self.window {
            window.append_entry(entry);
        }
        if let Some(id) = entry.id().map(str::to_string) {
            self.by_id.insert(id.clone(), index);
            self.leaf_id = Some(id);
        }
        // A newer durable row supersedes any retained-but-unpersisted tip
        // the served context was still reaching for.
        self.unpersisted_leaf_id = None;
        tracing::debug!(
            event = "session_appended",
            session_id = %self.session_id,
            kind = crate::session::manager_ext::entry_type(entry),
            entries = self.file_entries.len(),
        );
        Ok(())
    }

    /// The ONE place an entry ordinal is attributed: every durable row this
    /// manager writes takes its `seq` here, so refs are monotone, distinct
    /// and never reused (a row whose write failed still consumed its `seq`,
    /// which leaves a gap, never a collision).
    pub(crate) fn next_base(&mut self) -> EntryBase {
        let seq = self.next_seq;
        self.next_seq += 1;
        EntryBase {
            id: Some(if self.window.is_some() {
                uuid::Uuid::new_v4().to_string()
            } else {
                generate_id(&self.by_id)
            }),
            parent_id: self.leaf_id.clone(),
            timestamp: Some(format_iso_now()),
            seq: Some(seq),
            rest: uh_types::JsonMap::new(),
        }
    }

    /// Append a conversation message; returns the new entry id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails; the
    /// entry is not kept in the in-memory index.
    pub fn append_message(&mut self, message: AgentMessage) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::Message { message, base })?;
        Ok(id)
    }

    /// Append a conversation message with the TS `_appendEntry`
    /// retained-write contract (the `_agentEventQueue` subscriber arm): the
    /// loop already owns the row in live agent state, so a failed disk write
    /// keeps it in the live entries (and the served context) too — the two
    /// stores stay in sync — and the error surfaces for logging only. Only
    /// the durable leaf/id index is withheld until the write succeeds, so a
    /// later row never parents to an id that is absent on disk.
    /// [`Self::append_message`] stays strict for callers that roll back on
    /// failure.
    pub fn append_message_retained(
        &mut self,
        message: AgentMessage,
    ) -> (String, Option<std::io::Error>) {
        self.invalidate_context_cache();
        if matches!(message, AgentMessage::Assistant(_)) {
            self.has_assistant_entry = true;
        }
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.file_entries.push(FileEntry::Message { message, base });
        let index = self.file_entries.len() - 1;
        let write_error = self.persist_entry(index).err();
        // The row stays in `file_entries` (the retained/live-store contract),
        // but the durable tip and id index must not name a row that never
        // reached disk: a later row would parent to a missing id and a
        // `flush_now` short-circuit could never heal the gap. Hold both back
        // to the last successful write; the next append parents there.
        if write_error.is_none() {
            let entry = &self.file_entries[index];
            if let Some(window) = &mut self.window {
                window.append_entry(entry);
            }
            if let Some(id) = entry.id().map(str::to_string) {
                self.by_id.insert(id.clone(), index);
                self.leaf_id = Some(id);
            }
            self.unpersisted_leaf_id = None;
        } else {
            // Keep the row in the served context even though it is not a
            // durable parent: `active_context` walks from this id, while
            // `next_base` still uses the durable `leaf_id` above.
            self.unpersisted_leaf_id = Some(id.clone());
        }
        (id, write_error)
    }

    /// Append a thinking-level change; returns the new entry id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_thinking_level_change(
        &mut self,
        thinking_level: &str,
    ) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::ThinkingLevelChange {
            payload: uh_types::session::ThinkingLevelChangeEntry {
                thinking_level: thinking_level.to_string(),
            },
            base,
        })?;
        Ok(id)
    }

    /// Append a service-tier change; returns the new entry id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_service_tier_change(
        &mut self,
        service_tier: Option<uh_types::ai::ServiceTier>,
    ) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::ServiceTierChange {
            payload: uh_types::session::ServiceTierChangeEntry { service_tier },
            base,
        })?;
        Ok(id)
    }

    /// Append a model change; returns the new entry id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_model_change(
        &mut self,
        provider: &str,
        model_id: &str,
    ) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::ModelChange {
            payload: uh_types::session::ModelChangeEntry {
                provider: provider.to_string(),
                model_id: model_id.to_string(),
            },
            base,
        })?;
        Ok(id)
    }

    /// `appendCompaction`: persist the compaction record. The full typed
    /// payload is stored (TS keeps `details`, `fromHook`,
    /// `customInstructions`, `usage`, and `harnessDigest` on the durable
    /// row; later compactions and branch summarization read them back).
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_compaction(
        &mut self,
        payload: uh_types::session::CompactionEntry,
    ) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::Compaction { payload, base })?;
        Ok(id)
    }

    /// Append a custom entry; returns the new entry id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_custom_entry(
        &mut self,
        custom_type: &str,
        data: Option<serde_json::Value>,
    ) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::Custom {
            payload: uh_types::session::CustomEntry {
                custom_type: custom_type.to_string(),
                data,
                rest: serde_json::Map::default(),
            },
            base,
        })?;
        Ok(id)
    }

    /// Journal a compression block: the row a rebuild reads to mask its
    /// coverage. The payload is the typed block, so the block travels with
    /// the session (resume, fork, compaction) instead of a side store.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_compression_block(
        &mut self,
        block: &crate::context::CompressionBlock,
    ) -> std::io::Result<String> {
        let data = block.to_payload().map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
        })?;
        self.append_custom_entry(crate::context::COMPRESSION_BLOCK, Some(data))
    }

    /// Journal a block transition (`expanded` / `retired`): a block is never
    /// mutated in place, so the whole history of a block stays readable.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_compression_block_state(
        &mut self,
        state: &crate::context::CompressionBlockState,
    ) -> std::io::Result<String> {
        let data = state.to_payload().map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
        })?;
        self.append_custom_entry(crate::context::COMPRESSION_BLOCK_STATE, Some(data))
    }

    /// Append a custom message entry (compaction notices, prompts).
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_custom_message(
        &mut self,
        custom_type: &str,
        content: uh_types::ai::UserContent,
        display: bool,
        details: Option<serde_json::Value>,
    ) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::CustomMessage {
            payload: uh_types::session::CustomMessageEntry {
                custom_type: custom_type.to_string(),
                content,
                details,
                display,
                rest: serde_json::Map::default(),
            },
            base,
        })?;
        Ok(id)
    }

    /// Append a best-effort disclosure row: a failed disk write keeps the
    /// entry in the live entries (the TS `_unpersistedOutcomes` guarantee —
    /// context rebuilds must not drop the disclosure; the gap-bridged usage
    /// walk tolerates the missing line on reload). The durable leaf/id index
    /// is withheld until the write succeeds. The write error surfaces for
    /// logging only.
    pub fn append_custom_message_retained(
        &mut self,
        custom_type: &str,
        content: uh_types::ai::UserContent,
        display: bool,
        details: Option<serde_json::Value>,
    ) -> (String, Option<std::io::Error>) {
        self.invalidate_context_cache();
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.file_entries.push(FileEntry::CustomMessage {
            payload: uh_types::session::CustomMessageEntry {
                custom_type: custom_type.to_string(),
                content,
                details,
                display,
                rest: serde_json::Map::default(),
            },
            base,
        });
        let index = self.file_entries.len() - 1;
        let write_error = self.persist_entry(index).err();
        // A disclosure row must stay reachable in memory even when the
        // durable append fails: a context rebuild walks from this leaf and
        // would otherwise drop the outcome the operator was told about.
        // This keeps the pre-existing disclosure contract pinned by
        // `record_survives_a_failed_disk_write`; the ordinary-message
        // append path above keeps the stricter durable-leaf rule.
        let entry = &self.file_entries[index];
        if let Some(window) = &mut self.window {
            window.append_entry(entry);
        }
        self.by_id.insert(id.clone(), index);
        self.leaf_id = Some(id.clone());
        self.unpersisted_leaf_id = None;
        (id, write_error)
    }

    /// Fold child usage into the target assistant message and record the
    /// attribution entry.
    ///
    /// # Errors
    ///
    /// Returns an invalid-input error when the target assistant message
    /// entry is missing, or the underlying I/O error when the durable
    /// append fails.
    pub fn append_child_usage_attribution(
        &mut self,
        target_id: &str,
        child_usage: uh_types::ai::Usage,
        aggregate_usage: uh_types::ai::Usage,
        origin: Option<ChildUsageOrigin>,
    ) -> std::io::Result<String> {
        let target_index = self.by_id.get(target_id).copied().filter(|&index| {
            matches!(
                self.file_entries[index],
                FileEntry::Message {
                    message: AgentMessage::Assistant(_),
                    ..
                }
            )
        });
        let target_index = target_index.ok_or_else(|| {
            // TS `appendChildUsageAttribution` throws the same text; the
            // caller treats a failed append as recoverable bookkeeping.
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Assistant message entry {target_id} not found"),
            )
        })?;
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::ChildUsageAttributed {
            payload: uh_types::session::ChildUsageAttributionEntry {
                target_id: target_id.to_string(),
                child_usage,
                aggregate_usage,
                origin,
            },
            base,
        })?;
        // The fold rewrites the target assistant row's usage, which the
        // context estimate reads: drop the memoized context.
        self.invalidate_context_cache();
        // Fold only after the durable append: a failed write must not leave
        // phantom usage for a later rewrite to persist.
        if let FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        } = &mut self.file_entries[target_index]
        {
            assistant.usage = aggregate_usage;
        }
        Ok(id)
    }

    /// Append a session-info row (the session name); returns the new entry
    /// id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_session_info(&mut self, name: &str) -> std::io::Result<String> {
        let base = self.next_base();
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::SessionInfo {
            payload: uh_types::session::SessionInfoEntry {
                name: Some(name.trim().to_string()),
            },
            base,
        })?;
        Ok(id)
    }
    /// Move the leaf (used by branch/branchWithSummary).
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    pub(crate) fn set_leaf_id(&mut self, leaf_id: Option<&str>) {
        self.invalidate_context_cache();
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.leaf_id = leaf_id.map(str::to_string);
        self.unpersisted_leaf_id = None;
    }

    /// Apply a label entry to the label index (last label wins).
    pub(crate) fn apply_label_entry(&mut self, target_id: &str, label: Option<&str>) {
        if let Some(label) = label {
            self.labels_by_id
                .insert(target_id.to_string(), label.to_string());
        } else {
            self.labels_by_id.remove(target_id);
        }
    }
}
