//! The settings screen, in the conversation's place: one row per key the
//! agent reports, drawn from its answer and never from a list of keys kept
//! here. The table below says only which keys the screen lets the user
//! write, and with which widget; every other key the agent reports is a
//! read-only row — so a key the daemon adds later shows up as a row
//! instead of vanishing, and a list that drifted cannot hide one.
//!
//! A corrupt file is said before anything: the agent reports what it could
//! not read, and defaults shown as if nothing was ever set would be a lie.

use std::cell::Cell;

use serde_json::Value;

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::{self, field, words, Spot};
use crate::draft::Draft;
use crate::line::Line;
use crate::text::{clean, fit, glyphs, width, Ink};
use crate::theme::{ACCENT, INK, RAISED};
use crate::view::{Screen, Ui};

use super::View;

/// What a key holds, as the client knows how to write it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Widget {
    /// A switch: on or off.
    Toggle,
    /// A whole number, typed into a field.
    Count,
    /// One of a fixed set of words, stepped through.
    Choice(&'static [&'static str]),
    /// A `provider/model-id` reference, picked from the models' menu.
    Model,
}

/// The keys the screen writes, and with what. Every other key the agent
/// reports is a row that shows and takes no key: this table is not the
/// list of the settings, only of those with a widget.
///
/// The six `compaction.*` are here because the agent reads them when it
/// starts (they carry its `restart` badge) and this screen is the only way
/// to set them. `retry.enabled`, `retry.maxRetries` and
/// `retry.failover.enabled` are the retry switches whose effect is
/// immediate and whose wrong value costs a delay, not a lost turn — the
/// tuning around them (delays, parks, usage windows) stays read-only.
/// `imageModel`, `images.autoResize` and `images.blockImages` are the keys
/// the chat and the renderer read live.
pub(crate) const EDITABLE: [(&str, Widget); 12] = [
    ("compaction.enabled", Widget::Toggle),
    ("compaction.reserveTokens", Widget::Count),
    ("compaction.keepRecentTokens", Widget::Count),
    ("compaction.agentDriven", Widget::Toggle),
    // The agent's `Kind::Choice`: its three words are part of the widget,
    // its refusal being the only other place they are said.
    (
        "compaction.preset",
        Widget::Choice(&["balanced", "aggressive", "conservative"]),
    ),
    ("compaction.forceTurn", Widget::Toggle),
    ("retry.enabled", Widget::Toggle),
    ("retry.maxRetries", Widget::Count),
    ("retry.failover.enabled", Widget::Toggle),
    ("imageModel", Widget::Model),
    ("images.autoResize", Widget::Toggle),
    ("images.blockImages", Widget::Toggle),
];

/// How `name` is written, when the screen writes it.
#[must_use]
pub(crate) fn widget(name: &str) -> Option<Widget> {
    (EDITABLE.iter())
        .find(|(key, _)| *key == name)
        .map(|(_, widget)| *widget)
}

/// One row of the screen: a key the agent reports.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub name: String,
    /// Its value, written the way its kind reads.
    pub value: String,
    /// The files leave it unset: what shows is the agent's default.
    pub by_default: bool,
    /// The agent applies a change when it next starts.
    pub restart: bool,
    /// How the screen writes it; `None`: it shows, and takes no key.
    pub widget: Option<Widget>,
}

/// A value as the screen says it: a switch on or off, a count, a choice's
/// word, a model's reference, how many servers the file names.
///
/// The value stays a `Value`: it is the user's own settings JSON, a key of
/// every shape the file holds, and the screen says whichever shape came.
#[must_use]
pub(crate) fn shown(value: Option<&Value>, name: &str) -> String {
    match value {
        None | Some(Value::Null) => "—".to_string(),
        Some(Value::Bool(on)) => if *on { "on" } else { "off" }.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(text)) => clean(text),
        Some(Value::Object(entries)) => {
            let what = if name == "mcpServers" {
                "server"
            } else {
                "entry"
            };
            count(entries.len(), what)
        }
        Some(Value::Array(items)) => count(items.len(), "entry"),
    }
}

/// How many of `what` there are: `1 server`, `3 servers`, `2 entries`.
fn count(n: usize, what: &str) -> String {
    let plural = match (n, what.ends_with('y')) {
        (1, _) => "",
        (_, true) => "ies",
        (_, false) => "s",
    };
    let what = if plural == "ies" {
        &what[..what.len() - 1]
    } else {
        what
    };
    format!("{n} {what}{plural}")
}

impl View {
    /// One row per key the agent reports, in the order it reports them; a
    /// key it only gives a default for comes after them.
    #[must_use]
    pub(crate) fn rows(&self) -> Vec<Row> {
        let mut names: Vec<&String> = self.values.keys().collect();
        names.extend((self.defaults.keys()).filter(|name| !self.values.contains_key(*name)));
        names.into_iter().map(|name| self.row(name)).collect()
    }

    fn row(&self, name: &str) -> Row {
        let set = self.values.get(name).filter(|value| !value.is_null());
        Row {
            name: name.to_string(),
            value: shown(set.or_else(|| self.defaults.get(name)), name),
            by_default: set.is_none(),
            restart: self.restart.iter().any(|key| key == name),
            widget: widget(name),
        }
    }
}

/// The row a page's arrows are on, by its key, and where the page is in its
/// rows: the settings', the skills' and the saved conversations' screens walk
/// the same cursor.
#[derive(Clone, Default)]
pub(crate) struct Cursor {
    /// The row the arrows are on, by its key: an answer to the agent keeps
    /// the place.
    pub chosen: Option<String>,
    /// The first row in view, and whether the chosen row is to be brought into it.
    top: Cell<usize>,
    reveal: Cell<bool>,
}

impl Cursor {
    /// The row Enter acts on: the one the arrows chose, while it shows; else
    /// the first.
    #[must_use]
    pub(crate) fn on<'a, T>(&self, rows: &'a [T], key: impl Fn(&T) -> &str) -> Option<&'a T> {
        let at = (rows
            .iter()
            .position(|row| Some(key(row)) == self.chosen.as_deref()))
        .unwrap_or(0);
        rows.get(at)
    }

    /// The arrows: the chosen row moves `by` rows through `rows`.
    pub(crate) fn step<T>(&mut self, by: isize, rows: &[T], key: impl Fn(&T) -> &str) {
        let last = rows.len().saturating_sub(1);
        let at = match rows
            .iter()
            .position(|row| Some(key(row)) == self.chosen.as_deref())
        {
            Some(at) => at.saturating_add_signed(by).min(last),
            None => 0,
        };
        self.chosen = rows.get(at).map(|row| key(row).to_string());
        self.reveal.set(true);
    }

    /// The screen's first row in view moves to `to`.
    pub(crate) fn show(&mut self, to: usize) {
        self.top.set(to);
    }

    /// The chosen row is to be brought into view, with what it opened on.
    pub(crate) fn reveal(&mut self) {
        self.reveal.set(true);
    }

    /// Where the page is in its rows, as `connect::page` takes it.
    pub(crate) fn place(&self) -> (&Cell<usize>, &Cell<bool>) {
        (&self.top, &self.reveal)
    }
}

/// The screen as the user left it.
#[derive(Clone, Default)]
pub(crate) struct Sheet {
    /// The row the arrows are on, and where the page is in the rows.
    pub cursor: Cursor,
    /// A count being written: its key, and the digits.
    pub typing: Option<(String, Draft)>,
}

impl Sheet {
    /// `key`'s count takes to be written, on the digits it has.
    pub(crate) fn writing(&mut self, key: &str, digits: &str) {
        self.typing = Some((key.to_string(), Draft::holding(digits)));
    }

    /// The screen's first row in view moves to `to`.
    pub(crate) fn show(&mut self, to: usize) {
        self.cursor.show(to);
    }
}

/// A key's row: its name, on the left, its value and the marks it carries
/// on the right — that the file leaves it unset (`default`: the agent's
/// value shows), that it applies on the agent's next start (`restart`). A
/// key the screen does not write is dimmed: it shows, and takes no key.
fn page_row(row: &Row, ui: &Ui, chosen: bool, inner: usize) -> connect::Row {
    let writable = row.widget.is_some();
    let ink = match (chosen, writable) {
        (true, _) => Ink::text(),
        (false, true) => Ink::of(INK, 0.78),
        (false, false) => Ink::faint(),
    };
    let mut right = glyphs(
        &row.value,
        if writable { Ink::text() } else { Ink::faint() },
        0,
    );
    if row.by_default {
        right.extend(glyphs("  default", Ink::faint(), 0));
    }
    if row.restart {
        right.extend(glyphs("  restart", Ink::of(ACCENT, 0.8), 0));
    }
    let room = inner.saturating_sub(width(&right) + 6);
    let mut text = fit(glyphs(&row.name, ink, 0), room);
    let at = inner.saturating_sub(2 + width(&right));
    text.extend(glyphs(
        &" ".repeat(at.saturating_sub(2 + width(&text))),
        Ink::faint(),
        0,
    ));
    text.extend(right);
    let mut line = Line::at(2, text);
    let spot = Spot::Setting(row.name.clone());
    let lit = chosen || ui.over.as_ref() == Some(&spot);
    if lit {
        line = line.on(RAISED, 0, inner);
    }
    connect::Row::of(line).on(0, inner, spot)
}

/// Draws the settings screen under the wordmark: what the file could not
/// be read as, then a row per key. While a count is written, its row is the
/// box's own field.
pub(crate) fn draw(canvas: &mut Canvas, chat: &Chat, ui: &Ui, sheet: &Sheet) -> Screen {
    let inner = usize::from(connect::column(canvas));
    let settings = &chat.settings;
    let mut rows = Vec::new();
    let mut seen = None;
    for error in settings.view.iter().flat_map(|view| &view.errors) {
        let said = format!(
            "The {} settings could not be read whole: {}",
            error.scope, error.message
        );
        rows.extend(words(&said, Ink::danger(), 0, inner));
        rows.push(connect::Row::blank());
    }
    match &settings.view {
        None => {
            let waiting = settings.unread.is_none();
            let said = (settings.unread.as_deref()).unwrap_or("Reading the settings…");
            let ink = if waiting { Ink::muted() } else { Ink::danger() };
            rows.extend(words(said, ink, 0, inner));
        }
        Some(view) => {
            let all = view.rows();
            let on = sheet
                .cursor
                .on(&all, |row| &row.name)
                .map(|row| row.name.clone());
            for row in &all {
                if let Some((_, digits)) = sheet.typing.as_ref().filter(|(key, _)| *key == row.name)
                {
                    rows.extend(words(
                        &format!(
                            "{} — type a whole number, Enter writes it, Esc leaves it",
                            row.name
                        ),
                        Ink::muted(),
                        2,
                        inner,
                    ));
                    rows.extend(field(digits, "whole number", true, 0, inner));
                    seen = Some((rows.len().saturating_sub(4), rows.len()));
                    continue;
                }
                let chosen = Some(&row.name) == on.as_ref();
                if chosen {
                    seen = Some((rows.len(), rows.len() + 1));
                }
                rows.push(page_row(row, ui, chosen, inner));
                // What the agent refused of it, under the row it belongs to.
                if let Some(refused) = settings.asked.refused.get(&row.name) {
                    rows.extend(words(refused, Ink::danger(), 4, inner));
                }
            }
            rows.push(connect::Row::blank());
            rows.extend(words(
                "Enter writes the row under the arrows. Changes marked restart apply when \
                 the agent next starts. Esc leaves this screen.",
                Ink::muted(),
                0,
                inner,
            ));
        }
    }
    connect::page(canvas, ui, "Settings", rows, seen, sheet.cursor.place())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn view(values: &Value, defaults: &Value) -> View {
        View {
            values: values.as_object().cloned().unwrap_or_default(),
            defaults: defaults.as_object().cloned().unwrap_or_default(),
            ..View::default()
        }
    }

    // What the screen must not do: hide a key the agent reports, or invent
    // one it does not. The rows come from the answer, in its order, and a
    // key the client's table does not know is a row all the same.
    #[test]
    fn every_key_the_agent_reports_is_a_row() {
        let view = view(
            &json!({
                "compaction.enabled": false,
                "a.key.this.client.never.heard.of": 7,
                "images.blockImages": null,
            }),
            &json!({
                "compaction.enabled": true,
                "a.key.this.client.never.heard.of": 1,
                "images.blockImages": false,
                "only.a.default": "word",
            }),
        );
        let rows = view.rows();
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "compaction.enabled",
                "a.key.this.client.never.heard.of",
                "images.blockImages",
                "only.a.default",
            ]
        );
        // A key the table does not know is read-only, whatever it holds.
        let unknown = rows
            .iter()
            .find(|row| row.name.starts_with("a.key"))
            .unwrap();
        assert_eq!(unknown.widget, None);
        assert_eq!(unknown.value, "7");
        assert!(!unknown.by_default);
        // Unset: the agent's default shows, and says so.
        let unset = rows
            .iter()
            .find(|row| row.name == "images.blockImages")
            .unwrap();
        assert_eq!(unset.value, "off");
        assert!(unset.by_default);
        assert_eq!(unset.widget, Some(Widget::Toggle));
        // A key only the defaults have is still a row.
        let only = rows
            .iter()
            .find(|row| row.name == "only.a.default")
            .unwrap();
        assert_eq!((only.value.as_str(), only.by_default), ("word", true));
    }

    // A value is said the way its kind reads: a switch as on or off, not as
    // true or false; a missing model as nothing rather than as `null`; the
    // servers by how many there are, not as a map.
    #[test]
    fn a_value_is_said_the_way_its_kind_reads() {
        assert_eq!(shown(Some(&json!(true)), "x"), "on");
        assert_eq!(shown(Some(&json!(false)), "x"), "off");
        assert_eq!(shown(Some(&json!(2_000_000)), "x"), "2000000");
        assert_eq!(shown(Some(&json!("balanced")), "x"), "balanced");
        assert_eq!(shown(Some(&json!(null)), "x"), "—");
        assert_eq!(shown(None, "x"), "—");
        assert_eq!(shown(Some(&json!({})), "mcpServers"), "0 servers");
        assert_eq!(shown(Some(&json!({ "a": {} })), "mcpServers"), "1 server");
        assert_eq!(
            shown(Some(&json!({ "a": {}, "b": {} })), "mcpServers"),
            "2 servers"
        );
        assert_eq!(shown(Some(&json!([])), "modelInstructions"), "0 entries");
        assert_eq!(
            shown(Some(&json!([{ "models": [] }])), "modelInstructions"),
            "1 entry"
        );
    }

    // The rows the screen writes are exactly the twelve it claims, and each
    // one's widget matches the kind the agent gives it (`Kind` in
    // `crates/uh-daemon/src/acp/settings.rs`): a count typed, a choice
    // stepped, a model picked, a switch flipped.
    #[test]
    fn the_twelve_written_keys_are_the_twelve_claimed() {
        let mut names: Vec<&str> = EDITABLE.iter().map(|(key, _)| *key).collect();
        names.sort_unstable();
        let mut expected = [
            "compaction.enabled",
            "compaction.reserveTokens",
            "compaction.keepRecentTokens",
            "compaction.agentDriven",
            "compaction.preset",
            "compaction.forceTurn",
            "retry.enabled",
            "retry.maxRetries",
            "retry.failover.enabled",
            "imageModel",
            "images.autoResize",
            "images.blockImages",
        ];
        expected.sort_unstable();
        assert_eq!(names, expected);
        let of = |name: &str| widget(name).unwrap();
        assert_eq!(of("compaction.enabled"), Widget::Toggle);
        assert_eq!(of("compaction.reserveTokens"), Widget::Count);
        assert_eq!(of("compaction.keepRecentTokens"), Widget::Count);
        assert_eq!(of("compaction.agentDriven"), Widget::Toggle);
        assert_eq!(
            of("compaction.preset"),
            Widget::Choice(&["balanced", "aggressive", "conservative"])
        );
        assert_eq!(of("compaction.forceTurn"), Widget::Toggle);
        assert_eq!(of("retry.enabled"), Widget::Toggle);
        assert_eq!(of("retry.maxRetries"), Widget::Count);
        assert_eq!(of("retry.failover.enabled"), Widget::Toggle);
        assert_eq!(of("imageModel"), Widget::Model);
        assert_eq!(of("images.autoResize"), Widget::Toggle);
        assert_eq!(of("images.blockImages"), Widget::Toggle);
        // What is not written is shown all the same: an object has no widget,
        // and neither has a model key the screen does not offer.
        for key in [
            "mcpServers",
            "modelInstructions",
            "auxiliaryModel",
            "retry.baseDelayMs",
        ] {
            assert_eq!(widget(key), None, "{key}");
        }
    }

    // The marks come from the agent's answer, not from a list kept here: a
    // key it says applies on its next start carries `restart`, and one it
    // does not, does not.
    #[test]
    fn the_restart_mark_is_the_agents_word() {
        let mut view = view(
            &json!({ "compaction.enabled": true, "images.blockImages": true }),
            &json!({}),
        );
        view.restart = vec!["compaction.enabled".to_string()];
        let rows = view.rows();
        assert!(rows[0].restart);
        assert!(!rows[1].restart);
        // The mark is drawn from the row, and only where it is set.
        assert_eq!(row_marks(&rows[0]), (false, true));
        assert_eq!(row_marks(&rows[1]), (false, false));
    }

    /// What the screen drew, all of it, its padding and its wraps taken out:
    /// a message that wrapped is found whole, and in the order it was drawn.
    fn flat(canvas: &Canvas) -> String {
        (canvas.text(0, 0, 100, 30).split_whitespace())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The screen's rows, each as its line read, its padding taken out.
    fn rows(canvas: &Canvas) -> Vec<String> {
        (canvas.text(0, 0, 100, 30).lines())
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    /// Whether the row's line carries the `default` and `restart` marks.
    fn row_marks(row: &Row) -> (bool, bool) {
        let drawn = page_row(row, &Ui::default(), false, 40);
        let text: String = (drawn.line.glyphs.iter()).map(|glyph| glyph.ch).collect();
        (text.contains("default"), text.contains("restart"))
    }

    // What must not happen with a file the agent could not read: the screen
    // showing defaults as if nothing was ever set. The load error is drawn
    // before any row, in the agent's words.
    #[test]
    fn a_broken_file_is_said_before_the_rows() {
        let mut view = view(
            &json!({ "compaction.enabled": null }),
            &json!({ "compaction.enabled": true }),
        );
        view.errors = vec![super::super::LoadError {
            scope: "global".to_string(),
            message: "key must be a string at line 1 column 3".to_string(),
        }];
        let mut chat = Chat::default();
        chat.settings.view = Some(view);
        let mut canvas = Canvas::new(100, 30);
        draw(&mut canvas, &chat, &Ui::default(), &Sheet::default());
        let shown = flat(&canvas);
        let error = (shown.find("could not be read whole"))
            .unwrap_or_else(|| panic!("no load error on the screen:\n{shown}"));
        let row = (shown.find("compaction.enabled"))
            .unwrap_or_else(|| panic!("no row on the screen:\n{shown}"));
        assert!(error < row, "the error comes before the rows:\n{shown}");
        assert!(
            shown.contains("key must be a string at line 1 column 3"),
            "the agent's own words:\n{shown}"
        );
    }

    // A refusal of a write must be shown under the row it belongs to, and
    // the row must still show the value it had: the agent refused, so
    // nothing changed.
    #[test]
    fn a_refusal_is_shown_under_its_row_and_the_value_stays() {
        let view = view(
            &json!({ "compaction.preset": "aggressive", "images.blockImages": false }),
            &json!({ "compaction.preset": "balanced" }),
        );
        let mut chat = Chat::default();
        chat.settings.view = Some(view);
        chat.settings.asked.refused.insert(
            "compaction.preset".to_string(),
            "compaction.preset takes one of: balanced, aggressive, conservative".to_string(),
        );
        let mut canvas = Canvas::new(100, 30);
        draw(&mut canvas, &chat, &Ui::default(), &Sheet::default());
        let shown = flat(&canvas);
        let row = (shown.find("compaction.preset"))
            .unwrap_or_else(|| panic!("no row on the screen:\n{shown}"));
        let refused = (shown.find("takes one of: balanced, aggressive, conservative"))
            .unwrap_or_else(|| panic!("no refusal on the screen:\n{shown}"));
        assert!(row < refused, "the refusal is under its row:\n{shown}");
        // The value the file had is still the row's, and it is not one by default.
        let drawn = rows(&canvas);
        let line = (drawn.iter())
            .find(|line| line.starts_with("compaction.preset "))
            .unwrap_or_else(|| panic!("no row's line in {drawn:?}"));
        assert!(line.contains("aggressive"), "{line:?}");
        assert!(!line.contains("default"), "{line:?}");
    }

    // The arrows walk every row, ends included, and Enter is on the chosen
    // row while it shows; a chosen key that the rows no longer hold (the
    // agent dropped it) falls back to the first.
    #[test]
    fn the_arrows_walk_the_rows_and_enter_is_on_the_chosen_one() {
        let view = view(&json!({ "a": 1, "b": 2, "c": 3 }), &json!({}));
        let rows = view.rows();
        let mut cursor = Cursor::default();
        let on = |cursor: &Cursor| {
            cursor
                .on(&rows, |row| &row.name)
                .map(|row| row.name.clone())
        };
        assert_eq!(on(&cursor).as_deref(), Some("a"));
        // With nothing chosen yet, the first arrow is on the first row.
        cursor.step(1, &rows, |row| &row.name);
        assert_eq!(on(&cursor).as_deref(), Some("a"));
        cursor.step(1, &rows, |row| &row.name);
        assert_eq!(on(&cursor).as_deref(), Some("b"));
        cursor.step(5, &rows, |row| &row.name);
        assert_eq!(on(&cursor).as_deref(), Some("c"));
        cursor.step(-9, &rows, |row| &row.name);
        assert_eq!(on(&cursor).as_deref(), Some("a"));
        cursor.chosen = Some("gone".to_string());
        assert_eq!(on(&cursor).as_deref(), Some("a"));
    }
}
