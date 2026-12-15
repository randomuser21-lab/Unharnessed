//! The `/` menu: what a `/` at the start of the message opens over the
//! message box. It offers the agent's commands, prompt
//! templates and skills, as its `available_commands_update` lists them
//! (`crates/uh-daemon/src/acp/commands.rs`), then the screen's own
//! (`/new`, `/history`, ...). This file holds how they are read, which of
//! them a message opens, what goes to the agent for a skill, and how the
//! menu is drawn.
use std::borrow::Cow;
use std::collections::HashSet;

use unicode_width::UnicodeWidthStr;

use serde_json::Value;
use uh_types::acp::meta::{
    command_kind, skill_source, UnharnessedCommandListMeta, UNHARNESSED_META_NAMESPACE,
};
use uh_types::acp::types::AvailableCommand;

use crate::acp;
use crate::canvas::Canvas;
use crate::connect::Spot;
use crate::pick::{self, Entry};
use crate::text::{clean, fit, glyphs, width, Glyph, Ink};
use crate::theme::INK;
use crate::view::{Area, Ui};

/// The most commands the menu shows at once.
const ROWS: usize = 12;
/// The widest the menu runs, and the narrowest.
const WIDE_MAX: usize = 88;
const WIDE_MIN: usize = 34;
/// The widest the names' column runs, and the cells between it and what
/// is said of each command.
const NAME_MAX: usize = 32;
const GAP: usize = 3;
/// The narrowest what is said of a command runs beside its name: in a
/// narrower menu, the rows keep to the names.
const ABOUT_LEAST: usize = 16;
/// The most commands an update is read for, the longest a name may run to
/// be typed, and the longest what is said of a command is kept: an update
/// beyond these is the agent's to answer for, not the menu's to hold whole
/// and rescan at every keystroke and frame.
const LISTED: usize = 512;
const NAME_CHARS: usize = 128;
const SAID_CHARS: usize = 512;

/// The agent's commands the menu offers, and what each takes after its name:
/// what it does is the agent's own description. The session commands it does
/// not list run typed.
const TOLD: [(&str, &str); 3] = [
    ("compact", "instructions"),
    ("context", ""),
    ("decompress", "blockId"),
];
/// The screen's own commands, as the dispatcher knows them: the menu takes
/// the name and the about from the table below, `submit` matches on this
/// and runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Own {
    New,
    History,
    Model,
    Effort,
    Todo,
    Panel,
    Skills,
    Btw,
    Quit,
}

/// The screen's own commands: which one each is, the name of each, the other
/// names it goes by, and what it does. The one list: the menu reads it, and
/// so does the dispatcher (`runs`).
const OWN: [(Own, &str, &[&str], &str); 9] = [
    (Own::New, "new", &[], "Starts a new conversation."),
    (
        Own::History,
        "history",
        &["resume"],
        "Opens a saved conversation of this folder.",
    ),
    (Own::Model, "model", &[], "Chooses the model."),
    (Own::Effort, "effort", &[], "Sets the reasoning effort."),
    (Own::Todo, "todo", &[], "Shows the plan and its steps."),
    (
        Own::Panel,
        "panel",
        &[],
        "Shows the kernel's servers and variables.",
    ),
    (
        Own::Skills,
        "skills",
        &[],
        "Shows the skills, and turns them on or off.",
    ),
    (
        Own::Btw,
        "btw",
        &["side"],
        "Asks a side question without adding it to the session.",
    ),
    (Own::Quit, "quit", &["exit"], "Leaves Unharnessed."),
];
/// What a skill takes after its name.
const TAKES: &str = "instructions";
/// What the menu says while no command matches.
const NONE: &str = "No command, prompt or skill by that name.";
/// What the agent puts before a skill's name.
const SKILL: &str = "skill:";
/// The order the menu lists them in: the screen's own have other ways in.
const ORDER: [Kind; 4] = [Kind::Command, Kind::Prompt, Kind::Skill, Kind::Own];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The agent runs it (`/compact`).
    Command,
    /// A prompt template: its text goes as the message.
    Prompt,
    /// A skill: instructions the agent follows.
    Skill,
    /// The screen's own (`/new`).
    Own,
}

/// One command, typed as `/name` at the start of a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Command {
    pub name: String,
    pub kind: Kind,
    /// What to write after the name, as the menu says it.
    pub takes: Option<String>,
    /// What it does, as the agent says it.
    pub about: String,
}

impl Command {
    /// The menu lists it: of the agent's commands, the ones it has words for.
    fn offered(&self) -> bool {
        self.kind != Kind::Command || TOLD.iter().any(|told| told.0 == self.name)
    }

    /// The names it is found by: its own, a skill's without the agent's
    /// `skill:`, the other names of one of the screen's.
    fn names(&self) -> Vec<&str> {
        let mut names = vec![self.name.as_str()];
        match self.kind {
            Kind::Skill => names.extend(self.name.strip_prefix(SKILL)),
            Kind::Own => {
                let own = OWN.iter().filter(|own| own.1 == self.name);
                names.extend(own.flat_map(|own| own.2.iter().copied()));
            }
            Kind::Command | Kind::Prompt => {}
        }
        names
    }
}

/// What the agent says of a command, on one line and made safe to show.
///
/// The contract names the fields; this is only what the screen does with
/// them: an escape sequence never reaches a row, and a word wrapped over
/// two lines counts as one.
fn saying(text: Option<&str>) -> Option<String> {
    let said = clean(text?);
    // Internal ACP tags are harness metadata, never menu text, even when
    // copied into a description or a hint.
    let said = acp::prose(&said);
    let mut said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    if said.len() > SAID_CHARS {
        let mut end = SAID_CHARS;
        while !said.is_char_boundary(end) {
            end -= 1;
        }
        said.truncate(end);
    }
    (!said.is_empty()).then_some(said)
}

/// `text` lower-cased, borrowed when it already is: the menu matches names
/// by the keystroke, in whatever case they were typed or listed.
fn lower(text: &str) -> Cow<'_, str> {
    if text.chars().any(char::is_uppercase) {
        Cow::Owned(text.to_lowercase())
    } else {
        Cow::Borrowed(text)
    }
}

/// Whether two names are the same, whatever their case.
fn name_eq(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        lower(a).as_ref() == lower(b).as_ref()
    }
}

/// Whether `name` is one of the screen's own names or their other names.
fn is_own_name(name: &str) -> bool {
    OWN.iter()
        .any(|own| name_eq(own.1, name) || own.2.iter().any(|other| name_eq(other, name)))
}

/// The commands an `available_commands_update` lists: the agent's
/// commands, the prompt templates and the skills, in its order. Its
/// built-in skills are its own business.
#[must_use]
pub(crate) fn listed(update: &Value) -> Vec<Command> {
    // The update's own key is the envelope the chat lot dispatches on; the
    // entries are the contract's, read one at a time so an entry it cannot
    // read is left out rather than costing the list.
    let entries = (update.get("availableCommands").and_then(Value::as_array))
        .into_iter()
        .flatten()
        .take(LISTED)
        .filter_map(|entry| serde_json::from_value::<AvailableCommand>(entry.clone()).ok());
    // A name listed twice (in whatever case) is offered once, as first listed.
    let mut seen: HashSet<String> = HashSet::new();
    let commands = (entries).filter_map(|entry| {
        let meta = (entry.meta.get(UNHARNESSED_META_NAMESPACE)).and_then(|meta| {
            serde_json::from_value::<UnharnessedCommandListMeta>(meta.clone()).ok()
        });
        if saying((meta.as_ref()).and_then(|meta| meta.source.as_deref())).as_deref()
            == Some(skill_source::BUILTIN)
        {
            return None;
        }
        // A name is one word: what follows it is written for the command.
        let name = acp::prose(&clean(&entry.name)).into_owned();
        if name.is_empty()
            || name.contains(char::is_whitespace)
            || name.chars().count() > NAME_CHARS
            || !seen.insert(lower(&name).into_owned())
        {
            return None;
        }
        let kind = match saying((meta.as_ref()).map(|meta| meta.kind.as_str())).as_deref() {
            Some(command_kind::PROMPT) => Kind::Prompt,
            Some(command_kind::SKILL) => Kind::Skill,
            _ => Kind::Command,
        };
        let told = (TOLD.iter()).find(|told| kind == Kind::Command && told.0 == name);
        let takes = match kind {
            Kind::Command => told
                .map(|tell| tell.1.to_string())
                .filter(|takes| !takes.is_empty()),
            // A template says what it takes itself.
            Kind::Prompt => {
                (entry.input.as_ref()).and_then(|input| saying(Some(input.hint.as_str())))
            }
            Kind::Skill | Kind::Own => Some(TAKES.to_string()),
        };
        let about = saying(Some(entry.description.as_str())).unwrap_or_else(|| {
            match kind {
                Kind::Prompt => "A prompt template: its text goes as your message.",
                Kind::Skill => "A skill: instructions the agent follows for this kind of task.",
                Kind::Command | Kind::Own => "A command of the agent.",
            }
            .to_string()
        });
        Some(Command {
            name,
            kind,
            takes,
            about,
        })
    });
    commands.collect()
}

/// The agent's commands with the screen's own after them. One of the
/// agent's named like one of the screen's is left out: that name runs the
/// screen's.
#[must_use]
pub(crate) fn with_own(agent: &[Command]) -> Vec<Command> {
    // By whatever case: a prompt named `Resume` is the screen's `resume`
    // alias here, and that name runs the screen's.
    let agent = agent
        .iter()
        .filter(|command| !is_own_name(&command.name))
        .cloned();
    let own = OWN.iter().map(|(_, name, _, about)| Command {
        name: (*name).to_string(),
        kind: Kind::Own,
        takes: None,
        about: (*about).to_string(),
    });
    agent.chain(own).collect()
}

/// Which of the screen's own a message runs: its exact name, with its `/`
/// and nothing after it (`/new`, `/exit`), and this is what the dispatcher
/// matches on, so a command added to the table and not handled there does
/// not compile.
#[must_use]
pub(crate) fn runs(text: &str) -> Option<Own> {
    let name = text.strip_prefix('/')?;
    let named = |(own, known, other, _): &(Own, &str, &[&str], &str)| {
        (*known == name || other.contains(&name)).then_some(*own)
    };
    OWN.iter().find_map(named)
}

/// What a message opens of the menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    /// The commands that match what is typed after the `/`, the ones
    /// whose name starts with it first; once a space follows a command's
    /// name, that command alone.
    pub found: Vec<Command>,
    /// How many bytes are written for that command, at the message's end.
    pub written: Option<usize>,
}

/// The menu for the message `text`, among `commands`; `None` when the
/// message opens none: it does not start with a `/`, starts with a path,
/// or names no command before its first space.
#[must_use]
pub(crate) fn offer(text: &str, commands: &[Command]) -> Option<Offer> {
    let rest = text.strip_prefix('/')?;
    let Some(end) = rest.find(char::is_whitespace) else {
        // A path (`/tmp/notes.md`), not a command.
        if rest.contains('/') {
            return None;
        }
        let query = lower(rest);
        // 0 when a name starts with what is typed, 1 when one only has it further in.
        let rank = |command: &Command| {
            let places = (command.names().into_iter()).filter_map(|name| {
                // A skill's short name that is one of the screen's own is
                // not a way to find the skill: that name runs the screen's.
                if command.kind == Kind::Skill && name != command.name.as_str() && is_own_name(name)
                {
                    return None;
                }
                lower(name).find(query.as_ref())
            });
            places.map(|at| usize::from(at > 0)).min()
        };
        // A skill typed by a short name that is whole as typed for another
        // command (or one of the screen's own) exits the menu for that
        // typing: the row it would sit in is that other command's, and
        // Enter on it sends that command, not the skill.
        let exact_alias = |command: &Command| {
            command.kind == Kind::Skill
                && command.name.strip_prefix(SKILL).is_some_and(|alias| {
                    name_eq(alias, &query)
                        && (is_own_name(alias)
                            || commands.iter().any(|other| name_eq(&other.name, alias)))
                })
        };
        let mut found = Vec::new();
        for kind in ORDER {
            let mut group: Vec<(usize, &Command)> = (commands.iter())
                .filter(|command| command.kind == kind && command.offered())
                .filter(|command| !exact_alias(command))
                .filter_map(|command| Some((rank(command)?, command)))
                .collect();
            group.sort_by_key(|(rank, _)| *rank);
            found.extend(group.into_iter().map(|(_, command)| command.clone()));
        }
        return Some(Offer {
            found,
            written: None,
        });
    };
    let space = rest[end..].chars().next().map_or(0, char::len_utf8);
    let written = &rest[end + space..];
    let offered: Vec<&Command> = (commands.iter())
        .filter(|command| command.offered())
        .collect();
    let command = named(&rest[..end], &offered)?;
    // The screen's own take nothing: what follows makes it a message.
    if command.kind == Kind::Own && !written.trim().is_empty() {
        return None;
    }
    Some(Offer {
        found: vec![command.clone()],
        written: Some(written.len()),
    })
}

/// The command `name` names among `commands`, whatever its case: by its
/// own name first, a skill's short name may be another's.
fn named<'a>(name: &str, commands: &[&'a Command]) -> Option<&'a Command> {
    let name = lower(name);
    let whole = (commands.iter()).find(|command| name_eq(&command.name, &name));
    if whole.is_some() {
        return whole.copied();
    }
    // One of the screen's own by its other name (`/resume`) before a
    // skill's short name that is the same word: that word runs the screen's.
    let own = (commands.iter()).find(|command| {
        command.kind == Kind::Own
            && command
                .names()
                .into_iter()
                .any(|known| name_eq(known, &name))
    });
    if own.is_some() {
        return own.copied();
    }
    commands
        .iter()
        .find(|command| {
            command.names().into_iter().any(|known| {
                known != command.name.as_str()
                    && !(command.kind == Kind::Skill && is_own_name(known))
                    && name_eq(known, &name)
            })
        })
        .copied()
}

/// The message `text` as the agent takes it. The agent knows a command
/// by its exact name: `/name` for the skill `name` goes as `/skill:name`
/// (a command or a prompt of that name keeps it), and a name typed in
/// another case goes as the agent has it.
#[must_use]
pub(crate) fn sent(text: &str, commands: &[Command]) -> String {
    let all: Vec<&Command> = commands.iter().collect();
    let known = text.strip_prefix('/').and_then(|rest| {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let command = named(&rest[..end], &all)?;
        // One of the screen's own with more after it is a message.
        (command.kind != Kind::Own).then(|| format!("/{}{}", command.name, &rest[end..]))
    });
    known.unwrap_or_else(|| text.to_string())
}

/// The menu as it is open over the message box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Slash {
    pub found: Vec<Command>,
    /// A command's text is being written (how many bytes of it): its row
    /// stays alone, and Enter sends.
    pub written: Option<usize>,
    /// The one Enter picks, and the first one in view.
    pub at: usize,
    pub top: usize,
}

impl Slash {
    /// How many commands the arrows go through.
    #[must_use]
    pub(crate) fn count(&self) -> usize {
        match self.written {
            Some(_) => 0,
            None => self.found.len(),
        }
    }

    /// The arrows: the command Enter picks moves a row up or down, round
    /// the ones found.
    pub(crate) fn step(&mut self, down: bool) {
        let count = self.count();
        if count > 0 {
            let by = if down { 1 } else { count - 1 };
            self.at = (self.at.min(count - 1) + by) % count;
            self.top = (self.top)
                .min(self.at)
                .max((self.at + 1).saturating_sub(ROWS));
        }
    }

    /// Whether picking `command` sends it at once, the message being
    /// `text`: one of the screen's own takes nothing more, and a name
    /// typed whole was not waiting for the menu.
    #[must_use]
    pub(crate) fn goes(command: &Command, text: &str) -> bool {
        if command.kind == Kind::Own {
            return true;
        }
        let typed = text.strip_prefix('/').unwrap_or(text);
        // A name of the screen's own, typed whole, runs the screen's on
        // submit: another command whose short name it also is does not
        // send as typed, it completes to its own name first.
        if is_own_name(typed) {
            return false;
        }
        command.names().into_iter().any(|name| name_eq(name, typed))
    }
}

/// A command's name as it is typed, then what it takes.
fn head(command: &Command, lit: bool) -> Vec<Glyph> {
    let ink = if lit { Ink::text() } else { Ink::of(INK, 0.78) };
    let mut head = glyphs(&format!("/{}", acp::prose(&command.name)), ink, 0);
    if let Some(takes) = &command.takes {
        head.extend(glyphs(&format!(" {}", acp::prose(takes)), Ink::faint(), 0));
    }
    head
}

/// The menu, over the last rows of the column `area` gives (its left, its
/// first row, the row it ends before, its width): a command per row, its
/// name, what it takes, and what it does, the one Enter picks on a
/// lighter surface. While a command's text is written, its row alone.
/// Answers the first row it covers, and where a click picks each command;
/// `None` when the screen has no room for it.
pub(crate) fn draw(
    canvas: &mut Canvas,
    slash: &Slash,
    ui: &Ui,
    area: (u16, u16, u16, u16),
) -> Option<(u16, Vec<Area>)> {
    let room = pick::room(area);
    if room == 0 {
        return None;
    }
    // As wide as the widest of all it offers: it keeps its width, and
    // its names their column, while they are searched.
    let all = ui.commands.as_slice();
    let (mut names, mut abouts) = (0, 0);
    for command in all.iter().filter(|command| command.offered()) {
        names = names.max(
            1 + UnicodeWidthStr::width(acp::prose(&command.name).as_ref())
                + command.takes.as_ref().map_or(0, |takes| {
                    1 + UnicodeWidthStr::width(acp::prose(takes).as_ref())
                }),
        );
        abouts = abouts.max(UnicodeWidthStr::width(acp::prose(&command.about).as_ref()));
        // Past the caps below nothing grows the menu.
        if names >= NAME_MAX && abouts >= WIDE_MAX {
            break;
        }
    }
    let names = names.min(NAME_MAX);
    let most = usize::from(area.3).min(WIDE_MAX);
    let wide = (names + GAP + abouts + 4).clamp(WIDE_MIN.min(most), most);
    let inner = wide.saturating_sub(4);
    if slash.found.is_empty() {
        let none = Entry::of(fit(glyphs(NONE, Ink::muted(), 0), inner));
        return pick::frame(canvas, area, wide, &[none], 0.08);
    }
    let shown = slash.found.len().min(ROWS).min(room);
    let at = slash.at.min(slash.found.len() - 1);
    let from = (slash.top.min(at))
        .max((at + 1).saturating_sub(shown))
        .min(slash.found.len() - shown);
    let beside = inner.saturating_sub(names + GAP);
    let entries = (slash.found.iter().enumerate().skip(from).take(shown))
        .map(|(place, command)| {
            let chosen = place == at;
            let lit = chosen || ui.over == Some(Spot::Pick(place));
            let mut row = fit(head(command, lit), names);
            if beside >= ABOUT_LEAST {
                let pad = (names + GAP).saturating_sub(width(&row));
                let ink = if lit { Ink::muted() } else { Ink::faint() };
                row.extend(glyphs(&" ".repeat(pad), ink, 0));
                row.extend(fit(glyphs(&acp::prose(&command.about), ink, 0), beside));
            }
            Entry {
                glyphs: fit(row, inner),
                lit: chosen,
                spots: vec![(0, wide, Spot::Pick(place))],
            }
        })
        .collect::<Vec<Entry>>();
    pick::frame(canvas, area, wide, &entries, 0.08)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{head, listed, offer, sent, with_own, Command, Kind, Slash};

    // Listed before the code, how the menu can fail:
    // - a built-in skill is offered; `/compact` is not;
    // - a name with an escape sequence or a line break reaches the screen,
    //   or one with a space in it, which could never be typed;
    // - a `/` further in the message, or after a space, opens the menu;
    // - a path written first (`/tmp/a.md`) opens it on "no command";
    // - what is typed is matched by its case;
    // - a name that only has what is typed further in comes before one
    //   that starts with it, or the kinds get mixed;
    // - a skill is not found by its short name, or one of the screen's by
    //   its other name (`/resume`, `/exit`);
    // - once a space follows the name, a command whose name merely has it
    //   stays, or the whole list;
    // - a line break after the name is not taken for that space, or what
    //   is written after it is counted short when it has line breaks or
    //   wide characters;
    // - `/new and more` keeps the row of `/new`, which takes nothing;
    // - a skill typed by its short name goes to the agent as typed, and
    //   is not expanded; or it goes as the skill although a command or a
    //   prompt has that name; `/skill:tidy` gets the prefix twice; a
    //   message that is no command is changed;
    // - a name typed in another case is shown its command by the menu,
    //   then goes as typed to the agent, which does not know it;
    // - a prompt of the agent's named like one of the screen's is listed
    //   beside it;
    // - Enter on a row sends a command half typed, or does not send one
    //   typed whole.
    fn update() -> serde_json::Value {
        let entry = |name: &str, kind: &str, source: Option<&str>, hint: Option<&str>| {
            let mut entry = json!({
                "name": name,
                "description": format!("About {name}."),
                "_meta": { "unharnessed": { "kind": kind } },
            });
            if let Some(source) = source {
                entry["_meta"]["unharnessed"]["source"] = json!(source);
            }
            if let Some(hint) = hint {
                entry["input"] = json!({ "hint": hint });
            }
            entry
        };
        json!({ "availableCommands": [
            entry("compact", "command", None, Some("[instructions]")),
            entry("goal", "command", None, Some("[objective]")),
            entry("review", "prompt", None, Some("[what to review]")),
            entry("regoal", "prompt", None, None),
            entry("new", "prompt", None, None),
            entry("two words", "prompt", None, None),
            entry("bad\u{1b}[31mname\nhere", "prompt", None, None),
            entry("skill:goal", "skill", Some("builtin"), None),
            entry("skill:tidy", "skill", Some("user"), None),
            entry("skill:review", "skill", Some("project"), None),
            entry("skill:Loud", "skill", Some("user"), None),
        ]})
    }

    fn commands() -> Vec<Command> {
        with_own(&listed(&update()))
    }

    fn names(text: &str) -> Option<Vec<String>> {
        let offer = offer(text, &commands())?;
        Some(
            offer
                .found
                .into_iter()
                .map(|command| command.name)
                .collect(),
        )
    }

    #[test]
    fn the_menu_lists_what_the_agent_offers_then_the_screens_own() {
        let all = names("/").unwrap();
        assert_eq!(
            all,
            [
                "compact",
                "review",
                "regoal",
                "skill:tidy",
                "skill:review",
                "skill:Loud",
                "new",
                "history",
                "model",
                "effort",
                "todo",
                "panel",
                "skills",
                "btw",
                "quit"
            ]
        );
        let commands = commands();
        let prompts = (commands.iter()).filter(|command| command.kind == Kind::Prompt);
        assert_eq!(prompts.count(), 2, "{commands:?}");
        let compact = commands.iter().find(|command| command.name == "compact");
        assert_eq!(compact.unwrap().takes.as_deref(), Some("instructions"));
        let review = commands.iter().find(|command| command.name == "review");
        assert_eq!(review.unwrap().takes.as_deref(), Some("[what to review]"));
        assert_eq!(review.unwrap().about, "About review.");
    }

    #[test]
    fn only_a_slash_that_starts_the_message_opens_it() {
        for text in [
            "",
            "go",
            " /go",
            "a /goal",
            "see\n/goal",
            "/tmp/a.md",
            "/ goal",
        ] {
            assert_eq!(names(text), None, "{text:?}");
        }
        assert_eq!(names("/zzz"), Some(Vec::new()));
    }

    #[test]
    fn what_is_typed_finds_the_names_that_start_with_it_first() {
        // The agent's own commands but `compact` run typed: they are not
        // offered, so `/GO` finds nothing (see `offered`).
        // `goal` runs typed now; `regoal` still contains "go".
        assert_eq!(names("/GO").unwrap(), ["regoal"]);
        assert_eq!(names("/to").unwrap(), ["todo", "history"]);
        assert_eq!(
            names("/re").unwrap(),
            ["review", "regoal", "skill:review", "history"]
        );
        // `/skill:tidy` has "ti" further in: it comes after the name that starts with it.
        assert_eq!(names("/ti").unwrap(), ["skill:tidy"]);
        assert_eq!(names("/lou").unwrap(), ["skill:Loud"]);
        assert_eq!(names("/ex").unwrap(), ["quit"]);
        assert_eq!(names("/auto").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_space_after_a_name_keeps_that_command_alone() {
        let commands = commands();
        let alone = |text: &str| {
            let offer = offer(text, &commands)?;
            assert_eq!(offer.found.len(), 1, "{text:?}");
            Some((offer.found[0].name.clone(), offer.written.unwrap()))
        };
        assert_eq!(alone("/todo "), Some(("todo".to_string(), 0)));
        assert_eq!(alone("/compact do it"), Some(("compact".to_string(), 5)));
        assert_eq!(
            alone("/compact\nline\n日本"),
            Some(("compact".to_string(), 11))
        );
        assert_eq!(alone("/tidy the docs"), Some(("skill:tidy".to_string(), 8)));
        assert_eq!(alone("/skill:tidy x"), Some(("skill:tidy".to_string(), 1)));
        // The prompt of that name, not the skill.
        assert_eq!(alone("/review x"), Some(("review".to_string(), 1)));
        assert_eq!(alone("/resume "), Some(("history".to_string(), 0)));
        assert_eq!(alone("/new "), Some(("new".to_string(), 0)));
        for text in ["/new and more", "/go ", "/zzz x", "/goa l"] {
            assert_eq!(alone(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_command_goes_to_the_agent_under_the_name_it_knows() {
        let commands = commands();
        let goes = |text: &str| sent(text, &commands);
        assert_eq!(goes("/tidy the docs"), "/skill:tidy the docs");
        assert_eq!(goes("/tidy"), "/skill:tidy");
        assert_eq!(goes("/tidy\nthe docs"), "/skill:tidy\nthe docs");
        assert_eq!(goes("/Tidy up"), "/skill:tidy up");
        assert_eq!(goes("/loud"), "/skill:Loud");
        assert_eq!(goes("/GOAL  ship it "), "/goal  ship it ");
        for text in [
            "/skill:tidy the docs",
            "/review the diff",
            "/goal tidy",
            "/new tidy",
            "/NEW tidy",
            "/missing x",
            "tidy /tidy",
            "/ tidy",
            "/tmp/tidy",
            "/",
            "",
        ] {
            assert_eq!(goes(text), text);
        }
    }

    // The failure list: the dynamic-compaction commands are not offered, or
    // one is offered with no words for what it takes, or a typed prefix does
    // not find it.
    #[test]
    fn the_context_commands_are_offered_with_what_they_take() {
        let update = json!({ "availableCommands": [
            { "name": "context", "description": "About context." },
            { "name": "decompress", "description": "About decompress." },
        ]});
        let commands = with_own(&listed(&update));
        let context = commands.iter().find(|c| c.name == "context").unwrap();
        assert_eq!(context.takes, None);
        assert_eq!(context.kind, Kind::Command);
        let decompress = commands.iter().find(|c| c.name == "decompress").unwrap();
        assert_eq!(decompress.takes.as_deref(), Some("blockId"));
        assert_eq!(decompress.kind, Kind::Command);
        let found = |text: &str| {
            (offer(text, &commands).unwrap().found)
                .into_iter()
                .map(|command| command.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(found("/con"), ["context"]);
        assert_eq!(found("/dec"), ["decompress"]);
        assert_eq!(offer("/decompress b3", &commands).unwrap().written, Some(2));
    }

    #[test]
    fn enter_sends_one_of_the_screens_own_and_a_name_typed_whole() {
        let commands = commands();
        let goes = |name: &str, text: &str| {
            let command = commands.iter().find(|command| command.name == name);
            Slash::goes(command.unwrap(), text)
        };
        assert!(goes("quit", "/q"));
        assert!(goes("history", "/resume"));
        assert!(goes("compact", "/compact"));
        assert!(goes("compact", "/COMPACT"));
        assert!(goes("skill:tidy", "/tidy"));
        assert!(goes("skill:tidy", "/skill:tidy"));
        assert!(!goes("compact", "/comp"));
        assert!(!goes("compact", "/"));
        assert!(!goes("skill:tidy", "/skill:"));
    }

    #[test]
    fn a_tag_in_what_the_agent_says_never_reaches_the_menu() {
        let tag = "< acp tokens=\"88\" type=\"assistant\">m00012< /acp>";
        let update = json!({ "availableCommands": [
            { "name": format!("{tag}tidy"), "description": format!("About {tag} tidy."),
              "_meta": { "unharnessed": { "kind": "prompt" } },
              "input": { "hint": format!("{tag} [text]") } },
        ]});
        let commands = listed(&update);
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert_eq!(commands[0].name, "tidy");
        assert_eq!(commands[0].about, "About tidy.");
        assert_eq!(commands[0].takes.as_deref(), Some("[text]"));
        // And a row drawn from a command built any other way strips it too.
        let command = Command {
            name: format!("{tag}tidy"),
            kind: Kind::Skill,
            takes: Some(format!("{tag}instructions")),
            about: format!("About {tag} tidy."),
        };
        let shown: String = head(&command, true).iter().map(|glyph| glyph.ch).collect();
        assert_eq!(shown, "/tidy instructions");
    }

    #[test]
    fn a_skill_whose_short_name_the_screen_owns_is_found_by_its_whole_name_only() {
        let entry = |name: &str, kind: &str| {
            json!({ "name": name, "description": format!("About {name}."),
                    "_meta": { "unharnessed": { "kind": kind } } })
        };
        let update = json!({ "availableCommands": [
            entry("skill:new", "skill"),
            entry("skill:resume", "skill"),
            entry("Resume", "prompt"),
            entry("review", "prompt"),
            entry("skill:review", "skill"),
        ]});
        let commands = with_own(&listed(&update));
        let found = |text: &str| {
            offer(text, &commands)
                .unwrap()
                .found
                .iter()
                .map(|command| command.name.clone())
                .collect::<Vec<_>>()
        };
        // The prompt named like the screen's alias, in another case, is
        // the screen's; the skills keep their whole names.
        assert!(!commands.iter().any(|command| command.name == "Resume"));
        assert_eq!(found("/new"), ["new"]);
        assert_eq!(found("/resume"), ["history"]);
        assert_eq!(found("/skill:new"), ["skill:new"]);
        assert_eq!(found("/review"), ["review"]);
        assert_eq!(found("/rev"), ["review", "skill:review"]);
        assert_eq!(sent("/resume the chat", &commands), "/resume the chat");
        assert_eq!(sent("/skill:new tidy", &commands), "/skill:new tidy");
        let skill = commands
            .iter()
            .find(|command| command.name == "skill:new")
            .unwrap();
        assert!(!Slash::goes(skill, "/new"));
        assert!(Slash::goes(skill, "/skill:new"));
    }

    #[test]
    fn a_listed_update_is_bounded_and_each_name_offered_once() {
        let entry = |name: String, description: String| {
            json!({ "name": name, "description": description,
                    "_meta": { "unharnessed": { "kind": "prompt" } } })
        };
        let update = json!({ "availableCommands": [
            entry("tidy".to_string(), "First.".to_string()),
            entry("TIDY".to_string(), "Again.".to_string()),
            entry("n".repeat(129), "Too long a name.".to_string()),
            entry("long".to_string(), "x".repeat(600)),
        ]});
        let commands = listed(&update);
        let names: Vec<&str> = commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(names, ["tidy", "long"]);
        assert_eq!(commands[0].about, "First.");
        assert_eq!(commands[1].about.len(), super::SAID_CHARS);

        let many: Vec<serde_json::Value> = (0..600)
            .map(|at| entry(format!("c{at}"), "x".to_string()))
            .collect();
        assert_eq!(
            listed(&json!({ "availableCommands": many })).len(),
            super::LISTED
        );
    }
}
