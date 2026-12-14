//! The manager unit battery (moved with its concern): the persistence
//! bootstrap rule, the crash-repair resume, the ISO round-trip, and the
//! fork contract (copy, torn-tail, cycles, rejection rows).

use super::*;

#[test]
fn failed_retained_write_stays_in_the_served_context() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let user = |text: &str| {
        uh_types::session::AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    };
    let assistant = uh_types::session::AgentMessage::Assistant(uh_types::ai::AssistantMessage {
        content: vec![],
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_types::ai::Usage::default(),
        stop_reason: uh_types::ai::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    });
    let mut manager = SessionManager::persisted(tmp.path(), &sessions);
    manager.append_message(assistant).unwrap();
    manager.flush_now().unwrap();
    let file = manager.get_session_file().unwrap().to_path_buf();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let (_, error) = manager.append_message_retained(user("retained after the failed write"));
    assert!(error.is_some(), "the durable write failed");
    // The production read path (`active_context` -> `get_leaf_id`) must still
    // see the row; rebuilding from the failed row's own id would not pin this.
    let context = manager.active_context();
    assert!(
        context.messages.iter().any(|message| matches!(
            message,
            uh_types::session::AgentMessage::User(user) if user.content.text() == "retained after the failed write"
        )),
        "the retained row stays in the served context after a failed write"
    );
    assert!(
        manager.get_leaf_id() != manager.file_entries.last().and_then(super::FileEntry::id),
        "the durable tip is still the last successful write"
    );
    // A later successful strict append advances the durable tip and must
    // supersede the unpersisted marker; otherwise the served context stays
    // frozen on the old failed branch.
    std::fs::remove_dir(&file).unwrap();
    std::fs::write(&file, "").unwrap();
    manager.append_thinking_level_change("high").unwrap();
    let context = manager.active_context();
    assert!(
        !context.messages.iter().any(|message| matches!(
            message,
            uh_types::session::AgentMessage::User(user)
                if user.content.text() == "retained after the failed write"
        )),
        "a newer durable row supersedes the unpersisted tip"
    );
}

#[test]
fn a_failed_custom_retained_write_withholds_the_durable_leaf() {
    // Mirror of `failed_retained_write_stays_in_the_served_context` for the
    // custom-message arm: the row stays served in memory, but the durable
    // tip must not name it (the next row would parent to a missing id).
    let tmp = tempfile::tempdir().unwrap();
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let assistant = uh_types::session::AgentMessage::Assistant(uh_types::ai::AssistantMessage {
        content: vec![],
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_types::ai::Usage::default(),
        stop_reason: uh_types::ai::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    });
    let mut manager = SessionManager::persisted(tmp.path(), &sessions);
    manager.append_message(assistant).unwrap();
    manager.flush_now().unwrap();
    let file = manager.get_session_file().unwrap().to_path_buf();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let (id, error) = manager.append_custom_message_retained(
        "operator_note",
        uh_types::ai::UserContent::Text("kept in memory".to_string()),
        true,
        None,
    );
    assert!(error.is_some(), "the durable write failed");
    assert!(
        manager.get_leaf_id() != Some(id.as_str()),
        "the durable tip is not the unpersisted row"
    );
    let context = manager.active_context();
    assert!(
        context.messages.iter().any(|message| matches!(
            message,
            uh_types::session::AgentMessage::Custom(custom) if custom.custom_type == "operator_note"
        )),
        "the disclosure stays in the served context"
    );
    // `flush_now` retries the retained row (it must not be cleared as
    // persisted): with the file restored it becomes the durable tip.
    std::fs::remove_dir(&file).unwrap();
    std::fs::write(&file, "").unwrap();
    manager.flush_now().unwrap();
    assert_eq!(manager.get_leaf_id(), Some(id.as_str()));
}

#[test]
fn generated_entry_ids_are_unique_and_link_to_previous_entry() {
    let mut manager = SessionManager::in_memory(Path::new("/tmp"));
    let mut previous = None;
    for _ in 0..1_000 {
        let id = manager.append_custom_entry("test", None).unwrap();
        let entry = manager.get_all_entries().last().unwrap();
        assert_eq!(entry.id(), Some(id.as_str()));
        assert_eq!(entry.parent_id(), previous.as_deref());
        assert_eq!(id.len(), 8);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        previous = Some(id);
    }
    assert_eq!(manager.by_id.len(), 1_000);
    assert_eq!(manager.get_leaf_id(), previous.as_deref());
}

/// The durable compaction line is the full TS `CompactionEntry` record:
/// `fromHook: false` is present (never a missing key), and the details
/// and usage ride along.
#[test]
fn append_compaction_serializes_the_full_ts_record() {
    let tmp = tempfile::tempdir().unwrap();
    let mut manager = SessionManager::in_memory(tmp.path());
    manager
        .append_compaction(uh_types::session::CompactionEntry {
            summary: "the overflow summary".to_string(),
            first_kept_entry_id: "e4".to_string(),
            tokens_before: 214,
            details: Some(serde_json::json!({
                "readFiles": [],
                "modifiedFiles": [],
            })),
            from_hook: Some(false),
            custom_instructions: None,
            usage: Some(uh_types::ai::Usage {
                input: 20,
                output: 10,
                cache_read: 80,
                cache_write: 0,
                total_tokens: 110,
                cost: uh_types::ai::UsageCost::default(),
            }),
            harness_digest: None,
            harness_state_fingerprint: None,
        })
        .unwrap();
    let line = serialize_entry(
        manager
            .get_entries()
            .iter()
            .rev()
            .find(|entry| matches!(entry, FileEntry::Compaction { .. }))
            .expect("compaction entry appended"),
    );
    assert!(line.contains("\"fromHook\":false"));
    assert!(line.contains("\"tokensBefore\":214"));
    assert!(line.contains("\"usage\":"));
}

#[test]
fn persist_appends_after_first_assistant() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    // Pre-model entries are not flushed until an assistant message exists.
    let first = manager.append_thinking_level_change("high");
    assert!(!manager.get_session_file().unwrap().exists());
    manager
        .append_message(AgentMessage::Assistant(uh_types::ai::AssistantMessage {
            content: vec![],
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            model: "gpt-4".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: uh_types::ai::Usage::default(),
            stop_reason: uh_types::ai::StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    let file = manager.get_session_file().unwrap().to_path_buf();
    assert!(file.exists());
    // The assistant append rewrote the whole file, including the earlier entry.
    let content = std::fs::read_to_string(&file).unwrap();
    assert!(content.contains("thinking_level_change"));
    assert!(content.contains("gpt-4"));
    assert_eq!(
        manager.get_leaf_id(),
        Some(manager.get_entries().last().and_then(|e| e.id()).unwrap())
    );
    let _ = first;
}

#[test]
fn open_repairs_and_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    let assistant = AgentMessage::Assistant(uh_types::ai::AssistantMessage {
        content: vec![],
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        model: "gpt-x".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_types::ai::Usage::default(),
        stop_reason: uh_types::ai::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    });
    manager.append_message(assistant).unwrap();
    let file = manager.get_session_file().unwrap().to_path_buf();
    // Simulate crash damage: torn tail (no trailing newline).
    let content = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, content.trim_end()).unwrap();
    let reopened = SessionManager::open(tmp.path(), &dir, &file);
    // The header is excluded, and so is the ordinal reservation the writer
    // journals before the first attribution (W17): the payload rows are the
    // assistant row alone.
    let entries = reopened.get_entries();
    let payload: Vec<&FileEntry> = entries
        .iter()
        .filter(|entry| crate::session::seq_watermark_through(entry).is_none())
        .collect();
    assert_eq!(payload.len(), 1);
    assert!(matches!(
        payload[0],
        FileEntry::Message {
            message: AgentMessage::Assistant(_),
            ..
        }
    ));
    assert_eq!(reopened.get_session_id(), manager.get_session_id());
}

#[test]
fn iso_format_round_trips() {
    let stamp = format_iso(1_704_067_200_012);
    assert_eq!(stamp, "2024-01-01T00:00:00.012Z");
    assert_eq!(super::super::timestamp_to_millis(&stamp), 1_704_067_200_012);
}

/// TS `forkFrom`: the fork copies the source branch into a fresh
/// session file under the target cwd, parented at the source; the
/// source's `git_state` rows drop out and their children re-link to
/// the nearest kept ancestor.
#[test]
fn fork_from_copies_the_branch_under_a_fresh_header() {
    let tmp = tempfile::tempdir().unwrap();
    let source_cwd = tmp.path().join("source-project");
    let source_dir = tmp.path().join("source-sessions");
    std::fs::create_dir_all(&source_cwd).unwrap();
    let mut source = SessionManager::persisted(&source_cwd, &source_dir);
    source
        .append_message(AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text("original question".to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    let user_id = source.get_leaf_id().unwrap().to_string();
    let assistant = AgentMessage::Assistant(uh_types::ai::AssistantMessage {
        content: vec![],
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        model: "gpt-x".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_types::ai::Usage::default(),
        stop_reason: uh_types::ai::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    });
    source.append_message(assistant).unwrap();
    let assistant_id = source.get_leaf_id().unwrap().to_string();
    // A git_state row: dropped by the fork, its child re-linked.
    // The row goes through the manager's single attribution point, like
    // every row a real writer produces (id, parent, seq).
    let git_state_base = source
        .next_base()
        .expect("the fixture is far from the ref ceiling");
    source
        .append_entry(FileEntry::GitState {
            payload: uh_types::session::GitStateEntry {
                git: GitContext::default(),
            },
            base: git_state_base,
        })
        .unwrap();
    source
        .append_custom_entry("after-git-state", Some(serde_json::json!({ "keep": true })))
        .unwrap();
    let trailing_id = source.get_leaf_id().unwrap().to_string();
    let source_file = source.get_session_file().unwrap().to_path_buf();

    // Fork into a different project root.
    let target_cwd = tmp.path().join("target-project");
    let target_dir = tmp.path().join("target-sessions");
    let forked = SessionManager::fork_from(&source_file, &target_cwd, &target_dir)
        .expect("fork copies the file");
    let fork_file = forked.get_session_file().unwrap().to_path_buf();
    assert!(fork_file.exists(), "the fork file landed on disk");
    assert!(fork_file != source_file, "the fork is a new session file");
    assert!(
        fork_file.starts_with(&target_dir),
        "the fork file lives in the target session dir"
    );

    // Fresh header: new id, target cwd, source as parentSession.
    let header = forked.get_header().unwrap();
    assert_ne!(header.id, source.get_session_id());
    assert_eq!(header.cwd, target_cwd.display().to_string());
    assert_eq!(
        header.parent_session.as_deref(),
        Some(source_file.display().to_string().as_str())
    );

    // The branch copied: the user + assistant rows survive with the
    // same ids; the git_state row is gone; its child re-linked to the
    // git_state's parent (the assistant row).
    let entries = forked.get_all_entries();
    assert!(entries
        .iter()
        .any(|entry| entry.id() == Some(user_id.as_str())));
    assert!(entries
        .iter()
        .any(|entry| entry.id() == Some(assistant_id.as_str())));
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, FileEntry::GitState { .. })),
        "git_state rows drop out of the fork"
    );
    let trailing = entries
        .iter()
        .find(|entry| entry.id() == Some(trailing_id.as_str()))
        .expect("the git_state child copied");
    assert_eq!(trailing.parent_id(), Some(assistant_id.as_str()));

    // The fork continues from the copied branch and the copy is durable.
    let before = std::fs::read_to_string(&fork_file).unwrap();
    let trailing_line = before
        .lines()
        .find(|line| line.contains(&trailing_id))
        .expect("the copied rows are on disk");
    assert!(trailing_line.contains("\"keep\":true"));
    let mut forked = forked;
    forked
        .append_message(AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text("follow up".to_string()),
            timestamp: 1,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    let after = std::fs::read_to_string(&fork_file).unwrap();
    assert!(after.contains("follow up"), "appends extend the fork file");
    assert!(after.lines().count() > before.lines().count());
}

/// The fork is a read-only copy: a source with a torn tail (an
/// in-progress append by a live writer) is copied with the torn row
/// skipped, and the source file itself stays byte-identical — repairing
/// would rewrite (and truncate) the live source.
#[test]
fn fork_from_never_rewrites_the_source() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("torn.jsonl");
    let content = "{\"type\":\"session\",\"version\":3,\"id\":\"torn-head\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}\n{\"type\":\"custom\",\"customType\":\"kept\",\"data\":{},\"id\":\"keep1\",\"parentId\":null,\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"seq\":1}\n{\"type\":\"custo";
    std::fs::write(&file, content).unwrap();
    let target_dir = tmp.path().join("fork-sessions");
    let forked = SessionManager::fork_from(&file, tmp.path(), &target_dir)
        .expect("the torn tail is skipped, not fatal");
    // The source is untouched, torn tail and all.
    assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
    let entries = forked.get_all_entries();
    assert!(
        entries.iter().any(|entry| entry.id() == Some("keep1")),
        "the complete rows copied"
    );
}

/// Malformed-but-parseable `git_state` parents can form a cycle (a's
/// dropped parent is b, b's is a): the fork's parent walk terminates at
/// the first repeated id instead of looping forever.
#[test]
fn fork_from_terminates_on_cyclic_git_state_parents() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    // A hand-written source: a valid header, two git_state rows that
    // parent at each other, and a surviving custom row under one of them.
    let file = dir.join("cyclic.jsonl");
    let header = "{\"type\":\"session\",\"version\":3,\"id\":\"cyc-head\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}";
    let git_a = "{\"type\":\"git_state\",\"git\":{},\"id\":\"cyc01\",\"parentId\":\"cyc02\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"seq\":2}";
    let git_b = "{\"type\":\"git_state\",\"git\":{},\"id\":\"cyc02\",\"parentId\":\"cyc01\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"seq\":3}";
    let custom = "{\"type\":\"custom\",\"customType\":\"survivor\",\"data\":{},\"id\":\"cyc03\",\"parentId\":\"cyc01\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"seq\":4}";
    std::fs::write(&file, format!("{header}\n{git_a}\n{git_b}\n{custom}\n")).unwrap();

    let target_dir = tmp.path().join("fork-sessions");
    let forked = SessionManager::fork_from(&file, tmp.path(), &target_dir)
        .expect("the cycle terminates and the fork completes");
    let entries = forked.get_all_entries();
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, FileEntry::GitState { .. })),
        "the git_state rows dropped"
    );
    let survivor = entries
        .iter()
        .find(|entry| entry.id() == Some("cyc03"))
        .expect("the surviving custom row copied");
    // The cycle consists entirely of dropped git_state rows, so there is
    // no kept ancestor to re-link to: the survivor is re-rooted rather
    // than parented to a dropped id that the fork does not contain. This
    // was previously asserted as `parent_id() == Some("cyc01")`, pinning
    // the bug where the child became unreachable from any root on reload.
    assert_eq!(survivor.parent_id(), None);
    // Reachability is the contract: a child parented to a dropped id is
    // not on the branch, so `get_branch` would lose it (and its
    // descendants) from every read path.
    assert!(
        forked
            .get_branch(None)
            .iter()
            .any(|entry| entry.id() == Some("cyc03")),
        "the re-rooted survivor is reachable from the fork's active branch"
    );
}

/// TS `forkFrom`'s failure contract: the loader (TS
/// `loadEntriesFromFile` -> `finalizeLoadedEntries`) returns no entries
/// for a missing file, an empty file, AND a file without a valid leading
/// header, so all three shapes take the "empty or invalid" arm (the
/// no-header error stays as TS-faithful defense-in-depth — its own
/// `forkFrom` finds the header only after the same finalize).
#[test]
fn fork_from_rejects_empty_and_headerless_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty.jsonl");
    std::fs::write(&empty, "").unwrap();
    let error = SessionManager::fork_from(&empty, tmp.path(), &tmp.path().join("sessions"))
        .err()
        .expect("fork rejects an empty source");
    assert_eq!(
        error,
        format!(
            "Cannot fork: source session file is empty or invalid: {}",
            empty.display()
        )
    );
    let headerless = tmp.path().join("headerless.jsonl");
    std::fs::write(
        &headerless,
        "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[],\"timestamp\":0},\"id\":\"aaaa1\",\"parentId\":null}\n",
    )
    .unwrap();
    let error = SessionManager::fork_from(&headerless, tmp.path(), &tmp.path().join("sessions"))
        .err()
        .expect("fork rejects a headerless source");
    assert_eq!(
        error,
        format!(
            "Cannot fork: source session file is empty or invalid: {}",
            headerless.display()
        ),
        "the loader finalizes a headerless file to zero entries"
    );
    let missing = tmp.path().join("absent.jsonl");
    let error = SessionManager::fork_from(&missing, tmp.path(), &tmp.path().join("sessions"))
        .err()
        .expect("fork rejects a missing source");
    assert!(error.starts_with("Cannot fork: source session file is empty or invalid:"));
}

#[test]
fn fork_from_rejects_a_non_regular_source() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_source = tmp.path().join("not-a-session");
    std::fs::create_dir_all(&dir_source).unwrap();
    let error = SessionManager::fork_from(&dir_source, tmp.path(), &tmp.path().join("sessions"))
        .err()
        .expect("fork rejects a non-regular source");
    assert_eq!(
        error,
        format!(
            "Cannot fork: source session file is not a regular file: {}",
            dir_source.display()
        )
    );
}

// ---------------------------------------------------------------------------
// Entry refs (`seq`): the pre-written failure list this battery pins.
//
// (a) two appends share an ordinal, or hand one out out of order;
// (b) a reload renumbers rows (a ref read before the reopen names another
//     row after it);
// (c) a session whose rows carry no `seq` loads with invented refs instead
//     of being refused.
// ---------------------------------------------------------------------------

fn ref_assistant() -> AgentMessage {
    AgentMessage::Assistant(uh_types::ai::AssistantMessage {
        content: vec![],
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_types::ai::Usage::default(),
        stop_reason: uh_types::ai::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    })
}

fn ref_user(text: &str) -> AgentMessage {
    AgentMessage::User(uh_types::ai::UserMessage {
        content: uh_types::ai::UserContent::Text(text.to_string()),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })
}

#[test]
fn appends_attribute_distinct_increasing_seqs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    let first = manager.append_message(ref_user("one")).unwrap();
    let second = manager.append_message(ref_user("two")).unwrap();
    manager.append_model_change("openai", "m").unwrap();
    // The writer journals its ordinal reservation before the first content
    // row (W17 J1), so the file opens with a `seq_watermark` row that owns a
    // bookkeeping ordinal. It is not content: the payload refs are still dense
    // and start at m00001.
    let payload = |entry: &&FileEntry| crate::session::seq_watermark_through(entry).is_none();
    let seqs: Vec<Option<u64>> = manager
        .get_entries()
        .iter()
        .filter(payload)
        .map(FileEntry::seq)
        .collect();
    assert_eq!(seqs, vec![Some(1), Some(2), Some(3)]);
    let by_id: Vec<Option<String>> = manager
        .get_entries()
        .iter()
        .filter(payload)
        .map(uh_types::session::FileEntry::ref_id)
        .collect();
    assert_eq!(
        by_id,
        vec![
            Some("m00001".to_string()),
            Some("m00002".to_string()),
            Some("m00003".to_string())
        ]
    );
    assert_ne!(first, second);
}

#[test]
fn reload_keeps_every_seq_and_continues_above_the_highest() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    manager.append_message(ref_user("one")).unwrap();
    manager.append_message(ref_assistant()).unwrap();
    let file = manager.get_session_file().unwrap().to_path_buf();
    let before: Vec<Option<u64>> = manager.get_entries().iter().map(FileEntry::seq).collect();
    let mut reopened = SessionManager::open(tmp.path(), &dir, &file);
    let after: Vec<Option<u64>> = reopened.get_entries().iter().map(FileEntry::seq).collect();
    assert_eq!(before, after, "a reload renumbers nothing");
    reopened.append_message(ref_assistant()).unwrap();
    assert_eq!(
        reopened.get_entries().last().and_then(FileEntry::seq),
        Some(3),
        "the next append continues above the highest ref on disk"
    );
}

#[test]
fn a_session_without_seqs_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("pre-ref.jsonl");
    std::fs::write(
        &file,
        concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"old\",\"cwd\":\"/tmp\",\"timestamp\":\"2024-01-01T00:00:00.000Z\"}\n",
            "{\"type\":\"message\",\"id\":\"e1\",\"parentId\":null,\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\",\"timestamp\":0}}\n"
        ),
    )
    .unwrap();
    let error = super::load_entries_from_file(&file, false)
        .expect_err("a session without refs is refused, never loaded");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        error.to_string().contains("entry e1 has no seq"),
        "the refusal names the offending entry: {error}"
    );
}

// ---------------------------------------------------------------------------
// Suffix-blind allocation and the ordinal reservation.
//
// (a) a windowed resume allocates a block id from the retained suffix, so the
//     file ends up with two rows claiming `b1`; a `decompress b1` then
//     unmasks the stale block and a `retired b1` disables the wrong one
//     (B2);
// (b) crash repair drops the rows above the highest surviving `seq`, so a
//     resumed session re-issues an ordinal a summary already quotes (S1).
// ---------------------------------------------------------------------------

fn test_block(block_id: &str, coverage: &[&str]) -> crate::context::CompressionBlock {
    crate::context::CompressionBlock::new(
        block_id,
        "r1",
        0,
        "setup",
        "what happened",
        coverage.iter().map(|id| (*id).to_string()).collect(),
        6_000,
    )
}

#[test]
fn the_next_block_id_sees_the_rows_before_the_retained_suffix() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    manager.append_message(ref_user("one")).unwrap();
    manager
        .append_compression_block(&test_block("b1", &["m1"]))
        .unwrap();
    manager.append_message(ref_assistant()).unwrap();
    // A windowed resume keeps the rows from the last compaction row on: the
    // `b1` row is off-memory while the file still holds it. (adopt_entries is
    // the same in-memory replacement the windowed open performs.)
    manager.adopt_entries(Vec::new());
    assert!(
        manager.get_entries().is_empty(),
        "the retained suffix must not hold the block row"
    );
    assert_eq!(
        manager.next_compression_block_id(),
        "b2",
        "allocation must fold the file, not just the retained suffix"
    );
}

/// J7 — the whole-file scan behind the block-id allocator is memoized by file
/// length: a `compress` whose batch is refused never touches the file, so the
/// retry must not pay a full parse to learn the same number.
#[test]
fn the_block_id_scan_is_memoized_by_file_length() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    manager.append_message(ref_assistant()).unwrap();
    manager
        .append_compression_block(&test_block("b1", &["m1"]))
        .unwrap();
    let file = manager.get_session_file().unwrap().to_path_buf();
    assert_eq!(manager.next_compression_block_id(), "b2");
    // The same LENGTH, a different claim: only a re-parse could see `b7`.
    let content = std::fs::read_to_string(&file).unwrap();
    let rewritten = content.replace("\"blockId\":\"b1\"", "\"blockId\":\"b7\"");
    assert_eq!(rewritten.len(), content.len(), "the edit keeps the length");
    std::fs::write(&file, &rewritten).unwrap();
    assert_eq!(
        manager.next_compression_block_id(),
        "b2",
        "the memo answers for an unchanged length instead of re-parsing"
    );
    // A length change invalidates it: the scan runs again and sees `b7`.
    std::fs::write(&file, format!("{rewritten}\n")).unwrap();
    assert_eq!(manager.next_compression_block_id(), "b8");
}

#[test]
fn crash_repair_never_reuses_a_reserved_ordinal() {
    // Fails before W17: a session shorter than one reservation chunk journaled
    // no watermark at all (the first claim waited for ordinal 64), so a repair
    // that dropped the tail seeded `next_seq` from the highest SURVIVING row and
    // handed the dropped ordinal out again.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    // The bootstrap rule defers the first writes until an assistant row
    // exists; without one nothing would reach the file.
    manager.append_message(ref_assistant()).unwrap();
    // Five rows: far below the chunk boundary that used to gate the first claim.
    for index in 0..5 {
        manager
            .append_message(ref_user(&format!("turn {index}")))
            .unwrap();
    }
    let file = manager.get_session_file().unwrap().to_path_buf();
    let content = std::fs::read_to_string(&file).unwrap();
    let reservation = content
        .lines()
        .filter_map(|line| serde_json::from_str::<FileEntry>(line).ok())
        .filter_map(|entry| crate::session::seq_watermark_through(&entry))
        .max();
    assert!(
        reservation.is_some(),
        "the first chunk is claimed before the first attribution, so even a \
         five-row session journals a floor"
    );
    let reservation = reservation.unwrap();
    // A torn tail: the repair drops the last complete row and the torn one, so
    // the highest `seq` left on disk is below the ordinals those rows carried.
    let mut lines: Vec<&str> = content.lines().collect();
    lines.pop();
    let mut kept = lines.join("\n");
    kept.push('\n');
    kept.push_str("{\"type\":\"message\",\"id\":\"tor");
    std::fs::write(&file, &kept).unwrap();

    let mut reopened = SessionManager::open(tmp.path(), &dir, &file);
    reopened.append_message(ref_assistant()).unwrap();
    let next = reopened
        .get_entries()
        .last()
        .and_then(FileEntry::seq)
        .unwrap_or(0);
    assert!(
        next > reservation,
        "ordinals up to the journaled reservation (m{reservation:05}) are never \
         handed out again, got m{next:05}"
    );
}

/// A fork reads its source without repairing it, so an unparsable row is simply
/// absent from the copy while its ordinal stays spent in the source: the fork
/// must not re-issue it.
#[test]
fn fork_never_reuses_an_ordinal_the_source_spent() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut source = SessionManager::persisted(tmp.path(), &dir);
    source.append_message(ref_assistant()).unwrap();
    for index in 0..4 {
        source
            .append_message(ref_user(&format!("turn {index}")))
            .unwrap();
    }
    let source_file = source.get_session_file().unwrap().to_path_buf();
    let content = std::fs::read_to_string(&source_file).unwrap();
    let spent = content
        .lines()
        .filter_map(|line| serde_json::from_str::<FileEntry>(line).ok())
        .filter_map(|entry| entry.seq())
        .max()
        .expect("the fixture journals rows");
    // A torn tail on the source: the fork's parse skips it (no repair of a
    // live file), so the copy's highest ordinal is below the one the source
    // already spent.
    let mut lines: Vec<&str> = content.lines().collect();
    lines.pop();
    std::fs::write(
        &source_file,
        format!("{}\n{{\"type\":\"message\",\"id\":\"tor", lines.join("\n")),
    )
    .unwrap();

    let target_dir = tmp.path().join("fork-sessions");
    let mut forked = SessionManager::fork_from(&source_file, tmp.path(), &target_dir)
        .expect("fork copies what parses");
    forked.append_message(ref_user("after the fork")).unwrap();
    let next = forked
        .get_entries()
        .last()
        .and_then(FileEntry::seq)
        .unwrap_or(0);
    assert!(
        next > spent,
        "the fork re-issued m{next:05} though its source had already spent it \
         (highest spent m{spent:05})"
    );
}

/// The ref space ends at `m99999`: past it a ref renders six digits and
/// `compress` (which requires exactly five) could never target the row again, so
/// the append refuses instead of minting an unaddressable row.
#[test]
fn the_end_of_the_ref_space_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    // A resumed session can already be near the ceiling; stand there directly.
    manager.next_seq = uh_types::session::MAX_ENTRY_SEQ - 2;
    for index in 0..3 {
        let id = manager
            .append_message(ref_user(&format!("last addressable {index}")))
            .unwrap();
        assert_eq!(manager.get_leaf_id(), Some(id.as_str()));
    }
    // The tail of the space is never claimed by a reservation row (a chunk is
    // claimed whole, and the row that claims it spends the chunk's top
    // ordinal), so no content row can collide with one.
    let seqs: Vec<u64> = manager
        .get_entries()
        .iter()
        .filter_map(FileEntry::seq)
        .collect();
    let mut distinct = seqs.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(seqs.len(), distinct.len(), "no ordinal is handed out twice");
    assert_eq!(
        distinct.last().copied(),
        Some(uh_types::session::MAX_ENTRY_SEQ)
    );
    let error = manager
        .append_message(ref_user("one too many"))
        .expect_err("the ref space is spent");
    // The exact ref, not a prefix of it: the ceiling moved from 99 999 to
    // 999 999, and `contains("m99999")` kept passing against `m999999` — the
    // assertion would have survived the change it exists to notice.
    let last = format!("m{:05}", uh_types::session::MAX_ENTRY_SEQ);
    assert!(
        error.to_string().contains(&last),
        "the refusal names the last addressable ref ({last}): {error}"
    );
    let rows = manager.get_entries().len();
    let (id, retained_error) = manager.append_message_retained(ref_user("also too many"));
    assert!(id.is_empty(), "a refused ordinal writes nothing");
    assert!(retained_error.is_some());
    assert_eq!(manager.get_entries().len(), rows);
}

// A SIX-DIGIT ref names its row, and the fold grammar accepts it.
//
// The ceiling moved from 99 999 to 999 999, and the proof was split in halves:
// minting at the new ceiling, and parsing `m000100` as UNKNOWN. Nothing showed
// a six-digit ref that RESOLVES — the shape every `compress` call in a session
// past 100 000 rows uses. Without it, a `ref_value`/parser width that silently
// stayed at five digits would keep the suite green while every fold in such a
// session failed as malformed.
#[test]
fn a_six_digit_ref_names_its_row() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    manager.next_seq = 100_000;
    manager
        .append_message(ref_user("one past the five-digit ceiling"))
        .expect("append");
    // The formatter prints six digits without losing the ordinal...
    assert_eq!(uh_types::session::entry_ref(100_000), "m100000");
    // ... and the row the manager actually minted past the old ceiling carries
    // one (a chunk claims its ordinals as a block, so the first row above the
    // ceiling is not necessarily 100 000).
    let row = manager
        .get_entries()
        .iter()
        .filter_map(|entry| entry.ref_id().map(|id| (id.to_string(), entry.seq())))
        .next_back()
        .expect("the row carries a ref");
    assert_eq!(row.0.chars().count(), 7, "six digits: {}", row.0);
    assert_eq!(Some(row.0.clone()), row.1.map(uh_types::session::entry_ref));
    let reference = row.0;

    // ... and the fold grammar resolves it over the branch it names.
    let branch = crate::tools::compress::range::Branch::new(
        vec![crate::tools::compress::range::BranchEntry {
            id: reference.clone(),
            tokens: 5_000,
        }],
        std::collections::HashSet::new(),
    );
    let decision = crate::tools::compress::range::plan(&branch, &reference, 100)
        .expect("a six-digit ref is a valid range");
    match decision {
        crate::tools::compress::range::Decision::Fold(plan) => assert_eq!(
            plan.ranges.len(),
            1,
            "the range resolved to the row: {plan:?}"
        ),
        other => panic!("expected a fold, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// P1-A: a row lost at load must be NAMED, never merely counted.
//
// Failure list:
// (1) the crash repair drops an interior torn row (the one a child's
//     `parent_id` points at) and says nothing, so the branch walk below
//     serves a context shorter than the journal with no trace of why;
// (2) a torn row that the next append re-terminated in place slides out of
//     the 1 MiB suspicion window behind a large row, so the repair never sees
//     it and the load skips it silently — the served context then loses every
//     row above it (the exact P1: window_cache::append_cached + repair.rs);
// (3) the walk that follows the skip reports the dead `parent_id` by name and
//     id.
// ---------------------------------------------------------------------------

const TORN_SESSION_HEADER: &str = "{\"type\":\"session\",\"version\":3,\"id\":\"s\",\"cwd\":\"/tmp\",\"timestamp\":\"2024-01-01T00:00:00.000Z\"}\n";
const TORN_FIRST_ROW: &str = "{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,\"seq\":1,\"timestamp\":\"2024-01-01T00:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":\"the first turn\",\"timestamp\":0}}\n";
// The row that never lands whole: `a1` is the id its child still names.
const TORN_ROW: &str =
    "{\"type\":\"message\",\"id\":\"a1\",\"parentId\":\"u1\",\"seq\":2,\"times\n";

fn torn_tail_session(id: &str) -> String {
    format!(
        "{TORN_SESSION_HEADER}{TORN_FIRST_ROW}{TORN_ROW}{{\"type\":\"message\",\"id\":\"u2\",\"parentId\":\"{id}\",\"seq\":3,\"timestamp\":\"2024-01-01T00:00:03.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"the second turn\",\"timestamp\":0}}}}\n"
    )
}

/// `..` resolved lexically: `Path::starts_with` compares components, so a
/// joined `/a/session-artifacts/../../evil` still "starts with" the artifact
/// directory while naming a file two levels above it.
fn lexical_parents_removed(path: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn logged(events: &[String], needle: &str) -> bool {
    events.iter().any(|event| event.contains(needle))
}

#[test]
fn the_crash_repair_names_the_row_it_drops() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("torn.jsonl");
    std::fs::write(&file, torn_tail_session("a1")).unwrap();
    let ((entries, damaged), events) = crate::session::trace_capture::capture(|| {
        super::load_entries_reporting_damage(&file, true).expect("a repairable file loads")
    });
    assert!(damaged, "the interior torn row made the file damaged");
    assert!(
        entries.iter().all(|entry| entry.id() != Some("a1")),
        "the torn row is out of the tree: its child keeps a dead parent_id"
    );
    assert!(
        logged(&events, "session_repair") && logged(&events, "a1"),
        "the repair names the dropped row by id: {events:?}"
    );
    // …and the rebuild that follows reports the hole that drop left behind.
    let (context, broken) = super::super::build_session_context_reporting(&entries, None);
    assert_eq!(context.messages.len(), 1, "only the orphan tail is served");
    let broken = broken.expect("the walk reports the hole");
    assert_eq!(broken.child_id, "u2");
    assert_eq!(broken.missing_parent_id, "a1");
}

#[test]
fn a_torn_row_past_the_suspicion_window_is_named_at_load() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("outside-window.jsonl");
    // A large valid row appended behind the torn one is what hides it: the
    // suspicion window only reads the last 1 MiB, so the repair sees a clean
    // tail and never runs. This is the P1's precondition (an append that
    // re-terminated the torn tail in place, then wrote a big row).
    let big = "x".repeat(1_200_000);
    let body = format!(
        "{TORN_SESSION_HEADER}{TORN_FIRST_ROW}{TORN_ROW}{{\"type\":\"message\",\"id\":\"u2\",\"parentId\":\"a1\",\"seq\":3,\"timestamp\":\"2024-01-01T00:00:03.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"{big}\",\"timestamp\":0}}}}\n"
    );
    std::fs::write(&file, &body).unwrap();
    assert!(
        body.len() > 1024 * 1024,
        "the torn row is outside the window"
    );
    let ((entries, damaged), events) = crate::session::trace_capture::capture(|| {
        super::load_entries_reporting_damage(&file, true).expect("the file still loads")
    });
    assert!(
        !damaged,
        "the window is clean, so the repair does NOT run: the torn row survives to the parse"
    );
    assert!(
        entries.iter().all(|entry| entry.id() != Some("a1")),
        "the skipped row is out of the tree"
    );
    assert!(
        logged(&events, "session_load_skipped_line") && logged(&events, "(a1,"),
        "the load names the row it skipped: {events:?}"
    );
    let (context, broken) = super::super::build_session_context_reporting(&entries, None);
    assert_eq!(
        context.messages.len(),
        1,
        "the served context lost the row above"
    );
    assert_eq!(
        broken.expect("the walk reports the hole").missing_parent_id,
        "a1",
        "the skipped row is named as the dead parent"
    );
}

// ---------------------------------------------------------------------------
// P1-B: the id in a session header is a path component.
//
// Failure list:
// (1) `../../evil` is adopted, so `session-artifacts/<id>/plan.md` resolves
//     outside the artifact tree (an arbitrary write);
// (2) the refusal has to be the same door as the format refusal (a panic with
//     an actionable message), not a silently ignored row.
// ---------------------------------------------------------------------------

#[test]
fn a_session_header_id_that_is_a_path_segment_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("evil.jsonl");
    std::fs::write(
        &file,
        concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"../../evil\",\"cwd\":\"/tmp\",\"timestamp\":\"2024-01-01T00:00:00.000Z\"}\n",
            "{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,\"seq\":1,\"timestamp\":\"2024-01-01T00:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\",\"timestamp\":0}}\n"
        ),
    )
    .unwrap();
    // What the load itself hands back: the traversal id, unvalidated. This is
    // the value the adoption gate exists to refuse, and the artifact path it
    // would build escapes the artifact tree.
    let entries = super::load_entries_from_file(&file, false).expect("the rows themselves load");
    let header_id = entries
        .iter()
        .find_map(|entry| match entry {
            super::FileEntry::Header { header } => Some(header.id.clone()),
            _ => None,
        })
        .expect("a header carries the id");
    assert_eq!(header_id, "../../evil");
    let artifacts = dir.parent().unwrap().join("session-artifacts");
    let escaped = lexical_parents_removed(&artifacts.join(&header_id).join("plan.md"));
    assert!(
        !escaped.starts_with(&artifacts),
        "the id walks out of the artifact tree: {}",
        escaped.display()
    );
    // The gate: adoption refuses the session, with an actionable message.
    let mut manager = SessionManager::persisted(tmp.path(), &dir);
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        manager.set_session_file(file.clone(), None);
    }));
    let payload = refused.expect_err("an id that leaves session-artifacts/ is refused");
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("refusing to open session") && message.contains("../../evil"),
        "the refusal names the file and the id: {message}"
    );
    assert!(
        message.contains("start a new session"),
        "the refusal is actionable: {message}"
    );
    // Nothing was adopted, so no artifact path was ever built from the id.
    assert_ne!(manager.get_session_id(), "../../evil");
}
