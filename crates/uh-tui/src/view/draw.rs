//! The screen: the conversation on the left, the kernel's panel on the
//! right, the message box under the conversation. Its look: one page,
//! surfaces told apart by a step of lightness, the cyan for what is live.

use std::borrow::Cow;
use std::rc::Rc;

use unicode_width::UnicodeWidthStr;

use crate::acp;
use crate::canvas::Canvas;
use crate::cell::{python, summary};
use crate::chat::{Chat, Item, Kind, Ran, Stream, Tone, ToolStatus, Turn, TurnState};
use crate::connect::Spot;
use crate::draft::Laid;
use crate::float;
use crate::fold::Fold;
use crate::history;
use crate::line::{cells, Lift, Line};
use crate::markdown;
use crate::mention::{mentions, name_of, Paths};
use crate::message::Attached;
use crate::motion::{breathe, progress, spinner, FADE_IN, FOLD};
use crate::pick::{self, Entry};
use crate::slash;
use crate::text::{fit, glyphs, width, wrap, wrap_hard, Glyph, Ink};
use crate::theme::{sunk, ACCENT, INK, PYTHON_BLUE, RAISED, RAISED_2};

use super::hit::{Area, Hit, Screen};
use super::kept::{key, still, Head, Kept, KeptTurn, Key};
use super::state::{Edited, Editing, Menu, Ui, Waiting};
use super::{
    CODE_ROWS, GONE, LEAD, LEAVES, MARGIN, MENU_MAX, MENU_MIN, MENU_ROWS, OUTPUT_ROWS, PANEL_FROM,
    QUEUE_ROWS, QUIET, RAIL, ROOMY_FROM, SAID, THOUGHT_ROWS, TOP,
};

pub(crate) mod composer;
mod panel;

use self::composer::{composer, image, queue, Tray};
use self::panel::{panel, rail};

/// Draws the screen. `kept` holds what the frame before it laid out and
/// that has not moved since.
pub(crate) fn draw(
    canvas: &mut Canvas,
    chat: &mut Chat,
    ui: &Ui,
    now: f64,
    kept: &mut Kept,
) -> Screen {
    let (w, h) = (canvas.width, canvas.height);
    // The rows the pointer can lift are taken again as this page is painted.
    // A page painted neither by the too-small note nor the history screen
    // lifts nothing, so what the last page left behind goes first.
    kept.heads.clear();
    kept.covered = None;
    if w < 44 || h < 12 {
        let note = fit(
            glyphs("The window is too small.", Ink::muted(), 0),
            usize::from(w),
        );
        canvas.put(0, 0, w, &note, 1.0);
        return Screen::default();
    }
    if let Some(history) = &ui.history {
        header(canvas, ui, false);
        return history::draw(canvas, chat, ui, history, now);
    }
    let mut spots = header(canvas, ui, true);
    let panel = match (w >= PANEL_FROM, ui.panel) {
        (false, _) => 0,
        (true, true) => (w / 4).clamp(26, 32),
        (true, false) => RAIL,
    };
    let column = if panel > 0 {
        w - panel - 1 - 2 - MARGIN
    } else {
        w - 2 * MARGIN
    };
    let top = TOP;
    let roomy = h >= ROOMY_FROM;
    let plan = planned(chat, ui, h, column, top, roomy, now);
    let (composer, box_rows) = (plan.composer, plan.box_rows);
    // A row of the page stays between the conversation and the message box.
    let area = (top, composer - 1 - top, column);
    let mut heads = Vec::new();
    let (most, first, length, mut hits, turns) =
        conversation(canvas, chat, ui, area, now, kept, &mut heads);
    let rows = usize::from(area.1);
    // Over the conversation's last rows; a row of the page stays under it.
    let area = (MARGIN, top, composer - 1, column);
    kept.covered = over(canvas, chat, ui, area, &mut hits, &mut spots);
    let area = (MARGIN, composer, column, box_rows);
    let boxed = boxed(canvas, chat, ui, &plan, area);
    spots.extend(boxed.links);
    let mut scrolls = None;
    if panel > 0 {
        let area = (w - panel - 1, top, panel, composer + box_rows - top);
        let (scrolled, rows) = glass(canvas, chat, ui, area, now, &mut hits, &mut spots);
        scrolls = scrolled;
        heads.extend(rows);
    }
    kept.heads.append(&mut heads);
    Screen {
        most,
        first,
        length,
        draft: plan.draft,
        hits,
        stop: boxed.stop,
        field: boxed.field,
        spots,
        panel: scrolls,
        rows,
        turns,
    }
}

/// The rows under the message box, as its column lays them out.
struct Plan {
    /// The rows the box takes, and the row it starts at.
    box_rows: u16,
    composer: u16,
    /// The message as the box lays it out, and the cells of its field.
    laid: Laid,
    draft: usize,
    /// The rows that stand over the message, and the messages that wait for
    /// the agent.
    tops: u16,
    tray: Tray,
}

/// The message box's rows, and where it starts, on a screen `h` rows high
/// whose conversation starts at `top` and runs `column` cells wide: the
/// message laid out in it, what stands over it, and the messages that wait on
/// top of it, in the room the conversation leaves.
fn planned(chat: &Chat, ui: &Ui, h: u16, column: u16, top: u16, roomy: bool, now: f64) -> Plan {
    // The message box grows with the message, to a part of the screen.
    let draft = usize::from(column.saturating_sub(4));
    let most = usize::from(if roomy { ((h - 14) / 3).clamp(1, 8) } else { 1 });
    let mut laid = ui.draft.lay(draft, most, Ink::text());
    // The message's mentions, found once for every row laid out from it.
    let found = found(ui.draft.text(), ui.files.as_deref());
    for row in &mut laid.rows {
        marked(row, &found);
    }
    let noted = noted(chat, ui);
    let tops = tops(ui, roomy, noted.as_ref());
    let box_rows = cells(laid.rows.len().max(1)) + if roomy { 4 } else { 3 } + tops;
    // On top of it all, the messages that wait: in what the screen has
    // left once the conversation has a few rows.
    let left = h.saturating_sub(box_rows + u16::from(roomy) + top + 5);
    let most = usize::from(if roomy { left } else { left.min(1) }).min(QUEUE_ROWS + 5);
    let tray = queue(chat, ui, draft, most, now);
    let box_rows = box_rows + cells(tray.rows.len());
    let composer = h - box_rows - u16::from(roomy);
    Plan {
        box_rows,
        composer,
        laid,
        draft,
        tops,
        tray,
    }
}

/// The menus and the floating panels over the conversation's last rows
/// (`area`: its left, its first row, the row it ends before, its width). A
/// click on one is not one on the line it covers, so the lines they cover
/// leave `hits`, and where a click lands on a menu goes into `spots`.
fn over(
    canvas: &mut Canvas,
    chat: &mut Chat,
    ui: &Ui,
    area: (u16, u16, u16, u16),
    hits: &mut Vec<Hit>,
    spots: &mut Vec<Area>,
) -> Option<u16> {
    let mut covered = None;
    let menu = match (&ui.pick, &ui.slash, &ui.menu) {
        (Some(pick), ..) => pick::draw(canvas, pick, chat, ui, area),
        (None, Some(slash), _) => slash::draw(canvas, slash, ui, area),
        (None, None, Some(menu)) => self::menu(canvas, menu, ui, area),
        (None, None, None) => None,
    };
    let open = menu.is_some();
    if let Some((first, picks)) = menu {
        // A click on it is not one on the line it covers.
        hits.retain(|hit| hit.y < first);
        spots.extend(picks);
        covered = Some(first);
    }
    // The agent's skills panel, over the conversation's last rows, in place
    // of the plan's own. A menu opened over the message box is the nearer of
    // the two: every panel stands down while one is open, or it would paint
    // over the menu while the menu's rows still take the clicks.
    if !open {
        if ui.skills {
            if let Some((first, landed)) = crate::skills::draw(canvas, chat, ui, area) {
                hits.retain(|hit| hit.y < first);
                spots.extend(landed);
                covered = Some(covered.map_or(first, |covered: u16| covered.min(first)));
            }
        } else if ui.todo {
            // The read-only plan panel, over the conversation's last rows: the plan
            // the session holds, read when a signal said it may have changed and
            // never here, on the frame path.
            chat.plan.refresh(chat.saved.as_ref());
            if let Some(first) = crate::todo::draw(canvas, chat.plan.state(), area) {
                hits.retain(|hit| hit.y < first);
                covered = Some(covered.map_or(first, |covered: u16| covered.min(first)));
            }
        } else if let Some(index) = chat.side_turn() {
            // The side question (`/btw`) as a transient follow-up over the last rows.
            if let Some(first) = side(canvas, &chat.turns[index], area) {
                hits.retain(|hit| hit.y < first);
                covered = Some(covered.map_or(first, |covered: u16| covered.min(first)));
            }
        }
    }
    covered
}

/// The message box as it was drawn.
struct Boxed {
    /// Where the mark that stops the agent is, while it works.
    stop: Option<(u16, u16)>,
    /// The field the message is written in: its first cell, how wide it runs,
    /// how many rows.
    field: Option<(u16, u16, u16, u16)>,
    /// Where a click lands on what the box leads to.
    links: Vec<Area>,
}

/// The message box in `area` (its left, its first row, its width, its rows):
/// what `plan` laid out, drawn.
fn boxed(
    canvas: &mut Canvas,
    chat: &Chat,
    ui: &Ui,
    plan: &Plan,
    area: (u16, u16, u16, u16),
) -> Boxed {
    let (x, y, w, _) = area;
    let (stop, links) = composer(canvas, chat, &plan.laid, area, ui, plan.tops, &plan.tray);
    let field = (!ui.draft.is_empty()).then(|| {
        let wide = w.saturating_sub(4);
        let first = y + 1 + cells(plan.tray.rows.len()) + plan.tops;
        (x + 2, first, wide, cells(plan.laid.rows.len()))
    });
    Boxed { stop, field, links }
}

/// The kernel's panel on the right, in `area`, or the rail it leaves once
/// closed: where a click lands on its rows and its marks, and, when it is
/// open, its column and how far it scrolls.
fn glass(
    canvas: &mut Canvas,
    chat: &Chat,
    ui: &Ui,
    area: (u16, u16, u16, u16),
    now: f64,
    hits: &mut Vec<Hit>,
    spots: &mut Vec<Area>,
) -> (Option<(u16, usize)>, Vec<Head>) {
    if area.2 == RAIL {
        spots.extend(rail(canvas, &chat.kernel, ui, area, now));
        return (None, Vec::new());
    }
    let (rows, marks, most, heads) = panel(canvas, &chat.kernel, ui, area, now);
    hits.extend(rows);
    spots.extend(marks);
    (Some((area.0, most)), heads)
}

/// What stands over the message in its box, a row each: the message being
/// changed, the images, what is said of them (the agent's death among it);
/// and a row before the message where there is room (`roomy`). Answers how
/// many rows they take.
fn tops(ui: &Ui, roomy: bool, noted: Option<&(String, bool)>) -> u16 {
    let tops = [ui.editing.is_some(), !ui.images.is_empty(), noted.is_some()];
    match cells(tops.into_iter().filter(|top| *top).count()) {
        0 => 0,
        count => count + u16::from(roomy),
    }
}

/// What the message box says: what was just said of it (refused, and why),
/// while that stands; else that the agent is gone; else that the model in use
/// reads no image while the message carries some and no image model stands in
/// for it.
fn noted(chat: &Chat, ui: &Ui) -> Option<(String, bool)> {
    if let Some((at, said)) = &ui.said {
        if ui.wall - at < SAID {
            return Some((said.clone(), true));
        }
    }
    if chat.gone {
        return Some((GONE.to_string(), true));
    }
    if ui.images.is_empty() || chat.settings.value("imageModel").is_string() {
        return None;
    }
    let model = (chat.models.iter()).find(|model| Some(&model.value) == chat.chosen.as_ref())?;
    let blind = !model.input.is_empty() && !model.input.iter().any(|input| input == "image");
    blind.then(|| {
        let said = format!(
            "{} doesn't read images: set an image model in the settings.",
            model.name
        );
        (said, false)
    })
}

/// The conversation in the rows `area` gives (its first row, how many
/// rows, how wide its text runs), from where the user scrolled it to, or
/// its end. Answers how many rows it can scroll, its first row in view, how
/// many rows it has, the lines a click folds, and each turn's first row.
fn conversation(
    canvas: &mut Canvas,
    chat: &Chat,
    ui: &Ui,
    area: (u16, u16, u16),
    now: f64,
    kept: &mut Kept,
    heads: &mut Vec<Head>,
) -> (usize, usize, usize, Vec<Hit>, Vec<(usize, usize)>) {
    let (top, rows, text) = area;
    let rows = usize::from(rows);
    let parts = transcript(chat, ui, usize::from(text), now, kept);
    // An empty part at the end adds nothing to how long the page is.
    let length = parts
        .iter()
        .filter(|part| part.rows > 0)
        .map(|part| part.from + part.rows)
        .max()
        .unwrap_or(0);
    let most = length.saturating_sub(rows);
    let first = ui.top.map_or(most, |top| top.min(most));
    let turns = (parts.iter())
        .filter_map(|part| Some((part.turn?, part.from)))
        .collect();
    let mut hits = Vec::new();
    for part in &parts {
        // Only what is in view is laid out again, if it was let go of.
        let seen = part.from < first + rows && part.from + part.rows > first;
        let lines: &[Line] = match (&part.lines, part.turn) {
            (Some(lines), _) => lines,
            (None, Some(index)) if seen => {
                // The key was taken once, in `transcript`; only a part that is
                // no turn has none, and it is never reached here.
                let from = part
                    .key
                    .unwrap_or_else(|| key(&chat.turns[index], index, ui, usize::from(text)));
                kept.lines(index, from, || {
                    turn_lines(&chat.turns[index], index, ui, usize::from(text), now)
                })
            }
            (None, Some(index)) => {
                kept.rest(index);
                continue;
            }
            (None, None) => continue,
        };
        // Off the page, a part's rows paint nothing and lift nothing: they
        // were laid out above only for the count they add to the length.
        if !seen {
            continue;
        }
        for (at, line) in lines.iter().enumerate() {
            let Some(row) = (part.from + at)
                .checked_sub(first)
                .filter(|row| *row < rows)
            else {
                continue;
            };
            let y = top + cells(row);
            // The pointer resting on a fold lifts its row as it is painted, so
            // the rows a turn drew are the same whether it is on them or not.
            let lifted = lifted_row(line, ui.hover);
            canvas.line(MARGIN, y, text, lifted.as_ref().unwrap_or(line));
            if let Some(fold) = line.fold {
                // What this row would be lifted from, for a frame that only
                // moves the pointer: the row, its width, and itself unlifted.
                heads.push((MARGIN, y, text, line.clone()));
                // A message is clicked on its card; a line that folds, anywhere on its row.
                let (from, to) = match (fold, &line.fill) {
                    (Fold::Prompt(_), Some(fill)) => (fill.from, fill.to.min(text)),
                    _ => (0, text),
                };
                hits.push(Hit {
                    y,
                    from: MARGIN + from,
                    to: MARGIN + to,
                    fold,
                });
            }
        }
    }
    (most, first, length, hits, turns)
}

/// The `start..end` spans `mentions` gives for a text, when `files` knows
/// the paths it names; empty when there is no text to look through.
fn found(text: &str, files: Option<&Paths>) -> Vec<(usize, usize)> {
    match files {
        Some(files) if text.contains('@') => mentions(text, |path| files.knows(path))
            .into_iter()
            .map(|mention| (mention.start, mention.end))
            .collect(),
        _ => Vec::new(),
    }
}

/// `glyphs`, drawn from a text, with each mention of a file or a folder the
/// session's has lying on the accent, as a pill. `found` is the start..end
/// spans `mentions` gave for that text, found once for every row drawn from
/// it rather than once a row.
fn marked(glyphs: &mut [Glyph], found: &[(usize, usize)]) {
    // `found` is in the text's order: one cursor walks both.
    let mut at = 0;
    for glyph in glyphs {
        let src = glyph.src as usize;
        while at < found.len() && found[at].1 <= src {
            at += 1;
        }
        if at < found.len() && found[at].0 <= src {
            glyph.ink = glyph.ink.on(ACCENT, 0.16);
        }
    }
}

/// The `@` menu, over the last rows of the column `area` gives (its left,
/// its first row, the row it ends before, its width): a file per row, its
/// name then where it is, the one Enter picks on a lighter surface; while
/// there is none to show, why. Answers the first row it covers, and where
/// a click picks each file; `None` when the screen has no room for it.
fn menu(
    canvas: &mut Canvas,
    menu: &Menu,
    ui: &Ui,
    area: (u16, u16, u16, u16),
) -> Option<(u16, Vec<Area>)> {
    let shown = menu.found.len().clamp(1, MENU_ROWS).min(pick::room(area));
    if shown == 0 {
        return None;
    }
    let row = |path: &str, lit: bool| {
        let name = name_of(path);
        let ink = if lit { Ink::text() } else { Ink::of(INK, 0.78) };
        let place = if lit { Ink::muted() } else { Ink::faint() };
        joined([
            glyphs(name, ink, 0),
            glyphs("  ", place, 0),
            glyphs(&path[..path.len() - name.len()], place, 0),
        ])
    };
    let widest = (menu.found.iter())
        .map(|path| {
            let name = name_of(path);
            UnicodeWidthStr::width(name)
                + 2
                + UnicodeWidthStr::width(&path[..path.len() - name.len()])
        })
        .max()
        .unwrap_or(0);
    let most = usize::from(area.3).min(MENU_MAX);
    let wide = (widest + 4).clamp(MENU_MIN.min(most), most);
    let inner = wide.saturating_sub(4);
    if menu.found.is_empty() {
        let why = match &ui.files {
            None => "Listing the folder's files…",
            Some(files) if files.is_empty() => "This folder has no file to mention.",
            Some(_) => "No file by that name.",
        };
        // As wide as what it says, where the screen has the room.
        let why = glyphs(why, Ink::muted(), 0);
        let wide = wide.max((width(&why) + 4).min(most));
        let why = Entry::of(fit(why, wide.saturating_sub(4)));
        return pick::frame(canvas, area, wide, &[why], 0.08);
    }
    let from = menu.top.min(menu.found.len() - shown);
    let entries = (menu.found.iter().enumerate().skip(from).take(shown))
        .map(|(at, path)| {
            let chosen = at == menu.at;
            let over = ui.over == Some(Spot::Pick(at));
            Entry {
                glyphs: fit(row(path, chosen || over), inner),
                lit: chosen,
                spots: vec![(0, wide, Spot::Pick(at))],
            }
        })
        .collect::<Vec<Entry>>();
    pick::frame(canvas, area, wide, &entries, 0.08)
}

/// What the wordmark's row leads to, on its right: a new conversation, and
/// the saved ones.
const NEW: &str = "New chat";
const HISTORY: &str = "History";

/// The wordmark, its U in the cyan; on the right the note, or with
/// `links`, in a session that can leave its conversation for another,
/// what leads to a new one and to the saved ones: answers where a click
/// lands on them.
fn header(canvas: &mut Canvas, ui: &Ui, links: bool) -> Vec<Area> {
    let brand = [("U", Ink::accent().bold()), ("nharnessed", Ink::text().bold())];
    let mut mark: Vec<Glyph> = Vec::new();
    for (word, ink) in brand {
        mark.extend(glyphs(word, ink, 0));
    }
    canvas.put(MARGIN, 0, canvas.width, &mark, 1.0);
    let mut end = canvas.width.saturating_sub(MARGIN);
    if !links {
        return Vec::new();
    }
    let mut areas = Vec::new();
    let links = [(HISTORY, Spot::History), (NEW, Spot::New)];
    for (word, spot) in links {
        let over = ui.over.as_ref() == Some(&spot);
        let word = glyphs(word, if over { Ink::text() } else { Ink::faint() }, 0);
        let x = end.saturating_sub(cells(width(&word)));
        canvas.put(x, 0, end, &word, 1.0);
        areas.push(Area {
            y: 0,
            from: x.saturating_sub(1),
            to: end + 1,
            spot,
        });
        end = x.saturating_sub(3);
    }
    areas
}

fn short(n: u64) -> String {
    let (value, unit) = match n {
        0..1_000 => return n.to_string(),
        // `999,999` would round to `1000k`: the next unit reads better.
        1_000..999_500 => (n as f64 / 1e3, "k"),
        _ => (n as f64 / 1e6, "M"),
    };
    if value < 10.0 && (value * 10.0).round() % 10.0 != 0.0 {
        format!("{value:.1}{unit}")
    } else {
        format!("{value:.0}{unit}")
    }
}

/// `6s`, `1m 12s`; whole seconds, as the count while it runs showed them.
fn took(seconds: f64) -> String {
    let seconds = (seconds.floor() as u64).max(1);
    match (seconds / 60, seconds % 60) {
        (0, rest) => format!("{rest}s"),
        (minutes, 0) => format!("{minutes}m"),
        (minutes, rest) => format!("{minutes}m {rest}s"),
    }
}

/// Glyph lists end to end.
fn joined(parts: impl IntoIterator<Item = Vec<Glyph>>) -> Vec<Glyph> {
    parts.into_iter().flatten().collect()
}

/// The first rows of `lines` that a fold open by `open` (0 to 1) leaves in view.
fn folded(mut lines: Vec<Line>, open: f64) -> Vec<Line> {
    let keep = (lines.len() as f64 * open.clamp(0.0, 1.0)).round() as usize;
    lines.truncate(keep);
    lines
}

/// What a fold opens a summary on, `width` cells wide: a row of the page,
/// the summary on a surface of its own, set in by two cells, and a row of
/// that surface under it — the first `open` (0 to 1) of them in view. The
/// fold is the caller's: the opening it is given here is the row's own.
fn summary_fold(summary: &str, width: usize, open: f64) -> Vec<Line> {
    let face = RAISED;
    let pad = Line::surface(face, 0, width);
    let mut under = vec![Line::blank(), pad.clone()];
    let shown = acp::prose(summary);
    let rows = markdown::render(&shown, width.saturating_sub(4), Ink::muted());
    under.extend(rows.into_iter().map(|row| {
        let row = row.shifted(2);
        if row.fill.is_some() {
            row
        } else {
            row.on(face, 0, width)
        }
    }));
    under.push(pad);
    folded(under, open)
}

/// What starts a line that folds: a mark in its two cells, then a space.
fn lead(mark: Vec<Glyph>) -> Vec<Glyph> {
    let pad = (LEAD - 1).saturating_sub(width(&mark)) + 1;
    joined([mark, glyphs(&" ".repeat(pad), Ink::faint(), 0)])
}

/// The mark, on a cell's line and on the line of cells in a row, that says
/// which way its fold is: closed, or open.
fn chevron(open: bool) -> Vec<Glyph> {
    glyphs(if open { "▾" } else { "▸" }, Ink::faint(), 0)
}

/// The spinner beside what is under way.
fn spinning(now: f64) -> Vec<Glyph> {
    glyphs(&spinner(now).to_string(), Ink::accent(), 0)
}

/// The mark of a cell. A terminal has no pictures: Python's is its two
/// letters in its blue; a command's, a prompt.
fn mark(cell: bool, shell: bool, failed: bool) -> Vec<Glyph> {
    let danger = Ink::danger().alpha(0.85);
    match (cell, shell, failed) {
        (false, ..) => glyphs("··", Ink::faint(), 0),
        (true, true, true) => glyphs(">_", danger, 0),
        (true, true, false) => glyphs(">_", Ink::muted(), 0),
        (true, false, true) => glyphs("py", danger, 0),
        (true, false, false) => glyphs("py", Ink::of(PYTHON_BLUE, 1.0), 0),
    }
}

/// The line under the pointer comes up: what is dim on it nears the ink.
/// `line` as the pointer leaves it, when that is another row at all: `None`
/// while nothing about it changes, which is every row without a lift.
fn lifted_row(line: &Line, hover: Option<Fold>) -> Option<Line> {
    let lifts = line.lift.is_some() && line.fold.is_some() && line.fold == hover;
    lifts.then(|| line.under(hover))
}

/// The side question (`/btw`) as a transient follow-up, over the last rows of
/// the column `area` gives (its left, its first row, the row it ends before,
/// its width): the question, then the agent's answer as it streams. Answers
/// the first row it covers. It is never part of the transcript.
fn side(canvas: &mut Canvas, turn: &Turn, area: (u16, u16, u16, u16)) -> Option<u16> {
    let (_, top, bottom, column) = area;
    let wide = usize::from(column);
    let inner = wide.saturating_sub(4);
    let room = usize::from(bottom.saturating_sub(top)).saturating_sub(3);
    if inner == 0 || room == 0 {
        return None;
    }
    let mut rows: Vec<Vec<Glyph>> = Vec::new();
    rows.push(fit(
        glyphs("side question  (esc to return)", Ink::muted(), 0),
        inner,
    ));
    if let Some(question) = turn.prompt.as_deref().filter(|q| !q.is_empty()) {
        rows.extend(wrap(glyphs(question, Ink::text(), 0), inner));
    }
    let mut answer = String::new();
    for (at, item) in turn.items.iter().enumerate() {
        if let Kind::Text(stream) = &item.kind {
            // The item still arriving holds back a tag half written, as the
            // main answer does; what is over is shown as it stands.
            let streaming = turn.running() && at + 1 == turn.items.len();
            answer.push_str(&acp::screen(&stream.text, streaming));
        }
    }
    let answer = answer.trim();
    if !answer.is_empty() {
        rows.push(Vec::new());
        rows.extend(wrap(glyphs(answer, Ink::text(), 0), inner));
    } else if turn.running() {
        rows.push(fit(glyphs("thinking…", Ink::faint(), 0), inner));
    }
    // The newest rows show: what is still arriving is the tail of a long
    // answer, and its head is what has already been read. The heading stays
    // above them, so what this is and how to leave it stay in view too.
    let rows: Vec<Entry> = if rows.len() > room {
        let keep = room - 1;
        let start = rows.len().saturating_sub(keep).max(1);
        let mut shown: Vec<Entry> = Vec::with_capacity(room);
        shown.push(Entry::of(rows[0].clone()));
        shown.extend(rows.into_iter().skip(start).map(Entry::of));
        shown
    } else {
        rows.into_iter().map(Entry::of).collect()
    };
    float::panel(canvas, area, wide, &rows)
}

/// A stretch of the conversation's rows: a turn.
struct Part {
    /// Its first row in the conversation, and how many it takes.
    from: usize,
    rows: usize,
    /// The turn it is, when it is one.
    turn: Option<usize>,
    /// Its rows; a turn that no longer moves has them kept instead.
    lines: Option<Vec<Line>>,
    /// What a still turn's kept rows were drawn from, taken once here and used
    /// again below: the key is not worked out twice for one frame.
    key: Option<Key>,
}

/// The rows of the page between two turns: one more than between the
/// user's message and what answers it, so a message stays with its answer.
const BETWEEN: usize = 2;

/// How long a just-landed item keeps its turn from being kept: the kept
/// turn's own calm period beside `kept.rs`, over which every fade and fold
/// in its rows has settled. A turn is kept only once nothing in it is
/// still arriving, at any age the turn itself may be.
const LANDING: f64 = 2.0;

/// The conversation, `width` cells wide: its turns one under the other, two
/// rows of the page between them. The messages that wait are on the
/// message box ([`queue`]).
fn transcript(chat: &Chat, ui: &Ui, width: usize, now: f64, kept: &mut Kept) -> Vec<Part> {
    kept.turns.retain(|index, _| *index < chat.turns.len());
    let drawn = (
        ui.listed,
        ui.editable,
        ui.editing.as_ref().and_then(Editing::turn),
    );
    if kept.with != drawn {
        kept.turns.clear();
        kept.with = drawn;
    }
    let mut parts: Vec<Part> = Vec::new();
    let mut place =
        |rows: usize, turn: Option<usize>, lines: Option<Vec<Line>>, key: Option<Key>| {
            // Where a part starts: after the last part that took rows, with
            // the gap between turns. A part with none still takes that start
            // — the start the next part will take — so it adds no gap of its
            // own, leading, between or trailing.
            let from = parts
                .iter()
                .rev()
                .find(|part| part.rows > 0)
                .map_or(0, |part| part.from + part.rows + BETWEEN);
            parts.push(Part {
                from,
                rows,
                turn,
                lines,
                key,
            });
        };
    // Whether any fold is on its way, looked at once for the whole frame: a turn
    // that is still then costs no search of the fold set.
    let folds_moving = ui.folds.moving(ui.wall);
    for (index, turn) in chat.turns.iter().enumerate() {
        // A side question (`/btw`) is shown as a transient follow-up, not in
        // the transcript.
        if turn.side {
            continue;
        }
        // `still` watches the turn's own times; a late item pushed into a
        // turn that ended long ago lands at today's time, and its rows
        // laid out at that instant would be kept mid-fade, frozen there.
        // While anything in the turn landed within the landing window it
        // is laid out fresh, as a running turn is.
        if !still(turn, index, ui, now, folds_moving)
            || turn.items.iter().rev().any(|item| now - item.at <= LANDING)
        {
            kept.turns.remove(&index);
            let lines = turn_lines(turn, index, ui, width, now);
            place(lines.len(), Some(index), Some(lines), None);
            continue;
        }
        let from = key(turn, index, ui, width);
        let rows = match kept.turns.get(&index) {
            Some(turn) if turn.from == from => turn.rows,
            _ => {
                let lines = turn_lines(turn, index, ui, width, now);
                let rows = lines.len();
                let lines = Some(lines);
                kept.turns.insert(index, KeptTurn { from, rows, lines });
                rows
            }
        };
        place(rows, Some(index), None, Some(from));
    }
    parts
}

/// A turn's items, each run of cells in a row gathered.
enum Piece {
    Item(usize),
    Run(usize, usize),
}

fn pieces(items: &[Item]) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    for (at, item) in items.iter().enumerate() {
        let tool = matches!(item.kind, Kind::Tool { .. });
        match out.last_mut() {
            Some(Piece::Run(_, end)) if tool => *end = at + 1,
            _ if tool => out.push(Piece::Run(at, at + 1)),
            _ => out.push(Piece::Item(at)),
        }
    }
    out
}

/// Where a done turn's answer begins: the text (and notices) it ended on.
/// What came before it folds, if a cell ran there; else nothing does.
fn answer_at(turn: &Turn) -> Option<usize> {
    if turn.state != TurnState::Done {
        return None;
    }
    let mut at = turn.items.len();
    while at > 0 && matches!(turn.items[at - 1].kind, Kind::Text(_) | Kind::Notice { .. }) {
        at -= 1;
    }
    turn.items[..at]
        .iter()
        .any(|item| matches!(item.kind, Kind::Tool { .. }))
        .then_some(at)
}

/// What a turn starts with: the user's message on its card, which a
/// click brings back to the message box when the conversation can go back
/// to before it; or what woke the agent.
fn opening(turn: &Turn, index: usize, ui: &Ui, width: usize, now: f64) -> Vec<Line> {
    if let Some(prompt) = &turn.prompt {
        let editing = ui.editing.as_ref().and_then(Editing::turn);
        let fold = Fold::Prompt(index);
        let opens = ui.editable && turn.rewind.is_some() && editing != Some(index);
        let card = Card {
            alpha: progress(now, turn.at, FADE_IN),
            fold: opens.then_some(fold),
            lift: opens,
            changed: editing == Some(index),
        };
        return bubble(prompt, &turn.images, width, ui.files.as_deref(), card);
    }
    let Some(wake) = &turn.wake else {
        return Vec::new();
    };
    let text = format!("The agent went on by itself: {wake}.");
    wrap(glyphs(&text, Ink::muted(), 0), width)
        .into_iter()
        .map(Line::of)
        .collect()
}

/// A turn, the conversation's `index`th.
fn turn_lines(turn: &Turn, index: usize, ui: &Ui, width: usize, now: f64) -> Vec<Line> {
    let mut out = Vec::new();
    // Where the conversation stops being what sending the changed message keeps.
    let editing = ui.editing.as_ref().and_then(Editing::turn);
    out.extend(opening(turn, index, ui, width, now));
    let kept = if turn.prompt.is_some() {
        out.len()
    } else {
        usize::MAX
    };
    let running = turn.running();
    let answer = answer_at(turn);
    let split = answer.unwrap_or(turn.items.len());
    let mut work = Vec::new();
    let mut rest = Vec::new();
    for piece in pieces(&turn.items) {
        // A text is a page kept elsewhere, and it is drawn from there: its
        // rows are copied into this turn once, not twice.
        let (first, block) = match piece {
            Piece::Item(at) => (at, item_lines(turn, index, at, ui, width, now)),
            Piece::Run(start, end) => (
                start,
                Rc::new(run_lines(turn, index, start..end, ui, width, now)),
            ),
        };
        if block.is_empty() {
            continue;
        }
        let target = if first < split { &mut work } else { &mut rest };
        if !target.is_empty() {
            target.push(Line::blank());
        }
        target.extend_from_slice(&block);
    }
    let mut section = |lines: Vec<Line>| {
        if !lines.is_empty() {
            if !out.is_empty() {
                out.push(Line::blank());
            }
            out.extend(lines);
        }
    };
    match (answer, turn.ended) {
        // What it did before its answer folds in one move into a line.
        (Some(_), Some(_)) => section(worked(turn, index, split, ui, width, now, work)),
        _ => section(work),
    }
    section(rest);
    if running && !busy(turn, now) {
        let dot = glyphs("●", Ink::accent().alpha(0.35 + 0.65 * breathe(now)), 0);
        section(vec![Line::of(joined([
            lead(dot),
            glyphs("Working", Ink::muted(), 0),
        ]))]);
    }
    match &turn.state {
        TurnState::Cancelled => section(vec![Line::of(glyphs("Stopped", Ink::faint(), 0))]),
        TurnState::Failed(error) => section(
            wrap(glyphs(&acp::prose(error), Ink::danger(), 0), width)
                .into_iter()
                .map(Line::of)
                .collect(),
        ),
        TurnState::Running | TurnState::Done => {}
    }
    // Sending the message being changed takes away its answer, and what came after.
    let leaves = match editing {
        Some(editing) if index > editing => 0,
        Some(editing) if index == editing => kept.min(out.len()),
        _ => out.len(),
    };
    let from = leaves.min(out.len());
    for line in &mut out[from..] {
        line.alpha *= LEAVES;
    }
    out
}

/// What the turn did before its answer, folded in one move into a line: how
/// long it worked, how many cells it ran, and the rows of it as the fold has
/// them.
fn worked(
    turn: &Turn,
    index: usize,
    split: usize,
    ui: &Ui,
    width: usize,
    now: f64,
    work: Vec<Line>,
) -> Vec<Line> {
    let Some(ended) = turn.ended else {
        return work;
    };
    let fold = Fold::Work(index);
    let tools = turn.items[..split]
        .iter()
        .filter(|item| matches!(item.kind, Kind::Tool { .. }))
        .count();
    let mut head = joined([
        lead(glyphs("≡", Ink::faint(), 0)),
        glyphs("Worked", Ink::muted(), 0),
        // A conversation that came back shows it without its time.
        glyphs(
            &if turn.replayed {
                String::new()
            } else {
                format!(" for {}", took(ended - turn.began))
            },
            Ink::faint(),
            0,
        ),
        glyphs(
            &format!(" · {tools} cell{} ", if tools == 1 { "" } else { "s" }),
            Ink::faint(),
            0,
        ),
    ]);
    let words = head.len();
    let rule = width.saturating_sub(self::width(&head));
    head.extend(glyphs(&"─".repeat(rule), Ink::of(INK, 0.1), 0));
    let closing = 1.0 - progress(now, ended, FOLD);
    let mut out = vec![Line::of(head)
        .faded(progress(now, ended, FADE_IN))
        .heads(fold)
        .lifts(Lift::Words(words))];
    // A fold closed on nothing keeps its row alone: no blank row under it.
    let rows = folded(work, ui.folds.amount(fold, ui.wall, closing));
    if !rows.is_empty() {
        out.push(Line::blank());
        out.extend(rows);
    }
    out
}

/// Reasoning, a running cell and the answer as it streams show their own
/// life; otherwise (a pause: the model writing a cell, say) the turn says it works.
fn busy(turn: &Turn, now: f64) -> bool {
    match turn.items.last().map(|item| &item.kind) {
        Some(Kind::Text(stream)) => stream.wave.last().is_some_and(|last| now - last < QUIET),
        Some(Kind::Thought { ended, .. } | Kind::Compaction { ended, .. }) => ended.is_none(),
        Some(Kind::Tool { status, .. }) => *status == ToolStatus::Running,
        _ => false,
    }
}

/// The user's message: a card on the left, where the answer starts too (a
/// terminal's column stops short of the screen's right edge, so a card on
/// the right would float in the middle, or stick to the panel). It is as
/// wide as its text, a row of its surface over and under it, its words set
/// in as the message box sets them, its mentions of `files` marked; then
/// its images, each by its name, a row of the card after the words.
fn bubble(
    prompt: &str,
    images: &[Attached],
    width: usize,
    files: Option<&Paths>,
    card: Card,
) -> Vec<Line> {
    let most = (width * 88 / 100).max(12).min(width);
    let inner = most.saturating_sub(4);
    let mut text = glyphs(prompt, Ink::text(), 0);
    let found = found(prompt, files);
    marked(&mut text, &found);
    let mut rows = if prompt.is_empty() {
        Vec::new()
    } else {
        wrap(text, inner)
    };
    if !images.is_empty() {
        if !rows.is_empty() {
            rows.push(Vec::new());
        }
        let mut names = Vec::new();
        for attached in images {
            if !names.is_empty() {
                names.extend(glyphs("   ", Ink::faint(), 0));
            }
            names.extend(image(attached, Ink::muted(), inner.saturating_sub(2)));
        }
        rows.extend(wrap(names, inner));
    }
    let widest = rows.iter().map(|row| self::width(row)).max().unwrap_or(0);
    let to = widest + 4;
    let surface = if card.changed {
        RAISED_2.mix(ACCENT, 0.14)
    } else {
        RAISED_2
    };
    let mut out = vec![Line::surface(surface, 0, to)];
    for row in rows {
        out.push(Line::at(2, row).on(surface, 0, to));
    }
    out.push(Line::surface(surface, 0, to));
    (out.into_iter())
        .map(|line| {
            let line = line.faded(card.alpha);
            match card.fold {
                Some(fold) if card.lift && !card.changed => line
                    .heads(fold)
                    .lifts(Lift::Surface(RAISED_2.mix(INK, 0.06))),
                Some(fold) => line.heads(fold),
                None => line,
            }
        })
        .collect()
}

/// How a message's card shows: how far in it is; the fold a click on it
/// stands for, when the message can be changed; whether that fold takes the
/// pointer's lift; whether it is the one being changed.
#[derive(Clone, Copy)]
struct Card {
    alpha: f64,
    fold: Option<Fold>,
    lift: bool,
    changed: bool,
}

fn item_lines(
    turn: &Turn,
    index: usize,
    at: usize,
    ui: &Ui,
    width: usize,
    now: f64,
) -> Rc<Vec<Line>> {
    let item = &turn.items[at];
    let running = turn.running();
    match &item.kind {
        Kind::Thought {
            stream,
            started,
            ended,
        } => {
            let ended = if running {
                *ended
            } else {
                ended.or(turn.ended)
            };
            Rc::new(thought(
                stream,
                // How long a replayed reasoning took was not kept.
                (!turn.replayed).then_some(*started),
                ended,
                Fold::Item(index, at),
                ui,
                width,
                now,
            ))
        }
        Kind::Text(stream) => {
            let streaming = running && at + 1 == turn.items.len();
            let healed = streaming.then(|| markdown::healed(&stream.text));
            let source = healed.as_deref().unwrap_or(stream.text.as_str());
            // A tag at the head of the message is harness metadata, not
            // prose: it is dropped. A tag still streaming is held back
            // whole rather than shown half written. One scan does all
            // three, where each used to scan the whole body again.
            let body = acp::screen(source, streaming);
            Rc::new(markdown::render(&body, width, Ink::text()))
        }
        // A cell is drawn by `run_lines`, which `pieces` gathers every one of
        // into a run: none reaches here. Spelled out rather than wildcarded, so
        // a kind added later still has to be drawn.
        Kind::Tool { .. } => unreachable!("a cell is drawn by run_lines"),
        Kind::Notice { tone, text } => {
            let ink = match tone {
                Tone::Info => Ink::muted(),
                Tone::Warning => Ink::text(),
                Tone::Error => Ink::danger(),
            };
            Rc::new(
                wrap(glyphs(&acp::prose(text), ink, 0), width)
                    .into_iter()
                    .map(|row| Line::of(row).faded(progress(now, item.at, FADE_IN)))
                    .collect::<Vec<Line>>(),
            )
        }
        Kind::Compaction { .. } => Rc::new(compaction(item, Fold::Item(index, at), ui, width, now)),
        Kind::ContextFold { .. } => Rc::new(context_fold(item, Fold::Item(index, at), ui, width)),
        Kind::Kernel { restored: true } => {
            let words = glyphs("Python kernel restored", Ink::text(), 0);
            Rc::new(wrap(words, width).into_iter().map(Line::of).collect())
        }
        Kind::Kernel { restored: false } => {
            let words = glyphs("The Python kernel could not be restored", Ink::text(), 0);
            Rc::new(
                wrap(words, width)
                    .into_iter()
                    .map(|row| Line::of(row).faded(progress(now, item.at, FADE_IN)))
                    .collect::<Vec<Line>>(),
            )
        }
    }
}

/// How long a compaction's rules take to grow out of it.
const SEAMS: f64 = 0.7;

/// Where the conversation was compacted, across
/// the conversation. While it runs, its words shine beside the spinner;
/// once over, "Compacted" and how many tokens it summarized, between two
/// rules. Landing, its letters come in blue and settle, the rules grow out
/// of it. A click opens the summary under it, on a surface of its own.
fn compaction(item: &Item, fold: Fold, ui: &Ui, width: usize, now: f64) -> Vec<Line> {
    let Kind::Compaction {
        auto,
        ended,
        tokens,
        summary,
    } = &item.kind
    else {
        return Vec::new();
    };
    let centred = |words: Vec<Glyph>, rule: f64| {
        let words = fit(words, width);
        let room = width.saturating_sub(self::width(&words) + 4);
        let (left, right) = (room / 2, room - room / 2);
        // Each rule grows from the words out.
        let grown = |cells: usize| (cells as f64 * rule).round() as usize;
        let seam = |cells: usize| glyphs(&"─".repeat(grown(cells)), Ink::of(INK, 0.1), 0);
        let space = |cells: usize| glyphs(&" ".repeat(cells), Ink::faint(), 0);
        joined([
            space(left - grown(left)),
            seam(left),
            space(2),
            words,
            space(2),
            seam(right),
        ])
    };
    let Some(ended) = ended else {
        let words = joined([spinning(now), glyphs(" ", Ink::faint(), 0)]);
        let words = joined([
            words,
            glyphs("Compacting the conversation", Ink::muted(), 0),
        ]);
        let line = Line::of(centred(words, 0.0)).faded(progress(now, item.at, FADE_IN));
        return vec![line];
    };
    let label = if *auto {
        "Compacted automatically"
    } else {
        "Compacted"
    };
    let mut words = glyphs(label, Ink::text(), 0);
    words.extend(glyphs(
        &format!(" · {} tokens summarized", short(*tokens)),
        Ink::faint(),
        0,
    ));
    let line = Line::of(centred(words, progress(now, *ended, SEAMS)));
    let Some(summary) = summary else {
        return vec![line];
    };
    let words = line.glyphs.len();
    let mut out = vec![line.heads(fold).lifts(Lift::Words(words))];
    let open = ui.folds.amount(fold, ui.wall, 0.0);
    if open > 0.0 {
        out.extend(summary_fold(summary, width, open));
    }
    out
}

/// One compression block of the dynamic journal. A folded block reads as its
/// id, the refs it hides and what that saved; an unfolded one says so, naming
/// the coverage that came back. A click opens the summary under it, on its own
/// surface. It is laid out like the compaction record (a head, then a folded
/// surface) but it is its own block: the base summarizer cut the conversation,
/// a block only masks the rows it names, and they are still in the session.
fn context_fold(item: &Item, fold: Fold, ui: &Ui, width: usize) -> Vec<Line> {
    let Kind::ContextFold {
        block_id,
        refs,
        tokens_before,
        tokens_after,
        summary,
        expanded,
    } = &item.kind
    else {
        return Vec::new();
    };
    let open = ui.folds.amount(fold, ui.wall, 0.0);
    let clickable = summary.is_some();
    let saved = tokens_before.saturating_sub(*tokens_after);
    let mut words = joined([
        chevron(open > 0.5),
        glyphs(
            &format!(" {block_id}"),
            if *expanded {
                Ink::muted()
            } else {
                Ink::accent()
            },
            0,
        ),
    ]);
    // What the block does, in the vocabulary of its wire: `folds` while it
    // masks, `unfolded` once `decompress` brought the coverage back. The refs
    // come from the block's own header, so the screen names what the model
    // sees.
    let detail = if *expanded {
        if refs.is_empty() {
            "unfolded".to_string()
        } else {
            format!("unfolded · {refs} back in the conversation")
        }
    } else {
        let coverage = if refs.is_empty() {
            "folds its coverage".to_string()
        } else {
            format!("folds {refs}")
        };
        if saved == 0 {
            coverage
        } else {
            format!("{coverage} · {} tokens saved", short(saved))
        }
    };
    words.extend(glyphs(&format!(" {detail}"), Ink::faint(), 0));
    let mut first = Line::of(fit(words, width));
    if clickable {
        let words = first.glyphs.len();
        first = first.heads(fold).lifts(Lift::Words(words));
    }
    let mut out = vec![first];
    let Some(summary) = summary else {
        return out;
    };
    if open <= 0.0 {
        return out;
    }
    out.extend(summary_fold(summary, width, open));
    out
}

/// The model's reasoning. While it thinks, its words stream in a window
/// that grows to a few rows, then keeps the newest in view under a fade;
/// once it is over it folds into "Thought for 6s", which a click opens whole.
fn thought(
    stream: &Stream,
    started: Option<f64>,
    ended: Option<f64>,
    fold: Fold,
    ui: &Ui,
    width: usize,
    now: f64,
) -> Vec<Line> {
    let live = ended.is_none();
    // While it thinks, a tag still being written is held back whole, as the
    // answer's is: half of one would show in the tail until it completes.
    let text = acp::screen(stream.text.trim(), live);
    let opens = !live && !text.is_empty();
    let head = if live {
        let seconds = started.map_or(0.0, |started| now - started);
        joined([
            lead(spinning(now)),
            glyphs("Thinking", Ink::muted(), 0),
            glyphs(
                &if seconds < 1.0 {
                    String::new()
                } else {
                    format!(" {}", took(seconds))
                },
                Ink::faint(),
                0,
            ),
        ])
    } else {
        // Its mark where the spinner was. No chevron: only the cells' lines carry one.
        joined([
            lead(glyphs("✦", Ink::faint(), 0)),
            glyphs("Thought", Ink::muted(), 0),
            glyphs(
                &started.map_or_else(String::new, |started| {
                    format!(" for {}", took(ended.unwrap_or(now) - started))
                }),
                Ink::faint(),
                0,
            ),
        ])
    };
    let mut head = Line::of(head);
    if opens {
        let words = head.glyphs.len();
        head = head.heads(fold).lifts(Lift::Words(words));
    }
    let mut out = vec![head];
    let mut rows: Vec<Line> = wrap(glyphs(&text, Ink::muted(), 0), width.saturating_sub(LEAD))
        .into_iter()
        .map(|row| Line::at(LEAD, row))
        .collect();
    // A row of the page between the line and the reasoning under it.
    let under = |rows: Vec<Line>| {
        let blank = (!rows.is_empty()).then(Line::blank);
        blank.into_iter().chain(rows)
    };
    if opens && ui.folds.held(fold) {
        // The user's fold: the reasoning whole.
        let rows = under(rows).collect();
        out.extend(folded(rows, ui.folds.amount(fold, ui.wall, 0.0)));
        return out;
    }
    // Under way, its newest rows; then they leave, the oldest first.
    let over = rows.len().saturating_sub(THOUGHT_ROWS);
    rows.drain(..over);
    if over > 0 {
        // The rows about to leave the window fade.
        for (row, alpha) in rows.iter_mut().zip([0.3, 0.65]) {
            row.alpha *= alpha;
        }
    }
    // Over, it folds at once: what the agent does next does not find it open.
    if let Some(ended) = ended {
        let closing = progress(now, ended, FOLD);
        let keep = (rows.len() as f64 * (1.0 - closing)).round() as usize;
        let gone = rows.len() - keep;
        rows.drain(..gone);
    }
    out.extend(under(rows));
    out
}

/// A cell the agent runs, as one line: its mark, what it does, the command
/// it runs (else its telling line of code), and once it ran, the exception
/// it raised. A click opens its code and what came out of it.
fn tool(item: &Item, fold: Fold, running: bool, ui: &Ui, width: usize, now: f64) -> Vec<Line> {
    let Kind::Tool {
        title,
        ran,
        status,
        input,
        output,
        error,
        images,
        ..
    } = &item.kind
    else {
        return Vec::new();
    };
    let live = running && *status == ToolStatus::Running;
    let failed = *status == ToolStatus::Failed;
    let cell = (*ran == Ran::Python).then(|| summary(input));
    // A command run straight, not as Python calling a shell, is a cell too:
    // its mark is the prompt a run of commands collapses to, danger included.
    let command = *ran == Ran::Command;
    let shell = command || cell.as_ref().is_some_and(|cell| cell.shell);
    let start = if live {
        joined([lead(spinning(now)), glyphs("Running", Ink::muted(), 0)])
    } else {
        let verb = if failed {
            glyphs("Failed", Ink::danger(), 0)
        } else {
            glyphs("Ran", Ink::muted(), 0)
        };
        joined([lead(mark(cell.is_some() || command, shell, failed)), verb])
    };
    let opens = cell.is_some();
    let target = cell.map_or(Cow::Borrowed(title.as_str()), |cell| {
        Cow::Owned(cell.target)
    });
    let meta = match error {
        Some(error) if failed => joined([
            glyphs(" · ", Ink::faint(), 0),
            glyphs(&acp::prose(error), Ink::danger().alpha(0.85), 0),
        ]),
        // The images it loaded into the context.
        _ if *images > 0 => {
            let plural = if *images == 1 { "" } else { "s" };
            glyphs(
                &format!(" · {images} image{plural} loaded"),
                Ink::faint(),
                0,
            )
        }
        _ => Vec::new(),
    };
    let end = if opens {
        joined([glyphs(" ", Ink::faint(), 0), chevron(ui.folds.open(fold))])
    } else {
        Vec::new()
    };
    let taken = self::width(&start) + 1 + self::width(&meta) + self::width(&end);
    let head = joined([
        start,
        glyphs(" ", Ink::muted(), 0),
        fit(
            glyphs(&acp::prose(&target), Ink::of(INK, 0.82), 0),
            width.saturating_sub(taken),
        ),
        meta,
        end,
    ]);
    let head = Line::of(head).faded(progress(now, item.at, FADE_IN));
    if !opens {
        return vec![head];
    }
    let words = head.glyphs.len();
    let mut out = vec![head.heads(fold).lifts(Lift::Words(words))];
    let open = ui.folds.amount(fold, ui.wall, 0.0);
    if open > 0.0 {
        // A row of the page between the line and what it opens on.
        let mut under = vec![Line::blank()];
        under.extend(sheet(input, output.as_deref(), failed, width));
        out.extend(folded(under, open));
    }
    out
}

/// What a cell opens on, one sheet without labels under the line's words:
/// its Python, then a tone deeper what came out of it.
fn sheet(code: &str, output: Option<&str>, failed: bool, width: usize) -> Vec<Line> {
    let room = width.saturating_sub(LEAD + 4);
    if room == 0 {
        return Vec::new();
    }
    let part = |glyphs: Vec<Glyph>, most: usize, face| {
        let mut rows = wrap_hard(glyphs, room);
        let more = rows.len().saturating_sub(most);
        rows.truncate(most);
        if more > 0 {
            let text = format!("… {more} more line{}", if more == 1 { "" } else { "s" });
            rows.push(self::glyphs(&text, Ink::faint(), 0));
        }
        let pad = Line::surface(face, LEAD, width);
        let rows = rows
            .into_iter()
            .map(move |row| Line::at(LEAD + 2, row).on(face, LEAD, width));
        std::iter::once(pad.clone()).chain(rows).chain([pad])
    };
    let mut out: Vec<Line> = part(
        python(&acp::prose(code.trim_end()), 0),
        CODE_ROWS,
        crate::theme::code(),
    )
    .collect();
    let output = output
        .map(str::trim_end)
        .filter(|output| !output.is_empty());
    if let Some(output) = output {
        let ink = if failed {
            Ink::danger().alpha(0.9)
        } else {
            Ink::muted()
        };
        out.extend(part(
            glyphs(&acp::prose(output), ink, 0),
            OUTPUT_ROWS,
            sunk(),
        ));
    }
    out
}

/// What a run of `cells` says it ran, and the mark it gets: a run of Python
/// cells goes as Python's, a run of commands as a command's, and a mixture —
/// or a run of other tools — as cells, the word a turn's own line already
/// counts them in. A run folds from two cells on, so it is always plural.
fn ran_line(turn: &Turn, cells: &std::ops::Range<usize>) -> (String, Vec<Glyph>) {
    let count = cells.len();
    let ran = |want: Ran| {
        cells
            .clone()
            .filter(|at| match &turn.items[*at].kind {
                Kind::Tool { ran, .. } => *ran == want,
                _ => false,
            })
            .count()
    };
    let python = ran(Ran::Python);
    let commands = ran(Ran::Command);
    let words = match (python == count, commands == count) {
        (true, _) => format!(" {count} Python cells "),
        (_, true) => format!(" {count} commands "),
        _ => format!(" {count} cells "),
    };
    // A command in the run takes the mark a command gets; else Python's, for
    // a run of its cells; else the plain mark a tool that is neither has.
    let ink = mark(python > 0 || commands > 0, commands > 0, false);
    (words, ink)
}

/// Cells in a row, `cells` of the turn's items. While they run, each shows
/// on its own; once the agent thinks or writes again (or the turn ends),
/// two or more fold into one line, "Ran 5 commands".
fn run_lines(
    turn: &Turn,
    index: usize,
    cells: std::ops::Range<usize>,
    ui: &Ui,
    width: usize,
    now: f64,
) -> Vec<Line> {
    let running = turn.running();
    let count = cells.len();
    let lines = |width: usize| -> Vec<Line> {
        let mut out = Vec::new();
        for at in cells.clone() {
            // A row of the page between two cells, running or not, open or not.
            if !out.is_empty() {
                out.push(Line::blank());
            }
            let item = &turn.items[at];
            out.extend(tool(item, Fold::Item(index, at), running, ui, width, now));
        }
        out
    };
    let since = turn.items.get(cells.end).map(|item| item.at).or(turn.ended);
    let Some(since) = since.filter(|_| count > 1) else {
        return lines(width);
    };
    let fold = Fold::Run(index, cells.start);
    let (words, heading) = ran_line(turn, &cells);
    let head = joined([
        lead(heading),
        glyphs("Ran", Ink::muted(), 0),
        glyphs(&words, Ink::of(INK, 0.82), 0),
        chevron(ui.folds.open(fold)),
    ]);
    let words = head.len();
    let head = Line::of(head)
        .faded(progress(now, since, FADE_IN))
        .heads(fold)
        .lifts(Lift::Words(words));
    let mut out = vec![head];
    let closing = 1.0 - progress(now, since, FOLD);
    // A row of the page between the line and the cells under it.
    let under = std::iter::once(Line::blank()).chain(
        lines(width.saturating_sub(LEAD))
            .into_iter()
            .map(|line| line.shifted(LEAD)),
    );
    out.extend(folded(
        under.collect(),
        ui.folds.amount(fold, ui.wall, closing),
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // How a count is shortened: the unit it is read in, and the one it
    // rounds up to rather than read as a thousand thousands.
    #[test]
    fn a_count_is_shortened_to_its_unit() {
        assert_eq!(short(0), "0");
        assert_eq!(short(999), "999");
        assert_eq!(short(1_000), "1k");
        assert_eq!(short(1_600), "1.6k");
        assert_eq!(short(999_499), "999k");
        assert_eq!(short(999_999), "1M");
        assert_eq!(short(1_000_000), "1M");
        assert_eq!(short(1_200_000), "1.2M");
    }

    /// A saved session whose plan mirror holds one step per status, laid
    /// out as the kernel writes it: `<root>/sessions/<id>.jsonl` beside
    /// `<root>/session-artifacts/<id>/plan.md`.
    fn saved_with_plan(tag: &str) -> (std::path::PathBuf, Chat) {
        let root =
            std::env::temp_dir().join(format!("uh-tui-draw-plan-{tag}-{}", std::process::id()));
        let sessions = root.join("sessions");
        let mirror = root.join("session-artifacts").join("sess");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&mirror).unwrap();
        let file = sessions.join("sess.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        std::fs::write(
            mirror.join("plan.md"),
            "# Plan\n\n## Phase 1\n- [ ] (1) first step\n- [~] (2) second step\n- [x] (3) third step\n",
        )
        .unwrap();
        let mut chat = Chat::default();
        chat.saved = Some(("sess".to_string(), file.to_string_lossy().into_owned()));
        (root, chat)
    }

    #[test]
    fn the_kernel_panel_does_not_show_the_plan_without_anything_toggled() {
        let (root, mut chat) = saved_with_plan("panel");
        let ui = Ui::default();
        let mut canvas = Canvas::new(140, 40);
        let mut kept = Kept::default();
        draw(&mut canvas, &mut chat, &ui, 0.0, &mut kept);
        let shown = canvas.text(0, 0, 139, 39);
        assert!(!shown.contains("[ ] (1) first step"), "{shown}");
        assert!(!shown.contains("[~] (2) second step"), "{shown}");
        assert!(!shown.contains("[x] (3) third step"), "{shown}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_toggled_plan_panel_shows_the_plan_on_a_narrower_screen() {
        let (root, mut chat) = saved_with_plan("floating");
        let ui = Ui {
            todo: true,
            ..Ui::default()
        };
        let mut canvas = Canvas::new(80, 24);
        let mut kept = Kept::default();
        draw(&mut canvas, &mut chat, &ui, 0.0, &mut kept);
        let shown = canvas.text(0, 0, 79, 23);
        assert!(shown.contains("[ ] (1) first step"), "{shown}");
        assert!(shown.contains("[~] (2) second step"), "{shown}");
        assert!(shown.contains("[x] (3) third step"), "{shown}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A whole copied tag, as an agent's prose sometimes carries one.
    const TAG: &str = "< acp tokens=\"88\" type=\"assistant\">m00012< /acp>";
    /// The same tag, half written: no closer yet.
    const HALF_TAG: &str = "< acp tokens=\"88\" type=\"assistant\">m00012";

    /// The characters `lines` draw, rows run together.
    fn shown_text(lines: &[Line]) -> String {
        let mut out = String::new();
        for line in lines {
            for glyph in &line.glyphs {
                out.push(glyph.ch);
                if let Some(more) = &glyph.more {
                    out.push_str(more);
                }
            }
            out.push('\n');
        }
        out
    }

    /// A finished turn at time zero, with `prompt` as its message.
    fn done_turn(prompt: Option<&str>) -> Turn {
        let mut turn = Turn::new(0.0, TurnState::Done);
        turn.prompt = prompt.map(str::to_string);
        turn.ended = Some(0.0);
        turn
    }

    /// A stream holding `text`, as the wire left it.
    fn streamed(text: &str) -> Stream {
        let mut stream = Stream::default();
        stream.text = text.to_string();
        stream
    }

    #[test]
    fn wave4_stale_heads_are_cleared_on_early_returns() {
        let mut chat = Chat::default();
        let mut turn = done_turn(Some("hello"));
        turn.rewind = Some("before".to_string());
        chat.turns.push(turn);
        let ui = Ui {
            editable: true,
            ..Ui::default()
        };
        let mut kept = Kept::default();
        let mut canvas = Canvas::new(80, 24);
        draw(&mut canvas, &mut chat, &ui, 10.0, &mut kept);
        assert!(!kept.heads.is_empty(), "a fold headline was drawn");
        kept.covered = Some(3);
        // Too small: the relift must find nothing of the page left behind.
        let mut tiny = Canvas::new(30, 10);
        draw(&mut tiny, &mut chat, &ui, 10.0, &mut kept);
        assert!(kept.heads.is_empty(), "tiny window kept stale heads");
        assert_eq!(kept.covered, None, "tiny window kept stale covered");
        // Back to a full page, then away to the history screen.
        let mut canvas = Canvas::new(80, 24);
        draw(&mut canvas, &mut chat, &ui, 10.0, &mut kept);
        assert!(!kept.heads.is_empty(), "a fold headline was drawn again");
        let ui = Ui {
            editable: true,
            history: Some(crate::history::History::default()),
            ..Ui::default()
        };
        let mut page = Canvas::new(80, 24);
        draw(&mut page, &mut chat, &ui, 10.0, &mut kept);
        assert!(kept.heads.is_empty(), "history kept stale heads");
    }

    #[test]
    fn wave4_todo_and_side_stand_down_under_an_open_menu() {
        let (root, mut chat) = saved_with_plan("menu");
        let ui = Ui {
            todo: true,
            pick: Some(pick::Pick::Effort),
            ..Ui::default()
        };
        let mut canvas = Canvas::new(80, 24);
        let mut kept = Kept::default();
        draw(&mut canvas, &mut chat, &ui, 0.0, &mut kept);
        let shown = canvas.text(0, 0, 79, 23);
        assert!(shown.contains("Reasoning effort"), "{shown}");
        assert!(
            !shown.contains("[ ] (1) first step"),
            "plan painted over the menu: {shown}"
        );
        let _ = std::fs::remove_dir_all(&root);

        let mut chat = Chat::default();
        let mut turn = done_turn(Some("why?"));
        turn.side = true;
        turn.items.push(Item {
            at: 0.0,
            kind: Kind::Text(streamed("because")),
        });
        chat.turns.push(turn);
        let ui = Ui {
            pick: Some(pick::Pick::Effort),
            ..Ui::default()
        };
        let mut canvas = Canvas::new(80, 24);
        let mut kept = Kept::default();
        draw(&mut canvas, &mut chat, &ui, 0.0, &mut kept);
        let shown = canvas.text(0, 0, 79, 23);
        assert!(shown.contains("Reasoning effort"), "{shown}");
        assert!(
            !shown.contains("side question"),
            "side panel painted over the menu: {shown}"
        );
    }

    #[test]
    fn wave4_live_thought_holds_back_a_half_written_tag() {
        let stream = streamed(&format!("thinking {HALF_TAG}"));
        let lines = thought(
            &stream,
            Some(0.0),
            None,
            Fold::Item(0, 0),
            &Ui::default(),
            40,
            1.0,
        );
        let shown = shown_text(&lines);
        assert!(shown.contains("thinking"), "{shown}");
        assert!(!shown.contains("< acp"), "half tag drawn: {shown}");
    }

    #[test]
    fn wave4_streaming_side_answer_holds_back_a_half_written_tag() {
        let mut turn = Turn::new(0.0, TurnState::Running);
        turn.side = true;
        turn.prompt = Some("why?".to_string());
        turn.items.push(Item {
            at: 0.0,
            kind: Kind::Text(streamed(&format!("because {HALF_TAG}"))),
        });
        let mut canvas = Canvas::new(80, 24);
        assert!(side(&mut canvas, &turn, (0, 0, 20, 40)).is_some());
        let shown = canvas.text(0, 0, 79, 23);
        assert!(shown.contains("because"), "{shown}");
        assert!(!shown.contains("< acp"), "half tag drawn: {shown}");
    }

    #[test]
    fn wave4_side_panel_shows_the_newest_rows_of_a_long_answer() {
        let answer = (1..=30)
            .map(|at| format!("line{at:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut turn = done_turn(Some("why?"));
        turn.side = true;
        turn.items.push(Item {
            at: 0.0,
            kind: Kind::Text(streamed(&answer)),
        });
        let mut canvas = Canvas::new(80, 24);
        // Ten rows of room: the newest answer rows must be the ones showing.
        assert!(side(&mut canvas, &turn, (0, 0, 13, 40)).is_some());
        let shown = canvas.text(0, 0, 79, 23);
        assert!(shown.contains("side question"), "{shown}");
        assert!(shown.contains("line30"), "tail lost: {shown}");
        assert!(!shown.contains("line05"), "head kept over tail: {shown}");
    }

    #[test]
    fn wave4_a_single_command_carries_the_prompt_mark() {
        let item = Item {
            at: 0.0,
            kind: Kind::Tool {
                id: "c1".to_string(),
                title: "bash".to_string(),
                ran: Ran::Command,
                status: ToolStatus::Failed,
                input: "ls".to_string(),
                output: None,
                error: Some("boom".to_string()),
                images: 0,
            },
        };
        let lines = tool(&item, Fold::Item(0, 0), false, &Ui::default(), 60, 10.0);
        let shown = shown_text(&lines);
        assert!(shown.contains('>'), "{shown}");
        assert!(!shown.contains("··"), "plain mark on a command: {shown}");
        let mark = lines[0]
            .glyphs
            .iter()
            .find(|glyph| glyph.ch == '>')
            .expect("the prompt mark");
        assert_eq!(mark.ink, Ink::danger().alpha(0.85));
    }

    #[test]
    fn wave4_agent_surfaces_strip_copied_tags() {
        // A notice.
        let mut turn = done_turn(None);
        turn.items.push(Item {
            at: 0.0,
            kind: Kind::Notice {
                tone: Tone::Warning,
                text: format!("careful {TAG} now"),
            },
        });
        let shown = shown_text(&item_lines(&turn, 0, 0, &Ui::default(), 60, 10.0));
        assert!(shown.contains("careful"), "{shown}");
        assert!(!shown.contains("< acp"), "notice drew a tag: {shown}");

        // A failed turn's error.
        let mut turn = done_turn(None);
        turn.state = TurnState::Failed(format!("failed {TAG}"));
        let shown = shown_text(&turn_lines(&turn, 0, &Ui::default(), 60, 10.0));
        assert!(shown.contains("failed"), "{shown}");
        assert!(!shown.contains("< acp"), "failed error drew a tag: {shown}");

        // A tool's title and its error.
        let item = Item {
            at: 0.0,
            kind: Kind::Tool {
                id: "t1".to_string(),
                title: format!("bash {TAG}"),
                ran: Ran::Other,
                status: ToolStatus::Failed,
                input: "input".to_string(),
                output: None,
                error: Some(format!("boom {TAG}")),
                images: 0,
            },
        };
        let shown = shown_text(&tool(
            &item,
            Fold::Item(0, 0),
            false,
            &Ui::default(),
            80,
            10.0,
        ));
        assert!(shown.contains("boom"), "{shown}");
        assert!(
            !shown.contains("< acp"),
            "tool title/error drew a tag: {shown}"
        );

        // A cell's sheet: its code and what came out of it.
        let code = format!("x = 1  # {TAG}");
        let output = format!("result {TAG}");
        let shown = shown_text(&sheet(&code, Some(&output), false, 80));
        assert!(shown.contains("result"), "{shown}");
        assert!(shown.contains("x = 1"), "{shown}");
        assert!(!shown.contains("< acp"), "sheet drew a tag: {shown}");
    }

    #[test]
    fn wave4_empty_turns_add_no_gap_and_no_length() {
        let length = |turns: Vec<Turn>| {
            let mut chat = Chat::default();
            chat.turns = turns;
            let ui = Ui::default();
            let mut canvas = Canvas::new(80, 24);
            let mut kept = Kept::default();
            draw(&mut canvas, &mut chat, &ui, 10.0, &mut kept).length
        };
        assert_eq!(length(vec![done_turn(Some("hi"))]), 3);
        assert_eq!(
            length(vec![done_turn(Some("hi")), done_turn(None)]),
            3,
            "a trailing empty turn adds length"
        );
        assert_eq!(
            length(vec![done_turn(None), done_turn(Some("hi"))]),
            3,
            "a leading empty turn adds a gap"
        );
        assert_eq!(
            length(vec![
                done_turn(Some("hi")),
                done_turn(None),
                done_turn(Some("yo"))
            ]),
            8,
            "a middle empty turn doubles the gap"
        );
        assert_eq!(length(vec![done_turn(None)]), 0);
    }

    #[test]
    fn wave4_a_late_item_is_not_kept_mid_fade() {
        let mut turn = done_turn(Some("hi"));
        turn.items.push(Item {
            at: 10.0,
            kind: Kind::Notice {
                tone: Tone::Info,
                text: "late".to_string(),
            },
        });
        let mut chat = Chat::default();
        chat.turns.push(turn);
        let ui = Ui::default();
        let mut kept = Kept::default();
        // The turn ended long ago, but its newest item just landed: laid out
        // fresh, not kept at the fade it lands with.
        let parts = transcript(&chat, &ui, 40, 10.0, &mut kept);
        assert!(parts[0].lines.is_some(), "late item kept mid-fade");
        // Once the landing is long past, the turn is kept again.
        let parts = transcript(&chat, &ui, 40, 13.0, &mut kept);
        assert!(parts[0].lines.is_none(), "settled turn not kept");
        assert!(kept.turns.contains_key(&0));
    }
}
