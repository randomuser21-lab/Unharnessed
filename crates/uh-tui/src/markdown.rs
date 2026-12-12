//! The agent's text: Markdown as rows of the page. Paragraphs, headings,
//! emphasis, inline code, lists, quotes, rules, fenced code and tables, their
//! columns aligned. Every glyph remembers the byte of the
//! text it renders, so the streaming wave can time it.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::cell::python;
use crate::line::Line;
use crate::text::{glyphs, width, wrap, wrap_hard, Glyph, Ink};
use crate::theme::{code, code_head, INK};
use crate::view::LEAVES;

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
    // Where bold opened and did not close, outside inline code.
    let mut open = None;
    let mut code = false;
    let mut chars = line.char_indices().peekable();
    let mut before = ' ';
    while let Some((at, ch)) = chars.next() {
        if ch == '`' {
            code = !code;
        } else if ch == '*' && !code && chars.peek().is_some_and(|next| next.1 == '*') {
            chars.next();
            // Before a word, it opens; at the line's end, its word is still to come.
            let opens = chars.peek().is_none_or(|next| !next.1.is_whitespace());
            match open {
                None if opens => open = Some(at),
                Some(_) if !before.is_whitespace() => open = None,
                _ => {}
            }
        }
        before = ch;
    }
    let kept = start + line.len();
    let Some(open) = open else {
        return if kept == text.len() {
            text.into()
        } else {
            text[..kept].to_string().into()
        };
    };
    let said = line.trim_end();
    let mut out = text[..start].to_string();
    if said.len() <= open + 2 {
        // Nothing after the asterisks yet.
        out.push_str(&line[..open]);
    } else {
        out.push_str(said);
        out.push_str("**");
        out.push_str(&line[said.len()..]);
    }
    out.into()
}

/// What a block sits in.
#[derive(Clone)]
enum Container {
    Quote,
    /// A list's item: its marker, until the item's first row took it.
    Item {
        marker: Vec<Glyph>,
        used: bool,
    },
}

/// A fenced block being read.
#[derive(Clone)]
struct Fence {
    language: String,
    text: String,
    src: u32,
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
    let mut used: usize = widths.iter().sum();
    while used > budget {
        let widest = (0..columns).max_by_key(|at| widths[*at])?;
        if widths[widest] <= COLUMN_LEAST {
            return None;
        }
        widths[widest] -= 1;
        used -= 1;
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
                let text = cell.get(line).cloned().unwrap_or_default();
                let pad = widths[column].saturating_sub(width(&text));
                let before = match table.aligns.get(column) {
                    Some(Alignment::Right) => pad,
                    Some(Alignment::Center) => pad / 2,
                    _ => 0,
                };
                glyphs.extend_from_slice(space(before));
                glyphs.extend(text);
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
    /// Each open list's next number; `None` for bullets.
    lists: Vec<Option<u64>>,
    fence: Option<Fence>,
    table: Option<Table>,
}

/// How many pages are kept, and how many bytes of text they may hold between
/// them: enough for the answer of a turn as it streams, and no more, so a long
/// conversation cannot grow this without end.
const KEPT_PAGES: usize = 32;
const KEPT_BYTES: usize = 1 << 20;

/// What a kept page is looked up by: its text, its width, and the ink it is
/// drawn in. The ink holds floats, so it is keyed by their bits.
type Key = (String, usize, InkKey);

/// A page is the same text at the same width in the same ink; `Ink` carries
/// floats, which are not `Hash`, so it is hashed by their bits while still
/// compared by value.
#[derive(Clone, Copy)]
struct InkKey(Ink);

impl PartialEq for InkKey {
    fn eq(&self, other: &InkKey) -> bool {
        self.0 == other.0
    }
}

impl Eq for InkKey {}

impl Hash for InkKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.rgb.0.hash(state);
        self.0.rgb.1.hash(state);
        self.0.rgb.2.hash(state);
        self.0.alpha.to_bits().hash(state);
        self.0.bold.hash(state);
        self.0.italic.hash(state);
        self.0.underline.hash(state);
        match self.0.bg {
            Some((rgb, alpha)) => {
                true.hash(state);
                rgb.0.hash(state);
                rgb.1.hash(state);
                rgb.2.hash(state);
                alpha.to_bits().hash(state);
            }
            None => false.hash(state),
        }
    }
}

struct KeptPage {
    lines: Vec<Line>,
    /// Each row's alpha before the leaves dimmed it.
    plain: Vec<f32>,
}

/// The pages rendered lately. A turn of a long conversation is looked at
/// again and again at the same width, and a frame keeps only what moved: those
/// pages are kept, and the ones the newest pushes out are the oldest. The one
/// text that does not come here is the answer still streaming: it is not the
/// same text twice, and [`Pages::streaming`] lays it out as it grows.
#[derive(Default)]
pub(crate) struct Pages {
    /// The pages kept, by what they are looked up by.
    kept: HashMap<Key, KeptPage>,
    /// The keys in the order they were kept, oldest first. A page looked up
    /// again leaves its key behind here; such a key, met when the oldest are
    /// pushed out, is one no page is kept for any more.
    order: VecDeque<Key>,
    bytes: usize,
    /// What the last page kept was drawn with, beside its own ink: the rows
    /// under the message being changed are dimmed, and a page kept for them is
    /// kept with that on.
    leaves: usize,
    /// The page of the answer that is still streaming, kept across frames as
    /// it grows, and the turn and item it is the answer of.
    growing: Growing,
    growing_for: Option<(usize, usize)>,
}

impl Pages {
    /// The pages kept are to be drawn with their last `leaves` rows dimmed, as
    /// the turn they belong to draws them.
    pub(crate) fn leave(&mut self, leaves: usize) {
        if self.leaves == leaves {
            return;
        }
        self.leaves = leaves;
        for page in self.kept.values_mut() {
            for (line, plain) in page.lines.iter_mut().zip(&page.plain) {
                line.alpha = *plain;
            }
            dim(&mut page.lines, leaves);
        }
    }

    /// The page kept for `key`, let go of so the one that comes back is held
    /// alone; `None` when none is.
    fn take(&mut self, key: &Key) -> Option<KeptPage> {
        self.kept.remove(key)
    }

    /// A page kept for `key`, the oldest pushed out to make it room.
    fn keep(&mut self, key: Key, page: KeptPage) {
        while self.kept.len() >= KEPT_PAGES || self.bytes + key.0.len() > KEPT_BYTES {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            // A key met here may be one a page looked up again left behind, with
            // no page kept for it: then there is nothing to push out.
            if self.kept.remove(&old).is_some() {
                self.bytes -= old.0.len();
            }
        }
        self.bytes += key.0.len();
        self.kept.insert(key.clone(), page);
        self.order.push_back(key);
        // Drop the keys of pages no longer kept, so the order cannot grow without end.
        if self.order.len() > 4 * KEPT_PAGES {
            self.order.retain(|key| self.kept.contains_key(key));
        }
    }

    /// The rows of the text of `at` (a turn and one of its items) that is
    /// still streaming: laid out again at each frame as it grows, from what
    /// the frame before it laid out, so a long answer costs what came and not
    /// what it is. Another turn or item starts it again.
    pub(crate) fn streaming(
        &mut self,
        at: (usize, usize),
        text: &str,
        width: usize,
        base: Ink,
    ) -> Vec<Line> {
        if self.growing_for != Some(at) {
            self.growing = Growing::default();
            self.growing_for = Some(at);
        }
        let mut lines = self.growing.lines(text, width, base);
        dim(&mut lines, self.leaves);
        lines
    }

    /// How many pages are kept, and how many bytes of text they hold.
    #[cfg(test)]
    pub(super) fn held(&self) -> (usize, usize) {
        (self.kept.len(), self.bytes)
    }

    /// Whether every page kept is shorter than `len` bytes of text.
    #[cfg(test)]
    pub(super) fn all_shorter_than(&self, len: usize) -> bool {
        self.kept.keys().all(|(text, ..)| text.len() < len)
    }
}

/// `text` as rows of at most `width` cells, in `base` ink.
#[must_use]
pub(crate) fn render(text: &str, width: usize, base: Ink) -> Vec<Line> {
    render_kept(text, width, base, None)
}

/// `render`, with the pages of `pages` looked in first and the new one kept
/// there. A page is the same text at the same width in the same ink, so what
/// comes back is what `render` would have given, to the glyph. A text still
/// growing does not come here: [`Pages::streaming`] lays it out as it goes.
#[must_use]
pub(crate) fn kept(pages: &mut Pages, text: &str, width: usize, base: Ink) -> Vec<Line> {
    render_kept(text, width, base, Some(pages))
}

fn render_kept(text: &str, width: usize, base: Ink, mut pages: Option<&mut Pages>) -> Vec<Line> {
    let leaves = pages.as_deref().map_or(0, |pages| pages.leaves);
    let key = || (text.to_string(), width, InkKey(base));
    let taken = pages.as_deref_mut().and_then(|pages| pages.take(&key()));
    // The page is let go of, so the one that comes back is held alone: the wave
    // and the rest draw on it.
    if let Some(page) = taken {
        return page.lines;
    }
    let mut lines = laid_out(text, width, base);
    let plain: Vec<f32> = lines.iter().map(|line| line.alpha).collect();
    dim(&mut lines, leaves);
    let Some(pages) = pages else {
        return lines;
    };
    if text.len() > KEPT_BYTES {
        return lines;
    }
    pages.leaves = leaves;
    pages.keep(
        key(),
        KeptPage {
            lines: lines.clone(),
            plain,
        },
    );
    lines
}

/// The last `leaves` rows of `lines` dimmed; none when there are none.
fn dim(lines: &mut [Line], leaves: usize) {
    if leaves == 0 {
        return;
    }
    let from = leaves.min(lines.len());
    for line in lines.iter_mut().skip(from) {
        line.alpha *= LEAVES;
    }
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
            lists: Vec::new(),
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

/// A text that is still growing, laid out as it goes: the rows of what was
/// already there are kept, with the renderer's state at the last block that is
/// whole, so a frame lays out only what came since the last one. What it gives
/// back is what [`laid_out`] gives of the whole text, row for row: the blocks
/// before that one are the page's own state, and what follows is read on a
/// copy of it, as the whole page would read it.
#[derive(Default)]
pub(crate) struct Growing(Option<Grown>);

struct Grown {
    /// How many bytes of the text `settled` accounts for: everything before
    /// the block the text is writing now.
    done: usize,
    /// The renderer as it stands at `done`, and the rows laid out so far.
    settled: Page,
    width: usize,
    ink: InkKey,
}

impl Growing {
    /// `text`'s rows, laying out only what came since the last call.
    pub(crate) fn lines(&mut self, text: &str, width: usize, base: Ink) -> Vec<Line> {
        // A text that shrank (a carriage return rewrote its line), another
        // width or another ink: nothing of it stands.
        let same = self.0.as_ref().is_some_and(|grown| {
            grown.width == width && grown.ink == InkKey(base) && text.len() >= grown.done
        });
        if !same {
            self.0 = Some(Grown {
                done: 0,
                settled: Page::new(width, base),
                width,
                ink: InkKey(base),
            });
        }
        let Some(grown) = self.0.as_mut() else {
            return laid_out(text, width, base);
        };
        // Where the text stops being whole: after its last blank line, and
        // never before what was settled the frame before — a text that added
        // no blank line has the same blocks whole as it had.
        let next = settle_at(text).map_or(grown.done, |at| at.max(grown.done));
        // Nothing is whole yet, or a block of the text runs across that
        // boundary (a list or a quote goes on after its blank line, a line of
        // `---` makes a heading of the paragraph before it): the page is laid
        // out whole, as it was before.
        if next == 0 || crosses(text, next) {
            self.0 = None;
            return laid_out(text, width, base);
        }
        let Grown { done, settled, .. } = grown;
        let mut tail: Option<Page> = None;
        // Whether the last settled row sits in the tail as the page it was
        // copied from: a block that starts after it needs it to decide its gap.
        let mut held = false;
        for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
            if range.end <= *done {
                continue;
            }
            let src = u32::try_from(range.start).unwrap_or(u32::MAX);
            if range.end <= next {
                settled.event(event, src);
                continue;
            }
            if let Some(tail) = &mut tail {
                tail.event(event, src);
                continue;
            }
            // The blocks after the settled ones are read on a copy of the
            // page as it stands, so that what is settled stays as it is.
            let mut copy = settled.clone();
            // Its rows are the settled ones, and they are in `settled`
            // still: only the last stays, for the gap a block starts after.
            held = copy.out.pop().is_some();
            copy.out.clear();
            if held {
                copy.out.extend(settled.out.last().cloned());
            }
            copy.event(event, src);
            tail = Some(copy);
        }
        *done = next;
        let mut out = settled.out.clone();
        if let Some(tail) = tail {
            out.extend(tail.out.into_iter().skip(usize::from(held)));
        }
        out
    }
}

/// Where the text stops being whole: just after the last blank line that is
/// not inside a code fence, which is where a block ends and the next one has
/// not begun. `None` before the first one.
fn settle_at(text: &str) -> Option<usize> {
    let mut fence = false;
    let mut last = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            fence = !fence;
        } else if !fence && line == "\n" {
            last = Some(at + 1);
        }
        at += line.len();
    }
    last
}

/// Whether an event of `text`'s parse runs across `at`: a block that starts
/// before it and ends after it (an item, a quote, a fence) makes the blocks
/// before it not whole after all.
fn crosses(text: &str, at: usize) -> bool {
    (Parser::new_ext(text, options()).into_offset_iter())
        .any(|(_, range)| range.start < at && range.end > at)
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
                Container::Quote => out.extend(glyphs("▎ ", Ink::faint(), 0)),
                Container::Item { marker, used } => {
                    if first && !*used {
                        *used = true;
                        out.extend(marker.iter().cloned());
                    } else {
                        out.extend(glyphs(&" ".repeat(width(marker)), Ink::faint(), 0));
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
        if let Some(fence) = &mut self.fence {
            match event {
                Event::Text(text) => {
                    if fence.text.is_empty() {
                        fence.src = src;
                    }
                    fence.text.push_str(&text);
                }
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
            Event::Code(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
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
            Event::FootnoteReference(_) => {}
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
                self.containers.push(Container::Quote);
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
                self.fence = Some(Fence {
                    language,
                    text: String::new(),
                    src,
                });
            }
            Tag::List(first) => {
                self.flush();
                self.gap();
                self.lists.push(first);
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
                self.containers.push(Container::Item {
                    marker: glyphs(&marker, Ink::faint(), src),
                    used: false,
                });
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
                self.containers.pop();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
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

    /// The fenced block read: its language on a band, when the model gave
    /// one, then its code on a face of its own, the page's width.
    fn fenced(&mut self) {
        let Some(fence) = self.fence.take() else {
            return;
        };
        let from = width(&self.prefix(false));
        let to = self.width;
        let room = to.saturating_sub(from + 4);
        if room == 0 {
            return;
        }
        // Its language on a band; then, as under every title, a row before the code.
        if !fence.language.is_empty() {
            let label = glyphs(&fence.language, Ink::faint(), fence.src);
            self.out
                .push(Line::at(from + 2, label).on(code_head(), from, to));
        }
        self.out.push(Line::surface(code(), from, to));
        let text = fence.text.strip_suffix('\n').unwrap_or(&fence.text);
        let coloured = if matches!(fence.language.as_str(), "python" | "py") {
            python(text, fence.src)
        } else {
            glyphs(text, Ink::text(), fence.src)
        };
        for row in wrap_hard(coloured, room) {
            self.out.push(Line::at(from + 2, row).on(code(), from, to));
        }
        self.out.push(Line::surface(code(), from, to));
    }
}

#[cfg(test)]
mod tests {
    use super::{healed, render};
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

    // Listed before the code, how a kept page can be the wrong one: the same
    // text twice at one width, the same text at another width, the same text in
    // another ink, a page kept for rows that are dimmed and looked up for rows
    // that are not, and more pages and bytes than are kept.
    #[test]
    fn a_kept_page_is_the_rendered_one() {
        let mut pages = super::Pages::default();
        for text in [
            TABLE,
            "# A heading\n\nwith **bold** and `code`\n",
            "- one\n- two\n",
        ] {
            for wide in [60, 30, 12] {
                for base in [Ink::text(), Ink::muted()] {
                    let fresh = render(text, wide, base);
                    let kept = super::kept(&mut pages, text, wide, base);
                    assert_eq!(
                        format!("{fresh:?}"),
                        format!("{kept:?}"),
                        "{text:?} at {wide}"
                    );
                    let again = super::kept(&mut pages, text, wide, base);
                    assert_eq!(format!("{fresh:?}"), format!("{again:?}"), "again");
                }
            }
        }
        // The pages are bounded, and the newest are the ones kept.
        for at in 0..200 {
            let text = format!("answer number {at}, with a few words in it");
            let fresh = render(&text, 40, Ink::text());
            let kept = super::kept(&mut pages, &text, 40, Ink::text());
            assert_eq!(format!("{fresh:?}"), format!("{kept:?}"), "{at}");
        }
        let (held, bytes) = pages.held();
        assert!(
            held <= 32 && bytes <= 1 << 20,
            "{held} pages, {bytes} bytes"
        );
        // A text longer than the whole budget is rendered, and not kept.
        let long = "word ".repeat(300_000);
        let fresh = render(&long, 40, Ink::text());
        let kept = super::kept(&mut pages, &long, 40, Ink::text());
        assert_eq!(format!("{fresh:?}"), format!("{kept:?}"));
        assert!(pages.all_shorter_than(long.len()));
        // What the leaves do: the last rows of a page kept are dimmed, and a
        // page looked up for rows that are not dimmed is not.
        let plain = render(TABLE, 60, Ink::text());
        let kept = super::kept(&mut pages, TABLE, 60, Ink::text());
        assert_eq!(format!("{plain:?}"), format!("{kept:?}"));
        // A page of three rows: the last is dimmed, the two before it are not.
        let three = "one\ntwo\nthree\n";
        let plain = render(three, 40, Ink::text());
        let kept = super::kept(&mut pages, three, 40, Ink::text());
        assert_eq!(format!("{plain:?}"), format!("{kept:?}"));
        pages.leave(1);
        let dimmed = super::kept(&mut pages, three, 40, Ink::text());
        assert_eq!(dimmed.len(), plain.len());
        for (at, line) in plain.iter().enumerate() {
            // The rows after the first `leaves` are dimmed, whatever their own ink.
            let want = if at < 1 {
                line.alpha
            } else {
                line.alpha * super::LEAVES
            };
            assert!(
                (dimmed[at].alpha - want).abs() < 1e-6,
                "row {at}: {:?} against {:?}",
                dimmed[at].alpha,
                want
            );
        }
        pages.leave(0);
        let back = super::kept(&mut pages, three, 40, Ink::text());
        let unkept = render(three, 40, Ink::text());
        assert_eq!(format!("{unkept:?}"), format!("{back:?}"));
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
}
