//! The plan as a read-only panel over the conversation: the current thread
//! plan (`crates/uh-core/src/todos`) grouped by phase, each step with its
//! status. Toggled by Ctrl+Y or the `/todo` command; it only reads the
//! on-disk `plan.md` mirror, so it never changes the model's state. The
//! same steps also stand in the kernel's panel on the right (`panel_lines`),
//! so a plan the agent made shows without anything being toggled.

use std::path::{Path, PathBuf};

use uh_core::todos::{parse_plan_md, TodoItem, TodoState, TodoStatus, PLAN_FILE_NAME};

use crate::canvas::Canvas;
use crate::line::{cells, Line};
use crate::text::{fit, glyphs, wrap, Glyph, Ink};
use crate::theme::{INK, RAISED_2};

/// The widest the panel runs, and the narrowest.
const WIDE_MAX: usize = 88;
const WIDE_MIN: usize = 34;
/// The most rows the panel shows at once.
const ROWS_MAX: usize = 18;

/// The `plan.md` path for a session, from the id and file the agent named
/// (`chat.saved`): `<root>/session-artifacts/<id>/plan.md`, where `<root>`
/// is the parent of the folder the session file sits in (see
/// `SessionManager::get_session_artifact_dir`).
fn plan_path(id: &str, file: &str) -> Option<PathBuf> {
    let session_dir = Path::new(file).parent()?;
    let root = session_dir.parent()?;
    Some(root.join("session-artifacts").join(id).join(PLAN_FILE_NAME))
}

/// The current plan, read back from the session's `plan.md` mirror; `None`
/// when nothing is saved yet, the file is absent, or it does not parse.
#[must_use]
pub(crate) fn read(saved: Option<&(String, String)>) -> Option<TodoState> {
    let (id, file) = saved?;
    let text = std::fs::read_to_string(plan_path(id, file)?).ok()?;
    parse_plan_md(&text)
}

/// One row of the panel: its glyphs, and whether it is a phase heading.
struct Row {
    glyphs: Vec<Glyph>,
    head: bool,
}

impl Row {
    fn new(text: &str, ink: Ink, wide: usize, head: bool) -> Row {
        Row {
            glyphs: fit(glyphs(text, ink, 0), wide),
            head,
        }
    }
}

/// The panel's rows: a heading per phase in ascending order, then its steps
/// in their kept order, each marked `[ ]`, `[~]` or `[x]` as it stands.
fn rows(state: &TodoState, wide: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    if state.items.is_empty() {
        rows.push(Row::new("No plan yet.", Ink::muted(), wide, false));
        return rows;
    }
    let phase = |item: &TodoItem| item.phase.unwrap_or(1);
    let mut phases: Vec<u32> = state.items.iter().map(phase).collect();
    phases.sort_unstable();
    phases.dedup();
    for number in phases {
        rows.push(Row::new(
            &format!("Phase {number}"),
            Ink::accent(),
            wide,
            true,
        ));
        for item in state.items.iter().filter(|item| phase(item) == number) {
            let (mark, ink) = match item.status {
                TodoStatus::Pending => ("[ ]", Ink::muted()),
                TodoStatus::InProgress => ("[~]", Ink::accent()),
                TodoStatus::Done => ("[x]", Ink::faint()),
            };
            let mut row = glyphs(&format!("{mark} "), ink, 0);
            row.extend(glyphs(
                &format!("({}) {}", item.id, item.text),
                Ink::text(),
                0,
            ));
            rows.push(Row {
                glyphs: fit(row, wide),
                head: false,
            });
        }
    }
    rows
}

/// The plan as rows of the kernel panel on the right: a heading per phase
/// in ascending order, then its steps in their kept order, each marked
/// `[ ]`, `[~]` or `[x]` as it stands, wrapped to the panel's inner width
/// so no step text is lost there. Empty when the plan is empty: the panel
/// then has no section for it.
pub(crate) fn panel_lines(state: &TodoState, inner: usize) -> Vec<Line> {
    if state.items.is_empty() || inner == 0 {
        return Vec::new();
    }
    let phase = |item: &TodoItem| item.phase.unwrap_or(1);
    let mut phases: Vec<u32> = state.items.iter().map(phase).collect();
    phases.sort_unstable();
    phases.dedup();
    let mut lines = Vec::new();
    for number in phases {
        lines.push(Line::of(glyphs(
            &format!("Phase {number}"),
            Ink::accent(),
            0,
        )));
        for item in state.items.iter().filter(|item| phase(item) == number) {
            let (mark, ink) = match item.status {
                TodoStatus::Pending => ("[ ]", Ink::muted()),
                TodoStatus::InProgress => ("[~]", Ink::accent()),
                TodoStatus::Done => ("[x]", Ink::faint()),
            };
            let mut row = glyphs(&format!("{mark} "), ink, 0);
            row.extend(glyphs(
                &format!("({}) {}", item.id, item.text),
                Ink::text(),
                0,
            ));
            lines.extend(wrap(row, inner).into_iter().map(Line::of));
        }
    }
    lines
}

/// Draws the plan over the last rows of the column `area` gives (its left,
/// its first row, the row it ends before, its width). Answers the first row
/// it covers; `None` when the screen has no room for it.
pub(crate) fn draw(
    canvas: &mut Canvas,
    state: &TodoState,
    area: (u16, u16, u16, u16),
) -> Option<u16> {
    let (x, top, bottom, column) = area;
    let room = usize::from(bottom.saturating_sub(top)).saturating_sub(3);
    if room == 0 {
        return None;
    }
    let wide = WIDE_MAX
        .min(usize::from(column))
        .max(WIDE_MIN.min(usize::from(column)));
    let rows = rows(state, wide.saturating_sub(4));
    let shown = rows.len().min(room).min(ROWS_MAX);
    if shown == 0 {
        return None;
    }
    let first = bottom - cells(shown) - 2;
    canvas.wipe(first - 1, x, x + column);
    for y in first..bottom {
        canvas.wipe(y, x, x + column);
        canvas.line(x, y, column, &Line::surface(RAISED_2, 0, wide));
    }
    let end = x + cells(wide);
    for (at, row) in rows.into_iter().take(shown).enumerate() {
        let y = first + 1 + cells(at);
        if row.head {
            canvas.fill(y, x, end, INK, 0.06);
        }
        canvas.put(x + 2, y, end, &row.glyphs, 1.0);
    }
    Some(first - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, text: &str, status: TodoStatus, phase: Option<u32>) -> TodoItem {
        TodoItem {
            id,
            text: text.to_string(),
            status,
            phase,
        }
    }

    fn plan() -> TodoState {
        TodoState {
            items: vec![
                item(1, "first step", TodoStatus::Pending, None),
                item(2, "second step", TodoStatus::InProgress, None),
                item(3, "third step", TodoStatus::Done, Some(2)),
            ],
            next_id: 4,
        }
    }

    fn glyphs_text(glyphs: &[Glyph]) -> String {
        let mut text = String::new();
        for glyph in glyphs {
            text.push(glyph.ch);
            if let Some(more) = &glyph.more {
                text.push_str(more);
            }
        }
        text
    }

    #[test]
    fn rows_group_by_phase_with_each_status_mark() {
        let rows = rows(&plan(), 40);
        let shown: Vec<String> = rows.iter().map(|row| glyphs_text(&row.glyphs)).collect();
        assert_eq!(
            shown,
            [
                "Phase 1",
                "[ ] (1) first step",
                "[~] (2) second step",
                "Phase 2",
                "[x] (3) third step",
            ]
        );
        let heads: Vec<bool> = rows.iter().map(|row| row.head).collect();
        assert_eq!(heads, [true, false, false, true, false]);
    }

    #[test]
    fn rows_say_so_when_there_is_no_plan_yet() {
        let rows = rows(&TodoState::default(), 40);
        let shown: Vec<String> = rows.iter().map(|row| glyphs_text(&row.glyphs)).collect();
        assert_eq!(shown, ["No plan yet."]);
    }

    #[test]
    fn panel_lines_group_phases_and_wrap_long_steps() {
        assert!(panel_lines(&TodoState::default(), 24).is_empty());
        let words: Vec<String> = (0..20).map(|n| format!("w{n:02}")).collect();
        let long = words.join(" ");
        let state = TodoState {
            items: vec![
                item(1, &long, TodoStatus::Pending, None),
                item(2, "second step", TodoStatus::InProgress, None),
                item(3, "third step", TodoStatus::Done, Some(2)),
            ],
            next_id: 4,
        };
        let lines = panel_lines(&state, 24);
        assert!(lines
            .iter()
            .all(|line| { crate::text::width(&line.glyphs) <= 24 }));
        let joined: String = lines
            .iter()
            .map(|line| glyphs_text(&line.glyphs))
            .collect::<Vec<String>>()
            .join(" ");
        let flat: Vec<&str> = joined.split_whitespace().collect();
        for word in &words {
            assert!(
                flat.contains(&word.as_str()),
                "lost word {word} in {joined:?}"
            );
        }
        assert!(flat.contains(&"Phase"), "{joined:?}");
        assert!(joined.contains("[ ] (1)"), "{joined:?}");
        assert!(joined.contains("[~] (2) second step"), "{joined:?}");
        assert!(joined.contains("[x] (3) third step"), "{joined:?}");
        // Phases stand in ascending order, phase 1 first.
        assert!(
            joined.find("Phase 1").unwrap() < joined.find("Phase 2").unwrap(),
            "{joined:?}"
        );
    }

    /// A saved session laid out as `<root>/sessions/<id>.jsonl` with its
    /// mirror at `<root>/session-artifacts/<id>/plan.md`, and the same under
    /// a per-conversation folder (`…/sessions/<folder>/<id>.jsonl`, whose
    /// artifacts sit in `…/sessions/session-artifacts/<id>/`): both are
    /// where the kernel writes the mirror the panel reads.
    fn saved_session(tag: &str, subdir: Option<&str>) -> (PathBuf, (String, String)) {
        let root = std::env::temp_dir().join(format!("uh-tui-todo-{tag}-{}", std::process::id()));
        let sessions = match subdir {
            Some(folder) => root.join("sessions").join(folder),
            None => root.join("sessions"),
        };
        let mirror_dir = match subdir {
            Some(_) => root.join("sessions").join("session-artifacts"),
            None => root.join("session-artifacts"),
        }
        .join("sess");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&mirror_dir).unwrap();
        let file = sessions.join("sess.jsonl");
        std::fs::write(
            &file, "{}
",
        )
        .unwrap();
        std::fs::write(
            mirror_dir.join("plan.md"),
            "# Plan\n\n## Phase 1\n- [ ] (1) first step\n- [~] (2) second step\n\n## Phase 2\n- [x] (3) third step\n",
        )
        .unwrap();
        (
            root,
            ("sess".to_string(), file.to_string_lossy().into_owned()),
        )
    }

    #[test]
    fn read_finds_the_plan_mirror_of_a_saved_session() {
        for (tag, subdir) in [("plain", None), ("nested", Some("mx-worker"))] {
            let (root, saved) = saved_session(tag, subdir);
            let got = read(Some(&saved)).unwrap_or_else(|| panic!("no plan read for {tag}"));
            let shown: Vec<(u64, TodoStatus)> = got
                .items
                .iter()
                .map(|item| (item.id, item.status))
                .collect();
            assert_eq!(
                shown,
                [
                    (1, TodoStatus::Pending),
                    (2, TodoStatus::InProgress),
                    (3, TodoStatus::Done),
                ],
                "{tag}"
            );
            assert_eq!(got.items[2].phase, Some(2), "{tag}");
            let _ = std::fs::remove_dir_all(&root);
        }
        // Nothing saved, or no mirror written yet: no plan, never a guessed one.
        assert_eq!(read(None), None);
        let (root, mut saved) = saved_session("missing", None);
        saved.0 = "nosuchsession".to_string();
        assert_eq!(read(Some(&saved)), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
