//! The message box: the messages that wait on top, the goal, the message
//! being written with its caret and its images, and the bar under it.

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::Spot;
use crate::draft::Laid;
use crate::goal::{clock, Goal, Status};
use crate::line::{cells, Line};
use crate::message::{Attached, Message};
use crate::motion::{breathe, progress, FADE_IN, FOLD};
use crate::pick::Pick;
use crate::text::{fit, glyphs, one_line, width, Glyph, Ink};
use crate::theme::{Rgb, ACCENT, INK, RAISED};

use std::borrow::Cow;

use crate::view::{CHANGE, DROP, EDIT, END, IMAGE, NOW, PLACEHOLDER, PLAY, RESUME, STOP};

use super::{joined, short, Area, Edited, Ui, Waiting};

pub(super) fn composer(
    canvas: &mut Canvas,
    chat: &Chat,
    laid: &Laid,
    area: (u16, u16, u16, u16),
    ui: &Ui,
    noted: Option<&(String, bool)>,
    (tray, goal_rows, now): (&Tray, u16, f64),
) -> (Option<(u16, u16)>, Vec<Area>) {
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
    // What stands over the message, a row each; the message starts
    // `goal_rows` under where it would.
    let mut top = y + 1 + tray_rows;
    let (y, rows) = (y + tray_rows + goal_rows, rows - tray_rows - goal_rows);
    if let Some(goal) = chat.goal.as_ref().filter(|_| goal_rows > 0) {
        let (row, end) = goal_row(goal, room, ui, now);
        let shown = progress(now, goal.shown, FADE_IN) as f32;
        canvas.put(x + 2, top, x + w, &row, shown);
        // A cell on each side of the mark takes the click too.
        spots.push(Area {
            y: top,
            from: x + 2 + cells(end.saturating_sub(1)),
            to: x + 2 + cells(end + 2),
            spot: Spot::EndGoal,
        });
        top += 1;
    }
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
    if let Some((said, refused)) = noted.map(|(said, refused)| (said, *refused)) {
        let ink = if refused { Ink::danger() } else { Ink::muted() };
        canvas.put(x + 2, top, x + w, &fit(glyphs(said, ink, 0), room), 1.0);
    }
    let caret = caret(RAISED);
    // While the models are searched, what is typed goes to their menu: the caret is there.
    let writes = !matches!(ui.pick, Some(Pick::Models(_)));
    if laid.rows.iter().all(Vec::is_empty) {
        let mut ask = glyphs(PLACEHOLDER, Ink::faint(), 0);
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
    let (bar, links) = bar(chat, room, ui, now);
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
    if let Some(play) = mark(PLAY) {
        spots.push(Area {
            y: row,
            from: play.saturating_sub(1),
            to: play + 2,
            spot: Spot::Play,
        });
    }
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

/// The goal on top of the message box, `room` cells wide: its mark, where
/// it stands, what it is after (blocked: why), and at the row's end what
/// ends it. Answers the row, and the cell of what ends it.
fn goal_row(goal: &Goal, room: usize, ui: &Ui, now: f64) -> (Vec<Glyph>, usize) {
    let mark = match goal.status {
        Status::Active => glyphs("⚑", Ink::accent().alpha(0.55 + 0.45 * breathe(now)), 0),
        Status::Complete => glyphs("✓", Ink::accent(), 0),
        _ => glyphs("⚑", Ink::muted(), 0),
    };
    let head = joined([
        mark,
        glyphs(" ", Ink::faint(), 0),
        glyphs(goal.state(), Ink::text().bold(), 0),
        glyphs("  ", Ink::faint(), 0),
    ]);
    let end = glyphs(
        END,
        if ui.over == Some(Spot::EndGoal) {
            Ink::text()
        } else {
            Ink::faint()
        },
        0,
    );
    // Two cells stay between what it says and what ends it.
    let says = room.saturating_sub(width(&head) + 3);
    let left = joined([head, fit(glyphs(goal.says(), Ink::muted(), 0), says)]);
    row_ending(left, end, room)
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

/// What stands in the bar for the model while no provider is connected: a
/// click on it leads to the providers' screen.
fn bar(chat: &Chat, room: usize, ui: &Ui, now: f64) -> (Vec<Glyph>, Vec<(usize, usize, Spot)>) {
    let space = |cells: usize| glyphs(&" ".repeat(cells), Ink::faint(), 0);
    let over = |spot: Spot| ui.over == Some(spot);
    let unconnected = chat.unconnected();
    let models = ui.live && !unconnected && !chat.models.is_empty();
    let efforts = ui.live && !unconnected && chat.efforts.len() > 1;
    let model = if unconnected {
        let over = over(Spot::Connect);
        let mut ink = Ink::of(ACCENT, if over { 1.0 } else { 0.85 });
        ink.underline = over;
        glyphs(CONNECT, ink, 0)
    } else {
        let open = matches!(ui.pick, Some(Pick::Models(_)));
        let name = chat.model.as_deref().unwrap_or_default();
        chip(
            glyphs(name, Ink::of(INK, 0.88), 0),
            models && (open || over(Spot::Model)),
        )
    };
    let effort = if unconnected {
        Vec::new()
    } else {
        let open = matches!(ui.pick, Some(Pick::Effort));
        chip(effort(chat), efforts && (open || over(Spot::Effort)))
    };
    let both = if effort.is_empty() {
        model.clone()
    } else {
        joined([model.clone(), space(3), effort])
    };
    let both_w = width(&both);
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
    let stop = stop(chat, ui, now);
    // The right part joins its parts with a two-cell blank between the ones
    // that are not empty. Only the chosen candidate row is built.
    let right = |parts: &[&[Glyph]]| -> Vec<Glyph> {
        let mut out = Vec::new();
        for part in parts.iter().copied().filter(|part| !part.is_empty()) {
            if !out.is_empty() {
                out.extend(space(2));
            }
            out.extend_from_slice(part);
        }
        out
    };
    let fits = |left: usize, right: usize| {
        let right = if right == 0 { 0 } else { right + 2 };
        left + right <= room
    };
    let named = width(&model);
    let (stop_w, num_w, word_w) = (width(&stop), width(&numbers), width(&word));
    let (stop_e, num_e, word_e) = (stop.is_empty(), numbers.is_empty(), word.is_empty());
    // The candidate rows, in order: the left part, and the parts the right one
    // joins. The stop mark stands before the numbers, so they stay where they
    // are when it comes and goes.
    let candidates = [
        (
            both_w,
            pair(stop_w, stop_e, num_w + word_w, num_e && word_e),
            0u8,
        ),
        (both_w, pair(stop_w, stop_e, num_w, num_e), 1),
        (both_w, stop_w, 2),
        (width(&model), stop_w, 3),
    ];
    let (left, right) = match candidates
        .into_iter()
        .find(|(left, right, _)| fits(*left, *right))
    {
        Some((_, _, 0)) => {
            let nw = joined([numbers, word]);
            (both, right(&[&stop[..], &nw[..]]))
        }
        Some((_, _, 1)) => (both, right(&[&stop[..], &numbers[..]])),
        Some((_, _, 2)) => (both, right(&[&stop[..]])),
        Some((_, _, _)) => (model, right(&[&stop[..]])),
        None => (fit(model, room.saturating_sub(stop_w + 2)), stop),
    };
    // What the left part kept of the model and of the effort.
    let kept = width(&left);
    let mut links = Vec::new();
    if unconnected {
        links.push((0, kept.min(named), Spot::Connect));
    } else if models && named > 0 {
        links.push((0, kept.min(named), Spot::Model));
    }
    if efforts && kept > named + 3 {
        links.push((named + 3, kept, Spot::Effort));
    }
    let gap = room.saturating_sub(kept + width(&right));
    (joined([left, space(gap), right]), links)
}

/// What stands at the bar's right while the agent works or the
/// conversation has a goal: the goal's time, and the mark of what a click
/// does there. The square stops the agent; while a goal is active, it
/// makes the goal wait too. A goal that waits has what lets it go on, and
/// one reached, its check.
fn stop(chat: &Chat, ui: &Ui, now: f64) -> Vec<Glyph> {
    let goal = chat.goal.as_ref();
    let square = || glyphs(STOP.encode_utf8(&mut [0; 4]), Ink::of(INK, 0.8), 0);
    let mark = match goal {
        Some(goal) if goal.going() => square(),
        _ if chat.busy() => square(),
        Some(goal) if goal.waits() => {
            let lit = ui.over == Some(Spot::Play);
            let ink = Ink::accent().alpha(if lit { 1.0 } else { 0.8 });
            glyphs(PLAY.encode_utf8(&mut [0; 4]), ink, 0)
        }
        _ => Vec::new(),
    };
    let done = match goal {
        Some(goal) if goal.status == Status::Complete => glyphs("✓", Ink::accent(), 0),
        _ => Vec::new(),
    };
    let time = goal
        .and_then(|goal| goal.seconds(now))
        .map_or_else(Vec::new, |seconds| glyphs(&clock(seconds), Ink::muted(), 0));
    let mut out = Vec::new();
    for part in [done, time, mark] {
        if !part.is_empty() && !out.is_empty() {
            out.extend(glyphs(" ", Ink::faint(), 0));
        }
        out.extend(part);
    }
    out
}

const CONNECT: &str = "Connect a provider";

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
