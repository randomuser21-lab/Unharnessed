//! The skills panel, over the conversation's last rows like the plan's: one
//! row per skill the agent resolves, drawn from its answer and never from a
//! list kept here. A row says the skill's name, where it comes from, what it
//! does, and — the point of the panel — whether it is on: `on` and `off` are
//! the two states, and a skill the answer puts in two minds (toggled off
//! while the running agent still has it, or on while the agent does not yet)
//! says so with an arrow, `on → off`, and gains a restart notice at the top.
//!
//! What keeps a skill from loading is said before any row: a skill that
//! fails silently is the worst case this panel exists to stop. The folders
//! the `skills` setting adds are one read-only line: managing them is not
//! this panel's business.

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::Spot;
use crate::float::{Row, TINT};
use crate::pick;
use crate::text::{fit, glyphs, width, width_of, Ink};
use crate::theme::{ACCENT, INK};
use crate::view::{Area, Ui};

use super::Skill;

/// The widest the panel runs, and the narrowest.
const WIDE_MAX: usize = 88;
const WIDE_MIN: usize = 40;
/// The most rows the panel shows at once.
const ROWS_MAX: usize = 18;
/// How wide a skill's name column runs at most, and at least.
const NAME_MOST: usize = 24;
const NAME_LEAST: usize = 8;
/// How wide its source's column runs at most.
const SOURCE_MOST: usize = 7;

/// Where a skill stands between what the agent loads when it starts
/// (`enabled`) and what the running agent has (`active`). The two agree,
/// or they will after a restart — and the row says which, never
/// flattening `off` into `off next time`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// Loaded when the agent starts, and by the agent running.
    On,
    /// Neither.
    Off,
    /// The agent running has it, the next start will not: `on → off`.
    OnThenOff,
    /// The next start loads it, the agent running does not: `off → on`.
    OffThenOn,
}

impl State {
    /// The state of a skill the answer gives these two words for.
    #[must_use]
    pub(crate) fn of(enabled: bool, active: bool) -> State {
        match (enabled, active) {
            (true, true) => State::On,
            (false, false) => State::Off,
            (false, true) => State::OnThenOff,
            (true, false) => State::OffThenOn,
        }
    }

    /// How the row says it: what the running agent has, then an arrow to
    /// what the next start loads, when the two disagree.
    #[must_use]
    pub(crate) fn said(self) -> &'static str {
        match self {
            State::On => "on",
            State::Off => "off",
            State::OnThenOff => "on → off",
            State::OffThenOn => "off → on",
        }
    }
}

/// How wide the name and source columns run, from what the answer names:
/// a column is as wide as its widest row, within what the panel keeps for
/// the description.
struct Columns {
    name: usize,
    source: usize,
}

impl Columns {
    fn of(rows: &[Skill]) -> Columns {
        let widest = |of: fn(&Skill) -> usize| rows.iter().map(of).max().unwrap_or(0);
        Columns {
            name: widest(|row| width_of(&row.name)).clamp(NAME_LEAST, NAME_MOST),
            source: widest(|row| width_of(&row.source)).min(SOURCE_MOST),
        }
    }

    /// The cells one row's name and source take, with the gaps after them.
    fn lead(&self) -> usize {
        self.name + 2 + self.source + 2
    }
}

/// A skill's row: its name, its source and what it does on the left, its
/// state on the right — the two words of a skill the answer puts in two
/// minds in the accent, with the arrow between them.
fn row(row: &Skill, columns: &Columns, lit: bool, inner: usize) -> Row {
    let state = State::of(row.enabled, row.active);
    let ink = match (lit, state) {
        (true, _) => Ink::text(),
        (false, State::On) => Ink::of(INK, 0.78),
        (false, State::Off) => Ink::faint(),
        (false, State::OnThenOff | State::OffThenOn) => Ink::of(ACCENT, 0.85),
    };
    let right = glyphs(state.said(), ink, 0);
    let at = inner.saturating_sub(width(&right));
    let room = at.saturating_sub(2 + columns.lead());
    let source = match row.source.as_str() {
        "builtin" => "builtin",
        "project" => "project",
        "folder" => "folder",
        _ => "user",
    };
    let mut text = fit(glyphs(&row.name, ink, 0), columns.name);
    text.extend(glyphs("  ", Ink::faint(), 0));
    text.extend(fit(glyphs(source, Ink::faint(), 0), columns.source));
    text.extend(glyphs("  ", Ink::faint(), 0));
    text.extend(fit(glyphs(&row.description, Ink::faint(), 0), room));
    text.extend(glyphs(
        &" ".repeat(at.saturating_sub(width(&text))),
        Ink::faint(),
        0,
    ));
    text.extend(right);
    let mut entry = Row::of(text);
    entry.lit = lit;
    entry.spots.push((0, inner, Spot::Skill(row.path.clone())));
    entry
}

/// A row of the panel's own words, lit when it is a heading.
fn said(text: &str, ink: Ink, lit: bool, inner: usize) -> Row {
    let mut entry = Row::of(fit(glyphs(text, ink, 0), inner));
    entry.lit = lit;
    entry
}

/// Draws the panel over the last rows of the column `area` gives (its left,
/// its first row, the row it ends before, its width): what keeps a skill
/// from loading, whether a change waits for the next start, the folders that
/// feed them, then a row per skill. Answers the first row it covers and
/// where a click lands on what; `None` when the screen has no room for it.
pub(crate) fn draw(
    canvas: &mut Canvas,
    chat: &Chat,
    ui: &Ui,
    area: (u16, u16, u16, u16),
) -> Option<(u16, Vec<Area>)> {
    let column = usize::from(area.3);
    let wide = WIDE_MAX.min(column).max(WIDE_MIN.min(column));
    let inner = wide.saturating_sub(4);
    let skills = &chat.skills;
    let mut rows = Vec::new();
    let mut chosen = None;
    match &skills.view {
        None => {
            let waiting = skills.unread.is_none();
            let said = (skills.unread.as_deref()).unwrap_or("Reading the skills…");
            let ink = if waiting { Ink::muted() } else { Ink::danger() };
            rows.push(self::said(said, ink, false, inner));
        }
        Some(view) => {
            // What keeps a skill from loading comes before any row, with the
            // path it is about: this panel exists to stop a silent failure.
            if !view.problems.is_empty() {
                rows.push(said(
                    "These keep a skill from loading:",
                    Ink::danger(),
                    true,
                    inner,
                ));
                for problem in &view.problems {
                    rows.push(said(
                        &format!("· {}", problem.message),
                        Ink::danger(),
                        false,
                        inner,
                    ));
                    if let Some(path) = &problem.path {
                        rows.push(said(path, Ink::faint(), false, inner));
                    }
                }
                rows.push(Row::blank());
            }
            // Once, at the top: a change is not the running agent's.
            if view.restart {
                rows.push(said(
                    "A change applies when the agent next starts: on → off says on now, off then.",
                    Ink::of(ACCENT, 0.8),
                    false,
                    inner,
                ));
                rows.push(Row::blank());
            }
            // The folders are read-only here: folder management is elsewhere.
            if !view.folders.is_empty() {
                rows.push(said(
                    &format!(
                        "Folders on the skills setting, read-only here: {}",
                        view.folders.join(", ")
                    ),
                    Ink::faint(),
                    false,
                    inner,
                ));
                rows.push(Row::blank());
            }
            let all = &view.skills;
            if all.is_empty() {
                rows.push(said(
                    "The agent resolves no skill.",
                    Ink::muted(),
                    false,
                    inner,
                ));
            }
            let columns = Columns::of(all);
            let on = (skills.cursor.on(all, |row| &row.path)).map(|row| row.path.clone());
            for skill in all {
                let lit = Some(&skill.path) == on.as_ref()
                    || matches!(&ui.over, Some(Spot::Skill(path)) if path == &skill.path);
                if lit && chosen.is_none() {
                    chosen = Some(rows.len());
                }
                rows.push(row(skill, &columns, lit, inner));
                // What the agent refused of it, under the row it belongs to.
                if let Some(refused) = skills.asked.refused.get(&skill.path) {
                    rows.push(said(refused, Ink::danger(), false, inner));
                }
            }
            rows.push(Row::blank());
            rows.push(said(
                "↑↓ the row · space turns it on or off, through the agent · Esc closes",
                Ink::muted(),
                false,
                inner,
            ));
        }
    }
    let room = pick::room(area).min(ROWS_MAX);
    if room == 0 || rows.is_empty() {
        return None;
    }
    let shown = rows.len().min(room);
    // The chosen row is in view, at the panel's end when the rows run past it.
    let first = match chosen {
        Some(at) if rows.len() > shown => at.saturating_sub(shown - 1).min(rows.len() - shown),
        _ => 0,
    };
    pick::frame(canvas, area, wide, &rows[first..first + shown], TINT)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::skills::View;

    fn listed(name: &str, source: &str, enabled: bool, active: bool) -> serde_json::Value {
        json!({
            "name": name,
            "description": format!("What {name} does."),
            "path": format!("/skills/{name}/SKILL.md"),
            "source": source,
            "enabled": enabled,
            "active": active,
        })
    }

    fn view(skills: &[serde_json::Value]) -> View {
        let result = json!({ "skills": skills });
        let mut listing = super::super::Skills::default();
        assert!(listing.sent(1, super::super::LIST, &json!({})));
        let frame = json!({ "jsonrpc": "2.0", "id": 1, "result": result });
        assert_eq!(listing.answered(1, &frame), Some(true));
        listing.view.expect("a view")
    }

    /// What the screen drew, all of it, its padding and its wraps taken out.
    fn flat(canvas: &Canvas) -> String {
        (canvas.text(0, 0, 100, 40).split_whitespace())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The screen's rows, each as its line read, its padding taken out.
    fn lines(canvas: &Canvas) -> Vec<String> {
        (canvas.text(0, 0, 100, 40).lines())
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    /// A row's line as it is drawn, its ink by word: what the arrow and the
    /// two words of a skill in two minds look like.
    fn drawn(row: &Skill, columns: &Columns) -> String {
        let line = self::row(row, columns, false, 60);
        (line.glyphs.iter()).map(|glyph| glyph.ch).collect()
    }

    // The whole point of the panel: `on` and `off` are two states, and a
    // skill whose two words disagree says so instead of reading as either.
    #[test]
    fn a_skill_in_two_minds_says_both_words() {
        let view = view(&[
            listed("on", "builtin", true, true),
            listed("off", "user", false, false),
            listed("stopped", "folder", false, true),
            listed("started", "project", true, false),
        ]);
        let rows = view.skills;
        let states: Vec<&str> = rows
            .iter()
            .map(|row| State::of(row.enabled, row.active).said())
            .collect();
        assert_eq!(states, ["on", "off", "on → off", "off → on"]);
        let columns = Columns::of(&rows);
        assert!(drawn(&rows[2], &columns).ends_with("on → off"));
        assert!(drawn(&rows[3], &columns).ends_with("off → on"));
        // Space moves the next start's word, never the running agent's: the
        // row carries both so nothing is read back out of what it says.
        assert_eq!(
            (rows[2].enabled, rows[2].active),
            (false, true),
            "a skill turned off while the agent still runs it"
        );
        assert_eq!((rows[3].enabled, rows[3].active), (true, false));
    }

    // The rows come from the answer, in its order, and every skill it lists
    // is a row: a list kept here would drift from the agent's.
    #[test]
    fn every_skill_the_agent_lists_is_a_row() {
        let view = view(&[
            listed("tidy", "user", true, true),
            listed("review", "project", false, false),
        ]);
        let rows = view.skills;
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["tidy", "review"]);
        assert_eq!(rows[0].path, "/skills/tidy/SKILL.md");
        let columns = Columns::of(&rows);
        let line = drawn(&rows[0], &columns);
        assert!(line.starts_with("tidy  user  What tidy does."), "{line:?}");
        assert!(line.ends_with("on"), "{line:?}");
    }

    // A refusal of a toggle must be drawn under the row it belongs to, with
    // the agent's own words, and the row must keep the state the last answer
    // gave it: the agent refused, so nothing changed.
    #[test]
    fn a_refusal_is_shown_under_its_row_and_the_state_stays() {
        let mut chat = Chat::default();
        let result = json!({ "skills": [listed("tidy", "user", true, true)] });
        let mut listing = super::super::Skills::default();
        assert!(listing.sent(1, super::super::LIST, &json!({})));
        let frame = json!({ "jsonrpc": "2.0", "id": 1, "result": result });
        assert_eq!(listing.answered(1, &frame), Some(true));
        listing.asked.refused.insert(
            "/skills/tidy/SKILL.md".to_string(),
            "another entry of the skills setting turns it off".to_string(),
        );
        chat.skills = listing;
        let mut canvas = Canvas::new(100, 40);
        draw(&mut canvas, &chat, &Ui::default(), (0, 0, 40, 100));
        let shown = flat(&canvas);
        let row = (shown.find("tidy")).unwrap_or_else(|| panic!("no row on the screen:\n{shown}"));
        let refused = (shown.find("another entry of the skills setting turns it off"))
            .unwrap_or_else(|| panic!("no refusal on the screen:\n{shown}"));
        assert!(row < refused, "the refusal is under its row:\n{shown}");
        let line = (lines(&canvas).into_iter())
            .find(|line| line.starts_with("tidy "))
            .unwrap_or_else(|| panic!("no row's line:\n{shown}"));
        assert!(
            line.ends_with("on"),
            "the state the answer gave it: {line:?}"
        );
    }

    // A skill that fails silently is the worst case this panel exists to
    // stop: what keeps them from loading is said, with its path, before any
    // skill's row.
    #[test]
    fn the_problems_and_the_restart_notice_come_before_the_rows() {
        let mut chat = Chat::default();
        let mut listing = super::super::Skills::default();
        let result = json!({
            "skills": [listed("tidy", "user", true, true)],
            "problems": [{ "message": "failed to parse the front matter", "path": "/p/odd/SKILL.md" }],
            "restart": true,
            "folders": ["~/.agents/skills"],
        });
        assert!(listing.sent(1, super::super::LIST, &json!({})));
        let frame = json!({ "jsonrpc": "2.0", "id": 1, "result": result });
        assert_eq!(listing.answered(1, &frame), Some(true));
        chat.skills = listing;
        let mut canvas = Canvas::new(100, 40);
        draw(&mut canvas, &chat, &Ui::default(), (0, 0, 40, 100));
        let shown = flat(&canvas);
        let problem = (shown.find("keep a skill from loading"))
            .unwrap_or_else(|| panic!("no problems on the panel:\n{shown}"));
        let message = (shown.find("failed to parse the front matter"))
            .unwrap_or_else(|| panic!("no problem's message:\n{shown}"));
        let path = (shown.find("/p/odd/SKILL.md"))
            .unwrap_or_else(|| panic!("no problem's path:\n{shown}"));
        let restart = (shown.find("A change applies when the agent next starts"))
            .unwrap_or_else(|| panic!("no restart notice:\n{shown}"));
        let folder = (shown.find("~/.agents/skills"))
            .unwrap_or_else(|| panic!("no folders on the panel:\n{shown}"));
        let row = (shown.find("tidy")).unwrap_or_else(|| panic!("no row on the panel:\n{shown}"));
        assert!(problem < message && message < path, "{shown}");
        assert!(
            path < restart && restart < folder && folder < row,
            "{shown}"
        );
        // Said once: not on every row.
        assert_eq!(shown.matches("A change applies").count(), 1, "{shown}");
    }

    // The arrows walk every row, ends included, and Space is on the chosen
    // row while it shows; a chosen skill the answer no longer holds falls
    // back to the first.
    #[test]
    fn the_arrows_walk_the_rows_and_space_is_on_the_chosen_one() {
        let view = view(&[
            listed("a", "user", true, true),
            listed("b", "user", true, true),
            listed("c", "user", true, true),
        ]);
        let rows = view.skills;
        let mut cursor = crate::settings::Cursor::default();
        let on = |cursor: &crate::settings::Cursor| {
            cursor
                .on(&rows, |row| &row.path)
                .map(|row| row.name.clone())
        };
        assert_eq!(on(&cursor).as_deref(), Some("a"));
        cursor.step(1, &rows, |row| &row.path);
        assert_eq!(on(&cursor).as_deref(), Some("a"));
        cursor.step(1, &rows, |row| &row.path);
        assert_eq!(on(&cursor).as_deref(), Some("b"));
        cursor.step(5, &rows, |row| &row.path);
        assert_eq!(on(&cursor).as_deref(), Some("c"));
        cursor.step(-9, &rows, |row| &row.path);
        assert_eq!(on(&cursor).as_deref(), Some("a"));
        cursor.chosen = Some("/skills/gone/SKILL.md".to_string());
        assert_eq!(on(&cursor).as_deref(), Some("a"));
    }
}
