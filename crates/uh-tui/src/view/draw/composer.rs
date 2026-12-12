//! The message box: the messages that wait on top, the message
//! being written with its caret and its images, and the bar under it.

use crate::canvas::Canvas;
use crate::chat::{Chat, Usage};
use crate::connect::Spot;
use crate::draft::Laid;
use crate::line::{cells, Line};
use crate::message::{Attached, Message};
use crate::motion::{breathe, progress, FADE_IN, FOLD};
use crate::pick::Pick;
use crate::text::{fit, glyphs, one_line, width, Glyph, Ink};
use crate::theme::{Rgb, ACCENT, INK, RAISED};

use std::borrow::Cow;

use crate::view::{CHANGE, DROP, EDIT, END, GONE, IMAGE, NOW, PLACEHOLDER, RESUME, STOP};

use super::{joined, short, Area, Edited, Ui, Waiting};

/// The message box, a surface `rows` high: the messages that wait on top,
/// while some do; the message being written (what the box asks for, while
/// there is none) with its caret; and under it the box's bar. Answers where
/// the mark that stops the agent is, while it works, and where a click
/// lands on what the box leads to.
pub(super) fn composer(
    canvas: &mut Canvas,
    chat: &Chat,
    laid: &Laid,
    area: (u16, u16, u16, u16),
    ui: &Ui,
    top_rows: u16,
    tray: &Tray,
) -> (Option<(u16, u16)>, Vec<Area>) {
    let noted = super::noted(chat, ui);
    let (x, y, w, rows) = area;
    let wide = usize::from(w);
    for row in 0..rows {
        canvas.line(x, y + row, w, &Line::surface(RAISED, 0, wide));
    }
    let room = wide.saturating_sub(4);
    let mut spots = Vec::new();
    for (at, (row, alpha)) in tray.rows.iter().enumerate() {
        canvas.put(x + 2, y + 1 + cells(at), x + w, row, *alpha);
    }
    spots.extend((tray.spots.iter()).map(|(row, from, to, spot)| Area {
        y: y + 1 + cells(*row),
        from: x + 2 + cells(*from),
        to: x + 2 + cells(*to),
        spot: spot.clone(),
    }));
    let tray_rows = cells(tray.rows.len());
    // What stands over the message, a row each; the message starts under them.
    let mut top = y + 1 + tray_rows;
    let (y, rows) = (
        y + tray_rows + top_rows,
        rows.saturating_sub(tray_rows + top_rows),
    );
    if ui.editing.is_some() {
        let (row, end) = editing_row(room, ui);
        canvas.put(x + 2, top, x + w, &row, 1.0);
        spots.push(Area {
            y: top,
            from: x + 2 + cells(end.saturating_sub(1)),
            to: x + 2 + cells(end + 2),
            spot: Spot::Keep,
        });
        top += 1;
    }
    if !ui.images.is_empty() {
        let (row, crosses) = images_row(room, ui);
        canvas.put(x + 2, top, x + w, &row, 1.0);
        spots.extend(crosses.into_iter().map(|(from, to, spot)| Area {
            y: top,
            from: x + 2 + cells(from),
            to: x + 2 + cells(to),
            spot,
        }));
        top += 1;
    }
    if let Some((said, refused)) = noted.as_ref().map(|(said, refused)| (said, *refused)) {
        let ink = if refused { Ink::danger() } else { Ink::muted() };
        canvas.put(x + 2, top, x + w, &fit(glyphs(said, ink, 0), room), 1.0);
    }
    let caret = caret(RAISED);
    // While the models are searched, what is typed goes to their menu: the caret is there.
    let writes = !matches!(ui.pick, Some(Pick::Models(_) | Pick::Setting { .. }));
    if laid.rows.iter().all(Vec::is_empty) {
        // An agent that is gone asks for nothing: its placeholder says so.
        let placeholder = if chat.gone { GONE } else { PLACEHOLDER };
        let mut ask = glyphs(placeholder, Ink::faint(), 0);
        if let Some(first) = ask.first_mut().filter(|_| writes) {
            first.ink = caret;
        }
        canvas.put(x + 2, y + 1, x + w, &fit(ask, room), 1.0);
    } else {
        for (at, row) in laid.rows.iter().enumerate() {
            if at == laid.caret.0 && writes {
                let row = with_caret(row.clone(), laid.caret.1, caret);
                canvas.put(x + 2, y + 1 + cells(at), x + w, &row, 1.0);
            } else {
                canvas.put(x + 2, y + 1 + cells(at), x + w, row, 1.0);
            }
        }
    }
    let (bar, links) = bar(chat, room, ui);
    let row = y + rows - 2;
    canvas.put(x + 2, row, x + w, &bar, 1.0);
    spots.extend(links.into_iter().map(|(from, to, spot)| Area {
        y: row,
        from: x + 2 + cells(from),
        to: x + 2 + cells(to),
        spot,
    }));
    let mark = |mark: char| {
        (bar.iter().position(|glyph| glyph.ch == mark)).map(|at| x + 2 + cells(width(&bar[..at])))
    };
    (mark(STOP).map(|stop| (row, stop)), spots)
}

/// `left` at the row's start and `end` at its last cell, a gap between them:
/// answers the row, and the cell `end` starts at.
fn row_ending(left: Vec<Glyph>, end: Vec<Glyph>, room: usize) -> (Vec<Glyph>, usize) {
    let at = room.saturating_sub(1);
    let gap = at.saturating_sub(width(&left));
    let mut row = left;
    row.extend(glyphs(&" ".repeat(gap), Ink::faint(), 0));
    row.extend(end);
    (row, at)
}

/// What says, on top of the message box, that the message in it takes
/// the place of an earlier one, or of one that waits; at the row's end,
/// what leaves that one as it was. Answers the row, and the cell of what
/// leaves it.
fn editing_row(room: usize, ui: &Ui) -> (Vec<Glyph>, usize) {
    let what = match ui.editing.as_ref().map(|editing| editing.of) {
        Some(Edited::Waiting(_)) => "Editing a waiting message",
        _ => "Editing an earlier message",
    };
    let left = joined([
        glyphs(EDIT, Ink::accent(), 0),
        glyphs(" ", Ink::faint(), 0),
        glyphs(what, Ink::text().bold(), 0),
    ]);
    let over = ui.over == Some(Spot::Keep);
    let end = glyphs(END, if over { Ink::text() } else { Ink::faint() }, 0);
    let left = fit(left, room.saturating_sub(3));
    row_ending(left, end, room)
}

/// The messages that wait, as they stand on top of the message box: its
/// rows, each with how far in it is (an empty one is a row of the box's
/// surface), and where a click lands on them: a row, its first cell, the
/// cell past its last.
#[derive(Default)]
pub(super) struct Tray {
    pub(super) rows: Vec<(Vec<Glyph>, f32)>,
    pub(super) spots: Vec<(usize, usize, usize, Spot)>,
}

/// How many cells the end of a row that waits takes: what it does under
/// the pointer (three buttons of three cells), or what is happening to it.
const QUEUE_END: usize = 9;

/// The messages that wait for the agent, `room` cells wide and in `most` rows at the most: a head that says how many,
/// a click on which folds them to it or opens them again; then a row
/// each, in the order they go. First the ones sent into the running turn
/// that it has not taken yet, a cyan dot breathing beside each; then the
/// ones that wait for its end, numbered, the one back in the message box
/// marked so. Under the pointer a row shows at its end what it does: go
/// now, come back to the message box to be changed, leave. A rule under
/// them, then the message box. Folded, the head says what goes next.
/// Paused by a stop, the head says so, and plays them again.
pub(super) fn queue(chat: &Chat, ui: &Ui, room: usize, most: usize, now: f64) -> Tray {
    let going: Vec<&Message> = chat.steering().chain(ui.rushed.iter()).collect();
    let count = going.len() + ui.waiting.len();
    let mut tray = Tray::default();
    if count == 0 || most == 0 {
        return tray;
    }
    // A row each, as many as fit with the head, the rule and the rows of the box between them.
    let fits = most.saturating_sub(5);
    let open = match (fits, ui.queue.shut) {
        (0, _) => 0.0,
        (_, true) => 1.0 - progress(now, ui.queue.at, FOLD),
        (_, false) => progress(now, ui.queue.at, FOLD),
    };
    let next = (going.first().copied()).or_else(|| ui.waiting.first().map(|w| &w.message));
    let (head, spots) = queue_head(ui, count, next, room, open);
    tray.spots.extend(
        spots
            .into_iter()
            .map(|(from, to, spot)| (0, from, to, spot)),
    );
    tray.rows.push((head, 1.0));
    if most == 1 {
        return tray;
    }
    let blank = || (Vec::new(), 1.0);
    let mut rows: Vec<(Vec<Glyph>, f32)> = Vec::new();
    let mut spots = Vec::new();
    for message in &going {
        let dot = glyphs("●", Ink::accent().alpha(0.55 + 0.45 * breathe(now)), 0);
        let tag = glyphs("Sending", Ink::faint(), 0);
        rows.push((queued(dot, message, tag, false, room), 1.0));
    }
    for (number, waiting) in (1..).zip(&ui.waiting) {
        let (row, its) = waiting_row(waiting, number, ui, room);
        let at = rows.len();
        spots.extend(its.into_iter().map(|(from, to, spot)| (at, from, to, spot)));
        rows.push((row, progress(now, waiting.at, FADE_IN) as f32));
    }
    let fits = fits.max(1);
    if rows.len() > fits {
        let more = rows.len() - (fits - 1);
        rows.truncate(fits - 1);
        spots.retain(|(at, ..)| *at < fits - 1);
        let more = glyphs(&format!("    +{more} more"), Ink::faint(), 0);
        rows.push((more, 1.0));
    }
    // Open: the head, a row of the box, the rows, a row, the rule, a row.
    let rule = glyphs(&"─".repeat(room), Ink::of(INK, 0.1), 0);
    let mut shown = vec![blank()];
    shown.extend(rows);
    shown.extend([blank(), (rule, 1.0), blank()]);
    // Opening, its rows come in from the head down; folding, they leave from the bottom up.
    let keep = ((shown.len() - 1) as f64 * open).round() as usize;
    shown.truncate(keep);
    shown.push(blank());
    tray.rows.extend(shown);
    let reached = tray.rows.len();
    tray.spots.extend(
        (spots.into_iter())
            .map(|(at, start, end, spot)| (2 + at, start, end, spot))
            .filter(|(at, ..)| *at < reached),
    );
    tray
}

/// The head of the messages that wait, `room` cells wide: whether they
/// wait or are paused, and how many; folded (`open` under 1), what goes
/// next beside it; paused, what plays them again at its end. Answers the
/// row, and where a click lands on it.
fn queue_head(
    ui: &Ui,
    count: usize,
    next: Option<&Message>,
    room: usize,
    open: f64,
) -> (Vec<Glyph>, Vec<(usize, usize, Spot)>) {
    let lit = ui.over == Some(Spot::Queue);
    let mut head = joined([
        glyphs(
            if ui.queue.paused { "Paused" } else { "Waiting" },
            if lit { Ink::text() } else { Ink::muted() },
            0,
        ),
        glyphs("  ", Ink::faint(), 0),
        glyphs(&format!(" {count} "), Ink::text().on(INK, 0.1), 0),
    ]);
    let resume = if ui.queue.paused {
        let ink = if ui.over == Some(Spot::Resume) {
            Ink::accent().on(ACCENT, 0.16)
        } else {
            Ink::accent()
        };
        glyphs(&format!(" {RESUME} "), ink, 0)
    } else {
        Vec::new()
    };
    let end = room.saturating_sub(width(&resume));
    if let Some(next) = next.filter(|_| open < 1.0) {
        let mut said = glyphs("   ", Ink::faint(), 0);
        said.extend(glyphs(&gist(next), Ink::faint(), 0));
        let said = fit(said, end.saturating_sub(width(&head) + 2));
        let fade = 1.0 - open as f32;
        head.extend(said.into_iter().map(|mut glyph| {
            glyph.ink.alpha *= fade;
            glyph
        }));
    }
    let mut spots = Vec::new();
    if !resume.is_empty() {
        let gap = end.saturating_sub(width(&head));
        head.extend(glyphs(&" ".repeat(gap), Ink::faint(), 0));
        head.extend(resume);
        spots.push((end, room, Spot::Resume));
    }
    spots.push((0, end, Spot::Queue));
    (head, spots)
}

/// The row of the message that waits `number`th in line, `room` cells
/// wide. Under the pointer it shows at its end what it does, each a
/// button, the one under the pointer lit; a click lands on them all the
/// same. Being changed, it says so. Answers the row, and where a click
/// lands on it.
fn waiting_row(
    waiting: &Waiting,
    number: usize,
    ui: &Ui,
    room: usize,
) -> (Vec<Glyph>, Vec<(usize, usize, Spot)>) {
    let id = waiting.id;
    if waiting.held {
        let tag = glyphs("Editing", Ink::faint(), 0);
        let mark = glyphs(EDIT, Ink::accent(), 0);
        return (queued(mark, &waiting.message, tag, false, room), Vec::new());
    }
    let over = |spot: &Spot| ui.over.as_ref() == Some(spot);
    let (rush, hold, drop) = (Spot::Rush(id), Spot::Hold(id), Spot::Unqueue(id));
    let lit = [&rush, &hold, &drop, &Spot::Waiting(id)]
        .into_iter()
        .any(&over);
    let button = |mark: &str, spot: &Spot, hot: Ink| {
        let ink = if over(spot) {
            hot.on(INK, 0.1)
        } else {
            Ink::muted()
        };
        glyphs(&format!(" {mark} "), ink.bold(), 0)
    };
    let acts = if lit {
        joined([
            button(NOW, &rush, Ink::accent()),
            button(CHANGE, &hold, Ink::text()),
            button(DROP, &drop, Ink::text()),
        ])
    } else {
        Vec::new()
    };
    let end = room.saturating_sub(QUEUE_END);
    let spots = vec![
        (end, end + 3, rush),
        (end + 3, end + 6, hold),
        (end + 6, room, drop),
        (0, end, Spot::Waiting(id)),
    ];
    let mark = glyphs(&number.to_string(), Ink::faint(), 0);
    (queued(mark, &waiting.message, acts, lit, room), spots)
}

/// What a message that waits says on its row: its words on one line, or
/// how many images it carries when it is nothing but them.
fn gist(message: &Message) -> Cow<'_, str> {
    let words = one_line(&message.text);
    match message.images.len() {
        _ if !words.is_empty() => Cow::Owned(words),
        1 => Cow::Borrowed("1 image"),
        count => Cow::Owned(format!("{count} images")),
    }
}

/// A row of a message that waits, `room` cells wide: its mark in two
/// cells, its gist (`lit`, under the pointer), its images when it has
/// words too, and `end` at the row's end.
fn queued(
    mark: Vec<Glyph>,
    message: &Message,
    end: Vec<Glyph>,
    lit: bool,
    room: usize,
) -> Vec<Glyph> {
    let pad = 2usize.saturating_sub(width(&mark));
    let mut row = joined([glyphs(&" ".repeat(pad), Ink::faint(), 0), mark]);
    row.extend(glyphs("  ", Ink::faint(), 0));
    let images = match message.images.len() {
        0 => Vec::new(),
        _ if message.text.trim().is_empty() => Vec::new(),
        1 => glyphs(&format!("  {IMAGE}"), Ink::of(ACCENT, 0.6), 0),
        count => joined([
            glyphs(&format!("  {IMAGE}"), Ink::of(ACCENT, 0.6), 0),
            glyphs(&format!(" {count}"), Ink::faint(), 0),
        ]),
    };
    let ink = if lit { Ink::text() } else { Ink::muted() };
    let says = room.saturating_sub(width(&row) + width(&images) + QUEUE_END + 2);
    row.extend(fit(glyphs(&gist(message), ink, 0), says));
    row.extend(images);
    let gap = room.saturating_sub(width(&row) + width(&end));
    row.extend(glyphs(&" ".repeat(gap), Ink::faint(), 0));
    row.extend(end);
    fit(row, room)
}

/// An image a message carries, as a word: its mark and its name, cut to
/// `most` cells.
pub(super) fn image(image: &Attached, ink: Ink, most: usize) -> Vec<Glyph> {
    joined([
        glyphs(IMAGE, Ink::of(ACCENT, ink.alpha.min(0.8)), 0),
        glyphs(" ", ink, 0),
        fit(glyphs(&image.name, ink, 0), most),
    ])
}

/// The images the message being written carries, each with what takes it
/// off. Answers the row, and where a click takes each off.
fn images_row(room: usize, ui: &Ui) -> (Vec<Glyph>, Vec<(usize, usize, Spot)>) {
    let mut row = Vec::new();
    let mut spots = Vec::new();
    for (at, attached) in ui.images.iter().enumerate() {
        let spot = Spot::Detach(at);
        let over = ui.over.as_ref() == Some(&spot);
        // A name too long for the row is cut, its cross kept.
        let mut chip = image(attached, Ink::of(INK, 0.82), room.saturating_sub(4));
        chip.extend(glyphs(" ", Ink::faint(), 0));
        chip.extend(glyphs(
            END,
            if over { Ink::text() } else { Ink::faint() },
            0,
        ));
        let from = width(&row) + if row.is_empty() { 0 } else { 3 };
        // The images that do not fit are counted.
        if from + width(&chip) + 6 > room && at + 1 < ui.images.len() {
            let more = format!("   +{}", ui.images.len() - at);
            row.extend(glyphs(&more, Ink::faint(), 0));
            break;
        }
        if !row.is_empty() {
            row.extend(glyphs("   ", Ink::faint(), 0));
        }
        let to = from + width(&chip);
        row.extend(chip);
        spots.push((to.saturating_sub(2), to + 1, spot));
    }
    (fit(row, room), spots)
}

/// The caret's ink on a surface of colour `surface`: the cell turned over.
#[must_use]
pub(crate) fn caret(surface: Rgb) -> Ink {
    Ink::of(surface, 1.0).on(INK, 0.82)
}

/// `row` with the caret at its cell `at`: the cell it stands before, in
/// the caret's ink; at the row's end, an empty one.
#[must_use]
pub(crate) fn with_caret(mut row: Vec<Glyph>, at: usize, caret: Ink) -> Vec<Glyph> {
    let mut cell = 0;
    let under = row.iter_mut().find(|glyph| {
        let here = cell == at;
        cell += usize::from(glyph.width);
        here
    });
    match under {
        Some(glyph) => glyph.ink = caret,
        None => row.extend(glyphs(" ", caret, 0)),
    }
    row
}

/// The width two parts joined take, without building them: a blank two cells
/// wide between the ones that are not empty.
fn pair(aw: usize, ae: bool, bw: usize, be: bool) -> usize {
    if ae && be {
        0
    } else if ae {
        bw
    } else if be {
        aw
    } else {
        aw + 2 + bw
    }
}

/// The width of parts joined in a row, each with whether it is empty:
/// [`pair`] folded over the row, so a candidate's width is one call.
fn chain(parts: &[(usize, bool)]) -> usize {
    let mut joined: Option<(usize, bool)> = None;
    for &(w, empty) in parts {
        joined = Some(match joined {
            None => (w, empty),
            Some((aw, ae)) => (pair(aw, ae, w, empty), ae && empty),
        });
    }
    joined.map_or(0, |(w, _)| w)
}

/// What stands in the bar for the model: its name in a chip, a click on
/// which opens the models' menu. On its right, [the aside](aside): the two
/// numbers the user cannot read anywhere else — what the conversation cost,
/// and the threshold it is compacted at — with the context's tokens and the
/// session's averages.
fn bar(chat: &Chat, room: usize, ui: &Ui) -> (Vec<Glyph>, Vec<(usize, usize, Spot)>) {
    let space = |cells: usize| glyphs(&" ".repeat(cells), Ink::faint(), 0);
    let over = |spot: Spot| ui.over == Some(spot);
    let models = !chat.models.is_empty();
    let efforts = chat.efforts.len() > 1;
    let model = {
        let open = matches!(ui.pick, Some(Pick::Models(_) | Pick::Setting { .. }));
        let name = chat.model.as_deref().unwrap_or_default();
        chip(
            glyphs(name, Ink::of(INK, 0.88), 0),
            models && (open || over(Spot::Model)),
        )
    };
    let effort = {
        let open = matches!(ui.pick, Some(Pick::Effort));
        chip(effort(chat), efforts && (open || over(Spot::Effort)))
    };
    let both = if effort.is_empty() {
        model.clone()
    } else {
        joined([model.clone(), space(3), effort])
    };
    let named = width(&model);
    let stop = stop(chat);
    let (left, right, cost) = match aside(chat, room, (width(&both), named)) {
        Some((true, right, cost)) => (both, right, cost),
        Some((false, right, cost)) => (model, right, cost),
        // Narrower than the model and the stop mark: the model is cut.
        None => (
            fit(model, room.saturating_sub(width(&stop) + 2)),
            stop,
            None,
        ),
    };
    // What the left part kept of the model and of the effort.
    let kept = width(&left);
    let mut links = Vec::new();
    if models && named > 0 {
        links.push((0, kept.min(named), Spot::Model));
    }
    if efforts && kept > named + 3 {
        links.push((named + 3, kept, Spot::Effort));
    }
    let mut gap = room.saturating_sub(kept + width(&right));
    let mut right = right;
    // What the cache saved of the spend is its second reading, said right after
    // it and out of the bar's slack: it takes room nothing else needed, so it
    // costs no part of the row and drops nothing when the terminal is narrow.
    if let Some((_, to)) = cost {
        let saved = saved(chat.usage);
        let more = width(&saved) + 2;
        if !saved.is_empty() && gap >= more {
            let mut said = glyphs("  ", Ink::faint(), 0);
            said.extend(saved);
            right.splice(to..to, said);
            gap -= more;
        }
    }
    (joined([left, space(gap), right]), links)
}

/// A part of the bar's right side, with whether it is the spend — the one part
/// that has a second reading to say after it.
type Part<'a> = (&'a [Glyph], bool);

/// The bar's right side: whether it fits beside the whole left part (the
/// model and the effort) or only beside the model's name, its glyphs, and
/// where in them the spend stands.
type Aside = (bool, Vec<Glyph>, Option<(usize, usize)>);

/// The bar's right part, and whether it fits beside the whole left part (the
/// model and the effort) or only beside the model's name: the stop mark first,
/// then the numbers that say where the context is, what the conversation cost,
/// the threshold a compaction runs at by itself, and the session's averages.
/// The rows are tried fullest first and each gives up what the screen can do
/// without before it gives up the numbers, so the bar never wraps or overflows:
/// it only says less. Also answers where, in the right part, the spend stands:
/// what the cache saved of it is said right there. `None` when not even the
/// model's name and the stop mark fit.
fn aside(chat: &Chat, room: usize, left: (usize, usize)) -> Option<Aside> {
    let (both_w, named) = left;
    let space = |cells: usize| glyphs(&" ".repeat(cells), Ink::faint(), 0);
    // Until a reply measures the context, there is nothing to say of it.
    let (mut numbers, mut word) = (Vec::new(), Vec::new());
    if let Some((usage, tokens)) = chat.usage.and_then(|usage| Some((usage, usage.tokens?))) {
        if usage.window > 0 {
            numbers = joined([
                glyphs(&short(tokens), Ink::muted(), 0),
                glyphs(&format!(" of {}", short(usage.window)), Ink::faint(), 0),
            ]);
            word = glyphs(" context", Ink::faint(), 0);
        }
    }
    let stop = stop(chat);
    let cost = spent(chat.usage);
    let compact_at = threshold(chat.usage, true);
    let compact_short = threshold(chat.usage, false);
    let speed = speed(chat.usage);
    let context = joined([numbers.clone(), word]);
    // Each row: whether it keeps the effort beside the model's name, and its
    // parts after the stop mark, each with whether it is the spend.
    let rungs: [(bool, [Part; 4]); 8] = [
        (
            true,
            [
                (&context, false),
                (&cost, true),
                (&compact_at, false),
                (&speed, false),
            ],
        ),
        (
            true,
            [
                (&numbers, false),
                (&cost, true),
                (&compact_at, false),
                (&speed, false),
            ],
        ),
        (
            true,
            [
                (&numbers, false),
                (&cost, true),
                (&compact_short, false),
                (&speed, false),
            ],
        ),
        (
            true,
            [
                (&numbers, false),
                (&cost, true),
                (&compact_short, false),
                (&[], false),
            ],
        ),
        (
            true,
            [(&numbers, false), (&cost, true), (&[], false), (&[], false)],
        ),
        (
            true,
            [(&numbers, false), (&[], false), (&[], false), (&[], false)],
        ),
        (
            true,
            [(&[], false), (&[], false), (&[], false), (&[], false)],
        ),
        (
            false,
            [(&[], false), (&[], false), (&[], false), (&[], false)],
        ),
    ];
    let stop_w = width(&stop);
    let (whole, parts) = (rungs.iter()).find(|(whole, parts)| {
        let left = if *whole { both_w } else { named };
        let widths: Vec<(usize, bool)> = std::iter::once((stop_w, stop.is_empty()))
            .chain(parts.iter().map(|(part, _)| (width(part), part.is_empty())))
            .collect();
        let right = chain(&widths);
        left + if right == 0 { 0 } else { right + 2 } <= room
    })?;
    let mut row = Vec::new();
    let mut cost_at = None;
    for (part, is_cost) in std::iter::once((&stop[..], false)).chain(parts.iter().copied()) {
        if part.is_empty() {
            continue;
        }
        if !row.is_empty() {
            row.extend(space(2));
        }
        if is_cost {
            cost_at = Some((width(&row), width(&row) + width(part)));
        }
        row.extend_from_slice(part);
    }
    Some((*whole, row, cost_at))
}

/// What the conversation cost, in dollars: `$1.23`.
fn spent(usage: Option<Usage>) -> Vec<Glyph> {
    let Some(usage) = usage.filter(|usage| usage.cost.is_finite() && usage.cost > 0.0) else {
        return Vec::new();
    };
    glyphs(&money(usage.cost), Ink::muted(), 0)
}

/// What the provider's cache saved of the conversation's spend: `\u{b7} saved
/// $1.20`. The spend's second reading, and not a cell of its own: most sessions
/// never reuse a prompt, and a permanent `saved $0.00` is noise in a bar that
/// has to fit in one row.
fn saved(usage: Option<Usage>) -> Vec<Glyph> {
    let Some(usage) =
        usage.filter(|usage| usage.cache_saved.is_finite() && usage.cache_saved > 0.0)
    else {
        return Vec::new();
    };
    joined([
        glyphs("\u{b7} saved ", Ink::faint(), 0),
        glyphs(&money(usage.cache_saved), Ink::muted(), 0),
    ])
}

/// Dollars, in as many digits as it takes to say something: `$0.42`, and
/// `$0.004` for a fraction of a cent that `$0.00` would hide.
fn money(dollars: f64) -> String {
    if dollars < 0.01 {
        format!("${dollars:.3}")
    } else {
        format!("${dollars:.2}")
    }
}

/// The context's size past which a compaction runs by itself: `compacts at
/// 61.0k`, and `auto 61.0k` where the words do not fit. Empty when automatic
/// compaction is off (the agent then sends no threshold).
fn threshold(usage: Option<Usage>, long: bool) -> Vec<Glyph> {
    let Some(at) = usage
        .and_then(|usage| usage.compact_at)
        .filter(|at| *at > 0)
    else {
        return Vec::new();
    };
    let words = if long { "compacts at " } else { "auto " };
    joined([
        glyphs(words, Ink::faint(), 0),
        glyphs(&short(at), Ink::muted(), 0),
    ])
}

/// The session averages at the bar's right: the mean TTFT and the mean
/// output throughput (`ttft 412ms · 42 tok/s`), each part only when a
/// completed request measured it; empty until then.
fn speed(usage: Option<Usage>) -> Vec<Glyph> {
    let Some(usage) = usage else {
        return Vec::new();
    };
    let mut parts: Vec<Vec<Glyph>> = Vec::new();
    if let Some(ms) = usage.avg_ttft_ms.filter(|ms| ms.is_finite() && *ms >= 0.0) {
        let shown = if ms < 1000.0 {
            format!("{}ms", ms.round() as u64)
        } else {
            format!("{:.1}s", ms / 1000.0)
        };
        parts.push(joined([
            glyphs("ttft ", Ink::faint(), 0),
            glyphs(&shown, Ink::muted(), 0),
        ]));
    }
    if let Some(tps) = usage
        .avg_tokens_per_sec
        .filter(|tps| tps.is_finite() && *tps > 0.0)
    {
        parts.push(joined([
            glyphs(&format!("{}", tps.round() as u64), Ink::muted(), 0),
            glyphs(" tok/s", Ink::faint(), 0),
        ]));
    }
    let mut out = Vec::new();
    for part in parts {
        if !out.is_empty() {
            out.extend(glyphs(" · ", Ink::faint(), 0));
        }
        out.extend(part);
    }
    out
}

/// What stands at the bar's right while the agent works: the mark that
/// stops it.
fn stop(chat: &Chat) -> Vec<Glyph> {
    if chat.busy() {
        glyphs(STOP.encode_utf8(&mut [0; 4]), Ink::of(INK, 0.8), 0)
    } else {
        Vec::new()
    }
}

/// A reasoning effort's name.
#[must_use]
pub(crate) fn effort_name(level: &str) -> String {
    match level {
        "off" => "Off".to_string(),
        "minimal" => "Minimal".to_string(),
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" => "XHigh".to_string(),
        "max" => "Max".to_string(),
        other => other.to_string(),
    }
}

/// The reasoning effort as a track, a stretch per level, lit up to the
/// current one (the slider, at rest); then its name.
fn effort(chat: &Chat) -> Vec<Glyph> {
    let Some(current) = chat.effort.as_deref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(at) = chat.efforts.iter().position(|level| level == current) {
        let lit = "━".repeat(at + 1);
        let rest = "━".repeat(chat.efforts.len() - at - 1);
        out.extend(glyphs(&lit, Ink::of(INK, 0.8), 0));
        out.extend(glyphs(&rest, Ink::of(INK, 0.16), 0));
        out.extend(glyphs(" ", Ink::faint(), 0));
    }
    out.extend(glyphs(&effort_name(current), Ink::muted(), 0));
    out
}

/// What opens a menu comes up under the pointer, and while its menu is
/// open: nearer the ink, on a lighter surface.
fn chip(mut glyphs: Vec<Glyph>, lit: bool) -> Vec<Glyph> {
    if lit {
        for glyph in &mut glyphs {
            glyph.ink.alpha += (1.0 - glyph.ink.alpha) * 0.6;
            glyph.ink = glyph.ink.on(INK, 0.1);
        }
    }
    glyphs
}
