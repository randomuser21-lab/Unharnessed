//! The agent's text: Markdown as rows of the page. Paragraphs, headings,
//! emphasis, inline code, lists, quotes, rules, fenced code and tables, their
//! columns aligned. Every glyph remembers the byte of the
//! text it renders, so the streaming wave can time it.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::cell::{python_line, Open};
use crate::line::Line;
use crate::text::{glyphs, width, wrap, wrap_hard, Glyph, Ink};
use crate::theme::{code, code_head, INK};

/// A text still streaming, with the emphasis its last line left open closed
/// (`**bold` reads bold at once instead of showing its asterisks), and
/// without the lone asterisk it may end on (half of a `**` to come). Code is
/// left alone: a fenced block, an inline span.
#[must_use]
pub(crate) fn healed(text: &str) -> std::borrow::Cow<'_, str> {
    let fences = text
        .lines()
        .filter(|line| line.trim_start().starts_with("```"))
        .count();
    if fences % 2 == 1 {
        return text.into();
    }
    let start = text.rfind('\n').map_or(0, |at| at + 1);
    let line = &text[start..];
    let line = match line.strip_suffix('*') {
        Some(rest) if !rest.ends_with('*') => rest,
        _ => line,
    };
    // Where bold opened and did not close, outside inline code: a run before a
    // word opens, a run after one closes.
    let mut open = None;
    let mut code = false;
    let mut before = ' ';
    let mut chars = line.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if ch == '`' {
            code = !code;
        } else if ch == '*' && !code && chars.peek().is_some_and(|next| next.1 == '*') {
            chars.next();
            let opens = chars.peek().is_none_or(|next| !next.1.is_whitespace());
            if opens && open.is_none() {
                open = Some(at);
            } else if !before.is_whitespace() {
                open = None;
            }
        }
        before = ch;
    }
    // A run with nothing after it yet is not closed, it is taken away.
    let said = line.trim_end();
    let (at, close) = match open {
        Some(open) if said.len() > open + 2 => (start + said.len(), true),
        Some(open) => (start + open, false),
        None => (start + line.len(), false),
    };
    match (close, at == text.len()) {
        (true, _) => format!("{}**{}", &text[..at], &line[said.len()..]).into(),
        (false, true) => text.into(),
        (false, false) => text[..at].to_string().into(),
    }
}

/// How deep containers (quotes, lists and their items) are drawn: past
/// it they flatten — their words still show, without their bars and
/// markers — so a text nested thousands deep cannot make every row
/// carry thousands of prefix glyphs, rebuilt per row.
const MAX_DEPTH: usize = 32;

/// What a block sits in, its prefix glyphs made once when it opened:
/// rebuilt per row, a quote's bar or an item's marker-space was parsed
/// and allocated again for every row of every block it held.
#[derive(Clone)]
enum Container {
    Quote(Vec<Glyph>),
    /// A list's item: its marker, until the item's first row took it,
    /// and the marker's width in spaces for the rows after.
    Item {
        marker: Vec<Glyph>,
        spaces: Vec<Glyph>,
        used: bool,
    },
}

/// A fenced block being read. Its rows go to the page as its lines are whole,
/// so that a block still being written costs what came and not what it is.
#[derive(Clone)]
struct Fence {
    language: String,
    /// The block's first byte in the text, known with its first line: its
    /// glyphs are timed from there.
    src: u32,
    /// Whether its language band and the surface its code sits on are on the
    /// page.
    opened: bool,
    /// The line of code being read, its newline not in yet, and the whole line
    /// before it, whose rows wait for the one after: the last line of a block
    /// is read whole.
    text: String,
    prev: Option<(u32, String)>,
    /// The bytes of the block before `text`.
    off: usize,
    /// The column its code starts at and ends before, and the cells it gets;
    /// no cells when the page cannot hold it, and then none of it is drawn.
    from: usize,
    to: usize,
    room: usize,
    /// The string its lines left open, when it is Python.
    quote: Open,
}

/// A table being read: its rows of cells, the head's first.
#[derive(Clone)]
struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Vec<Glyph>>>,
    /// The rows that are its head.
    head: usize,
}

/// The cells between two columns of a table, and the narrowest a column gets.
const TABLE_GAP: usize = 3;
const COLUMN_LEAST: usize = 4;

/// Narrow `widths` to fit `budget`, the widest columns first, no column
/// below [`COLUMN_LEAST`] (one already narrower stays): the same widths
/// as taking one cell at a time from the widest column, computed level
/// by level — every column at the widest width down to the next width
/// below it — so a cell a hundred thousand cells wide costs the same
/// arithmetic as a narrow one. `false` when even the narrowest fitting
/// widths are past the budget, which leaves `widths` untouched.
fn narrow(widths: &mut [usize], budget: usize) -> bool {
    let mut excess = widths.iter().sum::<usize>().saturating_sub(budget);
    if excess == 0 {
        return true;
    }
    let least: usize = widths.iter().map(|width| (*width).min(COLUMN_LEAST)).sum();
    if least > budget {
        return false;
    }
    while excess > 0 {
        let level = widths
            .iter()
            .copied()
            .filter(|width| *width > COLUMN_LEAST)
            .max()
            .unwrap_or(COLUMN_LEAST);
        let below = widths
            .iter()
            .copied()
            .filter(|width| *width < level && *width > COLUMN_LEAST)
            .max();
        let next = below.unwrap_or(COLUMN_LEAST);
        let group: Vec<usize> = (0..widths.len())
            .filter(|&at| widths[at] == level)
            .collect();
        let capacity = group.len() * (level - next);
        if excess >= capacity {
            for &at in &group {
                widths[at] = next;
            }
            excess -= capacity;
        } else {
            let rounds = excess / group.len();
            let extra = excess % group.len();
            for &at in &group {
                widths[at] -= rounds;
            }
            // The last of the widest column was taken first, one cell at a
            // time: the partial round comes off the group's end.
            for &at in group.iter().rev().take(extra) {
                widths[at] -= 1;
            }
            excess = 0;
        }
    }
    true
}

/// A table as rows of at most `room` cells: each column as wide as its
/// widest cell, the widest ones narrowed (their cells wrap) until the table
/// fits; a rule under the head. `None` when `room` cannot hold its columns.
fn table_rows(table: &Table, room: usize) -> Option<Vec<Vec<Glyph>>> {
    let columns = table.rows.iter().map(Vec::len).max().filter(|n| *n > 0)?;
    let budget = room.checked_sub(TABLE_GAP * (columns - 1))?;
    let mut widths = vec![1; columns];
    for row in &table.rows {
        for (at, cell) in row.iter().enumerate() {
            widths[at] = widths[at].max(width(cell));
        }
    }
    if !narrow(&mut widths, budget) {
        return None;
    }
    // One row of spaces, as wide as the table: the gaps and the padding are
    // cut from it.
    let spaces = vec![
        Glyph {
            ch: ' ',
            more: None,
            width: 1,
            ink: Ink::faint(),
            src: 0,
        };
        room + 1
    ];
    let space = |cells: usize| &spaces[..cells];
    let mut out = Vec::new();
    for (at, row) in table.rows.iter().enumerate() {
        let cells: Vec<Vec<Vec<Glyph>>> = (0..columns)
            .map(|column| {
                let cell = row.get(column).cloned().unwrap_or_default();
                wrap(cell, widths[column])
            })
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for line in 0..height {
            let mut glyphs = Vec::new();
            for (column, cell) in cells.iter().enumerate() {
                if column > 0 {
                    glyphs.extend_from_slice(space(TABLE_GAP));
                }
                let text: &[Glyph] = cell.get(line).map_or(&[], Vec::as_slice);
                let pad = widths[column].saturating_sub(width(text));
                let before = match table.aligns.get(column) {
                    Some(Alignment::Right) => pad,
                    Some(Alignment::Center) => pad / 2,
                    _ => 0,
                };
                glyphs.extend_from_slice(space(before));
                glyphs.extend(text.iter().cloned());
                glyphs.extend_from_slice(space(pad - before));
            }
            out.push(glyphs);
        }
        if at + 1 == table.head {
            // The rule comes in with the head's last word.
            let src = row.iter().flatten().last().map_or(0, |glyph| glyph.src);
            let wide = widths.iter().sum::<usize>() + TABLE_GAP * (columns - 1);
            out.push(glyphs(&"─".repeat(wide), Ink::of(INK, 0.14), src));
        }
    }
    Some(out)
}

#[derive(Clone)]
struct Page {
    width: usize,
    base: Ink,
    out: Vec<Line>,
    /// The block being read.
    inline: Vec<Glyph>,
    bold: u32,
    italic: u32,
    link: u32,
    heading: bool,
    containers: Vec<Container>,
    /// Whether each open quote or item (in the order they opened) is in
    /// `containers`, or was flattened past [`MAX_DEPTH`]: its end leaves
    /// the containers as it found them either way.
    container_marks: Vec<bool>,
    /// Each open list's next number; `None` for bullets.
    lists: Vec<Option<u64>>,
    /// Whether each open list is in `lists`, or flattened likewise.
    list_marks: Vec<bool>,
    fence: Option<Fence>,
    table: Option<Table>,
}

/// `text` as rows of at most `width` cells, in `base` ink.
#[must_use]
pub(crate) fn render(text: &str, width: usize, base: Ink) -> Vec<Line> {
    laid_out(text, width, base)
}

/// The Markdown this screen reads.
fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

impl Page {
    fn new(width: usize, base: Ink) -> Page {
        Page {
            width,
            base,
            out: Vec::new(),
            inline: Vec::new(),
            bold: 0,
            italic: 0,
            link: 0,
            heading: false,
            containers: Vec::new(),
            container_marks: Vec::new(),
            lists: Vec::new(),
            list_marks: Vec::new(),
            fence: None,
            table: None,
        }
    }
}

fn laid_out(text: &str, width: usize, base: Ink) -> Vec<Line> {
    let mut page = Page::new(width, base);
    for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
        page.event(event, u32::try_from(range.start).unwrap_or(u32::MAX));
    }
    page.flush();
    page.out
}

impl Page {
    fn ink(&self) -> Ink {
        let mut ink = if self.heading {
            Ink::text().bold()
        } else {
            self.base
        };
        ink.bold |= self.bold > 0;
        ink.italic |= self.italic > 0;
        ink.underline = self.link > 0;
        ink
    }

    /// A blank row of the page before a block that starts at the page's own
    /// level, whatever comes before it: a paragraph, a heading, a list, a
    /// fenced block, a table.
    fn gap(&mut self) {
        let after_block = self
            .out
            .last()
            .is_some_and(|line| !line.glyphs.is_empty() || line.fill.is_some());
        if self.containers.is_empty() && after_block {
            self.out.push(Line::blank());
        }
    }

    /// What starts a row inside the open containers: a quote's bar, an
    /// item's marker on its first row and its width in spaces after.
    fn prefix(&mut self, first: bool) -> Vec<Glyph> {
        let mut out = Vec::new();
        for container in &mut self.containers {
            match container {
                Container::Quote(bar) => out.extend(bar.iter().cloned()),
                Container::Item {
                    marker,
                    spaces,
                    used,
                } => {
                    if first && !*used {
                        *used = true;
                        out.extend(marker.iter().cloned());
                    } else {
                        out.extend(spaces.iter().cloned());
                    }
                }
            }
        }
        out
    }

    /// The block read so far goes to the page, wrapped.
    fn flush(&mut self) {
        if self.inline.is_empty() {
            return;
        }
        let inline = std::mem::take(&mut self.inline);
        let first = self.prefix(true);
        let rest = self.prefix(false);
        let room = self.width.saturating_sub(width(&first)).max(1);
        for (at, row) in wrap(inline, room).into_iter().enumerate() {
            let mut line = if at == 0 { first.clone() } else { rest.clone() };
            line.extend(row);
            self.out.push(Line::of(line));
        }
    }

    fn event(&mut self, event: Event<'_>, src: u32) {
        if self.fence.is_some() {
            match event {
                Event::Text(text) => self.code(&text, src),
                Event::End(TagEnd::CodeBlock) => self.fenced(),
                _ => {}
            }
            return;
        }
        match event {
            Event::Start(tag) => self.start(tag, src),
            Event::End(tag) => self.end(tag),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                let ink = self.ink();
                self.inline.extend(glyphs(&text, ink, src));
            }
            Event::Code(text) => {
                let ink = Ink::text().on(INK, 0.1);
                self.inline
                    .extend(glyphs(&text, ink, src.saturating_add(1)));
            }
            Event::SoftBreak => self.inline.extend(glyphs(" ", self.base, src)),
            Event::HardBreak => self.inline.extend(glyphs("\n", self.base, src)),
            Event::Rule => {
                self.flush();
                self.gap();
                self.out.push(Line::of(glyphs(
                    &"─".repeat(self.width),
                    Ink::of(INK, 0.12),
                    src,
                )));
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "☑ " } else { "☐ " };
                self.inline.extend(glyphs(mark, Ink::faint(), src));
            }
            // Math and footnotes are not read: their options are never set.
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>, src: u32) {
        match tag {
            Tag::Paragraph => {
                self.flush();
                self.gap();
            }
            Tag::Table(aligns) => {
                self.flush();
                self.gap();
                self.table = Some(Table {
                    aligns,
                    rows: Vec::new(),
                    head: 0,
                });
            }
            Tag::Heading { .. } => {
                self.flush();
                self.gap();
                self.heading = true;
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.gap();
                let held = self.containers.len() < MAX_DEPTH;
                self.container_marks.push(held);
                if held {
                    self.containers
                        .push(Container::Quote(glyphs("▎ ", Ink::faint(), 0)));
                }
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.gap();
                // Where its code sits: after the bars of what holds it, and
                // two cells in from the surface it sits on.
                let from = width(&self.prefix(false));
                let to = self.width;
                self.fence = Some(Fence {
                    language,
                    src,
                    opened: false,
                    text: String::new(),
                    prev: None,
                    off: 0,
                    from,
                    to,
                    room: to.saturating_sub(from + 4),
                    quote: Open::default(),
                });
            }
            Tag::List(first) => {
                self.flush();
                self.gap();
                let held = self.lists.len() < MAX_DEPTH && self.containers.len() < MAX_DEPTH;
                self.list_marks.push(held);
                if held {
                    self.lists.push(first);
                }
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    _ => "• ".to_string(),
                };
                let held = self.containers.len() < MAX_DEPTH;
                self.container_marks.push(held);
                if held {
                    let marker = glyphs(&marker, Ink::faint(), src);
                    let spaces = glyphs(&" ".repeat(width(&marker)), Ink::faint(), 0);
                    self.containers.push(Container::Item {
                        marker,
                        spaces,
                        used: false,
                    });
                }
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::TableHead => {
                self.bold += 1;
                self.row();
            }
            Tag::Link { .. } => self.link += 1,
            Tag::TableRow => self.row(),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.inline);
                if let Some(row) = self.table.as_mut().and_then(|table| table.rows.last_mut()) {
                    row.push(cell);
                }
            }
            TagEnd::Table => self.tabled(),
            TagEnd::Heading(_) => {
                self.flush();
                self.heading = false;
            }
            TagEnd::BlockQuote(_) | TagEnd::Item => {
                self.flush();
                if self.container_marks.pop().unwrap_or(false) {
                    self.containers.pop();
                }
            }
            TagEnd::List(_) => {
                self.flush();
                if self.list_marks.pop().unwrap_or(false) {
                    self.lists.pop();
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::TableHead => {
                self.bold = self.bold.saturating_sub(1);
                if let Some(table) = &mut self.table {
                    table.head = table.rows.len();
                }
            }
            TagEnd::Link => self.link = self.link.saturating_sub(1),
            _ => {}
        }
    }

    /// A row of the table being read starts.
    fn row(&mut self) {
        if let Some(table) = &mut self.table {
            table.rows.push(Vec::new());
        }
    }

    /// The table read: its rows, their columns aligned. Where the page is
    /// too narrow for its columns, each row is a line of its cells.
    fn tabled(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        let first = self.prefix(true);
        let rest = self.prefix(false);
        let room = self.width.saturating_sub(width(&first)).max(1);
        let rows = table_rows(&table, room).unwrap_or_else(|| {
            let between = || glyphs(" │ ", Ink::faint(), 0);
            table
                .rows
                .iter()
                .flat_map(|row| {
                    let mut line = Vec::new();
                    for (at, cell) in row.iter().enumerate() {
                        if at > 0 {
                            line.extend(between());
                        }
                        line.extend(cell.iter().cloned());
                    }
                    wrap(line, room)
                })
                .collect()
        });
        for (at, row) in rows.into_iter().enumerate() {
            let mut line = if at == 0 { first.clone() } else { rest.clone() };
            line.extend(row);
            self.out.push(Line::of(line));
        }
    }

    /// The language band of the fence being read and the surface its code sits
    /// on, the page's width: they come with its first line, which is where the
    /// block's bytes are known.
    fn fence_open(&mut self, src: u32) {
        let Some(fence) = self.fence.as_mut() else {
            return;
        };
        if fence.opened {
            return;
        }
        fence.opened = true;
        fence.src = src;
        let (from, to) = (fence.from, fence.to);
        // Its language on a band; then, as under every title, a row before the code.
        if !fence.language.is_empty() {
            let label = glyphs(&fence.language, Ink::faint(), fence.src);
            self.out
                .push(Line::at(from + 2, label).on(code_head(), from, to));
        }
        self.out.push(Line::surface(code(), from, to));
    }

    /// A line of the fence being read: its rows go to the page as it is whole,
    /// so that a block still being written costs the lines that came.
    fn code(&mut self, text: &str, src: u32) {
        if self.fence.as_ref().is_none_or(|fence| fence.room == 0) {
            return;
        }
        self.fence_open(src);
        let Some(fence) = self.fence.as_mut() else {
            return;
        };
        fence.text.push_str(text);
        // Everything before the line still being written is whole, and the one
        // before that is read whole with it: the last line of the block is
        // laid out with the fence's closing row.
        let Some(last) = fence.text.rfind('\n') else {
            return;
        };
        let rest = fence.text.split_off(last + 1);
        let whole = std::mem::replace(&mut fence.text, rest);
        for line in whole.split_inclusive('\n') {
            let body = line.strip_suffix('\n').unwrap_or(line);
            let at = fence
                .src
                .saturating_add(u32::try_from(fence.off).unwrap_or(u32::MAX));
            fence.off += line.len();
            if let Some((was, prev)) = fence.prev.replace((at, body.to_string())) {
                code_rows(fence, &mut self.out, was, &prev);
            }
        }
    }

    /// The fenced block read: its last line, then the surface under its code.
    fn fenced(&mut self) {
        let Some(fence) = self.fence.take() else {
            return;
        };
        if fence.room == 0 {
            return;
        }
        let (from, to, src) = (fence.from, fence.to, fence.src);
        self.fence = Some(fence);
        // A block of nothing is read with no line at all: its band and its
        // surface come with its end, and a row of no code under them.
        self.fence_open(src);
        let Some(fence) = self.fence.as_mut() else {
            return;
        };
        let had = fence.prev.is_some();
        if let Some((at, prev)) = fence.prev.take() {
            code_rows(fence, &mut self.out, at, &prev);
        }
        // The line its newline never came for: nothing of it when the block
        // ended on one and had lines before.
        let last = std::mem::take(&mut fence.text);
        let at = fence
            .src
            .saturating_add(u32::try_from(fence.off).unwrap_or(u32::MAX));
        if !last.is_empty() || !had {
            code_rows(fence, &mut self.out, at, &last);
        }
        self.out.push(Line::surface(code(), from, to));
    }
}

/// One whole line of a fence's code goes to the page: its glyphs, coloured the
/// way this terminal colours code, on the surface the block sits on, as many
/// rows as the page is narrow. `at` is its first byte in the text.
fn code_rows(fence: &mut Fence, out: &mut Vec<Line>, at: u32, line: &str) {
    let coloured = if matches!(fence.language.as_str(), "python" | "py") {
        python_line(line, at, &mut fence.quote)
    } else {
        glyphs(line, Ink::text(), at)
    };
    for row in wrap_hard(coloured, fence.room) {
        out.push(Line::at(fence.from + 2, row).on(code(), fence.from, fence.to));
    }
}

#[cfg(test)]
mod tests {
    use super::{healed, narrow, render};
    use crate::text::Ink;

    // Listed before the code: Python's power operator in a fenced block, in
    // an inline span and in plain prose; bold left open with words after it,
    // with a space after them, with nothing yet; half of a closing `**`; an
    // open inline span; a line above the last one.
    #[test]
    fn a_streaming_line_closes_its_bold_and_nothing_else() {
        for (streamed, shown) in [
            ("**bold", "**bold**"),
            ("**bold text ", "**bold text** "),
            (
                "- **docs.html** is the **heavy",
                "- **docs.html** is the **heavy**",
            ),
            ("a **b** c", "a **b** c"),
            ("text **", "text "),
            ("ends with *", "ends with "),
            ("**bold*", "**bold**"),
            ("2 ** 3", "2 ** 3"),
            ("```python\nx = 2 **", "```python\nx = 2 **"),
            ("`a ** b` and **c", "`a ** b` and **c**"),
            ("`2 **", "`2 **"),
            ("**a\nb", "**a\nb"),
            ("", ""),
        ] {
            assert_eq!(healed(streamed), shown, "{streamed:?}");
        }
    }

    // Listed before the code, how a table can fail: a row runs past the
    // page (long cells, many columns, wide characters); its columns do not
    // line up from row to row (an empty cell, a row with fewer cells than
    // the head or more, a cell on several rows, a wide character in it);
    // a narrowed column loses words; a column set to the right or the
    // centre is padded by characters instead of cells; a page too narrow
    // for the columns panics or loses the table; the head has no rule, or
    // one wider than the table.
    fn shown(text: &str, wide: usize) -> Vec<String> {
        render(text, wide, Ink::text())
            .iter()
            .map(|line| {
                let mut row = String::new();
                for glyph in &line.glyphs {
                    row.push(glyph.ch);
                    row.push_str(glyph.more.as_deref().unwrap_or(""));
                }
                format!("{}{row}", " ".repeat(usize::from(line.x)))
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    const TABLE: &str = "| Page | On disk | Note |\n|:--|--:|:-:|\n| docs.html | 13,794 B | heavy |\n| 漢字.html | 30 B | |\n| a | 1 B | ok | extra |\n| lone |\n";

    #[test]
    fn a_table_lines_its_columns_up() {
        assert_eq!(
            shown(TABLE, 60),
            [
                "Page         On disk   Note",
                "────────────────────────────",
                "docs.html   13,794 B   heavy",
                "漢字.html       30 B",
                "a                1 B    ok",
                "lone",
            ]
        );
    }

    #[test]
    fn a_table_fits_the_page_and_keeps_its_words() {
        let long = "| Name | What it does |\n|---|---|\n| fetch | A page's bytes over HTTP, and the milliseconds it took to come back |\n| 漢字かな | wide ones |\n";
        for text in [TABLE, long] {
            // Its characters, whatever their order: a cell on several rows is read across the others.
            let words = |rows: &[String]| -> Vec<char> {
                let mut all: Vec<char> = rows
                    .concat()
                    .chars()
                    .filter(|ch| !ch.is_whitespace() && !"─│|:-".contains(*ch))
                    .collect();
                all.sort_unstable();
                all
            };
            let whole = words(&shown(text, 200));
            for wide in 1..70 {
                let rows = shown(text, wide);
                for row in &rows {
                    let cells = unicode_width::UnicodeWidthStr::width(row.as_str());
                    assert!(cells <= wide, "{wide} cells: {row:?} takes {cells}");
                }
                if wide >= 8 {
                    assert_eq!(words(&rows), whole, "{wide} cells: words were lost");
                }
            }
        }
        // Narrowed, a cell goes on under itself, in its column.
        assert_eq!(
            shown(long, 30),
            [
                "Name       What it does",
                "──────────────────────────────",
                "fetch      A page's bytes over",
                "           HTTP, and the",
                "           milliseconds it",
                "           took to come back",
                "漢字かな   wide ones",
            ]
        );
    }

    // How narrowing a table's columns can fail: a cell wider than the
    // page taken one cell at a time (a loop per cell of the widest
    // column), tied widest columns narrowed in the wrong order, columns
    // at the narrowest taken below it, a table that cannot fit anyway.
    #[test]
    fn columns_narrow_by_levels_not_one_cell_at_a_time() {
        let mut widths = [1_000_000, 5];
        assert!(narrow(&mut widths, 20));
        assert_eq!(widths, [15, 5]);
        let mut widths = [10, 10, 10];
        assert!(narrow(&mut widths, 25));
        assert_eq!(widths, [9, 8, 8]);
        let mut widths = [20, 12, 5];
        assert!(narrow(&mut widths, 28));
        assert_eq!(widths, [12, 11, 5]);
        let mut widths = [3, 10];
        assert!(narrow(&mut widths, 10));
        assert_eq!(widths, [3, 7], "a column under the narrowest stays under");
        let mut widths = [10, 10];
        assert!(!narrow(&mut widths, 5));
        assert_eq!(widths, [10, 10], "what cannot fit is left as it was");
        let mut widths = [4, 4];
        assert!(narrow(&mut widths, 8));
        assert_eq!(widths, [4, 4]);
    }

    // How deep nesting can fail: a quote or list inside itself a
    // thousand times makes every row's prefix a thousand bars (and the
    // row wider than the page), or the renderer dies on the way down.
    // Past the depth drawn, the words still show, flattened.
    #[test]
    fn deeply_nested_containers_flatten_and_the_words_show() {
        let quoted = format!("{}deep words here{}", ">".repeat(500), "");
        let rows = shown(&quoted, 80);
        let joined = rows.concat();
        assert!(
            joined.replace(['▎', ' '], "").contains("deepwordshere"),
            "the words show, flattened: {rows:?}"
        );
        assert!(
            rows.iter()
                .all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= 80),
            "no row is wider than the page: {rows:?}"
        );
        let nested = (0..200).map(|depth| format!("{}- item{depth}\n", "  ".repeat(depth))).collect::<String>();
        let rows = shown(&nested, 80);
        let joined = rows.concat();
        assert!(
            joined.replace(' ', "").contains("item199"),
            "the innermost item shows: {rows:?}"
        );

        // A huge cell narrows by arithmetic and still fits the page.
        let table = format!("| A | B |\n|---|---|\n| {} | x |\n", "w".repeat(100_000));
        let rows = shown(&table, 40);
        assert!(
            rows.iter()
                .all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= 40),
            "the table fits: {} rows", rows.len()
        );
    }
}
