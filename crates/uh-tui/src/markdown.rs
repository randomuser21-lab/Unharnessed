//! The agent's text: Markdown as rows of the page. Paragraphs, headings,
//! emphasis, inline code, lists, quotes, rules, fenced code and tables, their
//! columns aligned. Every glyph remembers the byte of the
//! text it renders, so the streaming wave can time it.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use pulldown_cmark::{Alignment, CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd};

use crate::cell::{python_line, Open};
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

/// How many pages are kept, how many bytes of text and how many bytes of rows
/// they may hold between them: enough for the answer of a turn as it streams,
/// and no more, so a long conversation cannot grow this without end.
const KEPT_PAGES: usize = 32;
const KEPT_BYTES: usize = 1 << 20;
/// What the rows of the pages kept may cost, glyphs and rows together. A page
/// holds some sixty times its text in glyphs — a 31 kB answer is 1563 rows and
/// 1.86 MB — so the text budget above is not a budget on the memory: 1 MiB of
/// text kept was 55 MB of glyphs. What a frame draws at once is a running
/// turn's earlier answers (~3.9 MB for twenty of them) or one long answer's
/// page (up to ~5 MB), so this holds four such sets and pushes out the turns
/// the user has scrolled away from, at a frame of re-laying out if they come
/// back.
const KEPT_COST: usize = 16 << 20;

/// What a kept page is looked up by: a fingerprint of its text, the text's
/// length, its width, and the ink it is drawn in. The text is not in the key:
/// a lookup would copy and hash the whole answer at every frame (36-43 µs for
/// 64 kB), so the fingerprint is a sample of it and the page kept holds the
/// text, which a hit is confirmed against before its rows are handed over. The
/// ink holds floats, so it is keyed by their bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    /// [`finger`] of the text.
    finger: u64,
    len: usize,
    width: usize,
    ink: InkKey,
}

/// A fingerprint of `text` that a lookup can afford: FNV-1a over its length,
/// its first and its last bytes, and sixteen bytes at each of eight places
/// spread through it — some two hundred bytes, not the 64 kB of an answer.
/// Two texts it cannot tell apart are told apart by the page kept, which holds
/// its own text: the rows handed over are always the rows of the text asked
/// for, and a text that merely shares a fingerprint is laid out again.
fn finger(text: &str) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let bytes = text.as_bytes();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |chunk: &[u8]| {
        for byte in chunk {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    mix(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    mix(&bytes[..bytes.len().min(32)]);
    mix(&bytes[bytes.len().saturating_sub(32)..]);
    // What is left once both ends are counted, sampled evenly.
    let inner = bytes.len().saturating_sub(64);
    for at in 1..=8 {
        let from = inner * at / 9;
        mix(&bytes[from..(from + 16).min(bytes.len())]);
    }
    hash
}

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
    /// The text it was laid out from, copied once when it was laid out: a hit
    /// is confirmed against it, so that a fingerprint two texts share costs a
    /// layout and never a wrong page.
    text: Rc<str>,
    /// The rows, shared with whoever was handed them: a page drawn again is
    /// not copied again.
    lines: Rc<Vec<Line>>,
    /// What those rows cost, counted when they were laid out.
    cost: usize,
    /// Each row's alpha before the leaves dimmed it.
    plain: Vec<f32>,
    /// When it was last handed out, so the pages drawn lately are the ones
    /// kept when the newest pushes one out.
    used: u64,
}

/// The pages rendered lately. A turn of a long conversation is looked at
/// again and again at the same width, and a frame keeps only what moved: those
/// pages are kept, and the ones drawn least lately are the ones the newest
/// pushes out. The one text that does not come here is the answer still
/// streaming: it is not the same text twice, and [`Pages::streaming`] lays it
/// out as it grows.
///
/// What a lookup hands back is the page's rows themselves, shared (`Rc`), and
/// still kept: `Pages` owns one share of them and the caller another, so
/// nothing is copied and the page is a hit again on the frame after. A caller
/// may hold what it is given as long as it likes, and must not expect it to
/// change under it: a page that has to be dimmed differently while someone
/// holds it is copied then, not handed over changed.
#[derive(Default)]
pub(crate) struct Pages {
    /// The pages kept, by what they are looked up by.
    kept: HashMap<Key, KeptPage>,
    /// How many pages have been handed out: the one handed out a moment ago
    /// is the one a page pushed out will not be.
    tick: u64,
    bytes: usize,
    cost: usize,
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
            let KeptPage { lines, plain, .. } = page;
            // Copied only where a caller still holds the page as it was.
            let lines = Rc::make_mut(lines);
            for (line, plain) in lines.iter_mut().zip(plain.iter()) {
                line.alpha = *plain;
            }
            dim(lines, leaves);
        }
    }

    /// The rows kept for `key`, shared rather than copied, and the page marked
    /// as drawn now; `None` when none is kept.
    fn drawn(&mut self, key: &Key, text: &str) -> Option<Rc<Vec<Line>>> {
        self.tick += 1;
        let tick = self.tick;
        let page = self.kept.get_mut(key)?;
        // The fingerprint is not the text: a page kept under it for another
        // text is no page of this one.
        if page.text.as_ref() != text {
            return None;
        }
        page.used = tick;
        Some(Rc::clone(&page.lines))
    }

    /// A page kept for `key`, the one drawn least lately pushed out to make it
    /// room.
    fn keep(&mut self, key: &Key, page: KeptPage) {
        while !self.kept.is_empty()
            && (self.kept.len() >= KEPT_PAGES
                || self.bytes + key.len > KEPT_BYTES
                || self.cost + page.cost > KEPT_COST)
        {
            let Some(old) = self
                .kept
                .iter()
                .min_by_key(|(_, page)| page.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(page) = self.kept.remove(&old) {
                self.bytes -= old.len;
                self.cost -= page.cost;
            }
        }
        let cost = page.cost;
        if let Some(old) = self.kept.insert(*key, page) {
            // The same text kept again — or another text whose fingerprint it
            // shares, which is then this one's: its page counts once, at what
            // it costs now. The one pushed out is laid out again when it is
            // asked for, which is a frame.
            self.cost = self.cost - old.cost + cost;
            return;
        }
        self.bytes += key.len;
        self.cost += cost;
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
    ) -> Rc<Vec<Line>> {
        if self.growing_for != Some(at) {
            self.growing = Growing::default();
            self.growing_for = Some(at);
        }
        let mut lines = self.growing.lines(text, width, base);
        dim(&mut lines, self.leaves);
        Rc::new(lines)
    }

    /// What the pages kept hold, for a test of the budget: the pages, the bytes
    /// of text they are keyed by, their rows, and what those rows cost.
    #[cfg(test)]
    pub(super) fn weigh(&self) -> (usize, usize, usize, usize) {
        let rows: usize = self.kept.values().map(|page| page.lines.len()).sum();
        let glyphs: usize = self
            .kept
            .values()
            .map(|page| {
                page.lines
                    .iter()
                    .map(|line| {
                        line.glyphs.capacity() * std::mem::size_of::<Glyph>()
                            + std::mem::size_of::<Line>()
                    })
                    .sum::<usize>()
            })
            .sum();
        let text: usize = self.kept.values().map(|page| page.text.len()).sum();
        (self.kept.len(), text, rows, glyphs)
    }

    /// How many pages are kept, and how many bytes of text they hold.
    #[cfg(test)]
    pub(super) fn held(&self) -> (usize, usize) {
        (self.kept.len(), self.bytes)
    }

    /// Whether every page kept is shorter than `len` bytes of text.
    #[cfg(test)]
    pub(super) fn all_shorter_than(&self, len: usize) -> bool {
        self.kept.values().all(|page| page.text.len() < len)
    }
}

/// `text` as rows of at most `width` cells, in `base` ink.
#[must_use]
pub(crate) fn render(text: &str, width: usize, base: Ink) -> Vec<Line> {
    laid_out(text, width, base)
}

/// `render`, with the pages of `pages` looked in first and the new one kept
/// there. A page is the same text at the same width in the same ink, so what
/// comes back is what `render` would have given, to the glyph — shared rather
/// than copied, and still kept, see [`Pages`]. A text still growing does not
/// come here: [`Pages::streaming`] lays it out as it goes.
#[must_use]
pub(crate) fn kept(pages: &mut Pages, text: &str, width: usize, base: Ink) -> Rc<Vec<Line>> {
    render_kept(text, width, base, Some(pages))
}

fn render_kept(
    text: &str,
    width: usize,
    base: Ink,
    mut pages: Option<&mut Pages>,
) -> Rc<Vec<Line>> {
    let leaves = pages.as_deref().map_or(0, |pages| pages.leaves);
    let key = Key {
        finger: finger(text),
        len: text.len(),
        width,
        ink: InkKey(base),
    };
    if let Some(page) = pages
        .as_deref_mut()
        .and_then(|pages| pages.drawn(&key, text))
    {
        return page;
    }
    let mut lines = laid_out(text, width, base);
    let plain: Vec<f32> = lines.iter().map(|line| line.alpha).collect();
    dim(&mut lines, leaves);
    let lines = Rc::new(lines);
    let Some(pages) = pages else {
        return lines;
    };
    // A page more expensive than the whole budget is drawn and not kept: it
    // would push out every page there is and still not fit.
    let cost = cost(&lines);
    if text.len() > KEPT_BYTES || cost > KEPT_COST {
        return lines;
    }
    pages.leaves = leaves;
    let used = pages.tick;
    pages.keep(
        &key,
        KeptPage {
            text: Rc::from(text),
            lines: Rc::clone(&lines),
            cost,
            plain,
            used,
        },
    );
    lines
}

/// What a page's rows cost: the rows themselves and the glyphs they hold. The
/// glyphs are counted by length and not by the capacity of their vectors, so
/// that a page copied to be dimmed (`Pages::leave`) costs the same as the page
/// it was copied from, and the count of what is kept cannot drift.
fn cost(lines: &[Line]) -> usize {
    std::mem::size_of_val(lines)
        + lines
            .iter()
            .map(|line| line.glyphs.len() * std::mem::size_of::<Glyph>())
            .sum::<usize>()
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
    laid_out_read(&read(text), width, base)
}

/// [`laid_out`], of a text read already: a page laid out whole after it was
/// read to find where it could stop being whole is read once, not twice.
fn laid_out_read(read: &Read<'_>, width: usize, base: Ink) -> Vec<Line> {
    let mut page = Page::new(width, base);
    for (event, start, _) in read {
        page.event(event.clone(), u32::try_from(*start).unwrap_or(u32::MAX));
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
        // The text is read once, and both what it is made of and where it
        // stops being whole are asked of that one reading: a page with nowhere
        // whole in it is laid out from it, not read again for it.
        let read = read(text);
        // Nothing is whole yet, or a block of the text runs across the place
        // it would be whole at (a table's columns, a heading's ink, a
        // paragraph's wrapping): the page is laid out whole.
        let Some(next) = settle(text, &read, grown.done) else {
            self.0 = None;
            return laid_out_read(&read, width, base);
        };
        let Grown { done, settled, .. } = grown;
        let mut tail: Option<Page> = None;
        // Whether the last settled row sits in the tail as the page it was
        // copied from: a block that starts after it needs it to decide its gap.
        let mut held = false;
        for (event, start, end) in read {
            let src = u32::try_from(start).unwrap_or(u32::MAX);
            // A text arrives whole and leaves in pieces: a line of code still
            // being written is one event, and the place the text is whole at
            // can fall in the middle of it. What is whole of it is settled,
            // the rest is laid out with the tail.
            if matches!(&event, Event::Text(_)) {
                if end <= *done {
                    continue;
                }
                let from = start.max(*done);
                let cut = next.min(end);
                if from < cut {
                    settled.event(Event::Text(CowStr::Borrowed(&text[from..cut])), src);
                }
                let after = next.max(start);
                if after < end {
                    start_tail(&mut tail, settled, &mut held);
                    let tail = tail.as_mut().expect("a tail was made above");
                    let rest = Event::Text(CowStr::Borrowed(&text[after..end]));
                    tail.event(rest, src);
                }
                continue;
            }
            // A block opens where it starts and closes where it ends: a block
            // opened before the settled point and closed after it is open on
            // both sides of it, as the page it is a row of is.
            let pos = match &event {
                Event::End(_) => end,
                _ => start,
            };
            if pos < *done {
                continue;
            }
            if pos < next {
                settled.event(event, src);
                continue;
            }
            start_tail(&mut tail, settled, &mut held);
            let tail = tail.as_mut().expect("a tail was made above");
            tail.event(event, src);
        }
        *done = next;
        let mut out = settled.out.clone();
        if let Some(tail) = tail {
            out.extend(tail.out.into_iter().skip(usize::from(held)));
        }
        out
    }

    /// How many bytes of the text are laid out whole, for a test of what is
    /// drawn being what the whole page would draw.
    #[cfg(test)]
    pub(super) fn done(&self) -> usize {
        self.0.as_ref().map_or(0, |grown| grown.done)
    }
}

/// The blocks after the settled ones are read on a copy of the page as it
/// stands, so that what is settled stays as it is. The rows of that copy are
/// the settled ones, and they are in `settled` still: only the last is taken
/// out of it, for the gap a block that starts after it has to decide.
fn start_tail(tail: &mut Option<Page>, settled: &mut Page, held: &mut bool) {
    if tail.is_some() {
        return;
    }
    // Only the last row is taken with it, and the others are out of the page
    // while it is copied: a copy of a whole page costs a page.
    let last = settled.out.pop();
    let rows = std::mem::take(&mut settled.out);
    let mut copy = settled.clone();
    settled.out = rows;
    *held = last.is_some();
    if let Some(line) = last {
        copy.out.push(line.clone());
        settled.out.push(line);
    }
    *tail = Some(copy);
}

/// One reading of the text: each event, and the bytes it covers.
type Read<'a> = Vec<(Event<'a>, usize, usize)>;

/// `text`'s events and their bytes.
fn read(text: &str) -> Read<'_> {
    (Parser::new_ext(text, options()).into_offset_iter())
        .map(|(event, range)| (event, range.start, range.end))
        .collect()
}

/// Where the text stops being whole: the last byte a longer text cannot change
/// what is laid out before, and never before `done`, which was whole already.
/// `None` when there is nowhere it can prove: then the page is laid out whole.
fn settle(text: &str, read: &Read<'_>, done: usize) -> Option<usize> {
    // The end of an item the text went on past, the next block of its list
    // begun there: nothing that comes can renumber it, nor re-indent it.
    let item = read
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, (event, _, end))| {
            let next = read.get(at + 1)?;
            (matches!(event, Event::End(TagEnd::Item)) && next.1 == *end).then_some(*end)
        });
    let mut places: Vec<usize> = lines_settled(text).into_iter().flatten().collect();
    places.extend(item);
    places.sort_unstable();
    places.dedup();
    // The latest place that is whole, the text going on past it — so that a
    // block it has closed there is closed by what came after it and not by the
    // text ending there — else the one it was whole at a frame ago.
    let proven = places
        .into_iter()
        .rev()
        .find(|at| *at > done && *at < text.len() && whole(read, *at));
    match proven {
        Some(at) => Some(at),
        None if done > 0 && whole(read, done) => Some(done),
        None => None,
    }
}

/// The two places the text's own lines say are whole: the last blank line
/// outside a code fence, which is where a block ends and the next one has not
/// begun, and the last line of a fence that has a line after it — a line of a
/// block that is still open never changes, and the block's last rows do.
fn lines_settled(text: &str) -> [Option<usize>; 4] {
    // Two of each: the last is often the text's own end, which is no place to
    // stop at, and the one before it then is.
    let mut blank = [None; 2];
    let mut fence_line = [None; 2];
    let mut fence = false;
    // The end of the last whole line of the fence read so far, and of the one
    // before it: the line being written may still change, so one is held back.
    let mut last = None;
    let mut before = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let end = at + line.len();
        if line.trim_start().starts_with("```") {
            if fence {
                // Its closing fence: its code is whole to its last line.
                if let Some(at) = last.or(before) {
                    fence_line = [fence_line[1], Some(at)];
                }
            }
            fence = !fence;
            last = None;
            before = None;
        } else if fence {
            let whole = line.ends_with('\n');
            if whole {
                before = last;
                last = Some(end);
            }
            if let Some(at) = if whole { before } else { last } {
                fence_line = [fence_line[1], Some(at)];
            }
        } else if empty(line) {
            blank = [blank[1], Some(end)];
        }
        at = end;
    }
    [blank[0], blank[1], fence_line[0], fence_line[1]]
}

/// Whether a line of the text holds none of the page's rows: blank, or nothing
/// but the marks of the quotes it is in — a block ends there all the same.
fn empty(line: &str) -> bool {
    (line.chars()).all(|ch| matches!(ch, '>' | '\n' | '\r' | ' ' | '\t'))
}

/// Whether `at` is a place the text stops being whole at: no row laid out so
/// far belongs to a block that runs across it, and what is open there is open
/// in a longer text too.
fn whole(read: &Read<'_>, at: usize) -> bool {
    // A line of code still being written: the one event a place inside it
    // splits, its rows before `at` being whole all the same.
    let fence = read.iter().any(|(event, start, end)| {
        *start < at && at < *end && matches!(event, Event::Start(Tag::CodeBlock(_)))
    });
    read.iter().all(|(event, start, end)| {
        if !(*start < at && at < *end) {
            return true;
        }
        match event {
            // A block or a list that goes on after the place: the rows it has
            // laid out are rows of it still, and its state holds what follows.
            Event::Start(Tag::List(_) | Tag::Item | Tag::BlockQuote(_) | Tag::CodeBlock(_))
            | Event::End(
                TagEnd::List(_) | TagEnd::Item | TagEnd::BlockQuote(_) | TagEnd::CodeBlock,
            ) => true,
            Event::Text(_) => fence,
            _ => false,
        }
    })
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
    use std::rc::Rc;

    use super::{healed, render, Growing};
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

    // Listed before the code, how the fingerprint of a text can be the wrong
    // key: a lookup must not copy the whole text (measured, not seen here), and
    // two texts that differ only where the fingerprint does not look are told
    // apart by the page kept, which holds its own text — the second is laid out,
    // never drawn from the first's rows, and the first comes back laid out too.
    #[test]
    fn a_fingerprint_two_texts_share_is_no_page_of_either() {
        let mut pages = super::Pages::default();
        let one = "alpha bravo charlie delta echo ".repeat(20);
        let mut bytes = one.clone().into_bytes();
        // A byte neither end of the text nor one of the eight places the
        // fingerprint samples covers.
        bytes[150] = b'Z';
        let other = String::from_utf8(bytes).expect("the byte is ASCII");
        assert_eq!(one.len(), other.len());
        assert_eq!(
            super::finger(&one),
            super::finger(&other),
            "the two texts are told apart by the fingerprint, so nothing here is tested"
        );
        let first = super::kept(&mut pages, &one, 40, Ink::text());
        let second = super::kept(&mut pages, &other, 40, Ink::text());
        assert_eq!(
            format!("{:?}", super::render(&other, 40, Ink::text())),
            format!("{second:?}"),
            "the page of one text was drawn for another"
        );
        assert!(!Rc::ptr_eq(&first, &second));
        let again = super::kept(&mut pages, &one, 40, Ink::text());
        assert_eq!(
            format!("{:?}", super::render(&one, 40, Ink::text())),
            format!("{again:?}"),
            "the page of a text pushed out is laid out again"
        );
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

    // Listed before the code, how the pages kept can cost too much: the rows of
    // a page are some sixty times its text, so a budget on the text alone lets a
    // long session hold tens of megabytes; a page that comes back after being
    // pushed out is laid out again, which is a frame, so what is pushed out has
    // to be the page drawn longest ago; and a page too big for the whole budget
    // must not push out every other one and still not fit.
    #[test]
    fn a_page_kept_costs_what_its_rows_cost() {
        let mut pages = super::Pages::default();
        // One long line of prose: a page of a few hundred rows, ~1 MB of
        // glyphs for 20 kB of text.
        let page = |at: usize| format!("prose {at} of a long answer, ").repeat(800);
        let mut drawn = Vec::new();
        for at in 0..40 {
            drawn.push(super::kept(&mut pages, &page(at), 60, Ink::text()));
        }
        let (held, text, rows, cost) = pages.weigh();
        assert!(
            cost <= super::KEPT_COST,
            "{cost} B of rows kept, {rows} rows, {text} B of text, {held} pages"
        );
        assert!(rows > 0 && text <= super::KEPT_BYTES);
        // The page kept last is not pushed out by the one kept next, nor by
        // the pages after it: what a frame draws stays.
        let last = super::kept(&mut pages, &page(39), 60, Ink::text());
        assert!(
            Rc::ptr_eq(&last, &drawn[39]),
            "the page kept last was laid out again"
        );
        // The page drawn longest ago is: it comes back laid out, not wrong.
        let first = super::kept(&mut pages, &page(0), 60, Ink::text());
        assert!(
            !Rc::ptr_eq(&first, &drawn[0]),
            "a page beyond the budget was kept"
        );
        assert_eq!(
            format!("{:?}", super::render(&page(0), 60, Ink::text())),
            format!("{first:?}")
        );
        // A page whose rows cost more than the whole budget is drawn and not
        // kept, and the pages kept are left alone.
        let huge = "word ".repeat(200_000);
        let held = super::kept(&mut pages, &huge, 60, Ink::text());
        assert_eq!(
            format!("{:?}", super::render(&huge, 60, Ink::text())),
            format!("{held:?}")
        );
        let (still, ..) = pages.held();
        assert!(still > 0, "a page too big for the budget emptied it");
        assert!(pages.all_shorter_than(huge.len()));
    }

    // Listed before the code, how a settled point can be the wrong one: a
    // line of code still being written (its last line may grow, its block may
    // close), an item of a list that a longer text renumbers or re-indents, a
    // table whose columns the rows after it widen, a quote a blank line does
    // not end, and a text a carriage return rewrote shorter. At every prefix,
    // at three widths, the page laid out as it grows is the page laid out whole.
    #[test]
    fn a_page_laid_out_as_it_grows_is_the_page_laid_out_whole() {
        // A table can only be whole at its end (a row after it widens a column
        // before it), so it is the one that settles nowhere.
        let texts = [
            (
                format!("```python\n{}\nprint(x)", "x = compute(1, 2)\n".repeat(8)),
                true,
            ),
            (
                format!(
                    "```\n{}\\n",
                    "plain words that wrap around the page\n".repeat(8)
                ),
                true,
            ),
            ("- a list item with several words in it\n".repeat(10), true),
            ("1. an ordered item with words\n".repeat(10), true),
            (
                format!("| a | b |\n|---|---|\n{}", "| 1 | 2 |\n".repeat(10)),
                false,
            ),
            ("| a |\n|---|\n".to_string(), false),
            // A quote of one block has no place that is whole: not even a
            // blank line, and its own rows depend on what quotes them.
            ("> quoted words that wrap\n".repeat(10), false),
            ("> quoted words\n>\n> more of them\n".repeat(4), true),
            ("prose paragraph with words\n\n".repeat(8), true),
            (TABLE.to_string(), false),
            (
                "- item with a fence\n  ```py\n  x = 1\n  y = 2\n  ```\n- next\n".to_string(),
                true,
            ),
            ("1. one\n\n2. two\n\n3. three\n".to_string(), true),
            ("- item\n\n  more of it\n".to_string(), true),
            // A carriage return rewrites the line it ends: one paragraph, and
            // no place in it is whole.
            ("prose one\nprose two\rrewritten line\n".to_string(), false),
            // One line of code is the whole block: nothing of it is before it.
            ("```python\nprint('x')\n".to_string(), false),
            // A string three quotes open goes on past the line it opened on.
            ("```py\ns = \"\"\"a\nb\nc\"\"\"\nx = 1\n".to_string(), true),
        ];
        for (text, settles) in texts {
            for wide in [12, 30, 60] {
                let mut growing = Growing::default();
                for end in 0..=text.len() {
                    if !text.is_char_boundary(end) {
                        continue;
                    }
                    let prefix = &text[..end];
                    let whole = render(prefix, wide, Ink::text());
                    let grown = growing.lines(prefix, wide, Ink::text());
                    assert_eq!(
                        format!("{whole:?}"),
                        format!("{grown:?}"),
                        "{wide} cells, {end} bytes: {prefix:?}"
                    );
                }
                // And the settled point is not always 0: the page really was
                // laid out as it grew.
                if settles {
                    assert!(
                        growing.done() > 0,
                        "{wide} cells, nothing of {:?} was settled",
                        &text[..text.len().min(40)]
                    );
                }
            }
        }
        // A line rewritten with a carriage return is another text: the page
        // grown from the one before it is the page of the new one, whatever it
        // was settled at.
        let mut growing = Growing::default();
        for text in [
            "prose one\n\nprose two is long and wraps\n",
            "prose one\n\nprose two is\r",
            "prose one\n\nprose two\nis short\n",
            "prose one\n\nprose two\nis short and long again\n\n",
            "prose one\n\nprose two\nis\r",
        ] {
            for wide in [12, 30, 60] {
                let whole = render(text, wide, Ink::text());
                let grown = growing.lines(text, wide, Ink::text());
                assert_eq!(
                    format!("{whole:?}"),
                    format!("{grown:?}"),
                    "{wide} cells: {text:?}"
                );
            }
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
}
