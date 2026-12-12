//! The skills screen, in the conversation's place: one row per skill the
//! agent resolves, drawn from its answer and never from a list kept here.
//! A row says the skill's name, where it comes from, what it does, and —
//! the point of the screen — whether it is on: `on` and `off` are the two
//! states, and a skill the answer puts in two minds (toggled off while the
//! running agent still has it, or on while the agent does not yet) says so
//! with an arrow, `on → off`, and gains a restart notice at the top.
//!
//! What keeps a skill from loading is said before any row: a skill that
//! fails silently is the worst case this screen exists to stop. The
//! folders the `skills` setting adds are one read-only line: managing them
//! is not this screen's business.

use std::cell::Cell;

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::{self, words, Spot};
use crate::line::Line;
use crate::text::{fit, glyphs, width, width_of, Ink};
use crate::theme::{ACCENT, INK, RAISED};
use crate::view::{Screen, Ui};

use super::View;

/// How wide a skill's name column runs at most, and at least.
const NAME_MOST: usize = 24;
const NAME_LEAST: usize = 8;
/// How wide its source's column runs at most.
const SOURCE_MOST: usize = 7;

/// Where a skill stands between what the agent loads when it starts
/// (`enabled`) and what the running agent has (`active`). The two agree,
/// or they will after a restart — and the screen says which, never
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

/// One row of the screen: a skill the agent resolves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub name: String,
    /// `builtin`, `user`, `folder` or `project`, as the agent words it.
    pub source: String,
    pub description: String,
    /// Its file: what Enter writes, and the row's identity.
    pub path: String,
    pub enabled: bool,
    pub active: bool,
}

impl Row {
    #[must_use]
    pub(crate) fn state(&self) -> State {
        State::of(self.enabled, self.active)
    }
}

impl View {
    /// One row per skill the agent lists, in its order: what it says comes
    /// first, and a skill it puts in two minds keeps both words.
    #[must_use]
    pub(crate) fn rows(&self) -> Vec<Row> {
        (self.skills.iter())
            .map(|skill| Row {
                name: skill.name.clone(),
                source: skill.source.clone(),
                description: skill.description.clone(),
                path: skill.path.clone(),
                enabled: skill.enabled,
                active: skill.active,
            })
            .collect()
    }
}

/// The screen as the user left it.
#[derive(Clone, Default)]
pub(crate) struct Sheet {
    /// The row the arrows are on, by the skill's file: an answer to a
    /// toggle keeps the place.
    pub chosen: Option<String>,
    /// The first row in view, and whether the chosen row is to be brought into it.
    top: Cell<usize>,
    reveal: Cell<bool>,
}

impl Sheet {
    /// The row Enter acts on: the one the arrows chose, while it shows; else
    /// the first.
    #[must_use]
    pub(crate) fn on<'a>(&self, rows: &'a [Row]) -> Option<&'a Row> {
        let chosen = |row: &&Row| Some(&row.path) == self.chosen.as_ref();
        rows.iter().find(chosen).or_else(|| rows.first())
    }

    /// The arrows: the chosen row moves `by` rows through `rows`.
    pub(crate) fn step(&mut self, by: isize, rows: &[Row]) {
        let last = rows.len().saturating_sub(1);
        let at = (rows.iter())
            .position(|row| Some(&row.path) == self.chosen.as_ref())
            .map_or(0, |at| at.saturating_add_signed(by).min(last));
        self.chosen = rows.get(at).map(|row| row.path.clone());
        self.reveal.set(true);
    }

    /// The screen's first row in view moves to `to`.
    pub(crate) fn show(&mut self, to: usize) {
        self.top.set(to);
    }
}

/// How wide the name and source columns run, from what the answer names:
/// a column is as wide as its widest row, within what the screen keeps for
/// the description.
struct Columns {
    name: usize,
    source: usize,
}

impl Columns {
    fn of(rows: &[Row]) -> Columns {
        let widest = |of: fn(&Row) -> usize| rows.iter().map(of).max().unwrap_or(0);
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
fn page_row(row: &Row, ui: &Ui, chosen: bool, columns: &Columns, inner: usize) -> connect::Row {
    let state = row.state();
    let ink = match (chosen, state) {
        (true, _) => Ink::text(),
        (false, State::On) => Ink::of(INK, 0.78),
        (false, State::Off) => Ink::faint(),
        (false, State::OnThenOff | State::OffThenOn) => Ink::of(ACCENT, 0.85),
    };
    let right = glyphs(state.said(), ink, 0);
    let at = inner.saturating_sub(2 + width(&right));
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
        &" ".repeat(at.saturating_sub(2 + width(&text))),
        Ink::faint(),
        0,
    ));
    text.extend(right);
    let mut line = Line::at(2, text);
    let spot = Spot::Skill(row.path.clone());
    let lit = chosen || ui.over.as_ref() == Some(&spot);
    if lit {
        line = line.on(RAISED, 0, inner);
    }
    connect::Row::of(line).on(0, inner, spot)
}

/// Draws the skills screen under the wordmark: what keeps a skill from
/// loading, whether a change waits for the next start, the folders that
/// feed them, then a row per skill.
pub(crate) fn draw(canvas: &mut Canvas, chat: &Chat, ui: &Ui, sheet: &Sheet) -> Screen {
    let inner = usize::from(connect::column(canvas));
    let skills = &chat.skills;
    let mut rows = Vec::new();
    let mut seen = None;
    match &skills.view {
        None => {
            let waiting = skills.unread.is_none();
            let said = (skills.unread.as_deref()).unwrap_or("Reading the skills…");
            let ink = if waiting { Ink::muted() } else { Ink::danger() };
            rows.extend(words(said, ink, 0, inner));
        }
        Some(view) => {
            // What keeps a skill from loading comes before any row, with the
            // path it is about: this screen exists to stop a silent failure.
            if !view.problems.is_empty() {
                rows.extend(words(
                    "These keep a skill from loading:",
                    Ink::danger(),
                    0,
                    inner,
                ));
                for problem in &view.problems {
                    let said = format!("· {}", problem.message);
                    rows.extend(words(&said, Ink::danger(), 2, inner));
                    if let Some(path) = &problem.path {
                        rows.extend(words(path, Ink::faint(), 4, inner));
                    }
                }
                rows.push(connect::Row::blank());
            }
            // Once, at the top: a change is not the running agent's.
            if view.restart {
                rows.extend(words(
                    "A change applies when the agent next starts: what the running agent has \
                     is on the left of the arrow.",
                    Ink::of(ACCENT, 0.8),
                    0,
                    inner,
                ));
                rows.push(connect::Row::blank());
            }
            // The folders are read-only here: folder management is elsewhere.
            if !view.folders.is_empty() {
                let line = format!(
                    "Folders on the skills setting, read-only here: {}",
                    view.folders.join(", ")
                );
                rows.extend(words(&line, Ink::faint(), 0, inner));
                rows.push(connect::Row::blank());
            }
            let all = view.rows();
            if all.is_empty() {
                rows.extend(words(
                    "The agent resolves no skill.",
                    Ink::muted(),
                    0,
                    inner,
                ));
            }
            let columns = Columns::of(&all);
            let on = sheet.on(&all).map(|row| row.path.clone());
            for row in &all {
                let chosen = Some(&row.path) == on.as_ref();
                if chosen {
                    seen = Some((rows.len(), rows.len() + 1));
                }
                rows.push(page_row(row, ui, chosen, &columns, inner));
                // What the agent refused of it, under the row it belongs to.
                if let Some(refused) = skills.refused.get(&row.path) {
                    rows.extend(words(refused, Ink::danger(), 4, inner));
                }
            }
            rows.push(connect::Row::blank());
            rows.extend(words(
                "Enter turns the skill under the arrows on or off, through the agent. \
                 on → off: it is on now and off at the next start. Esc leaves this screen.",
                Ink::muted(),
                0,
                inner,
            ));
        }
    }
    connect::page(
        canvas,
        ui,
        "Skills",
        rows,
        seen,
        (&sheet.top, &sheet.reveal),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn listed(name: &str, source: &str, enabled: bool, active: bool) -> serde_json::Value {
        json!({
            "name": name,
            "description": format!("What {name} does."),
            "path": format!("/skills/{name}/SKILL.md"),
            "location": "/skills",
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
    fn drawn(row: &Row, columns: &Columns) -> String {
        let line = page_row(row, &Ui::default(), false, columns, 60);
        (line.line.glyphs.iter()).map(|glyph| glyph.ch).collect()
    }

    // The whole point of the screen: `on` and `off` are two states, and a
    // skill whose two words disagree says so instead of reading as either.
    #[test]
    fn a_skill_in_two_minds_says_both_words() {
        let view = view(&[
            listed("on", "builtin", true, true),
            listed("off", "user", false, false),
            listed("stopped", "folder", false, true),
            listed("started", "project", true, false),
        ]);
        let rows = view.rows();
        let states: Vec<&str> = rows.iter().map(|row| row.state().said()).collect();
        assert_eq!(states, ["on", "off", "on → off", "off → on"]);
        let columns = Columns::of(&rows);
        assert!(drawn(&rows[2], &columns).ends_with("on → off"));
        assert!(drawn(&rows[3], &columns).ends_with("off → on"));
        // Enter moves the next start's word, never the running agent's: the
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
        let rows = view.rows();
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
        listing.refused.insert(
            "/skills/tidy/SKILL.md".to_string(),
            "another entry of the skills setting turns it off".to_string(),
        );
        chat.skills = listing;
        let mut canvas = Canvas::new(100, 40);
        draw(&mut canvas, &chat, &Ui::default(), &Sheet::default());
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

    // A skill that fails silently is the worst case this screen exists to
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
        draw(&mut canvas, &chat, &Ui::default(), &Sheet::default());
        let shown = flat(&canvas);
        let problem = (shown.find("keep a skill from loading"))
            .unwrap_or_else(|| panic!("no problems on the screen:\n{shown}"));
        let message = (shown.find("failed to parse the front matter"))
            .unwrap_or_else(|| panic!("no problem's message:\n{shown}"));
        let path = (shown.find("/p/odd/SKILL.md"))
            .unwrap_or_else(|| panic!("no problem's path:\n{shown}"));
        let restart = (shown.find("A change applies when the agent next starts"))
            .unwrap_or_else(|| panic!("no restart notice:\n{shown}"));
        let folder = (shown.find("~/.agents/skills"))
            .unwrap_or_else(|| panic!("no folders on the screen:\n{shown}"));
        let row = (shown.find("tidy")).unwrap_or_else(|| panic!("no row on the screen:\n{shown}"));
        assert!(problem < message && message < path, "{shown}");
        assert!(
            path < restart && restart < folder && folder < row,
            "{shown}"
        );
        // Said once: not on every row.
        assert_eq!(shown.matches("A change applies").count(), 1, "{shown}");
    }

    // The arrows walk every row, ends included, and Enter is on the chosen
    // row while it shows; a chosen skill the answer no longer holds falls
    // back to the first.
    #[test]
    fn the_arrows_walk_the_rows_and_enter_is_on_the_chosen_one() {
        let view = view(&[
            listed("a", "user", true, true),
            listed("b", "user", true, true),
            listed("c", "user", true, true),
        ]);
        let rows = view.rows();
        let mut sheet = Sheet::default();
        assert_eq!(sheet.on(&rows).map(|row| row.name.as_str()), Some("a"));
        sheet.step(1, &rows);
        assert_eq!(sheet.on(&rows).map(|row| row.name.as_str()), Some("a"));
        sheet.step(1, &rows);
        assert_eq!(sheet.on(&rows).map(|row| row.name.as_str()), Some("b"));
        sheet.step(5, &rows);
        assert_eq!(sheet.on(&rows).map(|row| row.name.as_str()), Some("c"));
        sheet.step(-9, &rows);
        assert_eq!(sheet.on(&rows).map(|row| row.name.as_str()), Some("a"));
        sheet.chosen = Some("/skills/gone/SKILL.md".to_string());
        assert_eq!(sheet.on(&rows).map(|row| row.name.as_str()), Some("a"));
    }
}
