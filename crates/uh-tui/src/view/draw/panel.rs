//! The kernel's panel on the right: its commands and variables, and the rail
//! that stands for it when it is closed.

use crate::acp;
use crate::canvas::Canvas;
use crate::connect::Spot;
use crate::fold::Fold;
use crate::kernel::{Command, Job, Kernel, Phase, Variable, LEAVE};
use crate::line::{cells, Lift, Line};
use crate::motion::{breathe, progress, FADE_IN};
use crate::text::{fit, glyphs, width, wrap, wrap_hard, Glyph, Ink};
use crate::theme::{ACCENT, BG, INK, RAISED, RAISED_2};

use crate::view::{CLOSE_PANEL, END, OPEN_PANEL};

use super::super::hit::Hit;
use super::{folded, joined, lifted_row, took, Area, Head, Ui};

struct Mark {
    row: usize,
    from: usize,
    to: usize,
    spot: Spot,
}

/// The panel's rows, `inner` cells wide: the servers under their title,
/// then the variables under theirs; or, while the kernel has nothing,
/// what it will show. Answers them, and what a click acts on in them.
fn panel_rows(kernel: &Kernel, ui: &Ui, inner: usize, now: f64) -> (Vec<Line>, Vec<Mark>) {
    let title = |text: &str| Line::of(glyphs(text, Ink::text().bold(), 0));
    let mut lines = Vec::new();
    let mut marks = Vec::new();
    if kernel.is_empty() {
        lines.push(title("Kernel"));
        lines.push(Line::blank());
        let empty =
            "The variables of the agent's REPL and the servers it leaves running show here.";
        lines.extend(
            wrap(glyphs(empty, Ink::faint(), 0), inner)
                .into_iter()
                .map(Line::of),
        );
    }
    if !kernel.commands.is_empty() {
        lines.push(title("Running servers"));
        lines.push(Line::blank());
        for command in &kernel.commands {
            let (rows, spots) = command_lines(command, ui, inner, now);
            let row = lines.len();
            marks.extend((spots.into_iter()).map(|(from, to, spot)| Mark {
                row,
                from,
                to,
                spot,
            }));
            lines.extend(rows);
            // Open, a command keeps a row of the panel before the next one.
            if lines.last().is_some_and(|line| line.fill.is_some()) {
                lines.push(Line::blank());
            }
        }
        if lines
            .last()
            .is_some_and(|line| line.fill.is_some() || !line.glyphs.is_empty())
        {
            lines.push(Line::blank());
        }
    }
    if !kernel.jobs.is_empty() {
        lines.push(title("Background Python jobs"));
        lines.push(Line::blank());
        for job in &kernel.jobs {
            let (row, spot) = job_line(job, ui, inner, now);
            let at = lines.len();
            if let Some((from, to, spot)) = spot {
                marks.push(Mark {
                    row: at,
                    from,
                    to,
                    spot,
                });
            }
            lines.push(Line::of(row));
        }
        lines.push(Line::blank());
    }
    if !kernel.variables.is_empty() {
        let count = kernel
            .variables
            .iter()
            .filter(|row| row.left.is_none())
            .count();
        let count = glyphs(&count.to_string(), Ink::faint(), 0);
        // The title in full where it fits beside the count, else shorter.
        let room = inner.saturating_sub(width(&count) + 1);
        let words = ["Agent's REPL variables", "REPL variables", "Variables"]
            .into_iter()
            .find(|words| words.chars().count() <= room)
            .unwrap_or("Variables");
        let mut title = fit(glyphs(words, Ink::text().bold(), 0), room);
        let gap = inner.saturating_sub(width(&title) + width(&count));
        title.extend(glyphs(&" ".repeat(gap), Ink::faint(), 0));
        title.extend(count);
        lines.push(Line::of(fit(title, inner)));
        lines.push(Line::blank());
        for variable in &kernel.variables {
            lines.extend(variable_lines(variable, ui, inner, now));
        }
    }
    // What a row opened on leaves no empty row at the panel's end to scroll to.
    while lines
        .last()
        .is_some_and(|line| line.fill.is_none() && line.glyphs.is_empty())
    {
        lines.pop();
    }
    (lines, marks)
}

/// The kernel's panel, a surface on the right: the servers the agent left
/// running, then the variables of its REPL, each a row. A click on a row
/// opens it: a server's last lines, the start of a variable's value. A
/// server's row ends on what stops it, and a click on its port opens it in
/// the browser. With more rows than the screen, it shows them from the row
/// the user scrolled it to. Answers the rows a click opens, what else a
/// click acts on, and how many rows it can scroll.
pub(super) fn panel(
    canvas: &mut Canvas,
    kernel: &Kernel,
    ui: &Ui,
    area: (u16, u16, u16, u16),
    now: f64,
) -> (Vec<Hit>, Vec<Area>, usize, Vec<Head>) {
    let (x, y, w, h) = area;
    if h < 4 || w < 12 {
        return (Vec::new(), Vec::new(), 0, Vec::new());
    }
    let (lines, marks) = panel_rows(kernel, ui, usize::from(w - 4), now);
    // With more rows than the panel has, its last one is kept to say how
    // many there are under it: a row never gives its place to that.
    let whole = usize::from(h - 2);
    let mut rows = whole;
    let mut most = lines.len().saturating_sub(rows);
    let mut top = ui.panel_top.min(most);
    let mut under = lines.len().saturating_sub(top + rows);
    if under > 0 {
        // The last row is kept to say how many are under it — only while
        // there are: scrolled to the end, that row shows a line of the
        // panel instead of standing blank under the last one.
        rows = whole - 1;
        most = lines.len().saturating_sub(rows);
        top = ui.panel_top.min(most);
        under = lines.len().saturating_sub(top + rows);
    }
    let more = (under > 0).then(|| Line::of(glyphs(&format!("… {under} more"), Ink::faint(), 0)));
    let surface = Line::surface(RAISED, 0, usize::from(w));
    // What the kernel first has to show comes in over the empty panel's
    // words; all of it comes in as the panel opens.
    let shown = kernel
        .opened
        .map_or(1.0, |opened| progress(now, opened, FADE_IN))
        * progress(ui.wall, ui.panel_at, FADE_IN);
    for row in 0..h {
        canvas.line(x, y + row, w, &surface);
    }
    // What closes it, in its top right corner: where the rail's mark is.
    let close = Spot::Panel;
    let ink = if ui.over.as_ref() == Some(&close) {
        Ink::text()
    } else {
        Ink::faint()
    };
    canvas.put(x + w - 2, y, x + w, &glyphs(CLOSE_PANEL, ink, 0), 1.0);
    if let Some(more) = more {
        canvas.line(x + 2, y + 1 + cells(rows), w - 4, &more.faded(shown));
    }
    let mut hits = Vec::new();
    let mut heads: Vec<Head> = Vec::new();
    for (row, line) in lines.into_iter().enumerate().skip(top).take(rows) {
        let y = y + 1 + cells(row - top);
        if let Some(fold) = line.fold {
            hits.push(Hit {
                y,
                from: x + 2,
                to: x + w - 2,
                fold,
            });
        }
        // The pointer resting on a row lifts it as it is painted, so a row is
        // the same whether it is under the pointer or not.
        let line = line.faded(shown);
        let lifted = lifted_row(&line, ui.hover);
        canvas.line(x + 2, y, w - 4, lifted.as_ref().unwrap_or(&line));
        if line.fold.is_some() {
            heads.push((x + 2, y, w - 4, line));
        }
    }
    let mut spots: Vec<Area> = (marks.into_iter())
        .filter(|mark| (top..top + rows).contains(&mark.row))
        .map(|mark| Area {
            y: y + 1 + cells(mark.row - top),
            from: x + 2 + cells(mark.from),
            to: (x + 2 + cells(mark.to)).min(x + w),
            spot: mark.spot,
        })
        .collect();
    spots.push(Area {
        y,
        from: x + w - 3,
        to: x + w,
        spot: close,
    });
    (hits, spots, most, heads)
}

/// The kernel's panel, closed: a rail at the screen's edge, with on top
/// what opens it again, and under it a dot while a command the agent left
/// runs. A click anywhere on it opens the panel.
pub(super) fn rail(
    canvas: &mut Canvas,
    kernel: &Kernel,
    ui: &Ui,
    area: (u16, u16, u16, u16),
    now: f64,
) -> Vec<Area> {
    let (x, y, w, h) = area;
    let over = ui.over == Some(Spot::Panel);
    let surface = Line::surface(if over { RAISED_2 } else { RAISED }, 0, usize::from(w));
    for row in 0..h {
        canvas.line(x, y + row, w, &surface);
    }
    let shown = progress(ui.wall, ui.panel_at, FADE_IN) as f32;
    let ink = if over { Ink::text() } else { Ink::muted() };
    canvas.put(x + 1, y, x + w, &glyphs(OPEN_PANEL, ink, 0), shown);
    let running = (kernel.commands.iter()).any(|command| command.phase == Phase::Running);
    if running && h > 3 {
        let dot = glyphs("●", Ink::accent().alpha(0.4 + 0.6 * breathe(now)), 0);
        canvas.put(x + 1, y + 2, x + w, &dot, shown);
    }
    (0..h)
        .map(|row| Area {
            y: y + row,
            from: x,
            to: x + w,
            spot: Spot::Panel,
        })
        .collect()
}

/// How much of a row shows: it comes in when listed, and fades as it leaves.
fn presence(now: f64, shown: f64, leaves: Option<f64>) -> f64 {
    let leaving = leaves.map_or(0.0, |leaves| progress(now, leaves, LEAVE));
    progress(now, shown, FADE_IN) * (1.0 - leaving)
}

/// What a row of the panel opens on: under a row of the panel, rows on the
/// page's grey, set in from the panel's edge.
fn inset(rows: impl IntoIterator<Item = Vec<Glyph>>, inner: usize) -> impl Iterator<Item = Line> {
    let rows = rows
        .into_iter()
        .map(move |row| Line::at(1, fit(row, inner.saturating_sub(2))).on(BG, 0, inner));
    std::iter::once(Line::blank()).chain(rows)
}

/// A background Python job: its mark, its handle, its state, where it came
/// from and how long it has run; while it can still be stopped, what stops it
/// at the row's end. `_unharnessed/kernel/kill` takes its `bg:<n>` handle
/// (`crates/uh-daemon/src/acp/kernel.rs:411`), the same id the list carries, so
/// the row is one click from the stop — the row is what the user means.
fn job_line(
    job: &Job,
    ui: &Ui,
    inner: usize,
    now: f64,
) -> (Vec<Glyph>, Option<(usize, usize, Spot)>) {
    let live = matches!(job.status.as_str(), "queued" | "running");
    let mark = if live {
        glyphs("●", Ink::accent().alpha(0.4 + 0.6 * breathe(now)), 0)
    } else {
        glyphs("●", Ink::faint(), 0)
    };
    let kill = Spot::Kill(job.id.clone());
    let end = if live {
        let ink = if ui.over.as_ref() == Some(&kill) {
            Ink::text()
        } else {
            Ink::faint()
        };
        joined([glyphs(" ", Ink::faint(), 0), glyphs(END, ink, 0)])
    } else {
        Vec::new()
    };
    let label = format!(
        "{}  {}  #{}  {}ms",
        job.id, job.status, job.source_index, job.duration_ms
    );
    let end_w = width(&end);
    let room = inner.saturating_sub(2 + end_w);
    let text = fit(glyphs(&acp::prose(&label), Ink::of(INK, 0.7), 0), room);
    let gap = inner.saturating_sub(2 + width(&text) + end_w);
    let at = 2 + width(&text) + gap;
    let row = joined([
        mark,
        glyphs(" ", Ink::faint(), 0),
        text,
        glyphs(&" ".repeat(gap), Ink::faint(), 0),
        end,
    ]);
    // The cell before the mark and the one after take the click too, as a
    // command's do.
    let spot = live.then(|| (at.saturating_sub(2), (at + end_w).min(inner), kill));
    (row, spot)
}

/// The cells a command's text keeps before a second port shows beside it.
/// Four: the widest panel is 32 cells (28 inside), and two four-digit ports
/// with the time and the stop mark already take 23 of them — a wider keep
/// would leave the second port unshowable at every width the panel reaches.
const COMMAND_ROOM: usize = 4;

/// How long a command has run, as its row says it: while it runs, from its
/// start; stopped, the word; ended, its own duration where the snapshot
/// named one, else from when the panel first saw it to when it ended, as
/// its running row counted — never a made-up second. `None` where neither
/// is known.
fn command_time(command: &Command, now: f64) -> Option<String> {
    match command.phase {
        Phase::Running => Some(took(now - command.started)),
        Phase::Killed => Some("stopped".to_string()),
        Phase::Ok | Phase::Ended => command
            .duration
            .or_else(|| {
                command
                    .ended
                    .map(|ended| (ended - command.started).max(0.0))
            })
            .map(took),
    }
}

/// A command: its mark, its text, its ports, its time, and while it runs
/// what stops it. Open, its last lines under it. Answers its rows, and
/// what a click acts on in the first: its cells, the spot.
fn command_lines(
    command: &Command,
    ui: &Ui,
    inner: usize,
    now: f64,
) -> (Vec<Line>, Vec<(usize, usize, Spot)>) {
    let fold = Fold::Command(command.key);
    let alpha = presence(now, command.shown, command.leaves());
    let running = command.phase == Phase::Running;
    let mark = match command.phase {
        Phase::Running => glyphs("●", Ink::accent().alpha(0.4 + 0.6 * breathe(now)), 0),
        Phase::Ok => glyphs("✓", Ink::accent(), 0),
        Phase::Killed | Phase::Ended => glyphs("●", Ink::faint(), 0),
    };
    let time = command_time(command, now).map_or_else(Vec::new, |time| {
        glyphs(&format!(" {time}"), Ink::faint(), 0)
    });
    // What stops it, at the row's end.
    let kill = Spot::Kill(command.id.clone());
    let end = if running {
        let ink = if ui.over.as_ref() == Some(&kill) {
            Ink::text()
        } else {
            Ink::faint()
        };
        joined([glyphs(" ", Ink::faint(), 0), glyphs(END, ink, 0)])
    } else {
        Vec::new()
    };
    let after = width(&time) + width(&end);
    let mut right = Vec::new();
    // The ports' chips: where each starts in what stands at the row's right, and how wide it is.
    let mut chips = Vec::new();
    if running {
        // Its first port, and a second where the command keeps room to be read.
        for (at, port) in command.ports.iter().take(2).enumerate() {
            let chip = format!(" :{port} ");
            let taken = 2 + width(&right) + 1 + chip.chars().count() + after;
            if taken > inner {
                break;
            }
            if at > 0 && inner < taken + COMMAND_ROOM {
                break;
            }
            right.extend(glyphs(" ", Ink::faint(), 0));
            let over = ui.over == Some(Spot::Port(*port));
            let ink = Ink::accent().on(ACCENT, if over { 0.26 } else { 0.13 });
            chips.push((width(&right), chip.chars().count(), *port));
            right.extend(glyphs(&chip, ink, 0));
        }
    }
    right.extend(time);
    right.extend(end);
    let room = inner.saturating_sub(2 + width(&right));
    let text = fit(
        glyphs(&acp::prose(&command.line), Ink::of(INK, 0.86), 0),
        room,
    );
    let gap = room.saturating_sub(width(&text));
    let from = 2 + width(&text) + gap;
    let mut spots: Vec<(usize, usize, Spot)> = (chips.into_iter())
        .map(|(at, wide, port)| (from + at, from + at + wide, Spot::Port(port)))
        .collect();
    if running {
        // The cell before the mark, and the one after, take the click too.
        let at = from + width(&right);
        spots.push((at.saturating_sub(2), at + 1, kill));
    }
    let row = joined([
        mark,
        glyphs(" ", Ink::faint(), 0),
        text,
        glyphs(&" ".repeat(gap), Ink::faint(), 0),
        right,
    ]);
    let words = row.len();
    let head = Line::of(row)
        .faded(alpha)
        .heads(fold)
        .lifts(Lift::Words(words));
    let open = ui.folds.amount(fold, ui.wall, 0.0);
    if open <= 0.0 {
        return (vec![head], spots);
    }
    let under: Vec<Line> = if command.tail.is_empty() {
        inset([glyphs("No output yet", Ink::faint(), 0)], inner).collect()
    } else {
        // A line that just came, comes in.
        let fresh = command.tail.iter().map(|line| {
            line.fresh
                .map_or(1.0, |fresh| progress(now, fresh, 0.26).max(0.15))
        });
        inset(
            command
                .tail
                .iter()
                .map(|line| glyphs(&acp::prose(&line.text), Ink::muted(), 0)),
            inner,
        )
        .zip(std::iter::once(1.0).chain(fresh))
        .map(|(row, fresh)| row.faded(fresh))
        .collect()
    };
    let mut out = vec![head];
    out.extend(folded(under, open).into_iter().map(|row| row.faded(alpha)));
    (out, spots)
}

/// The most rows of a variable's value the panel shows.
const PREVIEW_ROWS: usize = 12;

/// A variable: its name, and its type on the right. Open, the start of its
/// value under it.
fn variable_lines(variable: &Variable, ui: &Ui, inner: usize, now: f64) -> Vec<Line> {
    let fold = Fold::Variable(variable.key);
    let alpha = presence(now, variable.shown, variable.left);
    // Each in full where both fit; else the type keeps half the row, or what the name leaves.
    let name = glyphs(&acp::prose(&variable.name), Ink::of(INK, 0.86), 0);
    let half = inner.saturating_sub(2) / 2;
    let left = inner.saturating_sub(2 + width(&name));
    let kind = fit(
        glyphs(&acp::prose(&variable.kind), Ink::faint(), 0),
        half.max(left),
    );
    let room = inner.saturating_sub(width(&kind) + 2);
    let name = fit(name, room);
    let gap = inner.saturating_sub(width(&name) + width(&kind));
    let row = joined([name, glyphs(&" ".repeat(gap), Ink::faint(), 0), kind]);
    let words = row.len();
    let head = Line::of(row)
        .faded(alpha)
        .heads(fold)
        .lifts(Lift::Words(words));
    let open = ui.folds.amount(fold, ui.wall, 0.0);
    if open <= 0.0 {
        return vec![head];
    }
    let room = inner.saturating_sub(2);
    let quiet = |text: &str| wrap(glyphs(&acp::prose(text), Ink::faint(), 0), room);
    let mut rows = match &variable.preview {
        Some(Ok(preview)) => {
            let text = glyphs(&acp::prose(preview.text.trim_end()), Ink::muted(), 0);
            let mut rows = if preview.code {
                // Its rows are the kernel's; one too long for the panel goes on under itself.
                wrap_hard(text, room)
            } else {
                wrap(text, room)
            };
            let more = preview.truncated || rows.len() > PREVIEW_ROWS;
            rows.truncate(PREVIEW_ROWS);
            if more {
                rows.push(glyphs("…", Ink::faint(), 0));
            }
            rows
        }
        Some(Err(why)) if why == "busy" => quiet("Shown once the agent's code is done"),
        Some(Err(why)) => quiet(why),
        // Not asked yet: what the kernel's list says of it.
        None if variable.meta.is_empty() => quiet("…"),
        None => wrap(glyphs(&acp::prose(&variable.meta), Ink::muted(), 0), room),
    };
    // Wrapping an empty text still answers one empty row: a value of
    // nothing is Empty, not a blank panel row.
    if rows.is_empty() || rows.iter().all(Vec::is_empty) {
        rows = quiet("Empty");
    }
    let mut under: Vec<Line> = inset(rows, inner).collect();
    under.push(Line::blank());
    let mut out = vec![head];
    out.extend(folded(under, open).into_iter().map(|row| row.faded(alpha)));
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::canvas::Canvas;
    use crate::kernel::Preview;

    fn text_of(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|line| line.glyphs.iter().map(|glyph| glyph.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn running_kernel() -> Kernel {
        let mut kernel = Kernel::default();
        kernel.changed(
            0.0,
            &json!({
                "commands": [{
                    "id": "c1", "command": "run server", "status": "running",
                    "ports": [3000, 5173]
                }]
            }),
        );
        kernel
    }

    // Failure list: the second port could never show (its keep exceeded the
    // widest panel); an ended command with no duration of its own read as
    // one second whatever it ran; an empty preview read as a blank row; and
    // scrolled to the panel's end, its "more" row stood blank.
    #[test]
    fn both_ports_show_and_an_ended_command_counts_its_whole_run() {
        let ui = Ui::default();
        let kernel = running_kernel();
        let command = &kernel.commands[0];
        let (_, spots) = command_lines(command, &ui, 28, 1.0);
        assert!(
            spots.iter().any(|(_, _, spot)| spot == &Spot::Port(3000)),
            "first port: {spots:?}"
        );
        assert!(
            spots.iter().any(|(_, _, spot)| spot == &Spot::Port(5173)),
            "second port: {spots:?}"
        );

        let mut kernel = running_kernel();
        kernel.changed(
            65.0,
            &json!({
                "commands": [{
                    "id": "c1", "command": "run server", "status": "done",
                    "exitCode": 0, "ports": [3000, 5173]
                }]
            }),
        );
        let (rows, _) = command_lines(&kernel.commands[0], &ui, 28, 65.0);
        let shown = text_of(&rows);
        assert!(shown.contains("1m 5s"), "ended row shows {shown:?}");
    }

    #[test]
    fn an_empty_preview_says_empty() {
        let mut kernel = Kernel::default();
        kernel.changed(
            0.0,
            &json!({"variables": [{"name": "x", "type": "str", "value": ""}]}),
        );
        kernel.previewed(
            "x",
            Ok(Preview {
                text: String::new(),
                code: false,
                truncated: false,
            }),
        );
        let variable = &kernel.variables[0];
        let mut ui = Ui::default();
        ui.folds.toggle(Fold::Variable(variable.key), 0.0);
        ui.wall = 10.0;
        let rows = variable_lines(variable, &ui, 28, 10.0);
        assert!(
            text_of(&rows).contains("Empty"),
            "rows: {:?}",
            text_of(&rows)
        );
    }

    #[test]
    fn the_more_row_is_reserved_only_while_there_is_more() {
        let mut kernel = Kernel::default();
        let variables: Vec<_> = (0..30)
            .map(|n| json!({"name": format!("v{n}"), "type": "int", "value": "1"}))
            .collect();
        kernel.changed(0.0, &json!({"variables": variables}));
        let mut canvas = Canvas::new(32, 10);
        let mut ui = Ui::default();
        // 32 rows of panel (a title, a blank, thirty variables) in 8 rows.
        let (_, _, most, _) = panel(&mut canvas, &kernel, &ui, (0, 0, 32, 10), 0.0);
        assert_eq!(most, 32 - 7, "at the top the more row is kept");
        ui.panel_top = usize::MAX;
        let (_, _, most, _) = panel(&mut canvas, &kernel, &ui, (0, 0, 32, 10), 0.0);
        assert_eq!(most, 32 - 8, "at the end every row shows a line");
    }
}
