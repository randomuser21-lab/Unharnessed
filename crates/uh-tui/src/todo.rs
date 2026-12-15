//! The plan as a read-only panel over the conversation: the current thread
//! plan (`crates/uh-core/src/todos`) grouped by phase, each step with its
//! status. Toggled by the `/todo` command; it only reads the
//! on-disk `plan.md` mirror, so it never changes the model's state.

use std::path::{Path, PathBuf};

use uh_core::todos::{parse_plan_md, TodoItem, TodoState, TodoStatus, PLAN_FILE_NAME};

use crate::canvas::Canvas;
use crate::float::{self, Row};
use crate::text::{fit, glyphs, Ink};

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
    // The id is joined as a directory name: one a forged id writes as
    // `../x` or an absolute path must not read another session's plan.
    uh_core::session::validate_session_id(id).ok()?;
    let session_dir = Path::new(file).parent()?;
    let root = session_dir.parent()?;
    Some(root.join("session-artifacts").join(id).join(PLAN_FILE_NAME))
}

/// How a read of the mirror came out: a plan, no plan there yet, or a
/// plan there that could not be read whole.
enum Outcome {
    Good(TodoState),
    Absent,
    Broken,
}

fn outcome(saved: Option<&(String, String)>) -> Outcome {
    match saved {
        None => Outcome::Absent,
        Some((id, file)) => {
            let Some(path) = plan_path(id, file) else {
                return Outcome::Broken;
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => parse_plan_md(&text).map_or(Outcome::Broken, Outcome::Good),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Outcome::Absent,
                Err(_) => Outcome::Broken,
            }
        }
    }
}

/// The current plan, read back from the session's `plan.md` mirror; `None`
/// when nothing is saved yet, the file is absent, or it does not parse.
#[must_use]
#[allow(dead_code)] // kept for the read path's callers and tests; `Panel` reads via `outcome`
pub(crate) fn read(saved: Option<&(String, String)>) -> Option<TodoState> {
    match outcome(saved) {
        Outcome::Good(state) => Some(state),
        Outcome::Absent | Outcome::Broken => None,
    }
}

/// The plan as the session holds it: the last good read, and when the next
/// one is owed. The panel draws this, never the disk: a frame is laid out
/// sixty times a second while the agent streams, and the plan only changes
/// when it is written.
///
/// A read is owed when the panel opens (`opened`), when the session is
/// another one (the id and file it answers for are not this session's), and
/// whenever something that can carry a write happened (`changed`). Every
/// change to the plan goes through the bound `todo` tool's host requests,
/// which run in a Python cell, and every cell of a turn ends with an update
/// on the wire: so a completed cell is a signal that cannot miss a write, and
/// a turn ending or the conversation being rewound (which reloads the plan
/// from the branch) close the ones that a cell of a turn that never reports
/// could leave open.
#[derive(Default)]
pub(crate) struct Panel {
    /// The session this state was read for; another one is read again.
    of: Option<(String, String)>,
    /// The last good read.
    state: Option<TodoState>,
    /// A signal said the plan may have changed since.
    stale: bool,
}

impl Panel {
    /// The plan may have been written: the next read of it is owed.
    pub(crate) fn changed(&mut self) {
        self.stale = true;
    }

    /// The panel is open: it shows the plan as it stands now, whatever was
    /// read when it was last open.
    pub(crate) fn opened(&mut self) {
        self.stale = true;
    }

    /// Reads the plan when it is owed, and only then: once when the panel
    /// opens, and once per signal after it.
    pub(crate) fn refresh(&mut self, saved: Option<&(String, String)>) {
        if !self.stale && self.of.as_ref() == saved {
            return;
        }
        let same = self.of.as_ref() == saved;
        match outcome(saved) {
            Outcome::Good(state) => {
                self.state = Some(state);
                self.stale = false;
            }
            Outcome::Absent => {
                self.state = None;
                self.stale = false;
            }
            Outcome::Broken => {
                // Unreadable is not absent: keep the last good read of
                // this session and stay stale, so the plan returns on
                // its own when the file is whole again. Another
                // session's last good is never shown for this one.
                if !same {
                    self.state = None;
                }
                self.stale = true;
            }
        }
        self.of = saved.cloned();
    }

    /// The plan as last read; `None` when nothing is saved or nothing parsed.
    #[must_use]
    pub(crate) fn state(&self) -> Option<&TodoState> {
        self.state.as_ref()
    }
}

/// The panel's rows: a heading per phase in ascending order, then its steps
/// in their kept order, each marked `[ ]`, `[~]` or `[x]` as it stands.
#[allow(dead_code)] // the panel draws `marked`; tests read the rows plain
fn rows(state: &TodoState, wide: usize) -> Vec<Row> {
    marked(state, wide).0
}

/// `rows` with the first in-progress row's index, when there is one: the
/// panel opens its window on what is under way, not on the first steps.
fn marked(state: &TodoState, wide: usize) -> (Vec<Row>, Option<usize>) {
    let mut rows = Vec::new();
    let mut in_progress: Option<usize> = None;
    if state.items.is_empty() {
        rows.push(Row::of(fit(glyphs("No plan yet.", Ink::muted(), 0), wide)));
        return (rows, None);
    }
    let phase = |item: &TodoItem| item.phase.unwrap_or(1);
    let mut phases: Vec<u32> = state.items.iter().map(phase).collect();
    phases.sort_unstable();
    phases.dedup();
    for number in phases {
        rows.push(Row {
            glyphs: fit(glyphs(&format!("Phase {number}"), Ink::accent(), 0), wide),
            lit: true,
            spots: Vec::new(),
        });
        for item in state.items.iter().filter(|item| phase(item) == number) {
            let (mark, ink) = match item.status {
                TodoStatus::Pending => ("[ ]", Ink::muted()),
                TodoStatus::InProgress => ("[~]", Ink::accent()),
                TodoStatus::Done => ("[x]", Ink::faint()),
            };
            if item.status == TodoStatus::InProgress && in_progress.is_none() {
                in_progress = Some(rows.len());
            }
            let mut row = glyphs(&format!("{mark} "), ink, 0);
            let text = crate::acp::prose(&item.text);
            row.extend(glyphs(
                &format!("({}) {}", item.id, text),
                Ink::text(),
                0,
            ));
            rows.push(Row::of(fit(row, wide)));
        }
    }
    (rows, in_progress)
}

/// Draws the plan over the last rows of the column `area` gives (its left,
/// its first row, the row it ends before, its width). Answers the first row
/// it covers; `None` when the screen has no room for it.
pub(crate) fn draw(
    canvas: &mut Canvas,
    state: Option<&TodoState>,
    area: (u16, u16, u16, u16),
) -> Option<u16> {
    let (_, top, bottom, column) = area;
    let room = usize::from(bottom.saturating_sub(top)).saturating_sub(3);
    let wide = WIDE_MAX
        .min(usize::from(column))
        .max(WIDE_MIN.min(usize::from(column)));
    let (rows, in_progress) = marked(
        state.unwrap_or(&TodoState::default()),
        wide.saturating_sub(4),
    );
    let shown = rows.len().min(room).min(ROWS_MAX);
    // The window opens on the step under way when the plan runs past it:
    // the first rows alone would hide the phase in progress for good.
    let first = match in_progress {
        Some(at) if rows.len() > shown => (at + 1)
            .saturating_sub(shown)
            .min(rows.len() - shown),
        _ => 0,
    };
    float::panel(canvas, area, wide, &rows[first..first + shown])
}

#[cfg(test)]
mod tests {
    use crate::text::Glyph;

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
        let heads: Vec<bool> = rows.iter().map(|row| row.lit).collect();
        assert_eq!(heads, [true, false, false, true, false]);
    }

    #[test]
    fn rows_say_so_when_there_is_no_plan_yet() {
        let rows = rows(&TodoState::default(), 40);
        let shown: Vec<String> = rows.iter().map(|row| glyphs_text(&row.glyphs)).collect();
        assert_eq!(shown, ["No plan yet."]);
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

    // How the panel can fail, listed before the code: a harness tag in a
    // step's text reaching the screen; a long plan's in-progress phase
    // below the first window never shown; a mirror gone unreadable
    // erasing the last good plan until reopened; a forged session id
    // walking out of session-artifacts.
    #[test]
    fn the_panel_shows_what_is_under_way_and_keeps_its_last_good() {
        let tag = "<acp tokens=\"1\" type=\"assistant\">m00001</acp>";
        let mut state = TodoState {
            items: (1..=29)
                .map(|id| item(id, &format!("step{id}"), TodoStatus::Pending, Some(1)))
                .collect(),
            next_id: 31,
        };
        state.items.push(item(
            30,
            &format!("{tag}do the last step"),
            TodoStatus::InProgress,
            Some(2),
        ));
        let rows = rows(&state, 60);
        let shown: Vec<String> = rows.iter().map(|row| glyphs_text(&row.glyphs)).collect();
        let joined = shown.concat();
        assert!(!joined.contains("acp"), "{joined}");
        assert!(joined.contains("do the last step"), "{joined}");

        let mut canvas = Canvas::new(88, 30);
        draw(&mut canvas, Some(&state), (0, 0, 30, 88));
        let shown = canvas.text(0, 0, 88, 30);
        assert!(shown.contains("do the last step"), "{shown}");

        // The mirror breaks, then is whole again: the last good plan
        // stands through the break and is replaced after.
        let (root, saved) = saved_session("keepgood", None);
        let mirror = root.join("session-artifacts").join("sess").join("plan.md");
        let mut panel = Panel::default();
        panel.refresh(Some(&saved));
        let first = panel.state().expect("the plan as written").items[0].text.clone();
        std::fs::write(&mirror, [0xff_u8]).unwrap();
        panel.changed();
        panel.refresh(Some(&saved));
        assert_eq!(
            panel.state().map(|state| state.items[0].text.as_str()),
            Some(first.as_str()),
            "the last good plan stands while the mirror is unreadable"
        );
        std::fs::write(
            &mirror,
            "# Plan\n\n## Phase 1\n- [ ] (1) restored step\n",
        )
        .unwrap();
        panel.refresh(Some(&saved));
        assert_eq!(
            panel.state().map(|state| state.items[0].text.as_str()),
            Some("restored step")
        );
        let _ = std::fs::remove_dir_all(&root);

        for forged in ["../x", "a/b", "/abs", "..", ""] {
            assert_eq!(plan_path(forged, "/r/sessions/sess.jsonl"), None, "{forged:?}");
        }
        assert!(plan_path("sess", "/r/sessions/sess.jsonl").is_some());
    }
}
