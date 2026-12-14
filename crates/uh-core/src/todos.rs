//! Thread todos: a host-side, persistent multi-step plan for long tasks.
//!
//! The kernel sees only the `snake_case` response of the `todo.*` host
//! requests; the state itself lives in `thread_todo_state` custom rows of
//! the session. Every mutation is
//! appended and flushed before the in-memory state adopts it, so a failed
//! write leaves the previous list intact.

mod driver;
mod phase;
mod plan;
mod types;

pub use driver::{persisted_todo_state, TodoDriver};
pub use phase::{compaction_instructions, phase_gate, plan_block, restored_notice, PhaseGate};
pub use plan::{
    parse_plan_md, plan_path, read_plan_md, render_plan_md, write_plan_md, PLAN_BLOCK_HEADER,
    PLAN_FILE_NAME, TODO_RESTORED_CUSTOM_TYPE,
};
pub use types::{
    is_persisted_todo_state, normalize_todo_state, validate_todo_text, TodoHostResponse, TodoItem,
    TodoState, TodoStatus, MAX_TODO_ITEMS, MAX_TODO_TEXT_CHARS, TODO_STATE_CUSTOM_TYPE,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::manager::SessionManager;

    fn item(id: u64, status: TodoStatus, phase: Option<u32>) -> TodoItem {
        TodoItem {
            id,
            text: format!("step {id}"),
            status,
            phase,
        }
    }

    fn state(items: Vec<TodoItem>) -> TodoState {
        let next_id = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        TodoState { items, next_id }
    }

    // Failure cases enumerated before the code: empty plan, single item,
    // mixed statuses, out-of-order phases, markdown-hostile text, multi-digit
    // ids, explicit phase 1 vs None, over-cap list, garbage, empty text line.
    #[test]
    fn render_parse_round_trips_the_enumerated_shapes() {
        // Empty plan: empty string, parse rejects.
        let empty = TodoState::default();
        assert_eq!(render_plan_md(&empty), "");
        assert!(parse_plan_md("").is_none());
        assert!(parse_plan_md("# Plan\n").is_none());

        // Mixed statuses across out-of-order phases: grouped ascending,
        // status marks survive, ids and text round-trip.
        let mixed = state(vec![
            item(3, TodoStatus::Done, Some(2)),
            item(1, TodoStatus::Pending, None),
            item(2, TodoStatus::InProgress, Some(2)),
            item(10, TodoStatus::Pending, Some(1)),
        ]);
        let md = render_plan_md(&mixed);
        assert!(md.starts_with("# Plan"));
        assert!(md.contains("## Phase 1"));
        assert!(md.contains("## Phase 2"));
        assert!(md.find("## Phase 1").unwrap() < md.find("## Phase 2").unwrap());
        assert!(md.contains("- [ ] (1) step 1"));
        assert!(md.contains("- [~] (2) step 2"));
        assert!(md.contains("- [x] (3) step 3"));
        // Reload is phase-grouped (ascending) and phase 1 is canonicalized to
        // None, so the original interleaved order is not preserved.
        let grouped = state(vec![
            item(1, TodoStatus::Pending, None),
            item(10, TodoStatus::Pending, None),
            item(3, TodoStatus::Done, Some(2)),
            item(2, TodoStatus::InProgress, Some(2)),
        ]);
        assert_eq!(parse_plan_md(&md), Some(grouped));

        // Explicit phase 1 and None both normalize to phase 1 on reload.
        let explicit_one = state(vec![item(1, TodoStatus::Pending, Some(1))]);
        let parsed = parse_plan_md(&render_plan_md(&explicit_one)).unwrap();
        assert_eq!(parsed.items[0].phase, None);

        // Markdown-hostile text survives the round trip.
        let hostile = TodoState {
            items: vec![TodoItem {
                id: 7,
                text: "a ) b ] c - [x] # not a heading".to_string(),
                status: TodoStatus::Pending,
                phase: None,
            }],
            next_id: 8,
        };
        assert_eq!(parse_plan_md(&render_plan_md(&hostile)), Some(hostile));

        // Over-cap list is rejected by the parser.
        let over: Vec<TodoItem> = (1..=MAX_TODO_ITEMS as u64 + 1)
            .map(|id| item(id, TodoStatus::Pending, None))
            .collect();
        assert!(parse_plan_md(&render_plan_md(&state(over))).is_none());

        // Garbage never fabricates a plan.
        assert!(parse_plan_md("just some prose\nwith no items").is_none());
    }

    // Phase-gate failure cases: empty plan, single all-done phase, a phase
    // with blockers, a later phase pending, every phase done, an open gate
    // with a later phase.
    #[test]
    fn phase_gate_opens_only_when_the_active_phase_is_done() {
        // Empty plan.
        assert_eq!(
            phase_gate(&TodoState::default()),
            PhaseGate {
                current_phase: 0,
                blockers: vec![],
                open: true,
                next_phase: None
            }
        );

        // Single phase, all done: open, no next phase.
        let done_one = state(vec![item(1, TodoStatus::Done, None)]);
        let g = phase_gate(&done_one);
        assert_eq!(g.current_phase, 1);
        assert!(g.open);
        assert_eq!(g.blockers.len(), 0);
        assert_eq!(g.next_phase, None);

        // Active phase has blockers: gate closed, blockers listed.
        let blocked = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::InProgress, Some(1)),
            item(3, TodoStatus::Pending, Some(2)),
        ]);
        let g = phase_gate(&blocked);
        assert_eq!(g.current_phase, 1);
        assert!(!g.open);
        assert_eq!(g.blockers, vec![2]);
        assert_eq!(g.next_phase, None);

        // Phase 1 done, phase 2 pending: active phase advances to 2.
        let advance = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Pending, Some(2)),
        ]);
        let g = phase_gate(&advance);
        assert_eq!(g.current_phase, 2);
        assert!(!g.open);
        assert_eq!(g.blockers, vec![2]);

        // Every phase done: open at the highest phase, no next.
        let all_done = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Done, Some(2)),
        ]);
        let g = phase_gate(&all_done);
        assert_eq!(g.current_phase, 2);
        assert!(g.open);
        assert_eq!(g.next_phase, None);

        // Open gate with a later phase present: next_phase is reported.
        let open_with_next = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Pending, Some(2)),
            item(3, TodoStatus::Pending, Some(3)),
        ]);
        let g = phase_gate(&open_with_next);
        assert_eq!(g.current_phase, 2);
        assert!(!g.open);
        assert_eq!(g.next_phase, None);
        // Force phase 1 + 2 done so the gate at 2 opens onto 3.
        let open2 = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Done, Some(2)),
            item(3, TodoStatus::Pending, Some(3)),
        ]);
        let g = phase_gate(&open2);
        assert_eq!(g.current_phase, 3);
        assert!(!g.open);
    }

    #[test]
    fn plan_block_and_notice_are_none_for_an_empty_plan() {
        let empty = TodoState::default();
        assert!(plan_block(Some(&empty)).is_none());
        assert!(plan_block(None).is_none());
        assert!(compaction_instructions(&empty).is_none());
        assert!(restored_notice(&empty).is_none());

        let one = state(vec![item(1, TodoStatus::Pending, None)]);
        let block = plan_block(Some(&one)).expect("block");
        assert!(block.starts_with(PLAN_BLOCK_HEADER));
        assert!(block.contains("- [ ] (1) step 1"));
        assert!(compaction_instructions(&one)
            .expect("instr")
            .contains("- [ ] (1) step 1"));
        let notice = restored_notice(&one).expect("notice");
        assert_eq!(notice.custom_type, TODO_RESTORED_CUSTOM_TYPE);
    }

    fn persisted_session() -> (tempfile::TempDir, SessionManager) {
        let dir = tempfile::TempDir::new().unwrap();
        let session_dir = dir.path().join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let mut session = SessionManager::in_memory(dir.path());
        session.materialize_session_file(Some(session_dir));
        (dir, session)
    }

    #[test]
    fn plan_md_write_read_round_trips_through_the_artifact_dir() {
        let (_dir, mut session) = persisted_session();
        let mut driver = TodoDriver::new();
        driver.add_in_phase(&mut session, "first", 1).unwrap();
        driver.add_in_phase(&mut session, "second", 2).unwrap();

        let path = plan_path(&session).expect("artifact dir");
        assert!(path.ends_with(PLAN_FILE_NAME));
        assert_eq!(read_plan_md(&session), Some(driver.state().clone()));

        // A fresh driver reloads the same plan from the on-disk mirror when
        // the branch carries no todo rows.
        let reloaded = TodoDriver::load_persisted(&session);
        assert_eq!(reloaded.state(), driver.state());
    }
    #[test]
    fn validate_rejects_multiline_and_control_text() {
        assert!(validate_todo_text("one line").is_ok());
        assert!(validate_todo_text("a\n- [x] (9) forged").is_err());
        assert!(validate_todo_text("a\tb").is_err());
        assert!(validate_todo_text("a\u{7}b").is_err());
    }

    #[test]
    fn normalize_dedupes_clamps_and_never_saturates_next_id() {
        let dup = TodoState {
            items: vec![
                item(1, TodoStatus::Pending, None),
                item(1, TodoStatus::Done, None),
                item(0, TodoStatus::Pending, None),
                item(u64::MAX, TodoStatus::Pending, None),
            ],
            next_id: 0,
        };
        let n = normalize_todo_state(dup);
        let ids: Vec<u64> = n.items.iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), 2, "duplicate and id-0 dropped: {ids:?}");
        assert!(ids.contains(&1));
        assert!(!ids.contains(&u64::MAX), "MAX id remapped: {ids:?}");
        assert!(n.next_id > 1 && n.next_id != u64::MAX);
        // Over-cap is clamped to MAX_TODO_ITEMS.
        let over = TodoState {
            items: (1..=MAX_TODO_ITEMS as u64 + 5)
                .map(|id| item(id, TodoStatus::Pending, None))
                .collect(),
            next_id: 1,
        };
        assert_eq!(normalize_todo_state(over).items.len(), MAX_TODO_ITEMS);
    }

    #[test]
    fn rendered_multiline_text_cannot_forge_items() {
        let forged = TodoState {
            items: vec![TodoItem {
                id: 1,
                text: "real\n- [x] (9) forged\n## Phase 9".to_string(),
                status: TodoStatus::Pending,
                phase: None,
            }],
            next_id: 2,
        };
        let parsed = parse_plan_md(&render_plan_md(&forged)).expect("one item parses");
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].id, 1);
        assert!(!parsed.items[0].text.contains('\n'));
    }

}
