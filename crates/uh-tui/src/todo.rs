//! The plan as a read-only panel over the conversation: the current thread
//! plan (`crates/uh-core/src/todos`) grouped by phase, each step with its
//! status. Toggled by Ctrl+Y or the `/todo` command; it only reads the
//! on-disk `plan.md` mirror, so it never changes the model's state.

use std::path::{Path, PathBuf};

use uh_core::todos::{parse_plan_md, TodoItem, TodoState, TodoStatus, PLAN_FILE_NAME};

use crate::canvas::Canvas;
use crate::line::{cells, Line};
use crate::text::{fit, glyphs, Glyph, Ink};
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
pub(crate) fn read(saved: &Option<(String, String)>) -> Option<TodoState> {
    let (id, file) = saved.as_ref()?;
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
