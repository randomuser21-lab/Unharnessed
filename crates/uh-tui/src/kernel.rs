//! The kernel's panel: the commands the agent left serving in the
//! background, with their last lines, and the variables of its REPL
//! (`_unharnessed/kernel/*`, crates/uh-daemon/src/acp/kernel.rs). The rows
//! follow what the panel shows: only a command that
//! listens on a port is listed, while it runs; one that ends well lights up
//! and goes, any other goes at once; a variable lights up when it is made
//! or bound to another object, and opens on the start of its value
//! (`_unharnessed/kernel/preview`). A command stopped from the panel
//! (`_unharnessed/kernel/kill`) shows stopped at once.

use serde::Deserialize;
use serde_json::Value;

use crate::fold::{Fold, Folds};
use crate::settings::Object;
use crate::text::clean;
use sent::Changed;

/// The `_unharnessed/kernel/changed` params, as the agent writes them
/// (`crates/uh-daemon/src/acp/kernel.rs`). The three lists are sent one at a
/// time: one the agent left out says nothing about that part of the panel.
mod sent {
    use serde::Deserialize;

    use crate::settings::{Given, Object};

    #[derive(Debug, Default, Deserialize)]
    pub(super) struct Changed {
        #[serde(default)]
        pub(super) commands: Given<Vec<Object<Activity>>>,
        #[serde(default)]
        pub(super) jobs: Given<Vec<Object<Job>>>,
        #[serde(default)]
        pub(super) variables: Given<Vec<Object<Variable>>>,
    }

    /// A command the agent left serving in the background (`bash_activity`).
    #[derive(Debug, Default, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct Activity {
        #[serde(default)]
        pub(super) id: Given<String>,
        /// The command as the agent wrote it.
        #[serde(default)]
        pub(super) command: Given<String>,
        #[serde(default)]
        pub(super) status: Given<String>,
        #[serde(default)]
        pub(super) killed: Given<bool>,
        #[serde(default)]
        pub(super) ports: Given<Vec<Given<u64>>>,
        #[serde(default)]
        pub(super) exit_code: Given<i64>,
        #[serde(default)]
        pub(super) duration_ms: Given<f64>,
    }

    /// One job of the kernel's own queue.
    #[derive(Debug, Default, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct Job {
        #[serde(default)]
        pub(super) id: Given<String>,
        #[serde(default)]
        pub(super) status: Given<String>,
        #[serde(default)]
        pub(super) source_index: Given<u64>,
        #[serde(default)]
        pub(super) duration_ms: Given<u64>,
    }

    /// A variable of the agent's REPL.
    #[derive(Debug, Default, Deserialize)]
    pub(super) struct Variable {
        #[serde(default)]
        pub(super) name: Given<String>,
        /// `type` on the wire: what the variable holds.
        #[serde(default, rename = "type")]
        pub(super) kind: Given<String>,
        #[serde(default)]
        pub(super) rev: Given<String>,
        /// Its value, when short enough for the agent to send whole.
        #[serde(default)]
        pub(super) value: Given<String>,
        /// A function's signature.
        #[serde(default)]
        pub(super) signature: Given<String>,
        /// An array's shape, and what it holds.
        #[serde(default)]
        pub(super) shape: Given<Vec<Given<u64>>>,
        #[serde(default)]
        pub(super) dtype: Given<String>,
        #[serde(default)]
        pub(super) unit: Given<String>,
        /// How many it holds, counted by the agent.
        #[serde(default)]
        pub(super) len: Given<u64>,
    }
}

/// A command's lines the panel shows.
pub(crate) const TAIL_LINES: usize = 7;
/// An ended command stays this long, then goes; a stopped one, less.
const OK_STAYS: f64 = 2.8;
const KILLED_STAYS: f64 = 0.9;
/// How long a row takes to leave.
pub(crate) const LEAVE: f64 = 0.46;
/// How often an open command's last lines are asked for again, and a value
/// the kernel was too busy to give.
const TAIL_EVERY: f64 = 1.0;
const PREVIEW_AGAIN: f64 = 0.6;
/// What a stopped command's lines end on.
const INTERRUPT: &str = "^C";
/// The status a listed command carries while it still runs; any other is the
/// agent saying it ended.
const RUNNING: &str = "running";

/// How a command stands on the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Running,
    Ok,
    Killed,
    Ended,
}

#[derive(Clone, Debug)]
pub(crate) struct TailLine {
    pub text: String,
    /// When it came, if the tail had lines before it: it comes in.
    pub fresh: Option<f64>,
}

#[derive(Clone, Debug)]
pub(crate) struct Command {
    /// Its own number on the panel, for as long as it is listed.
    pub key: usize,
    pub id: String,
    /// The command as the agent wrote it.
    pub line: String,
    pub phase: Phase,
    pub ports: Vec<u64>,
    /// How long it ran, once ended.
    pub duration: Option<f64>,
    /// When the panel first listed it, and when the agent first told of it.
    pub shown: f64,
    pub started: f64,
    /// When it ended, on the list.
    pub ended: Option<f64>,
    pub tail: Vec<TailLine>,
    /// When its last lines were last asked for.
    asked: Option<f64>,
}

impl Command {
    /// The interrupt closes its lines.
    fn interrupt(&mut self, now: f64) {
        self.tail.push(TailLine {
            text: INTERRUPT.to_string(),
            fresh: Some(now),
        });
        let extra = self.tail.len().saturating_sub(TAIL_LINES);
        self.tail.drain(..extra);
    }

    /// When the row starts to leave, once the command has ended.
    #[must_use]
    pub(crate) fn leaves(&self) -> Option<f64> {
        let stays = match self.phase {
            Phase::Running => return None,
            Phase::Ok => OK_STAYS,
            Phase::Killed => KILLED_STAYS,
            Phase::Ended => 0.0,
        };
        self.ended.map(|ended| ended + stays)
    }
}

/// The start of a variable's value, as the kernel formats it.
#[derive(Clone, Debug)]
pub(crate) struct Preview {
    pub text: String,
    /// It keeps its columns (a table, a repr over lines); else it wraps.
    pub code: bool,
    /// The value goes on after it.
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Variable {
    /// Its own number on the panel, for as long as it is listed.
    pub key: usize,
    pub name: String,
    pub kind: String,
    rev: String,
    /// Its value when short, a function's signature, or a size.
    pub meta: String,
    /// The start of its value, once the kernel gave it; else why it could not.
    pub preview: Option<Result<Preview, String>>,
    /// When the panel first listed it.
    pub shown: f64,
    /// When the kernel dropped it: the row leaves.
    pub left: Option<f64>,
    /// When its value was last asked for, and whether the answer is still to come.
    asked: Option<f64>,
    waits: bool,
    /// The object the value shown is of: asked again once it is another.
    of: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Job {
    pub id: String,
    pub status: String,
    pub source_index: usize,
    pub duration_ms: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Kernel {
    pub commands: Vec<Command>,
    pub jobs: Vec<Job>,
    pub variables: Vec<Variable>,
    /// When the panel first had something to show.
    pub opened: Option<f64>,
    /// When each command was first on the agent's list: its time counts from there.
    seen: std::collections::HashMap<String, f64>,
    /// How many rows the panel has listed: the next one's number.
    listed: usize,
}

impl Kernel {
    /// Nothing to show: the panel is not drawn.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.commands.is_empty() && self.jobs.is_empty() && self.variables.is_empty()
    }

    /// `_unharnessed/kernel/changed`: a list, again, each time it changes.
    ///
    /// The params arrive as a `Value` in the notification; they are read once,
    /// here, and the panel works on `sent` from then on.
    pub(crate) fn changed(&mut self, now: f64, params: &Value) {
        let sent = Object::<Changed>::deserialize(params)
            .ok()
            .and_then(|given| given.0);
        if let Some(sent) = sent {
            if let Some(commands) = sent.commands.0 {
                self.set_commands(now, &commands);
            }
            if let Some(jobs) = sent.jobs.0 {
                self.set_jobs(&jobs);
            }
            if let Some(variables) = sent.variables.0 {
                self.set_variables(now, &variables);
            }
        }
        if self.opened.is_none() && !self.is_empty() {
            self.opened = Some(now);
        }
    }

    fn set_jobs(&mut self, list: &[Object<sent::Job>]) {
        self.jobs = list
            .iter()
            .filter_map(|row| {
                let job = row.0.as_ref()?;
                Some(Job {
                    id: job.id.said().to_string(),
                    status: job.status.said().to_string(),
                    source_index: job.source_index.0.unwrap_or(0) as usize,
                    duration_ms: job.duration_ms.0.unwrap_or(0),
                })
            })
            .collect();
    }

    fn set_commands(&mut self, now: f64, list: &[Object<sent::Activity>]) {
        for row in list {
            // A row that is not an object names no command.
            let Some(command) = row.0.as_ref() else {
                continue;
            };
            let id = command.id.said();
            let started = if let Some(started) = self.seen.get(id) {
                *started
            } else {
                self.seen.insert(id.to_string(), now);
                now
            };
            let running = command.status.said() == RUNNING;
            let killed = command.killed.0 == Some(true);
            let ports: Vec<u64> = (command.ports.0.iter().flatten())
                .filter_map(|port| port.0)
                .collect();
            // One stopped from the panel shows so before the agent says it ended.
            let stopping = (self.commands.iter())
                .any(|row| row.id == id && row.phase == Phase::Killed && row.ended.is_none());
            let phase = if killed || stopping {
                Phase::Killed
            } else if running {
                Phase::Running
            } else if command.exit_code.0 == Some(0) {
                Phase::Ok
            } else {
                Phase::Ended
            };
            let Some(row) = self.commands.iter_mut().find(|row| row.id == id) else {
                // Ended before the panel saw it serve, or not serving (yet): a
                // build or a test run ends on its own.
                if running && !ports.is_empty() {
                    self.listed += 1;
                    self.commands.push(Command {
                        key: self.listed,
                        id: id.to_string(),
                        line: clean(command.command.said()),
                        phase,
                        ports,
                        duration: None,
                        shown: now,
                        started,
                        ended: None,
                        tail: Vec::new(),
                        asked: None,
                    });
                }
                continue;
            };
            if row.phase == Phase::Running && phase == Phase::Killed {
                row.interrupt(now);
            }
            if row.ended.is_none() && !running {
                row.ended = Some(now);
            }
            row.phase = phase;
            row.ports = ports;
            row.duration = command.duration_ms.0.map(|ms| ms / 1000.0);
        }
        // The ones the agent dropped leave; a row that is not an object names
        // no command, so it neither keeps nor drops one.
        let listed = |id: &str| {
            list.iter()
                .filter_map(|sent| sent.0.as_ref())
                .any(|sent| sent.id.0.as_deref() == Some(id))
        };
        for row in &mut self.commands {
            if row.ended.is_none() && !listed(&row.id) {
                row.phase = Phase::Ended;
                row.ended = Some(now);
            }
        }
        // A command the agent dropped is not the panel's to time any more.
        self.seen.retain(|id, _| listed(id));
    }

    fn set_variables(&mut self, now: f64, list: &[Object<sent::Variable>]) {
        use std::collections::{HashMap, HashSet};
        // Each listed variable's row, by name, so the update stays linear in the
        // list's length rather than a scan of every row for each of them.
        let mut index: HashMap<String, usize> = self
            .variables
            .iter()
            .enumerate()
            .filter(|(_, row)| row.left.is_none())
            .map(|(at, row)| (row.name.clone(), at))
            .collect();
        let mut listed: HashSet<String> = HashSet::with_capacity(list.len());
        for row in list {
            // A row that is not an object names no variable.
            let Some(variable) = row.0.as_ref() else {
                continue;
            };
            let name = clean(variable.name.said());
            let meta = meta_of(variable);
            if let Some(&at) = index.get(&name) {
                let row = &mut self.variables[at];
                row.kind = clean(variable.kind.said());
                row.rev = variable.rev.said().to_string();
                row.meta = meta;
            } else {
                self.listed += 1;
                let at = self.variables.len();
                self.variables.push(Variable {
                    key: self.listed,
                    name: name.clone(),
                    kind: clean(variable.kind.said()),
                    rev: variable.rev.said().to_string(),
                    meta,
                    preview: None,
                    shown: now,
                    left: None,
                    asked: None,
                    waits: false,
                    of: None,
                });
                index.insert(name.clone(), at);
            }
            listed.insert(name);
        }
        // The ones the kernel dropped leave.
        for row in &mut self.variables {
            if row.left.is_none() && !listed.contains(&row.name) {
                row.left = Some(now);
            }
        }
    }

    /// The panel asked the agent to stop command `id`
    /// (`_unharnessed/kernel/kill`): it shows stopped at once; the agent's
    /// list then says it ended.
    pub(crate) fn stop(&mut self, now: f64, id: &str) {
        let running = |row: &&mut Command| row.id == id && row.phase == Phase::Running;
        if let Some(row) = self.commands.iter_mut().find(running) {
            row.phase = Phase::Killed;
            row.interrupt(now);
        }
    }

    /// The agent could not stop command `id`: it runs on, and shows so.
    pub(crate) fn unstopped(&mut self, id: &str) {
        let stopping =
            |row: &&mut Command| row.id == id && row.phase == Phase::Killed && row.ended.is_none();
        if let Some(row) = self.commands.iter_mut().find(stopping) {
            row.phase = Phase::Running;
            if row.tail.last().is_some_and(|line| line.text == INTERRUPT) {
                row.tail.pop();
            }
        }
    }

    /// `_unharnessed/kernel/preview` answered for the variable `name`: the
    /// start of its value, or why the kernel could not show it. While a cell
    /// runs the kernel reads no value (`busy`): what was shown stays.
    pub(crate) fn previewed(&mut self, name: &str, preview: Result<Preview, String>) {
        let Some(row) = self
            .variables
            .iter_mut()
            .find(|row| row.name == name && row.left.is_none())
        else {
            return;
        };
        row.waits = false;
        let busy = matches!(&preview, Err(why) if why == "busy");
        if !busy {
            row.of = Some(row.rev.clone());
        }
        if busy && row.preview.is_some() {
            return;
        }
        row.preview = Some(preview);
    }

    /// What the panel shows and does not have: the names of the open
    /// variables whose value is missing or of an object since replaced, and
    /// the ids of the open running commands whose last lines are due. They
    /// count as asked from `now`.
    pub(crate) fn wanted(&mut self, now: f64, open: &Folds) -> (Vec<String>, Vec<String>) {
        let due = |asked: Option<f64>, every: f64| asked.is_none_or(|asked| now - asked >= every);
        let mut names = Vec::new();
        for row in &mut self.variables {
            let shows = row.left.is_none() && open.open(Fold::Variable(row.key));
            if shows
                && !row.waits
                && row.of.as_ref() != Some(&row.rev)
                && due(row.asked, PREVIEW_AGAIN)
            {
                row.asked = Some(now);
                row.waits = true;
                names.push(row.name.clone());
            }
        }
        let mut ids = Vec::new();
        for row in &mut self.commands {
            let shows = row.phase == Phase::Running && open.open(Fold::Command(row.key));
            if shows && due(row.asked, TAIL_EVERY) {
                row.asked = Some(now);
                ids.push(row.id.clone());
            }
        }
        (names, ids)
    }

    /// `_unharnessed/kernel/tail` answered: command `id`'s last lines. The
    /// new tail is the old one moved up; the lines that came since come in.
    pub(crate) fn tail(&mut self, now: f64, id: &str, tail: &str) {
        // A stopped command's lines are closed: what was asked before stays out.
        let listed = |row: &&mut Command| row.id == id && row.phase != Phase::Killed;
        let Some(row) = self.commands.iter_mut().find(listed) else {
            return;
        };
        let text = clean(tail);
        if text.is_empty() {
            row.tail.clear();
            return;
        }
        let lines: Vec<&str> = text.split('\n').collect();
        let lines = &lines[lines.len().saturating_sub(TAIL_LINES)..];
        let before = &row.tail;
        let mut shift = 0;
        while shift < before.len()
            && !before[shift..]
                .iter()
                .enumerate()
                .all(|(at, line)| lines.get(at) == Some(&line.text.as_str()))
        {
            shift += 1;
        }
        let kept = before.len() - shift;
        let had = !before.is_empty();
        row.tail = lines
            .iter()
            .enumerate()
            .map(|(at, line)| TailLine {
                text: (*line).to_string(),
                fresh: if at < kept {
                    before[shift + at].fresh
                } else {
                    had.then_some(now)
                },
            })
            .collect();
    }

    /// The kernel went with its agent: every row leaves.
    pub(crate) fn gone(&mut self, now: f64) {
        for row in &mut self.commands {
            if row.ended.is_none() {
                row.phase = Phase::Ended;
                row.ended = Some(now);
            }
        }
        for row in &mut self.variables {
            row.left.get_or_insert(now);
        }
    }

    /// The rows that finished leaving are dropped.
    pub(crate) fn tick(&mut self, now: f64) {
        self.commands
            .retain(|row| row.leaves().is_none_or(|leaves| now < leaves + LEAVE));
        self.variables
            .retain(|row| row.left.is_none_or(|left| now < left + LEAVE));
    }
}

/// What a variable holds, in a few characters: its value when short, else
/// its signature or size.
fn meta_of(variable: &sent::Variable) -> String {
    if let Some(value) = variable.value.0.as_deref() {
        return clean(value);
    }
    if let Some(signature) = variable.signature.0.as_deref() {
        return clean(signature);
    }
    if let Some(shape) = variable.shape.0.as_ref() {
        let shape: Vec<String> = (shape.iter().filter_map(|side| side.0))
            .map(grouped)
            .collect();
        let shape = shape.join(" × ");
        return match variable.dtype.0.as_deref() {
            Some(dtype) => format!("{shape} {}", clean(dtype)),
            None => shape,
        };
    }
    if let (Some(len), Some(unit)) = (variable.len.0, variable.unit.0.as_deref()) {
        let unit = if len == 1 {
            unit.trim_end_matches('s')
        } else {
            unit
        };
        return format!("{} {unit}", grouped(len));
    }
    String::new()
}

/// `1,204,000`.
#[must_use]
pub(crate) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // How a count is written: its groups of three, and the ones a comma
    // would come at the start of.
    #[test]
    fn a_count_is_grouped_in_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000), "1,000");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(u64::MAX), "18,446,744,073,709,551,615");
    }
}
