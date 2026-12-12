//! `@` mentions in a message: a path of the session's folder after an `@`
//! that starts a word, quoted when it holds a space (`@"docs/read me.md"`), a
//! folder ending with `/`. The message box offers the folder's files for the
//! `@` word being written and marks each mention it knows; a message goes
//! to the agent with a link for each one that exists, and comes back from a
//! saved conversation without them.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR_STR};
use std::sync::{Mutex, PoisonError};

use url::Url;

use crate::r#match::subsequence_at;

/// The files the `@` menu offers at most.
pub(crate) const SHOWN: usize = 50;

/// A mention in a text: from its `@` to its end, and the path it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mention {
    pub start: usize,
    pub end: usize,
    pub path: String,
}

/// What ends a sentence rather than a path: `see @a.rs.` names `a.rs`.
const TRAILING: [char; 8] = ['.', ',', ';', ':', '!', '?', ')', ']'];

/// The mentions in `text` whose path `known` says names something.
pub(crate) fn mentions(text: &str, known: impl Fn(&str) -> bool) -> Vec<Mention> {
    let mut found = Vec::new();
    // Whether an `@` here would start a word.
    let mut opens = true;
    let mut at = 0;
    while let Some(ch) = text[at..].chars().next() {
        if ch != '@' || !opens {
            opens = ch.is_whitespace();
            at += ch.len_utf8();
            continue;
        }
        opens = false;
        let rest = &text[at + 1..];
        if let Some(quoted) = rest.strip_prefix('"') {
            // Up to the quote that closes it, on the same line.
            let closed = quoted.find(['"', '\n']).filter(|end| *end > 0);
            match closed.filter(|end| quoted[*end..].starts_with('"')) {
                Some(end) => {
                    let path = &quoted[..end];
                    let stop = at + path.len() + 3;
                    if known(path) {
                        let path = path.to_string();
                        found.push(Mention {
                            start: at,
                            end: stop,
                            path,
                        });
                    }
                    at = stop;
                }
                None => at += 1,
            }
            continue;
        }
        let raw = rest
            .find(|ch: char| ch.is_whitespace() || ch == '"')
            .map_or(rest, |end| &rest[..end]);
        let path = if known(raw) {
            raw
        } else {
            raw.trim_end_matches(TRAILING)
        };
        if !path.is_empty() && known(path) {
            found.push(Mention {
                start: at,
                end: at + 1 + path.len(),
                path: path.to_string(),
            });
        }
        at += 1 + raw.len();
    }
    found
}

/// How `path` is written after its `@`.
#[must_use]
pub(crate) fn written(path: &str) -> String {
    if path.contains(char::is_whitespace) {
        format!("@\"{path}\"")
    } else {
        format!("@{path}")
    }
}

/// The `@` word the caret is in: from its `@` to its end, and what is
/// typed of it up to the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Word {
    pub start: usize,
    pub end: usize,
    pub query: String,
}

/// The `@` word of `text` the caret (its byte) is in, if it is in one.
#[must_use]
pub(crate) fn word_at(text: &str, caret: usize) -> Option<Word> {
    let head = text.get(..caret)?;
    // The word runs back to a space, which opens it, or to a quote, which does not.
    let edge = |ch: char| ch.is_whitespace() || ch == '"';
    let start = match head.char_indices().rev().find(|(_, ch)| edge(*ch)) {
        Some((_, '"')) => return None,
        Some((at, ch)) => at + ch.len_utf8(),
        None => 0,
    };
    let query = head[start..].strip_prefix('@')?;
    let tail = &text[caret..];
    let rest = tail
        .find(|ch: char| ch.is_whitespace() || ch == '"')
        .unwrap_or(tail.len());
    Some(Word {
        start,
        end: caret + rest,
        query: query.to_string(),
    })
}

/// The folder's files as the `@` menu has them, and its subfolders: a
/// mention may also name a folder (ending with `/`).
#[derive(Debug, Default)]
pub(crate) struct Paths {
    files: Vec<String>,
    /// `files` lower-cased, parallel to `files`: computed once, not per keystroke.
    lower: Vec<String>,
    /// `files`' indices, the least deep first: computed once, not per keystroke.
    by_depth: Vec<usize>,
    /// The characters each of `lower` holds, as `mask_of` reads them: a query
    /// asking for one a path does not hold never matches it.
    masks: Vec<u32>,
    known: HashSet<String>,
    /// A stamp of the names: two listings that print the same offer the same
    /// files, which is all that is asked of a folder listed again.
    print: u64,
    /// The query `find` ranked last, and what matched it: a query typed a
    /// letter at a time re-ranks only those files.
    ranked: Mutex<Ranked>,
}

/// A file of the folder that matches the query `find` ranked, and how well.
#[derive(Clone, Copy, Debug)]
struct Hit {
    /// 0: its name starts with the query; 1: its name holds it; 2: its path
    /// holds it; 3: its letters are there in order.
    grade: u8,
    /// Where the letters of the query ended, when `grade` is 3: the next
    /// query goes on from there rather than from the path's start.
    at: usize,
    /// Its index in `Paths::lower`.
    file: usize,
}

/// The folder as `find` last ranked it: the query, the files that match it
/// with their rank, and the best of them as the menu shows them.
#[derive(Debug, Default)]
struct Ranked {
    /// The query `hits` and `offered` were made for, lower-cased.
    query: String,
    /// The files that match it, in no order.
    hits: Vec<Hit>,
    /// `SHOWN` of those, in the order the menu shows them.
    offered: Vec<String>,
    /// Whether every file was asked for the letters in order too: a menu that
    /// filled up without them has not asked the others.
    whole: bool,
    /// The files that hold no part of the query as text, to ask for its
    /// letters: kept from one pass to the next, not made per keystroke.
    rest: Vec<usize>,
}

impl Ranked {
    /// The files of `paths` that match `query` (lower-cased), the best `SHOWN`
    /// first, as the menu shows them.
    ///
    /// A query that only adds letters to the one ranked before keeps the files
    /// that matched it — a file that does not hold the shorter word cannot hold
    /// the longer one — and ranks only those again, each from where the shorter
    /// query left it; the same query again is answered from what was ranked for
    /// it. Only the best `SHOWN` of what matches are ever put in order.
    fn offer<'a>(&'a mut self, paths: &Paths, query: &str) -> &'a [String] {
        if query == self.query {
            return &self.offered;
        }
        let grew = !self.query.is_empty()
            && query.len() > self.query.len()
            && query.starts_with(self.query.as_str());
        let asked = Asked {
            query,
            need: mask_of(query),
            done: if grew { self.query.len() } else { 0 },
        };
        if grew {
            let lower = &paths.lower;
            self.hits.retain_mut(|hit| {
                match rank_from(
                    &lower[hit.file],
                    paths.masks[hit.file],
                    hit.at,
                    hit.grade,
                    &asked,
                ) {
                    Some((grade, at)) => {
                        (hit.grade, hit.at) = (grade, at);
                        true
                    }
                    None => false,
                }
            });
            // The menu went from full to not: the files whose letters were only
            // in order were never asked about, and they may be what is left.
            if !self.whole && self.hits.len() < SHOWN {
                self.rank_all(paths, &asked);
            }
        } else {
            self.rank_all(paths, &asked);
        }
        let files = &paths.files;
        let order = |a: &Hit, b: &Hit| {
            (a.grade.cmp(&b.grade))
                .then(files[a.file].len().cmp(&files[b.file].len()))
                .then(files[a.file].cmp(&files[b.file]))
        };
        // A folder where everything matches sorts nothing but its first fifty.
        let shown = self.hits.len().min(SHOWN);
        if shown < self.hits.len() {
            self.hits.select_nth_unstable_by(shown - 1, order);
        }
        let best = &mut self.hits[..shown];
        best.sort_by(order);
        self.offered.clear();
        self.offered
            .extend(best.iter().map(|hit| files[hit.file].clone()));
        self.query.clear();
        self.query.push_str(query);
        &self.offered
    }

    /// Ranks every file of `paths` against `asked`, from cold: the ones that
    /// hold the query as text, then — only while the menu is not full of those —
    /// the ones whose letters are there in order, which is the pass that costs.
    fn rank_all(&mut self, paths: &Paths, asked: &Asked) {
        self.hits.clear();
        self.rest.clear();
        for (file, path) in paths.lower.iter().enumerate() {
            let have = paths.masks[file];
            if asked.need & !have != 0 {
                continue;
            }
            match rank_text(path, 0, asked) {
                Some(grade) => self.hits.push(Hit { grade, at: 0, file }),
                None => self.rest.push(file),
            }
        }
        if self.hits.len() >= SHOWN {
            // The menu is full of files that hold the query: one whose letters
            // are only in order sorts after all of them, so the rest are not
            // asked, and a longer query that empties the menu asks them then.
            self.whole = false;
        } else {
            for &file in &self.rest {
                if let Some(at) = subsequence_at(&paths.lower[file], 0, asked.query) {
                    self.hits.push(Hit { grade: 3, at, file });
                }
            }
            self.whole = true;
        }
        self.rest.clear();
    }
}

impl Paths {
    /// `files`, relative to the folder and `/`-separated.
    #[must_use]
    pub(crate) fn of(files: Vec<String>) -> Paths {
        let mut known: HashSet<String> = HashSet::new();
        for file in &files {
            for (at, _) in file.match_indices('/') {
                if !known.contains(&file[..=at]) {
                    known.insert(file[..=at].to_string());
                }
            }
        }
        known.extend(files.iter().cloned());
        let lower: Vec<String> = files.iter().map(|file| file.to_lowercase()).collect();
        let masks: Vec<u32> = lower.iter().map(|file| mask_of(file)).collect();
        let mut by_depth: Vec<usize> = (0..files.len()).collect();
        by_depth.sort_by_key(|&at| files[at].split('/').count());
        let print = print_of(&files);
        Paths {
            files,
            lower,
            by_depth,
            masks,
            known,
            print,
            ranked: Mutex::new(Ranked::default()),
        }
    }

    /// Whether this listing offers what `other` does — the folder listed again,
    /// which is the same folder while its names are (a stamp, not a walk of
    /// every path: this is asked on the loop, once per menu opening).
    #[must_use]
    pub(crate) fn same_as(&self, other: &Paths) -> bool {
        self.print == other.print
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Whether `path` names a file or a folder; a folder without its `/` too.
    #[must_use]
    pub(crate) fn knows(&self, path: &str) -> bool {
        self.known.contains(path) || self.known.contains(&format!("{path}/"))
    }

    /// The files matching what is typed after the `@`, best first: by
    /// name, then anywhere in the path, then by its letters in order.
    /// Nothing typed: the least deep first.
    ///
    /// The folder is ranked once per word and not once per letter: a query
    /// that grows what was ranked before ranks only the files that matched it,
    /// the same query again costs nothing, and only the best `SHOWN` of what
    /// matches are ever put in order.
    #[must_use]
    pub(crate) fn find(&self, query: &str) -> Vec<String> {
        let query = query.to_lowercase();
        if query.is_empty() {
            return (self.by_depth.iter().take(SHOWN))
                .map(|&at| self.files[at].clone())
                .collect();
        }
        let mut ranked = self.ranked.lock().unwrap_or_else(PoisonError::into_inner);
        ranked.offer(self, &query).to_vec()
    }
}

/// What a query asks of a path: its letters, and how many bytes of it the
/// shorter query this one grew from already asked.
struct Asked<'a> {
    query: &'a str,
    /// The characters it needs, as `mask_of` reads them.
    need: u32,
    /// How many bytes of `query` were ranked before.
    done: usize,
}

/// The characters `text` holds: the letters of the alphabet it has, and one
/// mark for having any other character at all.
fn mask_of(text: &str) -> u32 {
    let mut mask = 0u32;
    for ch in text.chars() {
        mask |= match ch {
            'a'..='z' => 1 << (ch as u32 - 'a' as u32),
            _ => 1 << 31,
        };
    }
    mask
}

/// A stamp of `files`: the count and the names, eight bytes at a time (a large
/// folder's list is hashed on the thread that listed it, not on the loop).
fn print_of(files: &[String]) -> u64 {
    let mut print = (files.len() as u64) ^ 0xcbf2_9ce4_8422_2325;
    for file in files {
        print = (print ^ (file.len() as u64)).wrapping_mul(0x100_0000_01b3);
        for chunk in file.as_bytes().chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            print = (print ^ u64::from_le_bytes(word)).wrapping_mul(0x100_0000_01b3);
        }
    }
    print
}

/// `path`'s grade when it holds the query as text, knowing it was `from`
/// against the shorter query this one grew from: a grade only stays or gets
/// worse, so the checks below `from` are skipped.
fn rank_text(path: &str, from: u8, asked: &Asked) -> Option<u8> {
    let query = asked.query;
    let name = name_of(path);
    if from == 0 && name.starts_with(query) {
        return Some(0);
    }
    if from < 2 && name.contains(query) {
        return Some(1);
    }
    if from < 3 && path.contains(query) {
        return Some(2);
    }
    None
}

/// `path`'s rank against `asked`, knowing it was `from` against the shorter
/// query this one grew from — a rank only stays or gets worse, so the checks
/// below `from` are skipped, and the letters found before are not looked for
/// again (they ended at `at`). `have` is the characters the path holds.
fn rank_from(path: &str, have: u32, at: usize, from: u8, asked: &Asked) -> Option<(u8, usize)> {
    // A path without one of the query's characters holds no part of it.
    if asked.need & !have != 0 {
        return None;
    }
    if let Some(grade) = rank_text(path, from, asked) {
        return Some((grade, 0));
    }
    let (start, added) = if from == 3 {
        (at, &asked.query[asked.done..])
    } else {
        (0, asked.query)
    };
    subsequence_at(path, start, added).map(|end| (3, end))
}

/// A path's last part: a folder keeps its `/`.
#[must_use]
pub(crate) fn name_of(path: &str) -> &str {
    let inner = path.strip_suffix('/').unwrap_or(path);
    inner.rfind('/').map_or(path, |at| &path[at + 1..])
}

/// `path` under `folder`, its `.` and `..` resolved as they are written.
fn resolved(folder: &Path, path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in folder.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// The mentions of `text` that name something in `folder`, as the links a
/// prompt carries: each one's address and its path as written, each path
/// once. The agent gets the path, not the content.
#[must_use]
pub(crate) fn links(folder: &Path, text: &str) -> Vec<(String, String)> {
    let here = resolved(folder, "");
    let exists = |path: &str| {
        let full = resolved(folder, path);
        full.starts_with(&here) && full != here && full.exists()
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for mention in mentions(text, exists) {
        let Ok(address) = Url::from_file_path(resolved(folder, &mention.path)) else {
            continue;
        };
        let address = String::from(address);
        if out.iter().all(|(known, _)| *known != address) {
            out.push((address, mention.path));
        }
    }
    out
}

/// A replayed prompt as it was written: the agent keeps its mentions'
/// links as its last lines (`file:///…`); the ones its mentions account for
/// go, or none of them does.
#[must_use]
pub(crate) fn without_links(text: &str) -> &str {
    let mut body = text;
    let mut linked: Vec<Option<String>> = Vec::new();
    while let Some((before, line)) = body.rsplit_once('\n') {
        let link = line.starts_with("file://") && !line.contains(char::is_whitespace);
        if !link {
            break;
        }
        let file = Url::parse(line)
            .ok()
            .and_then(|url| url.to_file_path().ok());
        linked.push(file.map(|file| file.to_string_lossy().into_owned()));
        body = before;
    }
    if linked.is_empty() {
        return text;
    }
    let names = |path: &str, file: &Option<String>| {
        let inner = path.trim_end_matches('/').replace('/', MAIN_SEPARATOR_STR);
        (file.as_deref()).is_some_and(|file| {
            file == path || file.ends_with(&format!("{MAIN_SEPARATOR_STR}{inner}"))
        })
    };
    let found = mentions(body, |path| linked.iter().any(|file| names(path, file)));
    let accounted =
        (linked.iter()).all(|file| found.iter().any(|mention| names(&mention.path, file)));
    if accounted {
        body
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::{links, mentions, name_of, without_links, word_at, written, Paths, SHOWN};

    // Listed before the code, how the mentions can fail:
    // - an `@` inside a word (an address, `a@b.c`) is taken for a mention;
    // - a path the folder does not have is marked;
    // - the dot that ends a sentence is taken into the path, or a path that
    //   really ends with one loses it;
    // - a quoted path's end is off by its quotes, or a quote never closed
    //   (or closed on another line) makes a mention;
    // - a folder written without its `/` is not known;
    // - a mention at the text's start, after a line break, or right after
    //   another is missed;
    // - a path with letters of several bytes puts its end inside a letter.
    fn found(text: &str, known: &[&str]) -> Vec<(String, String)> {
        mentions(text, |path| known.contains(&path))
            .into_iter()
            .map(|mention| (text[mention.start..mention.end].to_string(), mention.path))
            .collect()
    }

    fn pair(written: &str, path: &str) -> (String, String) {
        (written.to_string(), path.to_string())
    }

    #[test]
    fn mentions_are_the_known_paths_after_an_at_that_starts_a_word() {
        let known = ["a.rs", "src/", "docs/read me.md", "notes.", "é/ü.md"];
        assert_eq!(found("@a.rs", &known), [pair("@a.rs", "a.rs")]);
        assert_eq!(found("mail me@a.rs now", &known), []);
        assert_eq!(found("see @b.rs", &known), []);
        assert_eq!(found("see @a.rs.", &known), [pair("@a.rs", "a.rs")]);
        assert_eq!(found("(@a.rs)!", &known), []);
        assert_eq!(found("in @a.rs)!?", &known), [pair("@a.rs", "a.rs")]);
        assert_eq!(found("@notes. done", &known), [pair("@notes.", "notes.")]);
        assert_eq!(
            found("x\n@src/ @a.rs", &known),
            [pair("@src/", "src/"), pair("@a.rs", "a.rs")]
        );
        assert_eq!(
            found("read @\"docs/read me.md\", then", &known),
            [pair("@\"docs/read me.md\"", "docs/read me.md")]
        );
        assert_eq!(found("@\"docs/read me.md", &known), []);
        assert_eq!(found("@\"docs/read\nme.md\"", &known), []);
        assert_eq!(found("@\"\" @ @@a.rs", &known), []);
        assert_eq!(found("ça @é/ü.md…", &known), []);
        assert_eq!(found("ça @é/ü.md, là", &known), [pair("@é/ü.md", "é/ü.md")]);
    }

    #[test]
    fn a_folder_is_known_with_its_slash_or_without() {
        let paths = Paths::of(vec!["src/view/a.rs".to_string(), "b.rs".to_string()]);
        for known in [
            "src/",
            "src",
            "src/view/",
            "src/view",
            "src/view/a.rs",
            "b.rs",
        ] {
            assert!(paths.knows(known), "{known}");
        }
        for unknown in ["", "sr", "src/view/a", "view/", "b.rs/", "/"] {
            assert!(!paths.knows(unknown), "{unknown}");
        }
        assert_eq!(written("src/a b.rs"), "@\"src/a b.rs\"");
        assert_eq!(written("src/a.rs"), "@src/a.rs");
    }

    // How the word under the caret can fail:
    // - the caret in the middle of the word: what is typed stops at the
    //   caret, the word goes on to its end;
    // - an `@` that does not start a word, or a word a quote is in, opens the menu;
    // - the caret before the `@`, or after the space that ends the word, still opens it;
    // - a second `@` in the word starts another word;
    // - letters of several bytes.
    #[test]
    fn the_word_under_the_caret_is_the_at_word_it_is_in() {
        let word = |text: &str, caret: usize| {
            word_at(text, caret).map(|word| (word.start, word.end, word.query))
        };
        assert_eq!(word("@", 1), Some((0, 1, String::new())));
        assert_eq!(word("see @src/vi", 11), Some((4, 11, "src/vi".to_string())));
        assert_eq!(
            word("see @src/view.rs now", 8),
            Some((4, 16, "src".to_string()))
        );
        assert_eq!(word("see @a", 4), None);
        assert_eq!(word("see @a ", 7), None);
        assert_eq!(word("me@a", 4), None);
        assert_eq!(word("@\"a b", 3), None);
        assert_eq!(word("\"@a", 3), None);
        assert_eq!(word("@a@b", 4), Some((0, 4, "a@b".to_string())));
        assert_eq!(word("é\n@ü", 6), Some((3, 6, "ü".to_string())));
        assert_eq!(word("é @ü", 9), None);
    }

    // How the files offered can fail:
    // - a file whose name starts with what is typed comes after one that
    //   only has it in its folders;
    // - capitals in the query or in the path hide a file;
    // - a file with the letters out of order is offered;
    // - nothing typed offers the deepest files first, or more than the menu takes;
    // - among equals the order changes from one time to the next.
    #[test]
    fn the_files_offered_are_the_nearest_to_what_is_typed() {
        let files = [
            "src/view/main.rs",
            "README.md",
            "src/main.rs",
            "docs/remain.md",
            "main/x.rs",
            "src/mod.rs",
        ];
        let paths = Paths::of(files.iter().map(ToString::to_string).collect());
        assert_eq!(
            paths.find("Main"),
            [
                "src/main.rs",
                "src/view/main.rs",
                "docs/remain.md",
                "main/x.rs"
            ]
        );
        assert_eq!(
            paths.find("smr"),
            ["src/mod.rs", "src/main.rs", "src/view/main.rs"]
        );
        assert_eq!(paths.find("readme"), ["README.md"]);
        assert_eq!(paths.find("zz"), Vec::<String>::new());
        assert_eq!(paths.find("")[..2], ["README.md", "src/main.rs"]);
        assert_eq!(
            paths.find("").last().map(String::as_str),
            Some("src/view/main.rs")
        );
        let many = Paths::of((0..SHOWN + 20).map(|at| format!("f{at:03}.rs")).collect());
        assert_eq!(many.find("").len(), SHOWN);
        assert_eq!(many.find("f0").len(), SHOWN);
        assert_eq!(name_of("src/view/"), "view/");
        assert_eq!(name_of("src/a.rs"), "a.rs");
        assert_eq!(name_of("a.rs"), "a.rs");
    }

    // How ranking the folder once per word can fail (no screen shows it):
    // - a file whose rank gets worse as the query grows keeps its old place;
    // - the letters of the shorter query are looked for again and another
    //   place is found than the first time;
    // - a query that is not the one ranked last with letters added (a
    //   backspace, the caret moved to another `@` word) answers from the old
    //   ranking;
    // - the same query twice gives a different answer;
    // - the fifty offered are not the fifty a folder ranked from cold offers.
    #[test]
    fn a_query_typed_a_letter_at_a_time_offers_what_ranking_from_cold_offers() {
        let files: Vec<String> = [
            "src/view/main.rs",
            "README.md",
            "src/main.rs",
            "docs/remain.md",
            "main/x.rs",
            "src/mod.rs",
            "é/ü.md",
            "src/view/drain.rs",
            "a/very/deep/path/that/holds/m-r-a-i-n/everywhere.rs",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let typed = [
            "m", "ma", "mai", "main", "main/", "main/x", "m", "ma", "", "r", "re", "rea", "read",
            "d", "dr", "dra", "drai", "drain", "é", "é/", "ü",
        ];
        let growing = Paths::of(files.clone());
        for query in typed {
            assert_eq!(
                growing.find(query),
                Paths::of(files.clone()).find(query),
                "{query}"
            );
        }
        // More files match than the menu shows: the fifty are still the best fifty.
        let many: Vec<String> = (0..SHOWN + 20).map(|at| format!("f{at:03}.rs")).collect();
        let growing = Paths::of(many.clone());
        for query in ["f", "f0", "f00", "f000", "f0", "f"] {
            assert_eq!(
                growing.find(query),
                Paths::of(many.clone()).find(query),
                "{query}"
            );
        }
        // A menu that filled up on files holding the query, then emptied as it
        // grew: the file whose letters are only in order is still offered.
        let mut thinned: Vec<String> = (0..SHOWN + 20)
            .map(|at| format!("abc/{at:03}.rs"))
            .collect();
        thinned.push("a/x/b/c/d.rs".to_string());
        let growing = Paths::of(thinned.clone());
        for query in ["abc", "abcd", "abc", "a", "ab", "abc"] {
            assert_eq!(
                growing.find(query),
                Paths::of(thinned.clone()).find(query),
                "{query}"
            );
        }
        assert_eq!(growing.find("abcd"), ["a/x/b/c/d.rs"]);
    }

    // How a prompt that comes back can fail:
    // - a prompt without links loses its last line;
    // - a link the user wrote themselves, which no mention accounts for, goes;
    // - a prompt that is only links comes back empty;
    // - a path with a space, linked with `%20`, is not matched to its mention;
    // - a mention matches the link of another file whose path ends the same.
    #[test]
    fn a_prompt_comes_back_without_the_links_of_its_mentions() {
        let both = "see @src/a.rs and @\"read me.md\"\nfile:///w/src/a.rs\nfile:///w/read%20me.md";
        assert_eq!(without_links(both), "see @src/a.rs and @\"read me.md\"");
        assert_eq!(without_links("in @src/\nfile:///w/src"), "in @src/");
        assert_eq!(without_links("no link\nat all"), "no link\nat all");
        let own = "look at\nfile:///w/src/a.rs";
        assert_eq!(without_links(own), own);
        let other = "see @a.rs\nfile:///w/src/xa.rs";
        assert_eq!(without_links(other), other);
        let one = "see @a.rs\nfile:///w/a.rs\nfile:///w/b.rs";
        assert_eq!(without_links(one), one);
        assert_eq!(without_links("file:///w/a.rs"), "file:///w/a.rs");
        assert_eq!(without_links("see @a.rs\n\nfile:///w/a.rs"), "see @a.rs\n");
    }

    // How a message's links can fail:
    // - a mention of nothing that exists is linked, or the folder itself (`@.`);
    // - a path named twice is linked twice;
    // - a space in a path makes an address the agent cannot read back.
    #[test]
    fn a_message_links_what_its_mentions_name_once_each() {
        let folder = std::env::temp_dir().join(format!("uh-tui-links-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/a b.rs"), "").unwrap();
        std::fs::write(folder.join("c.rs"), "").unwrap();
        let text = "@c.rs @./c.rs @. @src @missing.rs @\"src/a b.rs\" again @c.rs.";
        let got = links(&folder, text);
        std::fs::remove_dir_all(&folder).unwrap();
        let names: Vec<&str> = got.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(names, ["c.rs", "src", "src/a b.rs"]);
        assert!(
            got[0].0.starts_with("file:///") && got[0].0.ends_with("/c.rs"),
            "{}",
            got[0].0
        );
        assert!(got[2].0.ends_with("/src/a%20b.rs"), "{}", got[2].0);
        let back = format!("@\"src/a b.rs\"\n{}", got[2].0);
        assert_eq!(without_links(&back), "@\"src/a b.rs\"");
    }
}
