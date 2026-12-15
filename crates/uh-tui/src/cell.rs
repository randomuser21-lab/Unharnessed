//! A Python cell on the page: its code quietly coloured, and what it does
//! in a few words: a command it runs, else its telling line.

use crate::acp;
use crate::text::{glyphs, Glyph, Ink};
use crate::theme::{ACCENT, INK};

/// Whether `word` is one of Python's keywords.
fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "False"
            | "None"
            | "True"
            | "and"
            | "as"
            | "assert"
            | "async"
            | "await"
            | "break"
            | "class"
            | "continue"
            | "def"
            | "del"
            | "elif"
            | "else"
            | "except"
            | "finally"
            | "for"
            | "from"
            | "global"
            | "if"
            | "import"
            | "in"
            | "is"
            | "lambda"
            | "nonlocal"
            | "not"
            | "or"
            | "pass"
            | "raise"
            | "return"
            | "try"
            | "while"
            | "with"
            | "yield"
    )
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

/// What a line of Python leaves open for the one after it: the quote of a
/// string three of them opened and three did not close, and — for an
/// f-string — whether it was left inside a replacement field, and how deep.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Open(Option<Inside>);

#[derive(Clone, Copy, Debug)]
struct Inside {
    quote: u8,
    fstring: bool,
    expr: bool,
    depth: usize,
}

/// Where an f-string stands: in its literal text, or inside a `{...}`
/// replacement field at `depth` braces.
#[derive(Clone, Copy, Debug, Default)]
struct FState {
    expr: bool,
    depth: usize,
}

struct FScan {
    end: Option<usize>,
    state: FState,
}

/// The end of the f-string whose content starts at `at` in `bytes`, scanned
/// from `state`: the index past its closing quotes, or past its line's end
/// for a one-line f-string left open. Inside a replacement field braces
/// nest and a quote opens a string of its own — since Python 3.12 a nested
/// string may use the f-string's own quote — which only its own closing
/// ends; `{{` and `}}` in the literal are braces, not a field.
fn fstring_scan(bytes: &[u8], mut at: usize, quote: u8, triple: bool, mut state: FState) -> FScan {
    while at < bytes.len() {
        let byte = bytes[at];
        if state.expr {
            if byte == b'#' {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
                continue;
            }
            if byte == quote {
                at = nested_string_end(bytes, at, quote);
                continue;
            }
            match byte {
                b'{' => state.depth += 1,
                b'}' => {
                    if state.depth <= 1 {
                        state.expr = false;
                        state.depth = 0;
                    } else {
                        state.depth -= 1;
                    }
                }
                _ => {}
            }
            at += 1;
            continue;
        }
        if byte == b'\\' {
            at += 2;
            continue;
        }
        if triple {
            if byte == quote
                && bytes.get(at + 1) == Some(&quote)
                && bytes.get(at + 2) == Some(&quote)
            {
                return FScan {
                    end: Some(at + 3),
                    state,
                };
            }
        } else {
            if byte == b'\n' {
                return FScan {
                    end: Some(at),
                    state,
                };
            }
            if byte == quote {
                return FScan {
                    end: Some(at + 1),
                    state,
                };
            }
        }
        if byte == b'{' {
            if bytes.get(at + 1) == Some(&b'{') {
                at += 2;
                continue;
            }
            state.expr = true;
            state.depth = 1;
        }
        at += 1;
    }
    FScan { end: None, state }
}

/// Past the string that opens at `at` with `quote`: its own closing (one or
/// three quotes), its line's end, or the code's end.
fn nested_string_end(bytes: &[u8], at: usize, quote: u8) -> usize {
    let triple = bytes.get(at + 1) == Some(&quote) && bytes.get(at + 2) == Some(&quote);
    let mut at = if triple { at + 3 } else { at + 1 };
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'\n' if !triple => return at,
            byte if byte == quote => {
                if triple {
                    if bytes.get(at + 1) == Some(&quote) && bytes.get(at + 2) == Some(&quote) {
                        return at + 3;
                    }
                    at += 1;
                } else {
                    return at + 1;
                }
            }
            _ => at += 1,
        }
    }
    bytes.len()
}

/// Where the three `quote`s that open a string at `at` are closed, had it been
/// closed in the code: `None` when they are not.
fn triple(code: &str, at: usize, quote: u8) -> Option<usize> {
    let bytes = code.as_bytes();
    let mut at = at;
    while at < bytes.len() {
        // An escaped quote is content, not a closing one, however many of
        // them stand together; an escaped backslash escapes nothing.
        if bytes[at] == b'\\' {
            at += 2;
            continue;
        }
        if bytes[at] == quote
            && bytes.get(at + 1) == Some(&quote)
            && bytes.get(at + 2) == Some(&quote)
        {
            return Some(at + 3);
        }
        at += 1;
    }
    None
}

/// Where the string literal that starts at `at` ends, if one starts there:
/// its prefix letters, its quotes (one or three), up to the closing ones;
/// one left open ends with its line, or with the code when triple-quoted, and
/// leaves `open` set for the lines after it.
fn string_end(code: &str, at: usize, open: &mut Open) -> Option<usize> {
    let bytes = code.as_bytes();
    let mut start = at;
    while start < bytes.len() && start - at < 2 && b"rRbBfFuU".contains(&bytes[start]) {
        start += 1;
    }
    let quote = *bytes.get(start)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let fstring = code[at..start]
        .bytes()
        .any(|byte| byte == b'f' || byte == b'F');
    if bytes.get(start + 1) == Some(&quote) && bytes.get(start + 2) == Some(&quote) {
        if fstring {
            let scan = fstring_scan(bytes, start + 3, quote, true, FState::default());
            if let Some(end) = scan.end {
                return Some(end);
            }
            open.0 = Some(Inside {
                quote,
                fstring: true,
                expr: scan.state.expr,
                depth: scan.state.depth,
            });
            return Some(bytes.len());
        }
        if let Some(end) = triple(code, start + 3, quote) {
            return Some(end);
        }
        open.0 = Some(Inside {
            quote,
            fstring: false,
            expr: false,
            depth: 0,
        });
        return Some(bytes.len());
    }
    if fstring {
        let scan = fstring_scan(bytes, start + 1, quote, false, FState::default());
        return Some(scan.end.unwrap_or(bytes.len()));
    }
    let mut end = start + 1;
    while end < bytes.len() {
        match bytes[end] {
            b'\\' => end += 2,
            b'\n' => return Some(end),
            byte if byte == quote => return Some(end + 1),
            _ => end += 1,
        }
    }
    Some(bytes.len())
}

/// `code`'s glyphs: its keywords in the cyan, its strings a step back, its
/// comments faint. Their `src` counts from `src`.
#[must_use]
pub(crate) fn python(code: &str, src: u32) -> Vec<Glyph> {
    // A whole cell is a surface of its own: internal tags it carries (in
    // its code or in a string it holds) are stripped before colouring, so
    // no raw tag reaches the screen or a copy made from these glyphs. Its
    // `src` counts in the stripped text, as it does for every surface the
    // screen draws. A fenced block's lines go through `python_line`
    // instead, unscreened here: the answer that fence sits in was screened
    // whole, fences kept as the quoted data they are.
    let shown = acp::prose(code);
    let mut open = Open::default();
    let mut out = Vec::with_capacity(shown.len());
    let mut at = 0;
    for line in shown.split_inclusive('\n') {
        let offset = src.saturating_add(u32::try_from(at).unwrap_or(u32::MAX));
        out.extend(python_line(line, offset, &mut open));
        at += line.len();
    }
    out
}

/// One line of a Python block, coloured as [`python`] colours the block: a
/// string the line before left open is taken up where it left it. Its `src`
/// counts from `src`, the line's first byte in the block.
#[must_use]
pub(crate) fn python_line(code: &str, src: u32, open: &mut Open) -> Vec<Glyph> {
    let keyword = Ink::of(ACCENT, 0.9);
    let string = Ink::of(INK, 0.6);
    let comment = Ink::faint().italic();
    let bytes = code.as_bytes();
    let mut out = Vec::with_capacity(code.len());
    let mut emit = |from: usize, to: usize, ink: Ink| {
        if from < to {
            let offset = src.saturating_add(u32::try_from(from).unwrap_or(u32::MAX));
            out.extend(glyphs(&code[from..to], ink, offset));
        }
    };
    let mut plain = 0;
    let mut at = 0;
    // The line begins inside the string the line before opened.
    if let Some(inside) = open.0 {
        let scanned = if inside.fstring {
            let scan = fstring_scan(
                bytes,
                0,
                inside.quote,
                true,
                FState {
                    expr: inside.expr,
                    depth: inside.depth,
                },
            );
            if let Some(end) = scan.end {
                Some(end)
            } else {
                open.0 = Some(Inside {
                    quote: inside.quote,
                    fstring: true,
                    expr: scan.state.expr,
                    depth: scan.state.depth,
                });
                None
            }
        } else {
            triple(code, 0, inside.quote)
        };
        let Some(end) = scanned else {
            // It closes on no line: the whole of this one is the string's.
            emit(0, bytes.len(), string);
            return out;
        };
        emit(0, end, string);
        open.0 = None;
        plain = end;
        at = end;
    }
    while at < bytes.len() {
        let (end, ink) = if bytes[at] == b'#' {
            let end = bytes[at..].iter().position(|&byte| byte == b'\n');
            (end.map_or(bytes.len(), |end| at + end), comment)
        } else if let Some(end) = string_end(code, at, open) {
            (end, string)
        } else if is_word(bytes[at]) {
            let mut end = at;
            while end < bytes.len() && is_word(bytes[end]) {
                end += 1;
            }
            if !is_keyword(&code[at..end]) {
                at = end;
                continue;
            }
            (end, keyword)
        } else {
            at += 1;
            continue;
        };
        emit(plain, at, Ink::text());
        emit(at, end, ink);
        plain = end;
        at = end;
    }
    emit(plain, bytes.len(), Ink::text());
    out
}

/// What a cell does, in a few words.
pub(crate) struct Summary {
    /// It runs a command: `target` is that command.
    pub shell: bool,
    pub target: String,
}

/// The command a cell runs (the first line of the first `bash("...")`), or
/// its telling line: its first that is not an import or a comment.
#[must_use]
pub(crate) fn summary(code: &str) -> Summary {
    let bytes = code.as_bytes();
    let mut open = Open::default();
    let mut at = 0;
    while at < bytes.len() {
        // A comment runs to its line's end; a literal is not code that runs.
        if bytes[at] == b'#' {
            at = (bytes[at..].iter())
                .position(|&byte| byte == b'\n')
                .map_or(bytes.len(), |end| at + end);
            continue;
        }
        if let Some(end) = string_end(code, at, &mut open) {
            at = end;
            continue;
        }
        if bytes[at..].starts_with(b"bash(")
            && (at == 0 || !(is_word(bytes[at - 1]) || bytes[at - 1] == b'.'))
        {
            let from = at + 5;
            let start = from + code[from..].len() - code[from..].trim_start().len();
            if let Some(end) = string_end(code, start, &mut open) {
                let command = decode_literal(&code[start..end]);
                if let Some(line) = command.lines().map(str::trim).find(|line| !line.is_empty()) {
                    return Summary {
                        shell: true,
                        target: acp::prose(line).into_owned(),
                    };
                }
            }
            at = from;
            continue;
        }
        at += 1;
    }
    Summary {
        shell: false,
        target: first_telling(code)
            .map(|line| acp::prose(&line).into_owned())
            .unwrap_or_default(),
    }
}

/// What a string literal says: its prefix and quotes peeled, its escapes
/// read as Python reads them (`\"` is a quote, `\n` a line break), except
/// in a raw string, where backslashes stand. An f-string's fields stand as
/// written — their value is not known here — while its doubled braces are
/// the literal ones. An escape Python does not know (`\d`) keeps its
/// backslash, as the value does.
fn decode_literal(literal: &str) -> String {
    let bytes = literal.as_bytes();
    let mut start = 0;
    while start < bytes.len() && start < 2 && b"rRbBfFuU".contains(&bytes[start]) {
        start += 1;
    }
    let Some(&quote) = bytes.get(start) else {
        return literal.to_string();
    };
    let prefix = &literal[..start];
    let raw = prefix.bytes().any(|byte| byte == b'r' || byte == b'R');
    let fstring = prefix.bytes().any(|byte| byte == b'f' || byte == b'F');
    let triple = bytes.get(start + 1) == Some(&quote) && bytes.get(start + 2) == Some(&quote);
    let (from, to) = if triple {
        let from = start + 3;
        let to = if literal.len() >= from + 3 && bytes[literal.len() - 3..] == [quote, quote, quote]
        {
            literal.len() - 3
        } else {
            literal.len()
        };
        (from, to)
    } else {
        let from = start + 1;
        let to = if literal.len() > from && bytes[literal.len() - 1] == quote {
            literal.len() - 1
        } else {
            literal.len()
        };
        (from, to)
    };
    let content = &literal[from..to];
    let mut out = String::with_capacity(content.len());
    let mut chars = content.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && !raw {
            match chars.next() {
                None => out.push('\\'),
                Some(esc) => decode_escape(esc, &mut chars, &mut out),
            }
        } else if fstring && ch == '{' && chars.peek() == Some(&'{') {
            chars.next();
            out.push('{');
        } else if fstring && ch == '}' && chars.peek() == Some(&'}') {
            chars.next();
            out.push('}');
        } else {
            out.push(ch);
        }
    }
    out
}

/// `\` and the escape `esc` after it, the rest read from `chars`: what
/// the escape says in the string, appended to `out`.
fn decode_escape(
    esc: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
) {
    match esc {
        'n' => out.push('\n'),
        't' => out.push('\t'),
        'r' => out.push('\r'),
        'a' => out.push('\u{7}'),
        'b' => out.push('\u{8}'),
        'f' => out.push('\u{c}'),
        'v' => out.push('\u{b}'),
        '\\' | '\'' | '"' => out.push(esc),
        '\n' => {}
        '\r' => {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        }
        '0'..='7' => {
            let mut value = esc.to_digit(8).unwrap_or(0);
            for _ in 0..2 {
                match chars.peek().and_then(|ch| ch.to_digit(8)) {
                    Some(digit) => {
                        value = value * 8 + digit;
                        chars.next();
                    }
                    None => break,
                }
            }
            out.push(char::from_u32(value).unwrap_or('\u{fffd}'));
        }
        'x' | 'u' | 'U' => {
            let need = match esc {
                'x' => 2,
                'u' => 4,
                _ => 8,
            };
            let mut value = 0u32;
            let mut got = 0;
            while got < need {
                match chars.peek().and_then(|ch| ch.to_digit(16)) {
                    Some(digit) => {
                        value = value * 16 + digit;
                        got += 1;
                        chars.next();
                    }
                    None => break,
                }
            }
            if got == need {
                out.push(char::from_u32(value).unwrap_or('\u{fffd}'));
            } else {
                out.push(esc);
            }
        }
        'N' => {
            if chars.peek() == Some(&'{') {
                chars.next();
                out.push('{');
                for ch in chars.by_ref() {
                    if ch == '}' {
                        break;
                    }
                    out.push(ch);
                }
                out.push('}');
            } else {
                out.push('N');
            }
        }
        other => {
            out.push('\\');
            out.push(other);
        }
    }
}

/// The first line of `code` that is code: not blank, not a comment, not an
/// import, and not inside a string literal — a docstring that opens a cell
/// is passed over with everything it holds, to the first line of code after
/// it. `None` when there is none, in which case the first line of the code
/// stands for it, as a cell of imports only is told by its first import.
fn first_telling(code: &str) -> Option<String> {
    fn counts(trimmed: &str) -> bool {
        !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && !trimmed.starts_with("import ")
            && !is_from_import(trimmed)
    }
    let mut open = Open::default();
    let mut first: Option<String> = None;
    for line in code.lines() {
        if first.is_none() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                first = Some(trimmed.to_string());
            }
        }
        if let Some(inside) = open.0 {
            if inside.fstring {
                let scan = fstring_scan(
                    line.as_bytes(),
                    0,
                    inside.quote,
                    true,
                    FState {
                        expr: inside.expr,
                        depth: inside.depth,
                    },
                );
                if scan.end.is_some() {
                    open.0 = None;
                } else {
                    open.0 = Some(Inside {
                        quote: inside.quote,
                        fstring: true,
                        expr: scan.state.expr,
                        depth: scan.state.depth,
                    });
                }
            } else if triple(line, 0, inside.quote).is_some() {
                open.0 = None;
            }
            // The line the literal closes on is its tail, not a line of
            // code of its own; the next line is looked at afresh.
            continue;
        }
        let trimmed = line.trim();
        if !counts(trimmed) {
            continue;
        }
        let start = line.len() - line.trim_start().len();
        let mut probe = Open::default();
        if string_end(line, start, &mut probe).is_some() {
            // A line that is a string literal: not code that runs. One
            // left open (a docstring) holds the lines after it too.
            if probe.0.is_some() {
                open = probe;
            }
            continue;
        }
        return Some(trimmed.to_string());
    }
    first
}

fn is_from_import(line: &str) -> bool {
    line.strip_prefix("from ")
        .is_some_and(|rest| rest.contains(" import "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code's runs of one colour, named: `k`eyword, `s`tring, `c`omment.
    fn runs(code: &str) -> Vec<(char, String)> {
        let mut out: Vec<(char, String)> = Vec::new();
        for glyph in python(code, 0) {
            let kind = match glyph.ink {
                ink if ink.italic => 'c',
                ink if ink.rgb == ACCENT => 'k',
                ink if ink.alpha < 1.0 => 's',
                _ => ' ',
            };
            match out.last_mut() {
                Some((last, text)) if *last == kind => text.push(glyph.ch),
                _ => out.push((kind, glyph.ch.to_string())),
            }
        }
        out.retain(|(kind, _)| *kind != ' ');
        out
    }

    fn run(kind: char, text: &str) -> (char, String) {
        (kind, text.to_string())
    }

    // Listed before the code: a `#` inside a string, a quote inside a
    // comment, an escaped quote, a keyword inside a name, a string left
    // open (on one line, triple-quoted), a prefixed string, a name that is
    // not ASCII.
    #[test]
    fn python_tells_strings_comments_and_keywords_apart() {
        assert_eq!(
            runs("x = 'a # b'  # c"),
            [run('s', "'a # b'"), run('c', "# c")]
        );
        assert_eq!(runs("# don't"), [run('c', "# don't")]);
        assert_eq!(runs(r"s = 'it\'s'"), [run('s', r"'it\'s'")]);
        assert_eq!(runs("format = important"), []);
        assert_eq!(runs("s = 'abc\nnext = 1"), [run('s', "'abc")]);
        assert_eq!(
            runs("'''a\nb''' if x"),
            [run('s', "'''a\nb'''"), run('k', "if")]
        );
        assert_eq!(runs("d = \"\"\"open"), [run('s', "\"\"\"open")]);
        assert_eq!(
            runs("f\"{x}\" or rb'y'"),
            [run('s', "f\"{x}\""), run('k', "or"), run('s', "rb'y'")]
        );
        assert_eq!(runs("données = None"), [run('k', "None")]);
    }

    // Listed before the code: `bash` as part of another name or as a
    // method, a command given as a variable, a command over several lines,
    // a cell of imports only.
    #[test]
    fn summary_finds_the_command_or_the_telling_line() {
        let of = |code: &str| {
            let summary = summary(code);
            (summary.shell, summary.target)
        };
        let shell = |command: &str| (true, command.to_string());
        let line = |line: &str| (false, line.to_string());
        assert_eq!(
            of("server = bash(\"python3 -m http.server\", timeout=None)"),
            shell("python3 -m http.server")
        );
        assert_eq!(
            of("r = await bash('''\n  npm test\n  npm run lint\n''')"),
            shell("npm test")
        );
        assert_eq!(of("h = bash(f'ls {path}')"), shell("ls {path}"));
        assert_eq!(of("rebash(\"x\")"), line("rebash(\"x\")"));
        assert_eq!(of("shell.bash(\"x\")"), line("shell.bash(\"x\")"));
        assert_eq!(of("bash(command)"), line("bash(command)"));
        assert_eq!(
            of("import os\n# setup\nfrom a import b\nx = 1"),
            line("x = 1")
        );
        assert_eq!(of("import os"), line("import os"));
        assert_eq!(of(""), line(""));
    }

    // Listed before the code: an escaped quote before three closing ones
    // is content, so the string runs to the real close; an f-string's
    // replacement field may hold a string using the f-string's own quote,
    // and braces themselves nest.
    #[test]
    fn python_tells_escaped_triples_and_fstring_fields_apart() {
        assert_eq!(
            runs("s = \"\"\"a\\\"\"\" more \"\"\" + t"),
            [run('s', "\"\"\"a\\\"\"\" more \"\"\"")]
        );
        assert_eq!(
            runs("x = f\"{d[\"k\"]} y\""),
            [run('s', "f\"{d[\"k\"]} y\"")]
        );
        assert_eq!(
            runs("x = f\"{ {1: 2} }\" + \"z\""),
            [run('s', "f\"{ {1: 2} }\""), run('s', "\"z\"")]
        );
        assert_eq!(runs("x = f'{{lit}} {v}'"), [run('s', "f'{{lit}} {v}'")]);
    }

    // Listed before the code: a docstring (one line or many) at a cell's
    // head is not its telling line; a command's escapes are read as the
    // command says them.
    #[test]
    fn summary_passes_a_docstring_and_reads_escapes() {
        let of = |code: &str| {
            let summary = summary(code);
            (summary.shell, summary.target)
        };
        assert_eq!(
            of("\"\"\"Run tests.\"\"\"\nimport os\nx = 1"),
            (false, "x = 1".to_string())
        );
        assert_eq!(
            of("\"\"\"\nRun tests.\n\"\"\"\nimport os\nresult = run()"),
            (false, "result = run()".to_string())
        );
        assert_eq!(
            of("bash(\"echo \\\"hi\\\"\")"),
            (true, "echo \"hi\"".to_string())
        );
        assert_eq!(of("bash('printf \\d')"), (true, "printf \\d".to_string()));
    }

    // A cell is a surface: a whole internal tag in its code is not drawn,
    // and what a string in it says contributes no tag to the head either.
    #[test]
    fn a_cell_carries_no_internal_tag() {
        let tag = "< acp tokens=\"88\" type=\"assistant\">m00012< /acp>";
        let code = format!("x = 1  # {tag}\nif y:\n    pass");
        let shown: String = python(&code, 0).iter().map(|glyph| glyph.ch).collect();
        assert!(!shown.contains("< acp"), "code shows {shown:?}");
        assert!(shown.contains("pass"), "code shows {shown:?}");
        let code = format!("x = \"{tag}\"");
        let summary = summary(&code);
        assert!(
            !summary.target.contains("acp"),
            "head: {:?}",
            summary.target
        );
    }
}
