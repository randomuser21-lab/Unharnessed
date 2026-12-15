//! The menus that open over the message box, on the conversation's last
//! rows: the models the session can run on, with a field that searches
//! them, and the reasoning effort's levels on a track. This file holds
//! what the user set on them and how they are drawn; `frame` is the
//! surface they share with the `@` menu.

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::Spot;
use crate::draft::Draft;
use crate::line::{cells, Line};
use crate::models::{connected, maker, matching, specs, Model, NO_KEY};
use crate::motion::progress;
use crate::providers::Provider;
use crate::text::{fit, glyphs, width, width_of, Glyph, Ink};
use crate::theme::{ACCENT, INK, RAISED_2, WHITE};
use crate::view::{caret, effort_name, with_caret, Area, Ui};

/// The most models the menu shows at once.
pub(crate) const ROWS: usize = 10;
/// The widest the models' menu runs, and the narrowest.
const WIDE_MAX: usize = 88;
const WIDE_MIN: usize = 40;
/// The cells before each column of what is said of a model.
const COLUMN: usize = 3;
/// How much of a model's name and its provider's the price leaves room for, at the least.
const NAME_LEAST: usize = 30;

/// The models' menu as the user left it.
#[derive(Clone, Default)]
pub(crate) struct Models {
    /// What the models are searched by.
    pub query: Draft,
    /// The one Enter picks, among those shown, and the first one in view.
    pub at: usize,
    pub top: usize,
    /// Whether the chosen row is kept in view: the arrows and the opening
    /// set it, the wheel clears it, so rows can be read past the choice.
    pub follow: bool,
}

/// The menu that is open over the message box.
#[derive(Clone)]
pub(crate) enum Pick {
    Models(Models),
    Effort,
}

impl Models {
    /// The menu opens on the model in use.
    #[must_use]
    pub(crate) fn on(chat: &Chat) -> Models {
        let mut models = Models::default();
        let shown = models.shown(chat);
        let current = |model: &&Model| Some(&model.value) == chat.chosen.as_ref();
        models.at = shown.iter().position(current).unwrap_or(0);
        models.reveal(shown.len());
        models
    }

    /// The models the search leaves, in the menu's order.
    #[must_use]
    pub(crate) fn shown<'a>(&self, chat: &'a Chat) -> Vec<&'a Model> {
        let providers = chat.providers.list.as_deref().unwrap_or_default();
        matching(
            &chat.models,
            self.query.text(),
            providers,
            chat.maker.as_deref(),
        )
    }

    /// The arrows: the model Enter picks moves `by` rows, round the `count` shown.
    pub(crate) fn step(&mut self, by: isize, count: usize) {
        if count > 0 {
            let at = self.enter_at(count).cast_signed() + by;
            self.at = at.rem_euclid(count.cast_signed()).cast_unsigned();
        }
        self.reveal(count);
    }

    /// The wheel: the rows in view move `by`, of the `count` shown, past
    /// the chosen row if it will: scrolling is reading, not choosing.
    pub(crate) fn roll(&mut self, by: isize, count: usize) {
        let most = count.saturating_sub(ROWS);
        self.top = self.top.saturating_add_signed(by).min(most);
        self.follow = false;
    }

    /// A new search starts at its first result.
    pub(crate) fn searched(&mut self) {
        self.at = 0;
        self.top = 0;
        self.follow = true;
    }

    /// The place Enter picks among `count` shown, clamped: the list may
    /// have shrunk under the menu while it stands open.
    #[must_use]
    pub(crate) fn enter_at(&self, count: usize) -> usize {
        self.at.min(count.saturating_sub(1))
    }

    /// `at` and `top` brought back inside `count` shown.
    #[allow(dead_code)] // for the Enter path in `live/menus.rs` (its slice)
    pub(crate) fn clamp(&mut self, count: usize) {
        self.at = self.enter_at(count);
        self.top = self.top.min(count.saturating_sub(ROWS));
    }

    /// The model Enter picks is in view, and stays there until the wheel.
    fn reveal(&mut self, count: usize) {
        self.reveal_in(count, ROWS);
    }

    /// The model Enter picks is in view within `visible` rows.
    fn reveal_in(&mut self, count: usize, visible: usize) {
        let visible = visible.max(1);
        let most = count.saturating_sub(visible);
        self.top = (self.top)
            .min(self.at)
            .max((self.at + 1).saturating_sub(visible))
            .min(most);
        self.follow = true;
    }
}

/// A row of a menu: its glyphs, whether it lies on the lighter surface of
/// the one Enter picks, and what a click on its cells `from..to` lands on
/// (counted from the menu's left edge).
pub(crate) struct Entry {
    pub glyphs: Vec<Glyph>,
    pub lit: bool,
    pub spots: Vec<(usize, usize, Spot)>,
}

impl Entry {
    #[must_use]
    pub(crate) fn of(glyphs: Vec<Glyph>) -> Entry {
        Entry {
            glyphs,
            lit: false,
            spots: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) fn blank() -> Entry {
        Entry::of(Vec::new())
    }
}

/// How many rows a menu can show in the column `area` gives (its left, its
/// first row, the row it ends before, its width): a row of its surface
/// goes over and under them, and a row of the page over it.
#[must_use]
pub(crate) fn room(area: (u16, u16, u16, u16)) -> usize {
    let (_, top, bottom, _) = area;
    usize::from(bottom.saturating_sub(top)).saturating_sub(3)
}

/// A menu over the last rows of the column `area` gives, `wide` cells
/// wide: its surface, then its rows set in by two cells, a lit row under
/// `tint` of the ink. Answers the first row it covers, and where a click
/// lands on what; `None` when it has no row, or the screen no room for them.
pub(crate) fn frame(
    canvas: &mut Canvas,
    area: (u16, u16, u16, u16),
    wide: usize,
    entries: &[Entry],
    tint: f32,
) -> Option<(u16, Vec<Area>)> {
    let (x, _, bottom, column) = area;
    if entries.is_empty() || entries.len() > room(area) {
        return None;
    }
    let wide = wide.min(usize::from(column));
    let first = bottom - cells(entries.len()) - 2;
    canvas.wipe(first - 1, x, x + column);
    for y in first..bottom {
        canvas.wipe(y, x, x + column);
        canvas.line(x, y, column, &Line::surface(RAISED_2, 0, wide));
    }
    let end = x + cells(wide);
    let mut spots = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        let y = first + 1 + cells(at);
        if entry.lit {
            canvas.fill(y, x, end, INK, tint);
        }
        canvas.put(x + 2, y, end, &entry.glyphs, 1.0);
        spots.extend(entry.spots.iter().map(|(from, to, spot)| Area {
            y,
            from: (x + cells(*from)).min(end),
            to: (x + cells(*to)).min(end),
            spot: spot.clone(),
        }));
    }
    Some((first - 1, spots))
}

/// Draws the open menu over the last rows of the column `area` gives.
/// Answers the first row it covers, and where a click lands on what;
/// `None` when the screen has no room for it.
pub(crate) fn draw(
    canvas: &mut Canvas,
    pick: &Pick,
    chat: &Chat,
    ui: &Ui,
    area: (u16, u16, u16, u16),
) -> Option<(u16, Vec<Area>)> {
    let column = usize::from(area.3);
    let room = room(area);
    match pick {
        Pick::Models(models) => {
            let (wide, entries) = models_entries(models, chat, ui, column, room);
            let entries = fitted(entries, room);
            frame(canvas, area, wide, &entries, 0.08)
        }
        Pick::Effort => {
            let (wide, entries) = effort_entries(chat, ui, column);
            let entries = fitted(entries, room);
            frame(canvas, area, wide, &entries, 0.08)
        }
    }
}

/// `entries` within `room` rows: blank rows go first, then rows from the
/// top (a menu's heading or search), never the last row: a picker too
/// short for its heading must still show what its keys act on.
fn fitted(mut entries: Vec<Entry>, room: usize) -> Vec<Entry> {
    while entries.len() > room && entries.len() > 1 {
        match entries.iter().position(|entry| entry.glyphs.is_empty()) {
            Some(blank) if entries.len() > 2 || room == 0 => entries.remove(blank),
            _ => entries.remove(0),
        };
    }
    entries
}

/// What is said of the models, each thing in a column of its own as
/// wide as its longest, set to the right: the context window, then what a
/// million tokens cost, in and out.
struct Said {
    /// Each column's width; those of the price are let go of where the menu is narrow.
    wide: [usize; 3],
    /// Which of the three columns show, in order: the first that has
    /// anything in it when only one fits, be it the window's or a price's.
    columns: Vec<usize>,
}

impl Said {
    /// How many cells the columns take, with the cells before each.
    fn width(&self) -> usize {
        self.columns
            .iter()
            .filter_map(|at| self.wide.get(*at))
            .filter(|wide| **wide > 0)
            .map(|wide| wide + COLUMN)
            .sum()
    }

    fn of(&self, model: &Model, ink: Ink) -> Vec<Glyph> {
        let said = specs(model);
        // Each to the right of its column, the cells before it kept.
        let mut out = String::new();
        for at in &self.columns {
            let Some(wide) = self.wide.get(*at).filter(|wide| **wide > 0) else {
                continue;
            };
            let said = said.get(*at).and_then(Option::as_deref).unwrap_or_default();
            let said = crate::acp::prose(said);
            let pad = (wide + COLUMN).saturating_sub(width_of(&said));
            for _ in 0..pad {
                out.push(' ');
            }
            out.push_str(&said);
        }
        glyphs(&out, ink, 0)
    }
}

/// A model's row, `inner` cells wide: its name, its provider's, and on the
/// right what is `said` of it and the check of the one in use. A model whose
/// provider has no credential configured says so after its provider's name:
/// it stays here (a key can be added, a local server can come up), but the
/// row is no longer one of a model that works.
fn model_row(
    model: &Model,
    providers: &[Provider],
    said: &Said,
    (lit, used, keyless): (bool, bool, bool),
    inner: usize,
) -> Vec<Glyph> {
    let ink = if lit { Ink::text() } else { Ink::of(INK, 0.78) };
    let dim = if lit { Ink::muted() } else { Ink::faint() };
    let mut left = glyphs(&crate::acp::prose(&model.name), ink, 0);
    left.extend(glyphs("  ", dim, 0));
    let maker = maker(providers, &model.provider);
    left.extend(glyphs(&crate::acp::prose(&maker), dim, 0));
    if keyless {
        left.extend(glyphs(NO_KEY, Ink::faint(), 0));
    }
    // The check keeps its cells on every row: what is said ends at the same one.
    let check = if used {
        glyphs("  ✓", Ink::accent(), 0)
    } else {
        glyphs("   ", dim, 0)
    };
    let mut right = said.of(model, Ink::faint());
    right.extend(check);
    let left = fit(left, inner.saturating_sub(width(&right)));
    let gap = inner.saturating_sub(width(&left) + width(&right));
    let mut row = Vec::with_capacity(inner);
    row.extend(left);
    row.extend(glyphs(&" ".repeat(gap), dim, 0));
    row.extend(right);
    row
}

/// The models' menu, in a column `column` cells wide with room for `room`
/// rows: its width, then the search, a row of its surface, and the models
/// the search leaves (why, while there is none).
fn models_entries(
    models: &Models,
    chat: &Chat,
    ui: &Ui,
    column: usize,
    room: usize,
) -> (usize, Vec<Entry>) {
    let listed = chat.providers.list.as_deref();
    let providers = listed.unwrap_or_default();
    // Whether a model is one of a provider the agent's list says has no key;
    // nothing is said of one whose provider is unknown, or while the list is.
    let keyless = |model: &Model| connected(listed, &model.provider) == Some(false);
    // Each provider's name once, not once per model per frame: the rows
    // below are rebuilt every frame the menu stands.
    let makers: std::collections::HashMap<&str, String> = (chat.models.iter())
        .map(|model| model.provider.as_str())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .map(|id| (id, maker(providers, id)))
        .collect();
    // As wide as the widest of all its models: it keeps its width, and
    // its columns theirs, while they are searched.
    let mut said = Said {
        wide: [0; 3],
        columns: vec![0, 1, 2],
    };
    let mut names = 0;
    for model in &chat.models {
        let maker_name = makers.get(model.provider.as_str()).map_or("", String::as_str);
        // The mark of a missing key keeps its cells too. Widths are the
        // stripped cells the screen shows, counted without building the row.
        let mut name = width_of(&crate::acp::prose(&model.name))
            + 2
            + width_of(&crate::acp::prose(maker_name));
        if keyless(model) {
            name += width_of(NO_KEY);
        }
        names = names.max(name);
        for (wide, said) in said.wide.iter_mut().zip(specs(model)) {
            *wide = (*wide).max(said.map_or(0, |said| width_of(&said)));
        }
    }
    let most = column.min(WIDE_MAX);
    // Where the names would be cut short for it, the price is let go of:
    // keep the first column that has anything in it, window or price.
    if NAME_LEAST.min(names) + said.width() + 3 + 4 > most {
        let first_filled = said
            .wide
            .iter()
            .position(|wide| *wide > 0)
            .unwrap_or(0);
        said.columns = vec![first_filled];
    }
    let wide = (names + said.width() + 3 + 4).clamp(WIDE_MIN.min(most), most);
    let inner = wide.saturating_sub(4);

    let caret = caret(RAISED_2);
    let search = if models.query.is_empty() {
        let mut ask = glyphs("Search models", Ink::faint(), 0);
        if let Some(first) = ask.first_mut() {
            first.ink = caret;
        }
        ask
    } else {
        let laid = models.query.lay(inner, 1, Ink::text());
        let row = laid.rows.into_iter().next().unwrap_or_default();
        with_caret(row, laid.caret.1, caret)
    };
    let shown = models.shown(chat);
    // Header rows the room affords: search and its blank go only when a
    // model row would otherwise not show at all.
    let header = 2.min(room.saturating_sub(1));
    let mut entries = Vec::new();
    if header >= 1 {
        entries.push(Entry::of(search));
    }
    if header >= 2 {
        entries.push(Entry::blank());
    }
    if shown.is_empty() {
        let none = if chat.models.is_empty() {
            "No model yet.".to_string()
        } else {
            format!("No model matches \u{201c}{}\u{201d}.", models.query.text().trim())
        };
        entries.push(Entry::of(fit(glyphs(&none, Ink::muted(), 0), inner)));
        return (wide, entries);
    }
    let rows = shown
        .len()
        .min(ROWS)
        .min(room.saturating_sub(header))
        .max(1);
    let at = models.enter_at(shown.len());
    // The first row in view: the stored top within the rows that fit, and
    // — while the choice is followed — moved just enough to hold the
    // choice in those rows, not the full ROWS the state was kept by.
    let mut from = models.top.min(shown.len() - rows);
    if models.follow {
        if at < from {
            from = at;
        } else if at >= from + rows {
            from = at + 1 - rows;
        }
        from = from.min(shown.len() - rows);
    }
    for (place, model) in shown.into_iter().enumerate().skip(from).take(rows) {
        let spot = Spot::Choice(place);
        let lit = place == at;
        let over = ui.over.as_ref() == Some(&spot);
        let used = Some(&model.value) == chat.chosen.as_ref();
        let bare = keyless(model);
        entries.push(Entry {
            glyphs: model_row(model, providers, &said, (lit || over, used, bare), inner),
            lit,
            spots: vec![(0, wide, spot)],
        });
    }
    (wide, entries)
}

/// How long the effort's fill takes to reach a level.
const SLIDE: f64 = 0.34;

/// The effort's menu: its name, a row of its surface, then a track with a
/// stretch per level, filled in the accent up to the one in use (the
/// extension's slider), each level's name under its stretch. Opening, the
/// fill runs out from nothing; a level chosen, it runs to it, its end
/// bright on the way, and the level's name lands.
fn effort_entries(chat: &Chat, ui: &Ui, column: usize) -> (usize, Vec<Entry>) {
    let names: Vec<String> = chat
        .efforts
        .iter()
        .map(|level| crate::acp::prose(&effort_name(level)).into_owned())
        .collect();
    // Widths in cells, not characters: a wide or combining name must
    // land its label on its stretch's cells.
    let wides: Vec<usize> = (names.iter()).map(|name| width_of(name).max(3)).collect();
    let total = |gap: usize| wides.iter().sum::<usize>() + gap * wides.len().saturating_sub(1);
    let gap = if total(2) + 4 <= column { 2 } else { 1 };
    let used = (chat.effort.as_ref())
        .and_then(|current| chat.efforts.iter().position(|level| level == current));
    // Where each level's stretch starts on the track, in cells.
    let starts: Vec<usize> = (wides.iter())
        .scan(0, |start, wide| {
            let at = *start;
            *start += wide + gap;
            Some(at)
        })
        .collect();
    let end = |level: usize| {
        starts
            .get(level)
            .zip(wides.get(level))
            .map(|(start, wide)| start + wide)
    };
    let target = used.and_then(end).unwrap_or(0) as f64;
    let (moved, from) = match ui.slid {
        Some((at, from)) => (
            progress(ui.wall, at, SLIDE),
            from.and_then(end).unwrap_or(0) as f64,
        ),
        None => (1.0, target),
    };
    let fill = from + (target - from) * moved;
    let rush = (1.0 - moved) as f32;
    let top = chat.efforts.len().saturating_sub(1);
    let (mut track, mut labels, mut spots) = (Vec::new(), Vec::new(), Vec::new());
    let mut cell: u32 = 0;
    for (at, (name, wide)) in names.iter().zip(&wides).enumerate() {
        let spot = Spot::Level(at);
        let over = ui.over.as_ref() == Some(&spot);
        if at > 0 {
            // The fill runs on between the levels it covers.
            for _ in 0..gap {
                let lit = f64::from(cell) + 0.5 < fill;
                let ink = Ink::of(ACCENT, 1.0);
                track.extend(glyphs(if lit { "━" } else { " " }, ink, 0));
                cell += 1;
            }
            labels.extend(glyphs(&" ".repeat(gap), Ink::faint(), 0));
        }
        for _ in 0..*wide {
            let centre = f64::from(cell) + 0.5;
            let ink = if centre < fill {
                // Its end comes near white while it runs.
                let near = (1.0 - (fill - centre) / 3.0).max(0.0) as f32 * rush;
                Ink::of(ACCENT.mix(WHITE, 0.75 * near), 1.0)
            } else if over {
                Ink::of(ACCENT, 0.4)
            } else {
                Ink::of(INK, 0.16)
            };
            track.extend(glyphs("━", ink, 0));
            cell += 1;
        }
        let ink = match (used == Some(at), over) {
            // The top level stays in the accent.
            (true, _) if at == top => Ink::accent(),
            (true, _) => Ink::text(),
            (false, true) => Ink::of(INK, 0.78),
            (false, false) => Ink::faint(),
        };
        let mut label = glyphs(name, ink, 0);
        let pad = wide.saturating_sub(width(&label));
        label.extend(glyphs(&" ".repeat(pad), ink, 0));
        labels.extend(label);
        // A click between two levels lands on the nearer one; the rows start two cells in.
        let start = starts[at];
        let (left, right) = (2 + start, 2 + start + wide);
        spots.push((left.saturating_sub(gap / 2), right + gap - gap / 2, spot));
    }
    let wide = (total(gap) + 4).max(20);
    let entries = vec![
        Entry::of(glyphs("Reasoning effort", Ink::muted(), 0)),
        Entry::blank(),
        Entry {
            glyphs: track,
            lit: false,
            spots: spots.clone(),
        },
        Entry {
            glyphs: labels,
            lit: false,
            spots,
        },
    ];
    (wide, entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Model;

    fn model(name: &str, window: u64, cost: Option<(f64, f64)>) -> Model {
        Model {
            value: format!("[\"p\", \"{name}\"]"),
            id: name.to_string(),
            name: name.to_string(),
            provider: "p".to_string(),
            window,
            cost,
            input: Vec::new(),
        }
    }

    fn chat(models: Vec<Model>) -> Chat {
        let mut chat = Chat::default();
        chat.models = models;
        chat
    }

    fn text_of(entries: &[Entry]) -> String {
        entries
            .iter()
            .flat_map(|entry| entry.glyphs.iter())
            .map(|glyph| {
                let mut text = glyph.ch.to_string();
                text.push_str(glyph.more.as_deref().unwrap_or_default());
                text
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    // How the menu's window can fail, listed before the code: the reveal
    // kept by the full ROWS while a short screen shows fewer, leaving the
    // chosen row dark; the wheel pinned to the choice; a choice left past
    // the end of a list that shrank; a short screen showing no row at all
    // while its keys act; the price column dropped with the empty window
    // column; an agent's tag in a model's name reaching the screen.
    #[test]
    fn the_chosen_row_stays_in_view_at_any_height() {
        let mut models = Models::default();
        models.at = 20;
        models.reveal_in(50, 3);
        assert!(models.top <= models.at && models.at < models.top + 3, "{models:?}", models = models.top);

        // The wheel scrolls past the choice; an arrow follows it again.
        let mut models = Models::default();
        models.roll(3, 50);
        assert_eq!(models.top, 3);
        assert!(!models.follow);
        models.roll(3, 50);
        assert_eq!(models.top, 6);
        models.step(1, 50);
        assert!(models.follow);
        assert!(models.top <= models.at && models.at < models.top + ROWS);

        // A list that shrank under the menu: Enter's place is clamped.
        let mut models = Models::default();
        models.at = 49;
        assert_eq!(models.enter_at(5), 4);
        models.clamp(5);
        assert_eq!(models.at, 4);
    }

    #[test]
    fn a_short_screen_still_shows_what_the_keys_act_on() {
        let models_list: Vec<Model> = (0..10)
            .map(|at| model(&format!("m{at}"), 1000, None))
            .collect();
        let chat = chat(models_list);
        let mut models = Models::default();
        models.at = 5;
        models.follow = true;
        let (_wide, entries) = models_entries(&models, &chat, &Ui::default(), 88, 2);
        assert!(entries.len() <= 2, "{}", entries.len());
        assert!(entries.iter().any(|entry| entry.lit));
        let shown = text_of(&entries);
        assert!(shown.contains("m5"), "{shown}");

        // Through draw, at a height whose room is two rows.
        let mut canvas = Canvas::new(88, 20);
        let pick = Pick::Models(models);
        assert!(draw(&mut canvas, &pick, &chat, &Ui::default(), (0, 15, 20, 88)).is_some());
        let shown = canvas.text(0, 0, 88, 20);
        assert!(shown.contains("m5"), "{shown}");

        // The effort menu at the same height shows its levels' names.
        let mut chat = Chat::default();
        chat.efforts = vec!["low".to_string(), "medium".to_string(), "high".to_string()];
        chat.effort = Some("medium".to_string());
        let mut canvas = Canvas::new(88, 20);
        assert!(draw(&mut canvas, &Pick::Effort, &chat, &Ui::default(), (0, 15, 20, 88)).is_some());
        let shown = canvas.text(0, 0, 88, 20);
        assert!(shown.contains("Medium"), "{shown}");
    }

    #[test]
    fn the_price_shows_when_the_window_column_is_empty() {
        let name = "a-very-long-model-name-for-the-menu";
        let chat = chat(vec![model(name, 0, Some((1.0, 2.0)))]);
        let models = Models::default();
        let (_wide, entries) = models_entries(&models, &chat, &Ui::default(), 40, 10);
        let shown = text_of(&entries);
        assert!(shown.contains("/M in"), "{shown}");
    }

    #[test]
    fn a_tag_in_a_models_name_is_not_shown() {
        let tag = "<acp tokens=\"1\" type=\"assistant\">m00001</acp>";
        let chat = chat(vec![model(&format!("{tag}Cool"), 1000, None)]);
        let models = Models::default();
        let (_wide, entries) = models_entries(&models, &chat, &Ui::default(), 88, 10);
        let shown = text_of(&entries);
        assert!(!shown.contains("acp"), "{shown}");
        assert!(!shown.contains("m00001"), "{shown}");
        assert!(shown.contains("Cool"), "{shown}");
    }
}
