//! The saved conversations of the session's folder, as the agent lists
//! them (`session/list`, `crates/uh-daemon/src/acp/history.rs`), and the
//! screen that shows them, the newest first, in the conversation's place:
//! one opens (its agent starts on its file), the one that is open has the
//! check, and one can be deleted once the row asked again.

use serde_json::Value;
use uh_types::acp::types::SessionListEntry;

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::{self, field, words, Row, Spot};
use crate::draft::Draft;
use crate::line::Line;
use crate::mention::without_links;
use crate::motion::spinner;
use crate::settings::Cursor;
use crate::text::{clean, fit, glyphs, one_line, width, Glyph, Ink};
use crate::theme::{DANGER, INK, RAISED};
use crate::view::{Screen, Ui};

/// Deletes a saved conversation.
pub(crate) const DELETE: &str = "_unharnessed/sessions/delete";
/// From this many conversations on, a field filters them.
const SEARCH_FROM: usize = 8;
/// The most of a title kept for the screen and the filter: a title a
/// foreign agent sends whole is cut here, once, rather than measured
/// and lower-cased again at every frame.
const TITLE_MOST: usize = 512;

/// One saved conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Saved {
    pub id: String,
    /// The start of its first message.
    pub title: Option<String>,
    /// Its title lower-cased once, as the filter reads it (the untitled
    /// fell-back included): the search does not lower-case every title
    /// again at every frame.
    pub lower: String,
    /// When its file was last written, in seconds since 1970.
    pub updated: Option<i64>,
    /// Its file, which an agent starts on.
    pub path: String,
    /// It is the one the agent that listed it holds.
    pub current: bool,
}

/// The rows of a `session/list` answer, one at a time: the answer's own key is
/// the method's envelope (the contract types the rows, not the envelopes), and
/// a row it cannot read is left out rather than costing the list.
#[must_use]
pub(crate) fn rows(result: &Value) -> Vec<SessionListEntry> {
    let rows = result.get("sessions").and_then(Value::as_array);
    (rows.into_iter().flatten())
        .filter_map(|row| serde_json::from_value(row.clone()).ok())
        .collect()
}

/// The conversations a `session/list` answered, in its order: a repeated
/// id or a repeated file (a session file copied within its folder) is
/// kept once, the first of them as listed.
#[must_use]
pub(crate) fn listed(result: &Value) -> Vec<Saved> {
    let raw = result.get("sessions").and_then(Value::as_array);
    let mut seen_ids: Vec<String> = Vec::new();
    let mut seen_paths: Vec<String> = Vec::new();
    let mut listed: Vec<Saved> = Vec::new();
    for row in rows(result) {
        // As it was written, on one line, without its tags: the links of
        // its mentions are the agent's, and a tag in its first message
        // is harness metadata, shown on no screen.
        let title = row
            .title
            .map(|title| {
                let shown = crate::acp::prose(without_links(&title));
                cut(&clean(&one_line(&shown)))
            })
            .filter(|title| !title.is_empty());
        // A row without its file is no conversation an agent could open.
        let Some(meta) = row.meta else { continue };
        let entry = Saved {
            lower: title
                .as_deref()
                .map_or_else(|| "untitled".to_string(), str::to_lowercase),
            id: row.session_id,
            title,
            updated: row.updated_at.as_deref().and_then(seconds),
            path: meta.unharnessed.path,
            current: meta.unharnessed.current,
        };
        if seen_ids.contains(&entry.id) || seen_paths.contains(&entry.path) {
            continue;
        }
        seen_ids.push(entry.id.clone());
        seen_paths.push(entry.path.clone());
        listed.push(entry);
    }
    // Every row left out is the list costing one row, as documented on
    // `rows`; none left in, from an answer that offered some (or offered
    // no rows at all), is said where it can be seen, the log, rather
    // than screenfuls of "no conversation": the caller that holds the
    // answer can also hold this as the screen's error.
    if raw.is_none() || (raw.is_some_and(|raw| !raw.is_empty()) && listed.is_empty()) {
        tracing::warn!(
            event = "tui_history_unreadable",
            "the conversations answer held no row that could be read"
        );
    }
    listed
}

/// `title` cut to its first `TITLE_MOST` characters, at a character's edge.
fn cut(title: &str) -> String {
    match title.char_indices().nth(TITLE_MOST) {
        Some((at, _)) => title[..at].to_string(),
        None => title.to_string(),
    }
}

/// A moment's field of exactly `width` digits, its value: a sign, a
/// padding past the width, or any other character is not a field the
/// agent writes.
fn digits(text: &str, width: usize) -> Option<i64> {
    if text.len() != width || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()
}

/// The seconds since 1970 of a moment the agent wrote
/// (`2026-11-20T08:15:30.250Z`); `None` for what is not one.
fn seconds(moment: &str) -> Option<i64> {
    let (date, time) = moment.strip_suffix('Z')?.split_once('T')?;
    // Exactly three fields a side: a fourth is not a moment the agent
    // writes, and a year past four digits is not one either (its days
    // multiplied out below would overflow).
    if date.split('-').count() != 3 {
        return None;
    }
    let mut date = date.splitn(3, '-');
    let (year, month, day) = (
        digits(date.next()?, 4)?,
        digits(date.next()?, 2)?,
        digits(date.next()?, 2)?,
    );
    let (whole, fraction) = match time.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (time, None),
    };
    // A fraction the agent writes is digits; what follows a point and is
    // not (or is nothing) is not a moment it wrote either.
    if fraction.is_some_and(|fraction| {
        fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return None;
    }
    if whole.split(':').count() != 3 {
        return None;
    }
    let mut time = whole.splitn(3, ':');
    let (hour, minute, second) = (
        digits(time.next()?, 2)?,
        digits(time.next()?, 2)?,
        digits(time.next()?, 2)?,
    );
    // The month's length, February's leap day included.
    let length = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => return None,
    };
    let fine = (1..=length).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..=60).contains(&second);
    if !fine {
        return None;
    }
    // The days since 1970 of a date of the calendar, its year from March.
    // Checked throughout: a year the range above let by (none can
    // overflow now) would still multiply out safely, never panic or wrap.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era.checked_mul(146_097)?.checked_add(
        of_era
            .checked_mul(365)?
            .checked_add(of_era / 4)?
            .checked_sub(of_era / 100)?
            .checked_add(of_year)?
            .checked_sub(719_468)?,
    )?;
    days.checked_mul(86_400)?
        .checked_add(hour.checked_mul(3_600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)
}

/// How long ago something `seconds` old happened, in words: no clock of
/// the user's is needed to read it.
#[must_use]
pub(crate) fn ago(seconds: i64) -> String {
    let (minutes, hours, days) = (seconds / 60, seconds / 3_600, seconds / 86_400);
    match () {
        () if minutes < 1 => "just now".to_string(),
        () if hours < 1 => format!("{minutes} min ago"),
        () if days < 1 => format!("{hours} h ago"),
        () if days < 2 => "yesterday".to_string(),
        () if days < 14 => format!("{days} days ago"),
        () if days < 60 => format!("{} weeks ago", days / 7),
        () if days < 730 => format!("{} months ago", days / 30),
        () => format!("{} years ago", days / 365),
    }
}

/// The conversations' screen as the user left it.
#[derive(Clone, Default)]
pub(crate) struct History {
    /// What the rows are filtered by.
    pub query: Draft,
    /// The row the arrows chose, and where the page is in the rows.
    pub cursor: Cursor,
    /// The row that asks once more before it is deleted.
    pub asking: Option<String>,
}

impl History {
    /// The conversations whose title holds what is typed.
    #[must_use]
    pub(crate) fn shown<'a>(&self, saved: &'a [Saved]) -> Vec<&'a Saved> {
        let words = self.query.text().trim().to_lowercase();
        (saved.iter())
            .filter(|chat| words.is_empty() || chat.lower.contains(&words))
            .collect()
    }

    /// The row Enter opens: the one the arrows chose, while it shows; else
    /// the first that is not open already.
    #[must_use]
    pub(crate) fn on<'a>(&self, saved: &'a [Saved]) -> Option<&'a Saved> {
        self.on_shown(&self.shown(saved))
    }

    /// The row Enter opens among `shown`, the rows already filtered this frame.
    #[must_use]
    fn on_shown<'a>(&self, shown: &[&'a Saved]) -> Option<&'a Saved> {
        let chosen = |chat: &&&Saved| Some(&chat.id) == self.cursor.chosen.as_ref();
        (shown.iter().find(chosen))
            .or_else(|| shown.iter().find(|chat| !chat.current))
            .or(shown.first())
            .copied()
    }

    /// The arrows: the chosen row moves `by` rows through those shown.
    pub(crate) fn step(&mut self, by: isize, saved: &[Saved]) {
        let shown = self.shown(saved);
        let on = self.on_shown(&shown).map(|chat| &chat.id);
        let at = shown.iter().position(|chat| Some(&chat.id) == on);
        let next = match at {
            Some(at) => at
                .saturating_add_signed(by)
                .min(shown.len().saturating_sub(1)),
            None if by > 0 => 0,
            None => shown.len().saturating_sub(1),
        };
        self.cursor.chosen = shown.get(next).map(|chat| chat.id.clone());
        self.asking = None;
        self.cursor.reveal();
    }

    /// The filter changed: the rows did, none of them is chosen, and they
    /// show from the first.
    pub(crate) fn searched(&mut self) {
        self.cursor.show(0);
        self.cursor.chosen = None;
        self.asking = None;
    }

    /// The row `id` asks once more before it is deleted.
    pub(crate) fn ask(&mut self, id: &str) {
        self.cursor.chosen = Some(id.to_string());
        self.asking = Some(id.to_string());
        self.cursor.reveal();
    }

    /// The screen's first row in view moves to `to`.
    pub(crate) fn show(&mut self, to: usize) {
        self.cursor.show(to);
    }
}

/// What a conversation is called: the start of its first message.
fn title(chat: &Saved) -> &str {
    chat.title.as_deref().unwrap_or("Untitled")
}

/// A conversation's row: its title, and on the right when it was last
/// written to, or the check of the one that is open. Lit (it is chosen, or
/// under the pointer), what deletes it stands before that; asked once
/// more, the button that does.
fn row(chat: &Saved, history: &History, ui: &Ui, lit: bool, inner: usize) -> Row {
    let over = |spot: &Spot| ui.over.as_ref() == Some(spot);
    let forget = Spot::Forget(chat.id.clone());
    let asking = history.asking.as_ref() == Some(&chat.id);
    let when = match chat.updated {
        _ if chat.current => glyphs("✓", Ink::accent(), 0),
        Some(updated) => glyphs(&ago(ui.clock - updated), Ink::faint(), 0),
        None => Vec::new(),
    };
    // What a click deletes with, and the cells it takes with the page's around it.
    let delete: Vec<Glyph> = if chat.current {
        Vec::new()
    } else if asking {
        let ink = Ink::danger().on(DANGER, if over(&forget) { 0.3 } else { 0.2 });
        glyphs(" Delete ", ink, 0)
    } else if lit {
        let ink = if over(&forget) {
            Ink::text()
        } else {
            Ink::faint()
        };
        glyphs("Delete", ink, 0)
    } else {
        Vec::new()
    };
    let empty = delete.is_empty();
    let wide = width(&delete);
    let right = match (empty, when.is_empty() || asking) {
        (true, _) => when,
        (false, true) => delete,
        (false, false) => {
            let mut right = delete;
            right.extend(glyphs("   ", Ink::faint(), 0));
            right.extend(when);
            right
        }
    };
    let room = inner.saturating_sub(4 + width(&right) + if right.is_empty() { 0 } else { 2 });
    let ink = match (&chat.title, lit) {
        (None, _) => Ink::faint(),
        (Some(_), true) => Ink::text(),
        (Some(_), false) => Ink::of(INK, 0.78),
    };
    let mut text = fit(glyphs(title(chat), ink, 0), room);
    let at = inner.saturating_sub(2 + width(&right));
    text.extend(glyphs(
        &" ".repeat(at.saturating_sub(2 + width(&text))),
        Ink::faint(),
        0,
    ));
    text.extend(right);
    let mut line = Line::at(2, text);
    if lit {
        line = line.on(RAISED, 0, inner);
    }
    let open = Spot::Chat(chat.id.clone());
    if empty {
        return Row::of(line).on(0, inner, open);
    }
    let to = at + wide + 1;
    Row::of(line)
        .on(0, at.saturating_sub(1), open.clone())
        .on(at.saturating_sub(1), to, forget)
        .on(to, inner, open)
}

/// Draws the conversations' screen under the wordmark: its title, a click
/// on which leaves it, the filter once they are many, then a row each.
pub(crate) fn draw(
    canvas: &mut Canvas,
    chat: &Chat,
    ui: &Ui,
    history: &History,
    now: f64,
) -> Screen {
    let inner = usize::from(connect::column(canvas));
    let mut rows = Vec::new();
    let mut seen = None;
    let query = history.query.text();
    let saved = chat.history.as_deref();
    if saved.is_some_and(|saved| saved.len() >= SEARCH_FROM) || !query.is_empty() {
        rows.extend(field(
            &history.query,
            "Search conversations",
            true,
            0,
            inner,
        ));
        rows.push(Row::blank());
    }
    match saved {
        None if chat.history_error.is_none() => {
            let mut wait = glyphs(&spinner(now).to_string(), Ink::accent(), 0);
            wait.extend(glyphs(" Reading the conversations", Ink::muted(), 0));
            rows.push(Row::of(Line::of(wait)));
        }
        None => {}
        Some([]) => {
            let none = "No conversation yet in this folder.";
            rows.extend(words(none, Ink::muted(), 0, inner));
        }
        Some(saved) => {
            let shown = history.shown(saved);
            if shown.is_empty() {
                let none = format!("No conversation matches “{}”.", query.trim());
                rows.extend(words(&none, Ink::muted(), 0, inner));
            }
            let on = history.on_shown(&shown).map(|chat| &chat.id);
            // Only the rows `connect::page` will show are formed: its rows
            // begin at the screen's fourth, and `height - 5` of them fit,
            // the first of them where the cursor left the page. A row
            // past the window is a blank of the right number, so the
            // page still counts and scrolls by the whole list. With an
            // error under the list the window would have to count its
            // rows too, and every row is formed as before.
            let room = usize::from(canvas.height.saturating_sub(5));
            let first_row = rows.len();
            let last_row = first_row + shown.len();
            let most = last_row.saturating_sub(room);
            let mut first = history.cursor.place().0.get().min(most);
            let chosen_at = history
                .cursor
                .place()
                .1
                .get()
                .then(|| shown.iter().position(|chat| Some(&chat.id) == on))
                .flatten();
            if let Some(at) = chosen_at {
                let from = first_row + at;
                let to = from + 1;
                if from < first {
                    first = from;
                } else if to > first + room {
                    first = (to - room).min(from);
                }
                first = first.min(most);
            }
            let window = if chat.history_error.is_none() {
                (first, (first + room).min(last_row))
            } else {
                (first_row, last_row)
            };
            for (at, chat) in shown.into_iter().enumerate() {
                let absolute = first_row + at;
                let chosen = Some(&chat.id) == on;
                let over =
                    matches!(&ui.over, Some(Spot::Chat(id) | Spot::Forget(id)) if *id == chat.id);
                if chosen {
                    seen = Some((absolute, absolute + 1));
                }
                if window.0 <= absolute && absolute < window.1 {
                    rows.push(row(chat, history, ui, chosen || over, inner));
                } else {
                    rows.push(Row::blank());
                }
            }
        }
    }
    if let Some(error) = &chat.history_error {
        if !rows.is_empty() {
            rows.push(Row::blank());
        }
        rows.extend(words(error, Ink::danger(), 0, inner));
        // Nothing is read again on its own: what does is said, or the screen
        // would hold no row and no way forward.
        if saved.is_none() {
            rows.extend(words(
                "Esc closes this screen; /history opens it again and reads them.",
                Ink::muted(),
                0,
                inner,
            ));
        }
    }
    connect::page(canvas, ui, "History", rows, seen, history.cursor.place())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // How a moment could be read wrong: its day off by one around the end
    // of February, in a leap year or in a century that is none (2100); the
    // hours taken for the user's, not the agent's; no fraction of a second,
    // or one, breaking it; a moment before 1970 going wrong way; what is no
    // moment (no `Z`, a 13th month, words) read as one.
    #[test]
    fn a_moment_is_its_seconds_since_1970() {
        for (moment, at) in [
            ("1970-01-01T00:00:00.000Z", Some(0)),
            ("2000-03-01T00:00:00Z", Some(951_868_800)),
            ("2024-02-29T12:00:00.000Z", Some(1_709_208_000)),
            ("2026-11-20T08:15:30.250Z", Some(1_795_162_530)),
            ("1969-12-31T23:59:59.000Z", Some(-1)),
            ("2100-03-01T00:00:00.000Z", Some(4_107_542_400)),
            ("2026-11-20T08:15:30+02:00", None),
            ("10000-01-01T00:00:00Z", None),
            ("999999999999-01-01T00:00:00Z", None),
            ("2026-11-20-01T08:15:30Z", None),
            ("2026-11-20T08:15:30:99Z", None),
            ("2026-13-20T08:15:30Z", None),
            ("2026-11-20", None),
            ("yesterday", None),
            ("", None),
        ] {
            assert_eq!(seconds(moment), at, "{moment}");
        }
    }

    // How an age could read wrong: a file dated after now (two clocks) as
    // a negative count; 59 seconds as `0 min ago`; an hour as `60 min ago`;
    // a day as `24 h ago` or `1 days ago`; 13 days as `1 weeks ago`; two
    // months as `8 weeks ago` for ever; two years as `24 months ago`.
    #[test]
    fn an_age_is_said_in_its_largest_unit() {
        let (minute, hour, day) = (60, 3_600, 86_400);
        for (age, said) in [
            (-120, "just now"),
            (0, "just now"),
            (59, "just now"),
            (minute, "1 min ago"),
            (hour - 1, "59 min ago"),
            (hour, "1 h ago"),
            (day - 1, "23 h ago"),
            (day, "yesterday"),
            (2 * day - 1, "yesterday"),
            (2 * day, "2 days ago"),
            (13 * day, "13 days ago"),
            (14 * day, "2 weeks ago"),
            (59 * day, "8 weeks ago"),
            (60 * day, "2 months ago"),
            (729 * day, "24 months ago"),
            (730 * day, "2 years ago"),
            (4_000 * day, "10 years ago"),
        ] {
            assert_eq!(ago(age), said, "{age}");
        }
    }

    // How the list could be read wrong: a row without its file, which no
    // agent could start on, kept; a title on several lines, or with the
    // links of its mentions, shown as it is stored; an empty title shown
    // empty; `current` read from the wrong place; the order changed.
    #[test]
    fn the_conversations_are_read_as_listed() {
        let result = json!({ "sessions": [
            { "sessionId": "b", "title": "Fix the\n  tests", "updatedAt": "1970-01-01T00:01:00.000Z",
              "_meta": { "unharnessed": { "path": "/s/b.jsonl", "current": true } } },
            { "sessionId": "a", "title": "  ", "_meta": { "unharnessed": { "path": "/s/a.jsonl" } } },
            { "sessionId": "nowhere", "title": "No file" },
        ] });
        let saved = listed(&result);
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].title.as_deref(), Some("Fix the tests"));
        assert_eq!((saved[0].updated, saved[0].current), (Some(60), true));
        assert_eq!((saved[1].id.as_str(), &saved[1].title), ("a", &None));
        assert_eq!((saved[1].updated, saved[1].current), (None, false));
    }

    fn saved(id: &str, title: &str, current: bool) -> Saved {
        Saved {
            id: id.to_string(),
            title: Some(title.to_string()),
            lower: title.to_lowercase(),
            updated: None,
            path: format!("/s/{id}.jsonl"),
            current,
        }
    }

    // How Enter could open the wrong row: the one that is open already,
    // first in the list; one the filter hides, chosen before it was typed;
    // none, at the list's ends, where the arrows went past them.
    #[test]
    fn enter_is_on_the_chosen_row_or_the_first_that_is_not_open() {
        let list = [
            saved("now", "The open one", true),
            saved("x", "Fix the tests", false),
            saved("y", "Write the docs", false),
        ];
        let mut history = History::default();
        assert_eq!(history.on(&list).map(|chat| chat.id.as_str()), Some("x"));
        history.step(1, &list);
        assert_eq!(history.cursor.chosen.as_deref(), Some("y"));
        history.step(5, &list);
        assert_eq!(history.cursor.chosen.as_deref(), Some("y"));
        history.step(-5, &list);
        assert_eq!(history.cursor.chosen.as_deref(), Some("now"));
        history.cursor.chosen = Some("y".to_string());
        history.query.insert("FIX");
        assert_eq!(history.on(&list).map(|chat| chat.id.as_str()), Some("x"));
        history.query.insert(" nothing");
        assert!(history.on(&list).is_none());
        // Alone, the open one is all Enter can be on: it leaves the screen.
        let alone = History::default();
        assert_eq!(
            alone.on(&list[..1]).map(|chat| chat.id.as_str()),
            Some("now")
        );
    }
    // How a moment could be read that the agent never wrote: a fraction
    // of nothing, or of words; a signed or over-padded field, as a year
    // of `+2026` or `02026`; an hour of one digit.
    #[test]
    fn a_moment_only_the_agent_writes_is_read() {
        for moment in [
            "2026-11-20T08:15:30.Z",
            "2026-11-20T08:15:30.garbageZ",
            "2026-11-20T08:15:30.25.5Z",
            "+2026-11-20T08:15:30Z",
            "02026-11-20T08:15:30Z",
            "2026-+11-20T08:15:30Z",
            "2026-11-20T8:15:30Z",
            "2026-11-20T08:15:30+02:00",
        ] {
            assert_eq!(seconds(moment), None, "{moment}");
        }
        for moment in ["2026-11-20T08:15:30.2Z", "2026-11-20T08:15:30.2500Z"] {
            assert_eq!(seconds(moment), Some(1_795_162_530), "{moment}");
        }
    }

    // How the listed conversations could be read wrong: a title carrying
    // a tag of the harness shown with it; a conversation listed twice
    // under one id or one file, both lit as current while the arrows
    // count only the first; a title sent whole held whole for every
    // frame's search to lower-case again.
    #[test]
    fn the_conversations_are_read_once_and_without_their_tags() {
        let tag = format!("<{} tokens=\"1\" type=\"user\">m00001<{}>", "acp", "/acp");
        let long = "word ".repeat(200);
        let result = json!({ "sessions": [
            { "sessionId": "a", "title": format!("{tag} Fix the tests"),
              "_meta": { "unharnessed": { "path": "/s/a.jsonl", "current": true } } },
            { "sessionId": "a", "title": "A copy under another file",
              "_meta": { "unharnessed": { "path": "/s/copy.jsonl" } } },
            { "sessionId": "b", "title": "Another id, the same file",
              "_meta": { "unharnessed": { "path": "/s/a.jsonl" } } },
            { "sessionId": "c", "title": format!("Two — {tag} words {long}"),
              "_meta": { "unharnessed": { "path": "/s/c.jsonl" } } },
        ] });
        let saved = listed(&result);
        let ids: Vec<&str> = saved.iter().map(|chat| chat.id.as_str()).collect();
        assert_eq!(ids, ["a", "c"]);
        assert_eq!(saved[0].title.as_deref(), Some("Fix the tests"));
        assert!(saved[0].current);
        assert_eq!(
            saved[1].title.as_deref().unwrap().chars().count(),
            TITLE_MOST
        );
        assert!(saved[1].title.as_deref().unwrap().chars().count() <= TITLE_MOST);
        assert!(!saved[1].title.as_deref().unwrap().contains("acp"));
        assert_eq!(
            saved[1].lower,
            saved[1].title.as_deref().unwrap().to_lowercase()
        );
    }
}
