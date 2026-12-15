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
    // The state is the point of the row: the name and source columns
    // shrink to hold it whole at the least width, the description
    // taking what is left, rather than the row running past the panel.
    let name_w = columns.name.min(at.saturating_sub(columns.source + 4));
    let source_w = columns.source.min(at.saturating_sub(name_w + 4));
    let room = at.saturating_sub(name_w + source_w + 6);
    let mut text = fit(glyphs(&row.name, ink, 0), name_w);
    text.extend(glyphs("  ", Ink::faint(), 0));
    // The source as the agent wrote it: an unknown one is not relabelled.
    text.extend(fit(glyphs(&row.source, Ink::faint(), 0), source_w));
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
    // The glyphs start two cells in (the frame's padding): the click
    // lands where they stand, state included.
    entry.spots.push((2, inner + 2, Spot::Skill(row.path.clone())));
    entry
}

/// A row of words from the answer, lit when it is a heading: cleaned and
/// stripped of harness tags here, at the drawing, since paths and
/// refusals arrive as the agent wrote them.
fn said(text: &str, ink: Ink, lit: bool, inner: usize) -> Row {
    let text = crate::acp::prose(text);
    let text = crate::text::one_line(&crate::text::clean(&text));
    let mut entry = Row::of(fit(glyphs(&text, ink, 0), inner));
    entry.lit = lit;
    entry
}

/// One row of the panel before it is drawn: only the rows in view are
/// built into glyphs, so a long list of problems costs a frame what the
/// screen shows, not what it hides.
enum Draft {
    Say(String, Ink, bool),
    Folders,
    Skill(usize),
    Blank,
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
    let mut drafts: Vec<Draft> = Vec::new();
    // The chosen skill's row in `drafts`, and its refusal row under it
    // when the agent refused it: the window's anchors.
    let mut chosen: Option<usize> = None;
    let mut chosen_end: Option<usize> = None;
    let mut columns = Columns::of(&[]);
    match &skills.view {
        None => {
            let waiting = skills.unread.is_none();
            let text = (skills.unread.as_deref()).unwrap_or("Reading the skills\u{2026}");
            let ink = if waiting { Ink::muted() } else { Ink::danger() };
            drafts.push(Draft::Say(text.to_string(), ink, false));
        }
        Some(view) => {
            // A view kept after a failed re-read (or the agent's leaving)
            // is stale: said at the top, never shown as current.
            if let Some(unread) = &skills.unread {
                drafts.push(Draft::Say(unread.clone(), Ink::danger(), true));
                drafts.push(Draft::Blank);
            }
            // What keeps a skill from loading comes before any row, with the
            // path it is about: this panel exists to stop a silent failure.
            if !view.problems.is_empty() {
                drafts.push(Draft::Say(
                    "These keep a skill from loading:".to_string(),
                    Ink::danger(),
                    true,
                ));
                for problem in &view.problems {
                    drafts.push(Draft::Say(
                        format!("\u{b7} {}", problem.message),
                        Ink::danger(),
                        false,
                    ));
                    if let Some(path) = &problem.path {
                        drafts.push(Draft::Say(path.clone(), Ink::faint(), false));
                    }
                }
                drafts.push(Draft::Blank);
            }
            // Once, at the top: a change is not the running agent's.
            if view.restart {
                drafts.push(Draft::Say(
                    "A change applies when the agent next starts: on \u{2192} off says on now, off then.".to_string(),
                    Ink::of(ACCENT, 0.8),
                    false,
                ));
                drafts.push(Draft::Blank);
            }
            // The folders are read-only here: folder management is elsewhere.
            if !view.folders.is_empty() {
                drafts.push(Draft::Folders);
                drafts.push(Draft::Blank);
            }
            if view.skills.is_empty() {
                drafts.push(Draft::Say(
                    "The agent resolves no skill.".to_string(),
                    Ink::muted(),
                    false,
                ));
            }
            columns = Columns::of(&view.skills);
            // At the least width the widest state still fits whole: the
            // lead columns give up cells together, keeping their alignment.
            let widest_state = view
                .skills
                .iter()
                .map(|skill| width_of(State::of(skill.enabled, skill.active).said()))
                .max()
                .unwrap_or(0);
            let lead_most = inner.saturating_sub(widest_state + 2);
            if columns.lead() > lead_most {
                let excess = columns.lead() - lead_most;
                let cut = excess.min(columns.name.saturating_sub(1));
                columns.name -= cut;
                let excess = excess - cut;
                let cut = excess.min(columns.source);
                columns.source -= cut;
                if columns.lead() > lead_most {
                    columns.name = columns.name.saturating_sub(columns.lead() - lead_most);
                }
            }
            let on = (skills.cursor.on(&view.skills, |row| &row.path)).map(|row| row.path.clone());
            for (at, skill) in view.skills.iter().enumerate() {
                if on.as_deref() == Some(skill.path.as_str()) && chosen.is_none() {
                    chosen = Some(drafts.len());
                }
                drafts.push(Draft::Skill(at));
                // What the agent refused of it, under the row it belongs to.
                if let Some(refused) = skills.asked.refused.get(&skill.path) {
                    if on.as_deref() == Some(skill.path.as_str()) && chosen_end.is_none() {
                        chosen_end = Some(drafts.len());
                    }
                    drafts.push(Draft::Say(refused.clone(), Ink::danger(), false));
                }
            }
            drafts.push(Draft::Blank);
            drafts.push(Draft::Say(
                "\u{2191}\u{2193} the row \u{b7} space turns it on or off, through the agent \u{b7} Esc closes".to_string(),
                Ink::muted(),
                false,
            ));
        }
    }
    let room = pick::room(area).min(ROWS_MAX);
    if room == 0 || drafts.is_empty() {
        return None;
    }
    let shown = drafts.len().min(room);
    let most = drafts.len() - shown;
    // Where the panel stands is the cursor's kept place, not recomputed
    // from the lit row each frame (a resting pointer would steal it):
    // a reveal brought by an arrow moves it just enough, and a refusal
    // landed under the chosen row brings its own row with it. At the
    // opening the place is the top, problems and all.
    let (top_cell, reveal_cell) = skills.cursor.place();
    let mut first = top_cell.get().min(most);
    if reveal_cell.take() {
        if let Some(at) = chosen {
            let end = chosen_end.unwrap_or(at);
            if at < first {
                first = at;
            } else if end >= first + shown {
                first = (end + 1).saturating_sub(shown).min(most).min(at);
            }
        }
    }
    if let (Some(at), Some(end)) = (chosen, chosen_end) {
        if at >= first && at < first + shown && end >= first + shown && shown >= 2 {
            first = (end + 1 - shown).min(most);
        }
    }
    top_cell.set(first);
    let on_path = (skills.view.as_ref()).and_then(|view| {
        chosen.and_then(|_| skills.cursor.on(&view.skills, |row| &row.path).map(|row| row.path.clone()))
    });
    let rows: Vec<Row> = drafts[first..first + shown]
        .iter()
        .map(|draft| match draft {
            Draft::Say(text, ink, lit) => said(text, *ink, *lit, inner),
            Draft::Folders => {
                let folders = skills
                    .view
                    .as_ref()
                    .map_or_else(String::new, |view| view.folders.join(", "));
                said(
                    &format!("Folders on the skills setting, read-only here: {folders}"),
                    Ink::faint(),
                    false,
                    inner,
                )
            }
            Draft::Skill(at) => {
                let view = skills.view.as_ref().expect("a skill row of a view");
                let skill = &view.skills[*at];
                let lit = on_path.as_deref() == Some(skill.path.as_str())
                    || matches!(&ui.over, Some(Spot::Skill(path)) if path == &skill.path);
                row(skill, &columns, lit, inner)
            }
            Draft::Blank => Row::blank(),
        })
        .collect();
    pick::frame(canvas, area, wide, &rows, TINT)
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

    fn read_listing(result: serde_json::Value) -> crate::skills::Skills {
        let mut listing = super::super::Skills::default();
        assert!(listing.sent(1, super::super::LIST, &json!({})));
        let frame = json!({ "jsonrpc": "2.0", "id": 1, "result": result });
        assert_eq!(listing.answered(1, &frame), Some(true));
        listing
    }

    fn many(count: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|at| listed(&format!("skill{at}"), "user", true, true))
            .collect()
    }

    // How the window can fail, listed before the code: problems above the
    // first skill pushed out of view at the opening; a refusal under the
    // chosen row at the window's end cut off; a resting pointer stealing
    // the scroll from the cursor; the state cut at the least width; a
    // stale view shown as current after a failed re-read; a click landing
    // two cells off the row it names.
    #[test]
    fn the_window_opens_on_the_problems_and_holds_the_refusal() {
        let problems: Vec<serde_json::Value> = (0..30)
            .map(|at| json!({ "message": format!("bad {at}") }))
            .collect();
        let mut chat = Chat::default();
        chat.skills = read_listing(json!({
            "skills": many(5),
            "problems": problems,
        }));
        let mut canvas = Canvas::new(100, 40);
        draw(&mut canvas, &chat, &Ui::default(), (0, 0, 40, 100));
        let shown = flat(&canvas);
        assert!(shown.contains("keep a skill from loading"), "{shown}");
        assert!(shown.contains("bad 0"), "{shown}");

        // The chosen last skill, refused: its refusal row is in view.
        let mut listing = read_listing(json!({ "skills": many(25) }));
        listing.cursor.chosen = Some("/skills/skill24/SKILL.md".to_string());
        listing.cursor.reveal();
        listing
            .asked
            .refused
            .insert("/skills/skill24/SKILL.md".to_string(), "refused24 reason".to_string());
        let mut chat = Chat::default();
        chat.skills = listing;
        let mut canvas = Canvas::new(100, 40);
        draw(&mut canvas, &chat, &Ui::default(), (0, 0, 40, 100));
        let shown = flat(&canvas);
        assert!(shown.contains("skill24"), "{shown}");
        assert!(shown.contains("refused24 reason"), "{shown}");

        // A pointer resting on the first row does not move the window
        // from the cursor's kept place.
        let mut listing = read_listing(json!({ "skills": many(25) }));
        listing.cursor.chosen = Some("/skills/skill20/SKILL.md".to_string());
        listing.cursor.show(8);
        let mut chat = Chat::default();
        chat.skills = listing;
        let mut ui = Ui::default();
        ui.over = Some(Spot::Skill("/skills/skill0/SKILL.md".to_string()));
        let mut canvas = Canvas::new(100, 40);
        draw(&mut canvas, &chat, &ui, (0, 0, 40, 100));
        let shown = flat(&canvas);
        assert!(shown.contains("skill20"), "{shown}");
        assert!(
            !shown.split_whitespace().any(|word| word == "skill0"),
            "{shown}"
        );
    }

    #[test]
    fn narrow_and_stale_rows_still_say_their_state() {
        // At the least width the state and source stand whole.
        let mut chat = Chat::default();
        chat.skills = read_listing(json!({
            "skills": [listed("averyverylongskillnamethatislong", "builtin", true, false)],
        }));
        let mut canvas = Canvas::new(44, 20);
        draw(&mut canvas, &chat, &Ui::default(), (0, 0, 20, 44));
        let shown = canvas.text(0, 0, 44, 20);
        assert!(shown.contains("builtin"), "{shown}");
        assert!(shown.contains("off \u{2192} on"), "{shown}");

        // A kept view after a failed re-read says it is stale at the top.
        let mut listing = read_listing(json!({ "skills": many(1) }));
        listing.unread = Some("The agent's skills could not be read.".to_string());
        let mut chat = Chat::default();
        chat.skills = listing;
        let mut canvas = Canvas::new(100, 40);
        let (_first, spots) = draw(&mut canvas, &chat, &Ui::default(), (0, 0, 40, 100))
            .expect("the panel shows");
        let shown = flat(&canvas);
        assert!(shown.contains("could not be read"), "{shown}");
        assert!(shown.contains("skill0"), "{shown}");
        // The row is clicked where its glyphs stand, two cells in.
        let spot = spots
            .iter()
            .find(|spot| spot.spot == Spot::Skill("/skills/skill0/SKILL.md".to_string()))
            .expect("the row's spot");
        assert_eq!(spot.from, 2);
    }
}
