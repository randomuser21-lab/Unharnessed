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
    if in_fence(text) {
        return text.into();
    }
    let start = text.rfind('\n').map_or(0, |at| at + 1);
    let whole = &text[start..];
    // A lone trailing star is half of a `**` to come and is taken away, unless
    // it stands in a code span still open (or is escaped), where it is text.
    let line = match whole.strip_suffix('*') {
        Some(rest) if !rest.ends_with('*') => {
            let (_, in_code, escaped) = scan_line(whole);
            if in_code || escaped { whole } else { rest }
        }
        _ => whole,
    };
    let (open, _, _) = scan_line(line);
    // Where bold opened and did not close, outside inline code: a run before a
    // word opens, a run after one closes.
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

/// Whether `text` ends inside a fenced code block: a fence line is three or
/// more backticks or tildes, after any blockquote bars, list markers and
/// indent; the closing fence is the same mark, at least as long, with
/// nothing after it. Fences open and close in the text as streamed so far.
fn in_fence(text: &str) -> bool {
    let mut fence: Option<(char, usize)> = None;
    for raw in text.lines() {
        let mut line = raw;
        loop {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix('>') {
                line = rest.strip_prefix(' ').unwrap_or(rest);
            } else if let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| trimmed.strip_prefix("+ "))
            {
                line = rest;
            } else {
                line = trimmed;
                break;
            }
        }
        let Some(mark) = line.chars().next().filter(|ch| matches!(ch, '`' | '~')) else {
            continue;
        };
        let run = line.chars().take_while(|ch| *ch == mark).count();
        if run < 3 {
            continue;
        }
        let after = &line[run..];
        match fence {
            None => fence = Some((mark, run)),
            Some((open, at_least)) if open == mark && run >= at_least && after.trim().is_empty() => {
                fence = None;
            }
            Some(_) => {}
        }
    }
    fence.is_some()
}

/// One streaming line scanned as prose: where a `**` run opened bold and no
/// run after a word closed it, whether a code span is still open at its end,
/// and whether its last character stood escaped. A code span opens on a run
/// of backticks and closes only on a run of the same length, so a span of
/// two holds `**` as text; a backslash escapes the next character.
fn scan_line(line: &str) -> (Option<usize>, bool, bool) {
    let mut open: Option<usize> = None;
    let mut code: Option<usize> = None;
    let mut before = ' ';
    let mut escaped = false;
    let mut last_escaped = false;
    let mut chars = line.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if escaped {
            escaped = false;
            last_escaped = true;
            before = ch;
            continue;
        }
        last_escaped = false;
        match ch {
            '\\' => escaped = true,
            '`' => {
                let mut run = 1;
                while chars.peek().is_some_and(|next| next.1 == '`') {
                    chars.next();
                    run += 1;
                }
                match code {
                    None => code = Some(run),
                    Some(opened) if opened == run => code = None,
                    Some(_) => {}
                }
            }
            '*' if code.is_none() && chars.peek().is_some_and(|next| next.1 == '*') => {
                chars.next();
                let opens = chars.peek().is_none_or(|next| !next.1.is_whitespace());
                if opens && open.is_none() {
                    open = Some(at);
                } else if !before.is_whitespace() {
                    open = None;
                }
                before = '*';
                continue;
            }
            _ => {}
        }
        before = ch;
    }
    (open, code.is_some(), last_escaped)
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

/// `glyphs` cut to at most `budget` cells, whole glyphs only: a container
/// prefix wider than the page must not swallow the words after it.
fn prefix_cells(glyphs: &[Glyph], budget: usize) -> Vec<Glyph> {
    let mut out = Vec::new();
    let mut used = 0;
    for glyph in glyphs {
        let cells = usize::from(glyph.width);
        if used + cells > budget {
            break;
        }
        used += cells;
        out.push(glyph.clone());
    }
    out
}

/// Where an `acp` opener or closer stands in `text`, either spelling (the
/// spaced one arrives as plain text, never as Html): the byte it opens at
/// and, for a closer, the byte just past its `>`.
fn acp_at(text: &str, closer: bool) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(found) = text[from..].find('<') {
        let at = from + found;
        let after_bracket = &text[at + 1..];
        let mut rest = after_bracket.trim_start_matches(' ');
        if closer {
            match rest.strip_prefix('/') {
                Some(stripped) => rest = stripped.trim_start_matches(' '),
                None => {
                    from = at + 1;
                    continue;
                }
            }
        }
        let Some(name) = rest.strip_prefix("acp") else {
            from = at + 1;
            continue;
        };
        let boundary = name
            .chars()
            .next()
            .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '>' | '/'));
        if !boundary {
            from = at + 1;
            continue;
        }
        let name_end = text.len() - name.len();
        if closer {
            let tail = text[name_end..].trim_start_matches(' ');
            // `tail` is a suffix of `text`: just past its `>` is its start + 1.
            match tail.strip_prefix('>') {
                Some(_) => return Some((at, text.len() - tail.len() + 1)),
                None => {
                    from = at + 1;
                    continue;
                }
            }
        }
        return Some((at, name_end));
    }
    None
}

/// `text` with every `acp` tag in it taken out, the reference between its
/// opener and closer included, where a tag opens in this piece or one
/// before it (`open` carries that state): a variant the scan upstream did
/// not take whole must not reach the screen either. A tag still opening at
/// the piece's end holds back the rest of the piece.
fn without_acp<'a>(text: &'a str, open: &mut bool) -> std::borrow::Cow<'a, str> {
    if !*open && !text.contains('<') {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        if *open {
            match acp_at(rest, true) {
                Some((_, past)) => {
                    *open = false;
                    rest = &rest[past..];
                }
                None => break,
            }
        }
        match acp_at(rest, false) {
            Some((at, _)) => {
                out.push_str(&rest[..at]);
                *open = true;
                rest = &rest[at..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out.into()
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
    strike: u32,
    /// Inside a raw `acp` tag the parser left as Html/Text: its reference
    /// text is metadata, not prose, and is not drawn.
    acp_open: bool,
    /// A lone `<` text piece held back: the parser gives it its own piece,
    /// so whether an `acp` tag starts is only known at the next one. Its
    /// ink and byte are kept to draw it plain when no tag follows.
    maybe_acp: bool,
    held_src: u32,
    held_ink: Ink,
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
            strike: 0,
            acp_open: false,
            maybe_acp: false,
            held_src: 0,
            held_ink: Ink::text(),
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
        // A prefix wider than the page is cut, never the words after it:
        // two cells are left at least, so a wide glyph still fits a row.
        let first = prefix_cells(&self.prefix(true), self.width.saturating_sub(2));
        let rest = prefix_cells(&self.prefix(false), self.width.saturating_sub(2));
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
        if self.maybe_acp && !matches!(event, Event::Text(_)) {
            self.maybe_acp = false;
            if !self.acp_open {
                let mut held = glyphs("<", self.held_ink, self.held_src);
                self.struck(&mut held);
                self.inline.extend(held);
            }
        }
        match event {
            Event::Start(tag) => self.start(tag, src),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                // A raw `acp` tag (either spelling) is harness metadata: it
                // and its reference are not prose, wherever it stands.
                if self.maybe_acp {
                    // The held `<` and this piece decide together; drawn
                    // with this piece's ink and byte, a byte's difference
                    // of timing no eye can see.
                    self.maybe_acp = false;
                    let combined = format!("<{text}");
                    let text = without_acp(&combined, &mut self.acp_open);
                    if !text.is_empty() {
                        let ink = self.ink();
                        let mut glyphs = glyphs(&text, ink, src);
                        self.struck(&mut glyphs);
                        self.inline.extend(glyphs);
                    }
                } else if text.as_ref() == "<" {
                    // Held whether or not a tag is open: after an opener
                    // this `<` may be its closer's, decided at the next piece.
                    self.maybe_acp = true;
                    self.held_src = src;
                    self.held_ink = self.ink();
                } else {
                    let text = without_acp(&text, &mut self.acp_open);
                    if !text.is_empty() {
                        let ink = self.ink();
                        let mut glyphs = glyphs(&text, ink, src);
                        self.struck(&mut glyphs);
                        self.inline.extend(glyphs);
                    }
                }
            }
            // Raw Html is not prose: its tags are dropped and the text
            // between them arrives as Text. A break becomes a space; an
            // `acp` tag holds back its reference until its closer.
            Event::Html(text) | Event::InlineHtml(text) => self.html(&text, src),
            Event::Code(text) => {
                let ink = Ink::text().on(INK, 0.1);
                let mut glyphs = glyphs(&text, ink, src.saturating_add(1));
                self.struck(&mut glyphs);
                self.inline.extend(glyphs);
            }
            Event::SoftBreak => self.inline.extend(glyphs(" ", self.base, src)),
            Event::HardBreak => self.inline.extend(glyphs("\n", self.base, src)),
            Event::Rule => {
                self.flush();
                self.gap();
                let bar = self.prefix(false);
                let used = width(&bar);
                let mut line = prefix_cells(&bar, self.width);
                if used < self.width {
                    line.extend(glyphs(
                        &"─".repeat(self.width - used),
                        Ink::of(INK, 0.12),
                        src,
                    ));
                }
                self.out.push(Line::of(line));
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
            Tag::Strikethrough => self.strike += 1,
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
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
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

    /// A raw Html piece: dropped, save a break as a space and an `acp` tag,
    /// which holds back its reference text until its closer arrives.
    fn html(&mut self, text: &str, src: u32) {
        let trimmed = text.trim_start();
        let inner = trimmed.strip_prefix('<').unwrap_or(trimmed).trim_start();
        let (closing, name_src) = match inner.strip_prefix('/') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, inner),
        };
        let name_end = name_src
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '>' | '/'))
            .unwrap_or(name_src.len());
        let name = &name_src[..name_end];
        if name.eq_ignore_ascii_case("acp") {
            if closing {
                self.acp_open = false;
            } else if !trimmed.trim_end().ends_with("/>") {
                self.acp_open = true;
            }
        } else if name.eq_ignore_ascii_case("br") && !self.acp_open {
            self.inline.extend(glyphs(" ", self.base, src));
        }
    }

    /// Struck text: a combining long stroke over each glyph, the one mark
    /// of strikethrough the screen's inks have no word for.
    fn struck(&self, glyphs: &mut [Glyph]) {
        if self.strike == 0 {
            return;
        }
        for glyph in glyphs.iter_mut() {
            if glyph.width == 0 || glyph.ch == ' ' {
                continue;
            }
            let mut more = glyph.more.as_deref().unwrap_or_default().to_string();
            more.push('\u{336}');
            glyph.more = Some(more.into());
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
        let first = prefix_cells(&self.prefix(true), self.width.saturating_sub(2));
        let rest = prefix_cells(&self.prefix(false), self.width.saturating_sub(2));
        let room = self.width.saturating_sub(width(&first)).max(1);
        let rows = table_rows(&table, room).unwrap_or_else(|| {
            // Too narrow for aligned columns: a cell a line (wrapped in the
            // room it has, wide glyphs kept), and the head's rule kept.
            let src = table
                .rows
                .iter()
                .take(table.head)
                .flat_map(|row| row.iter())
                .flat_map(|cell| cell.iter())
                .last()
                .map_or(0, |glyph| glyph.src);
            let mut out = Vec::new();
            for (at, row) in table.rows.iter().enumerate() {
                let cells: Vec<Vec<Glyph>> = if row.is_empty() {
                    vec![Vec::new()]
                } else {
                    row.clone()
                };
                for cell in cells {
                    out.extend(wrap(cell, room));
                }
                if at + 1 == table.head {
                    out.push(glyphs(&"─".repeat(room), Ink::of(INK, 0.14), src));
                }
            }
            out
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
            // No surface could hold the block (the page or its containers
            // leave it no room): its words still show, wrapped as prose,
            // after its language when it has one.
            if let Some(fence) = self.fence.as_mut() {
                if !fence.opened {
                    fence.opened = true;
                    if !fence.language.is_empty() {
                        let language = std::mem::take(&mut fence.language);
                        self.inline
                            .extend(glyphs(&format!("{language}\n"), Ink::faint(), src));
                    }
                }
            } else {
                return;
            }
            if self.fence.is_some() {
                self.inline.extend(glyphs(text, Ink::text(), src));
            }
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
            self.flush();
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

    // The fences and spans the first list had not named: a tilde fence, a
    // fence in a quote or a list, a star still inside an open code span, a
    // two-backtick span holding `**`, an escaped backtick.
    #[test]
    fn a_streaming_line_keeps_its_code_whole() {
        for (streamed, shown) in [
            ("~~~\nx = **", "~~~\nx = **"),
            ("~~~python\nx = 2 *", "~~~python\nx = 2 *"),
            ("> ```\n> x = **", "> ```\n> x = **"),
            ("- ```\ncode *", "- ```\ncode *"),
            ("`code *", "`code *"),
            ("``a ** b`` and **c", "``a ** b`` and **c**"),
            ("``unclosed **", "``unclosed **"),
            ("\\` **c", "\\` **c**"),
        ] {
            assert_eq!(healed(streamed), shown, "{streamed:?}");
        }
    }


    // Raw Html and a variant `acp` tag the scan upstream did not take whole
    // (no `type`, or either spelling) must not show: the tags, a comment,
    // and the reference between an `acp` opener and its closer are not
    // prose, while the words between other tags are.
    #[test]
    fn raw_html_and_a_variant_acp_tag_are_not_prose() {
        for text in [
            "before <acp tokens=\"9\">m00007</acp> after <b>bold</b> <!-- note --> end",
            "before < acp tokens=\"9\">m00007< /acp> after end",
        ] {
            let rows = shown(text, 80);
            let joined = rows.concat();
            assert!(!joined.contains("acp"), "{text:?}: {rows:?}");
            assert!(!joined.contains("m00007"), "{text:?}: {rows:?}");
            assert!(!joined.contains("note"), "{text:?}: {rows:?}");
            assert!(joined.contains("before"), "{text:?}: {rows:?}");
            assert!(joined.contains("after"), "{text:?}: {rows:?}");
            assert!(joined.contains("end"), "{text:?}: {rows:?}");
        }
        let joined = shown("a <b>bold</b> word", 80).concat();
        assert!(joined.contains("bold") && joined.contains("word"), "{joined:?}");
    }

    // A prefix wider than the page, a fence the page cannot hold, a rule in
    // a quote, struck text and a table too narrow for columns: the words
    // show, inside the width, with their marks.
    #[test]
    fn narrow_pages_keep_their_words() {
        let quoted = format!("{}deep words here", ">".repeat(32));
        let rows = shown(&quoted, 40);
        let joined = rows.concat();
        assert!(
            joined.replace(['\u{258e}', ' '], "").contains("deepwordshere"),
            "the words show past the prefix: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= 40),
            "no row is wider than the page: {rows:?}"
        );

        let rows = shown("```rust\nlet x = 1;\n```\nafter", 4);
        let joined = rows.concat();
        assert!(joined.contains("let"), "the code shows unfenced: {rows:?}");
        assert!(joined.contains("after"), "the prose after shows: {rows:?}");

        let rows = shown("> before\n\n> ---\n\n> after", 20);
        assert!(
            rows.iter().any(|row| row.starts_with("\u{258e} \u{2500}")),
            "the rule keeps its bar: {rows:?}"
        );

        let rows = shown("a ~~gone~~ b", 20);
        let joined = rows.concat();
        assert!(joined.replace('\u{336}', "").contains("gone"), "{rows:?}");
        assert!(joined.contains('\u{336}'), "struck: {rows:?}");

        let wide = "> | A | B | C | D |\n> |---|---|---|---|\n> | \u{6f22}\u{5b57} | x | y | z |";
        let rows = shown(wide, 12);
        let joined = rows.concat();
        assert!(joined.contains("\u{6f22}\u{5b57}"), "wide cells kept: {rows:?}");
        assert!(
            rows.iter().any(|row| row.contains("\u{2500}")),
            "the head rule kept: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= 12),
            "no row is wider than the page: {rows:?}"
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
