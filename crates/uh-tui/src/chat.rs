//! The conversation as the agent tells it over ACP: what the user sent
//! (with its images), what the agent streamed back (reasoning, text,
//! Python cells), what it used, its kernel, the providers it can
//! use, its settings, the models and the reasoning efforts its session can
//! be set to, and the folder's saved conversations. It can go back to
//! before a message (`REWIND`): that message and what came after then
//! leave it. It reads the frames the agent sends over ACP, a part of them
//! for
//! now: one prompt at a time, the messages sent into its turn, the turns
//! the agent starts on its own, a saved conversation coming back, where
//! the conversation was compacted. A new agent is a new conversation, and so
//! is a session that opens: it starts again from nothing when one begins
//! (`anew`, or `Session::begin` for a fresh agent) — never because a frame was
//! sent.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use uh_types::acp::meta::{UnharnessedTuiMeta, UNHARNESSED_TUI_NAMESPACE};

use crate::acp;
use crate::history::{self, Saved};
use crate::json::why;
use crate::kernel::{Kernel, Preview};
use crate::mention::without_links;
use crate::message::{Attached, Message, UNNAMED};
use crate::models::{self, Model};
use crate::motion::{Wave, THOUGHT_COOL, WAVE_FADE};
use crate::providers::Providers;
use crate::settings::Settings;
use crate::skills::Skills;
use crate::slash::{self, Command};
use crate::text::{clean, Cleaner};

/// A message into the running turn (`crates/uh-daemon/src/acp/steer.rs`).
pub(crate) const STEER: &str = "_unharnessed/session/steer";
/// What stops a command the agent left running (`crates/uh-daemon/src/acp/kernel.rs`).
pub(crate) const KILL: &str = "_unharnessed/kernel/kill";
/// Takes the conversation back to before a prompt, to send it again
/// changed (`crates/uh-daemon/src/acp/rewind.rs`).
pub(crate) const REWIND: &str = "_unharnessed/session/rewind";
/// What a prompt with images carries beside its blocks (`_meta`): their names,
/// in the client's own namespace.
#[must_use]
pub(crate) fn named(images: &[Attached]) -> Value {
    let names: Vec<String> = images.iter().map(|image| image.name.clone()).collect();
    serde_json::json!({
        UNHARNESSED_TUI_NAMESPACE: UnharnessedTuiMeta {
            images: Some(names),
            side: None,
        }
    })
}

/// How long before it came a saved conversation is dated: it happened
/// before, so nothing of it moves in, and the panel opens on its variables.
const LONG_AGO: f64 = 1.0e5;
/// How long a streamed update is kept before it is pruned: the wave no longer
/// fades a frame, so this only bounds the front's history.
const WAVE_KEEP: f64 = WAVE_FADE + THOUGHT_COOL;

/// The most raw text a stream holds uncleaned: past it, a chunk settles
/// the stream where it stands, so what came is never kept twice (once raw,
/// once clean) without bound, however long the stream runs.
const REST_MOST: usize = 64 * 1024;

/// How much of a stream's end is scanned for a tag still being written, and
/// the most of one held back: a whole tag is a few dozen bytes, so an opener
/// with far more than this after it is prose that quotes one, shown as it is.
const TAG_TAIL: usize = 512;
const TAG_HOLD: usize = 256;

/// `text` as a finished surface shows it: harness tags stripped whole and a
/// tag still being written at its end held back, on top of [`clean`] for the
/// controls. Fenced tags are quoted data and stay (see `acp::screen`).
fn screened(text: &str) -> String {
    acp::screen(text, true).into_owned()
}

/// A text as it streams in.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stream {
    /// What came since the last settle, as it came: only the new chunk is
    /// cleaned when the stream settles, onto the clean text already shown.
    rest: String,
    /// Clean, as shown.
    pub text: String,
    /// The cleaning state at the end of `text`: how an escape or a carriage
    /// return cut by a chunk boundary goes on in the next chunk.
    cleaner: Cleaner,
    /// The bytes of `text` the cleaner produced: a `text` set from outside
    /// (none in the conversation, the tests) is told by their differing.
    settled: usize,
    pub wave: Wave,
    /// The rest has not been cleaned since the last chunk.
    stale: bool,
    /// When the last chunk came, until the frame settles it.
    pending: Option<f64>,
}

impl Stream {
    fn push(&mut self, now: f64, chunk: &str) {
        self.rest.push_str(chunk);
        self.stale = true;
        self.pending = Some(now);
        if self.rest.len() > REST_MOST {
            self.settle();
        }
    }

    /// The text that came cleaned once a frame and not once a chunk, a piece
    /// at a time: what is drawn is what [`clean`] gives of the whole of it,
    /// however its chunks were cut, for the cost of the chunks that came
    /// since the last settle alone.
    fn settle(&mut self) {
        if self.text.len() != self.settled {
            // The clean text was replaced under the cleaner: take it as it
            // stands, its last line where a return or a tab would count from.
            let line = self.text.rfind('\n').map_or(0, |at| at + 1);
            let column = self.text[line..].chars().count();
            self.cleaner = Cleaner::at(line, column);
            self.settled = self.text.len();
        }
        if !self.stale {
            return;
        }
        self.stale = false;
        let rest = std::mem::take(&mut self.rest);
        self.cleaner.feed_str(&mut self.text, &rest);
        self.hold_pending_tag();
        self.settled = self.text.len();
        if let Some(now) = self.pending.take() {
            self.wave
                .arrive(now, u32::try_from(self.text.len()).unwrap_or(u32::MAX));
        }
    }

    /// Hold back a tag the stream is still writing: half of one must not
    /// show, in a thought or in a text a tool call or the output limit cut
    /// off, nor be copied from the glyphs those draw. The held piece goes
    /// back to `rest` and is cleaned again with what comes next, so a tag
    /// completed by a later chunk is whole in the text the draw strips it
    /// from; one never completed stays held, unseen. `acp::pending` is
    /// test-only, so the piece is read off the screen pair: the text as
    /// shown whole (`streaming` off) ends with it, the text as shown while
    /// streaming (`on`) is its prefix. Only a short piece is held (see
    /// `TAG_HOLD`), and only when the tail could hold an opener at all.
    fn hold_pending_tag(&mut self) {
        let tail = self.text.len().saturating_sub(TAG_TAIL);
        if !self.text[tail..].contains("acp") {
            return;
        }
        let whole = acp::screen(&self.text, false);
        let shown = acp::screen(&self.text, true);
        if whole == shown || !whole.starts_with(shown.as_ref()) {
            return;
        }
        let held = &whole[shown.len()..];
        if held.is_empty() || held.len() > TAG_HOLD {
            return;
        }
        let at = self.text.len() - held.len();
        if &self.text[at..] != held {
            return;
        }
        let held = held.to_string();
        self.text.truncate(at);
        let line = self.text.rfind('\n').map_or(0, |at| at + 1);
        let column = self.text[line..].chars().count();
        self.cleaner = Cleaner::at(line, column);
        self.settled = self.text.len();
        self.rest = held;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolStatus {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Info,
    Warning,
    Error,
}

/// What a tool call ran, as the wire says it: the daemon titles a Python
/// cell `Python cell` and every other tool by its own name, and gives the
/// call its ACP `kind`. What a run of cells reads on its one line comes
/// from here, never from the title on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ran {
    /// A Python cell: `ipython`, whose code is what it ran.
    Python,
    /// A command in the shell: `bash`, whose ACP kind is `execute`.
    Command,
    /// Another tool: a file read or written, an integration's own.
    Other,
}

#[derive(Clone, Debug)]
pub(crate) enum Kind {
    /// The model's reasoning: when it started, and when it was over.
    Thought {
        stream: Stream,
        started: f64,
        ended: Option<f64>,
    },
    Text(Stream),
    Tool {
        id: String,
        /// `Python cell`, or the tool's name.
        title: String,
        /// What it ran, from the wire.
        ran: Ran,
        status: ToolStatus,
        /// The cell's code, or the tool's input as JSON.
        input: String,
        output: Option<String>,
        /// The exception a failed cell raised.
        error: Option<String>,
        /// How many images the cell loaded into the context.
        images: usize,
    },
    Notice {
        tone: Tone,
        text: String,
    },
    /// Where the conversation was compacted (`/compact`, or on its own:
    /// `auto`). Once over: when, how many tokens it summarized, and the
    /// summary; while it runs, none of them.
    Compaction {
        auto: bool,
        ended: Option<f64>,
        tokens: u64,
        summary: Option<String>,
    },
    /// One compression block of the dynamic compaction journal: the id the
    /// model's `<context-fold bN …>` line names, the refs its coverage hides,
    /// what folding them saved, and its summary. Distinct from
    /// [`Kind::Compaction`]: that is the base summarizer's record, this is one
    /// reversible fold whose originals stay in the session.
    ContextFold {
        block_id: String,
        /// The covered `mNNNNN` refs, as the header renders them
        /// (`m00012–m00019`), or empty when the event named none.
        refs: String,
        tokens_before: u64,
        tokens_after: u64,
        summary: Option<String>,
        /// `decompress` stopped this block masking: its coverage is served
        /// again, and the block reads as unfolded instead of folded.
        expanded: bool,
    },
    /// The kernel came back with the conversation's variables, or could
    /// not: a line of its own, which lands when it comes.
    Kernel {
        restored: bool,
    },
}

/// What a turn shows, in the order the agent did it.
#[derive(Clone, Debug)]
pub(crate) struct Item {
    /// When it came.
    pub at: f64,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TurnState {
    Running,
    Done,
    Cancelled,
    Failed(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Turn {
    /// What the user sent; absent on a turn the agent started on its own.
    pub prompt: Option<String>,
    /// The images that went with it.
    pub images: Vec<Attached>,
    /// Where the conversation stood before it, as the agent names it: it
    /// can go back there, for the message to be sent again changed.
    pub rewind: Option<String>,
    /// What woke the agent, on its own turns.
    pub wake: Option<String>,
    pub state: TurnState,
    pub items: Vec<Item>,
    /// When it showed, when the agent began it, when it ended.
    pub at: f64,
    pub began: f64,
    pub ended: Option<f64>,
    /// A turn of a saved conversation that came back: how long it took, and
    /// its reasoning, was not kept.
    pub replayed: bool,
    /// A side question (`/btw`): shown as a transient follow-up, never added
    /// to the transcript or the session log.
    pub side: bool,
    /// How often what this turn shows was rewritten in place (a cell's
    /// output arriving late, a fold block rewritten): counted so the rows
    /// kept of a still turn are laid out again from then on, never kept
    /// from before the rewrite. A new item changes the item count beside
    /// it; this counts the writes that do not.
    pub epoch: u64,
}

impl Turn {
    /// A turn at `now`, in `state`: every field a turn has before the site that
    /// builds it says what only it knows.
    pub(crate) fn new(now: f64, state: TurnState) -> Self {
        Turn {
            prompt: None,
            images: Vec::new(),
            rewind: None,
            wake: None,
            state,
            items: Vec::new(),
            at: now,
            began: now,
            ended: None,
            side: false,
            replayed: false,
            epoch: 0,
        }
    }

    /// What this turn shows was rewritten in place: rows kept of it are
    /// no longer the rows it draws.
    pub(crate) fn touch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    #[must_use]
    pub(crate) fn running(&self) -> bool {
        self.state == TurnState::Running
    }
}

/// What the conversation has used (`_meta.unharnessed.usage`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Usage {
    /// The context's tokens; absent until a reply measures it.
    pub tokens: Option<u64>,
    /// The model's context window; 0 when unknown.
    pub window: u64,
    /// The context's tokens past which a compaction runs on its own; absent
    /// when automatic compaction is off. Nothing else on the screen says it.
    pub compact_at: Option<u64>,
    /// What the conversation has cost so far, in dollars, at the catalog's
    /// prices (the replies and the compaction summaries).
    pub cost: f64,
    /// Dollars the provider's cache reads saved.
    pub cache_saved: f64,
    /// The session's mean time-to-first-token, in ms; absent until a
    /// completed request measured it.
    pub avg_ttft_ms: Option<f64>,
    /// The session's mean output throughput, in tokens per second;
    /// absent until a completed request produced output.
    pub avg_tokens_per_sec: Option<f64>,
}

/// What a request the client sent was for, until its answer comes.
enum Asked {
    Session,
    Prompt(usize),
    /// The launch's `session/list`: which conversation the agent holds. Its
    /// answer is the stage machine's (`Stage::Finding`), not the screen's.
    Held,
    /// A side question (`/btw`) being sent: the marker `sent` replaces with
    /// `Prompt` once its turn starts.
    Side,
    Steer,
    Tail(String),
    Preview(String),
    /// A command the panel stops.
    Kill(String),
    /// An option of the session set: what it was before, to put back if it is refused.
    Option(Box<Set>),
    /// The folder's saved conversations, and one of them deleted.
    History,
    Forget(String),
    /// The conversation taken back to before that turn.
    Rewind(usize),
}

/// The session's options as the screen shows them: the model in use (its
/// value, its name, its provider) and the reasoning effort.
#[derive(Clone)]
struct Set {
    chosen: Option<String>,
    model: Option<String>,
    maker: Option<String>,
    effort: Option<String>,
}

#[derive(Default)]
pub(crate) struct Chat {
    /// Every turn of the conversation, oldest first. Unbounded for now: a long
    /// session keeps all of them, each with its items, in memory. Bounding it
    /// (a budget or an LRU that drops the oldest) is not a local change: a turn's
    /// index is its identity throughout the screen — rewind cuts at an index,
    /// `forget` truncates, the transcript and the kept rows key on it — and a
    /// dropped turn has no rehydration path yet, the agent replays only what it
    /// is asked to load. So the RAM this costs is documented, not yet capped.
    pub turns: Vec<Turn>,
    pub usage: Option<Usage>,
    /// The model's name and the reasoning effort, as the session's options give them.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The efforts the model takes, from the least: the session's options list them.
    pub efforts: Vec<String>,
    /// The models the session can run on, and the value of the one in use.
    pub models: Vec<Model>,
    pub chosen: Option<String>,
    /// The commands, prompt templates and skills the agent takes after a
    /// `/`, as it last listed them.
    pub commands: Arc<Vec<Command>>,
    /// The folder's saved conversations, once the agent listed them; why
    /// it could not, or could not delete one.
    pub history: Option<Vec<Saved>>,
    pub history_error: Option<String>,
    /// The agent that held this conversation is gone: nothing more can be
    /// sent until a new chat starts one. Set with the notice that says it
    /// stopped, cleared when a conversation begins (`anew`).
    pub gone: bool,
    pub kernel: Kernel,
    /// The providers the agent can use, and the sign-in under way.
    pub providers: Providers,
    /// The agent's settings.
    pub settings: Settings,
    /// The skills the agent resolves, and the toggles the screen makes.
    pub skills: Skills,
    /// The turn the next going back cuts the conversation at, and how the
    /// last one went: the turn it cut at, or why it was refused.
    cut: Option<usize>,
    pub rewound: Option<Result<usize, String>>,
    /// The open session's id, as the agent gave it.
    pub session: Option<String>,
    /// The saved conversation the session writes to, as the agent names
    /// it: its id and its file, either of which a saved-conversation
    /// launch takes.
    pub saved: Option<(String, String)>,
    /// The plan panel's state, read on a signal rather than on a frame.
    pub plan: crate::todo::Panel,
    /// A saved conversation is coming back: the agent replays its turns.
    loading: bool,
    /// The kernel came back with the saved variables: the next list of them is no news.
    restored: bool,
    /// The provider of the model in use.
    pub maker: Option<String>,
    asked: HashMap<i64, Asked>,
    /// Our prompt, sent and not answered yet.
    sent_turn: Option<usize>,
    /// The messages sent into the running turn that it has not taken yet,
    /// each with its request, in the order they went.
    steering: Vec<(i64, Message)>,
    /// The ones it refused, or ended without taking: to send again.
    back: Vec<Message>,
    /// The turn the agent's updates go to: ours, or one it started.
    live: Option<usize>,
    /// The agent's turn ids, ours.
    ids: HashMap<i64, usize>,
    /// The last streamed item's message and kind: chunks of the same join it.
    streaming: Option<(bool, String)>,
    /// The reasoning under way: its turn and its place there.
    thinking: Option<(usize, usize)>,
    /// The compaction under way: its turn and its place there.
    compacting: Option<(usize, usize)>,
    /// The last nudge the agent published, and the last forced compaction
    /// turn: both are published as they stand, so only a change in them is
    /// news in the conversation.
    nudged: Option<(u64, String)>,
    forced: Option<(Option<u64>, bool)>,
    /// The last `event_sequence` seen, connection-wide: a jump in it is a
    /// frame the producer dropped (its bounded queue), said on screen
    /// instead of passing in silence. Reset when a conversation begins.
    seq: Option<u64>,
    /// The first turn `tick` has not settled and seen its wave expire:
    /// turns before it need no visit until they are cut away.
    ticked: usize,
    /// Which turn each `ContextFold` block lives in, so a second update for
    /// one block finds it without scanning the whole history.
    fold_at: HashMap<String, usize>,
    /// Per command whose last lines could not be read: how often it failed
    /// and when it may be asked again (backing off), so a wedged kernel is
    /// not asked every second for ever.
    tail_backoff: HashMap<String, (u32, f64)>,
}

mod answer;
mod flow;
mod tools;
mod update;
mod wire;

impl Chat {
    /// The active side question (`/btw`): the newest side turn, wherever
    /// it stands. A notice landed after it (a queued second question, an
    /// image, the agent stopping) does not bury it: it is still the one
    /// on screen, and Esc still returns from it.
    pub(crate) fn side_turn(&self) -> Option<usize> {
        self.turns.iter().rposition(|turn| turn.side)
    }

    /// A conversation begins: the screen keeps no turn of another one, and the
    /// session the agent gave for it is not this one's. What was asked of the
    /// agent itself — its settings, its providers, its commands, the folder's
    /// saved conversations, the requests still waiting for an answer — is not a
    /// conversation and stays, so this can run on an agent the screen has
    /// already talked to. Idempotent: a screen with no conversation is already
    /// so.
    pub(crate) fn anew(&mut self) {
        self.truncate_after(0);
        self.usage = None;
        self.model = None;
        self.effort = None;
        self.efforts.clear();
        self.models.clear();
        self.chosen = None;
        self.maker = None;
        self.session = None;
        self.saved = None;
        self.loading = false;
        self.restored = false;
        self.cut = None;
        self.rewound = None;
        self.steering.clear();
        self.back.clear();
        self.gone = false;
        self.nudged = None;
        self.forced = None;
        self.seq = None;
        self.tail_backoff.clear();
        self.plan = crate::todo::Panel::default();
        // The panel shows what this session's kernel holds: another one's
        // commands and variables are not this conversation's, and a new one
        // says nothing until it runs something.
        self.kernel = Kernel::default();
    }

    /// Drop every side turn, wherever it stands: what came after one
    /// (notices, a turn of the main conversation) stays, and every index
    /// that named a kept turn is remapped to its new place. Answers
    /// whether one was there.
    pub(crate) fn dismiss_side(&mut self) -> bool {
        if !self.turns.iter().any(|turn| turn.side) {
            return false;
        }
        let mut remap: Vec<Option<usize>> = Vec::with_capacity(self.turns.len());
        let mut kept: Vec<Turn> = Vec::with_capacity(self.turns.len());
        for turn in std::mem::take(&mut self.turns) {
            if turn.side {
                remap.push(None);
            } else {
                remap.push(Some(kept.len()));
                kept.push(turn);
            }
        }
        self.turns = kept;
        let moved = |at: usize| remap.get(at).copied().flatten();
        self.ids.retain(|_, kept| moved(*kept).is_some());
        for kept in self.ids.values_mut() {
            *kept = moved(*kept).unwrap_or_default();
        }
        self.sent_turn = self.sent_turn.and_then(moved);
        self.live = self.live.and_then(moved);
        if let Some((turn, at)) = self.thinking {
            self.thinking = moved(turn).map(|turn| (turn, at));
        }
        if let Some((turn, at)) = self.compacting {
            self.compacting = moved(turn).map(|turn| (turn, at));
        }
        self.cut = self.cut.and_then(moved);
        self.asked.retain(|_, asked| match asked {
            Asked::Prompt(turn) | Asked::Rewind(turn) => moved(*turn).is_some(),
            _ => true,
        });
        for asked in self.asked.values_mut() {
            match asked {
                Asked::Prompt(turn) | Asked::Rewind(turn) => {
                    *turn = moved(*turn).unwrap_or_default();
                }
                _ => {}
            }
        }
        if let Some(Ok(turn)) = self.rewound {
            self.rewound = moved(turn).map(Ok);
        }
        self.fold_at.retain(|_, kept| moved(*kept).is_some());
        for kept in self.fold_at.values_mut() {
            *kept = moved(*kept).unwrap_or_default();
        }
        self.streaming = None;
        self.ticked = 0;
        true
    }

    /// The conversation is cut at `turn`: that turn and what came after it are
    /// no longer in it, and no index of the screen points past the cut.
    pub(super) fn truncate_after(&mut self, turn: usize) {
        self.turns.truncate(turn);
        self.ids.retain(|_, kept| *kept < turn);
        self.fold_at.retain(|_, kept| *kept < turn);
        self.ticked = self.ticked.min(turn);
        let gone = |kept: &usize| *kept >= turn;
        if self.sent_turn.as_ref().is_some_and(gone) {
            self.sent_turn = None;
        }
        if self.live.as_ref().is_some_and(gone) {
            self.live = None;
        }
        if self.thinking.is_some_and(|(kept, _)| kept >= turn) {
            self.thinking = None;
        }
        if self.compacting.is_some_and(|(kept, _)| kept >= turn) {
            self.compacting = None;
        }
        self.streaming = None;
    }
}

fn compacts(turn: &Turn) -> bool {
    let text = turn.prompt.as_deref().unwrap_or_default();
    text.strip_prefix("/compact")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// What a prompt's blocks say, as the user wrote it: its text, without
/// the links that go with it, and its images, each by the name the
/// prompt gives it beside its blocks.
///
/// The blocks are the user's own JSON (`parse_prompt_blocks` in the contract
/// splits them for the agent's side, and drops the per-image names this screen
/// shows), so they are read as they came.
fn message(params: Option<&Value>) -> Message {
    let blocks = || {
        (params.and_then(|params| params.get("prompt")))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let text: Vec<&str> = blocks()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    let names = params.map_or_else(Vec::new, |params| {
        (params.get("_meta"))
            .and_then(|meta| meta.get(UNHARNESSED_TUI_NAMESPACE))
            .and_then(|tui| serde_json::from_value::<UnharnessedTuiMeta>(tui.clone()).ok())
            .and_then(|tui| tui.images)
            .unwrap_or_default()
    });
    let name = |at: usize| names.get(at).map(String::as_str);
    let images = blocks()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("image"))
        .enumerate()
        .filter_map(|(at, block)| image(block, name(at).unwrap_or(UNNAMED)));
    // As sent, verbatim: this text is kept on the turn and brought back
    // to the message box to be changed or sent again, so cleaning it here
    // (a lone return rewrites its line, escapes go, tabs become spaces)
    // would have the resend differ from what was sent. The draw
    // neutralizes controls through its glyphs instead.
    Message {
        text: text.join("\n"),
        images: images.collect(),
    }
}

/// The image a block of a prompt is, called `name`.
fn image(block: &Value, name: &str) -> Option<Attached> {
    if block.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    Some(Attached {
        // As named, verbatim: the name is sent back with a resend.
        name: name.to_string(),
        mime: block.get("mimeType")?.as_str()?.to_string(),
        data: block.get("data")?.as_str()?.into(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn turn(prompt: &str) -> Turn {
        Turn {
            prompt: Some(prompt.to_string()),
            ..Turn::new(0.0, TurnState::Running)
        }
    }

    // How a stream settled a piece at a time can differ from one cleaned
    // whole at the end: a chunk cut inside an escape or after a carriage
    // return, a second settle cleaning nothing twice, and raw text past
    // what a stream holds uncleaned, settled where it stands.
    #[test]
    fn a_stream_settles_each_chunk_once() {
        let mut stream = Stream::default();
        for (at, chunk) in [
            "a\u{1b}[3",
            "1mred\r",
            "green\t",
            "x\u{1b}]0;t\u{7}y",
        ]
        .iter()
        .enumerate()
        {
            stream.push(at as f64, chunk);
            stream.settle();
        }
        // The chunks above are pieces of this whole:
        let whole = "a\u{1b}[31mred\rgreen\tx\u{1b}]0;t\u{7}y";
        let mut all = Stream::default();
        all.push(0.0, whole);
        all.settle();
        assert_eq!(stream.text, "green   xy");
        assert_eq!(stream.text, all.text);
        assert!(stream.rest.is_empty(), "settled raw text is let go of");
        // Settling again cleans nothing twice.
        stream.settle();
        assert_eq!(stream.text, all.text);

        // Past what is held uncleaned, a chunk settles as it comes.
        let mut long = Stream::default();
        long.push(0.0, &"é".repeat(super::REST_MOST / 2 + 1));
        assert!(long.rest.is_empty(), "a long chunk is settled where it stands");
        assert_eq!(long.text.len(), super::REST_MOST + 2);
        long.push(1.0, "x\r");
        long.push(2.0, "y");
        long.settle();
        assert!(long.text.ends_with("y"), "a return still rewrites its line");
    }

    // A record nothing can answer is kept for the life of the agent, and the
    // map grows with every turn that ends before its steer is answered. Both
    // cases are invisible on screen, so they are checked here: a steer past
    // its turn goes, a listing that can still answer stays, and a dead agent
    // -- which answers nothing -- leaves no record at all.
    #[test]
    fn a_request_nothing_can_answer_leaves_no_record() {
        let mut chat = Chat::default();
        chat.turns.push(turn("one"));
        chat.asked.insert(1, Asked::Steer);
        chat.asked.insert(2, Asked::History);
        chat.end(0.0, 0, TurnState::Done);
        assert!(
            !chat.asked.contains_key(&1),
            "a steer whose turn ended has no answer left"
        );
        assert!(
            chat.asked.contains_key(&2),
            "a listing can answer after a turn ends"
        );

        chat.asked.insert(3, Asked::Steer);
        chat.stopped(1.0, "the agent went", &[]);
        assert!(chat.asked.is_empty(), "a dead agent answers nothing");
    }

    // How a prompt could be read wrong: its blocks taken for one text, an
    // image without a name shifting the names of the ones after it, a block
    // that is neither text nor image adding a word of its own.
    #[test]
    fn a_prompt_is_read_as_its_blocks() {
        let asked = json!({ "prompt": [
            { "type": "text", "text": "one" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "tool", "name": "shell" },
            { "type": "text", "text": "two" },
            { "type": "image", "mimeType": "image/png", "data": "BB==" },
        ], "_meta": { "unharnessedTui": { "images": ["first.png"] } } });
        let read = message(Some(&asked));
        assert_eq!(read.text, "one\ntwo");
        assert_eq!(
            (read.images.iter())
                .map(|image| image.name.as_str())
                .collect::<Vec<_>>(),
            ["first.png", UNNAMED]
        );
        assert_eq!(message(None).text, "");
    }

    // A compaction is the user's only when the turn is `/compact`: a word
    // that starts with it, or a line under it, is one; a word that merely
    // begins with those letters is not.
    #[test]
    fn a_turn_is_a_compaction_when_it_is_compact() {
        for said in ["/compact", "/compact now", "/compact\nnow"] {
            assert!(compacts(&turn(said)), "{said:?} is a compaction");
        }
        for said in ["/compactx", "/compacts", " /compact", ""] {
            assert!(!compacts(&turn(said)), "{said:?} is not one");
        }
    }

    // Why the agent refused: its own words first, in the order it puts them,
    // else the error's message, else what the caller falls back on.
    #[test]
    fn a_refusal_is_read_from_its_details() {
        let refused = |error: Value| json!({ "error": error });
        assert_eq!(
            why(
                &refused(json!({ "data": { "details": "no key", "reason": "why" } })),
                "gone"
            ),
            "no key"
        );
        assert_eq!(
            why(&refused(json!({ "data": { "reason": "why" } })), "gone"),
            "why"
        );
        assert_eq!(
            why(&refused(json!({ "message": "Invalid params" })), "gone"),
            "Invalid params"
        );
        assert_eq!(why(&json!({}), "gone"), "gone");
    }

    // How an answer could be routed wrong: the two requests that ask
    // `session/list` told apart by a field of the request instead of by the
    // record the caller made with its id, so the launch's lookup of the
    // conversation the agent holds becomes the history screen's the moment it
    // is sent with a folder, and two answers in flight swap. Both requests
    // carry a `cwd` here on purpose: a field of the request must say nothing.
    #[test]
    fn an_answer_goes_to_the_request_that_made_it() {
        // Either request as it is sent: the launch's names no folder today,
        // and carries one here on purpose.
        let request = |id: i64| {
            json!({ "jsonrpc": "2.0", "id": id, "method": "session/list",
                    "params": { "cwd": "/one" } })
        };
        let answer = |id: i64, session: &str| {
            json!({ "jsonrpc": "2.0", "id": id, "result": { "sessions": [
                { "sessionId": session,
                  "_meta": { "unharnessed": { "path": "/one/kept.jsonl" } } },
            ] } })
        };
        let shown = |chat: &Chat| {
            (chat.history.as_ref())
                .and_then(|saved| saved.first())
                .map(|saved| saved.id.clone())
        };
        // Asked in that order, answered in this one and in the other.
        for (first, second) in [(1, 2), (2, 1)] {
            let mut chat = Chat::default();
            chat.sent(0.0, &request(1));
            chat.holding(1);
            chat.sent(0.0, &request(2));
            chat.listing(2);
            for id in [first, second] {
                let before = shown(&chat);
                chat.received(0.0, &answer(id, if id == 1 { "held" } else { "saved" }));
                let after = shown(&chat);
                assert_ne!(
                    after.as_deref(),
                    Some("held"),
                    "the launch's answer is not the history screen's"
                );
                if id == 1 {
                    assert_eq!(
                        after, before,
                        "the launch's answer leaves the screen as it was"
                    );
                } else {
                    assert_eq!(
                        after.as_deref(),
                        Some("saved"),
                        "the history screen's answer is its own, wherever it comes"
                    );
                }
            }
        }
        // A `session/list` whose answer nobody recorded is nobody's: the
        // screen keeps what it has rather than take the first answer that fits.
        let mut chat = Chat::default();
        chat.sent(0.0, &request(3));
        chat.received(0.0, &answer(3, "saved"));
        assert!(
            chat.history.is_none(),
            "an unrecorded answer changes nothing"
        );
    }
    // A tag still being written is held out of a stream's shown text, in
    // pieces, and back in it whole once completed (the draw strips whole
    // tags from there); a fenced one is quoted data and is never held.
    #[test]
    fn a_half_written_tag_is_held_out_of_a_stream() {
        let tag_open = format!("<{}acp tokens=\"8\" type=\"assistant\">m00001<{}acp>", " ", " /");
        let mut stream = Stream::default();
        stream.push(0.0, &format!("answer {}", &tag_open[..20]));
        stream.settle();
        assert_eq!(stream.text, "answer ");
        stream.push(1.0, &format!("{} done", &tag_open[20..]));
        stream.settle();
        assert_eq!(stream.text, format!("answer {tag_open} done"));
        // Never completed: still held, unseen.
        let mut held = Stream::default();
        held.push(0.0, &format!("words <{}acp tokens=\"8\"", " "));
        held.settle();
        assert_eq!(held.text, "words ");
    }

    #[test]
    fn a_fenced_tag_in_a_stream_is_shown_as_quoted() {
        let inner = format!("<{}acp tokens=\"8\"", " ");
        let mut stream = Stream::default();
        stream.push(0.0, &format!("```\n{inner}\n```"));
        stream.settle();
        assert_eq!(stream.text, format!("```\n{inner}\n```"));
    }

    // The user's own text goes back to the message box to be changed or
    // sent again: a lone return, a tab or an escape in it must survive
    // the round trip, not be cleaned away on the way in.
    #[test]
    fn a_prompt_is_kept_verbatim_for_resend() {
        let asked = json!({ "prompt": [
            { "type": "text", "text": "a\tb\rc\u{1b}[31md" },
        ] });
        assert_eq!(message(Some(&asked)).text, "a\tb\rc\u{1b}[31md");
    }

    // A side turn with notices landed after it is still the side turn on
    // screen, and dismissing it leaves those notices standing with every
    // index remapped.
    #[test]
    fn a_side_turn_is_found_and_dismissed_wherever_it_stands() {
        let mut chat = Chat::default();
        chat.turns.push(turn("main"));
        let mut side = Turn::new(0.0, TurnState::Done);
        side.side = true;
        side.prompt = Some("question".to_string());
        chat.turns.push(side);
        chat.turns.push(turn("a notice landed here"));
        chat.ids.insert(5, 2);
        chat.live = Some(2);
        assert_eq!(chat.side_turn(), Some(1));
        assert!(chat.dismiss_side());
        assert_eq!(chat.turns.len(), 2);
        assert_eq!(chat.turns[1].prompt.as_deref(), Some("a notice landed here"));
        assert_eq!(chat.ids.get(&5), Some(&1));
        assert_eq!(chat.live, Some(1));
        assert_eq!(chat.side_turn(), None);
        assert!(!chat.dismiss_side());
    }

    fn chunk(text: &str, turn_id: u64, seq: u64) -> Value {
        json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": "a1",
            "content": { "type": "text", "text": text },
            "_meta": { "unharnessed": { "promptTurnId": turn_id, "eventSequence": seq } },
        })
    }

    // Frames are routed by the agent's own turn id: a mapped chunk lands
    // on its turn, an unmapped one (its start lost, its turn dismissed or
    // ended) is dropped instead of joining or ending the live turn, and
    // a jump in the sequence says frames were lost in between.
    #[test]
    fn frames_go_to_their_own_turn_or_nowhere() {
        let mut chat = Chat::default();
        chat.turns.push(Turn::new(0.0, TurnState::Running));
        chat.turns.push(Turn::new(0.0, TurnState::Running));
        chat.ids.insert(1, 0);
        chat.live = Some(1);
        chat.update(0.0, &chunk("hello", 1, 1));
        assert_eq!(chat.turns[0].items.len(), 1);
        assert!(chat.turns[1].items.is_empty());
        chat.update(1.0, &chunk("lost", 99, 2));
        assert_eq!(chat.turns[0].items.len(), 1);
        assert!(chat.turns[1].items.is_empty(), "nothing joins the live turn");
        chat.update(2.0, &json!({
            "sessionUpdate": "session_info_update",
            "_meta": { "unharnessed": {
                "promptTurnId": 99, "eventSequence": 3,
                "turnEnd": { "state": "done" },
            } },
        }));
        assert!(chat.turns[1].running(), "an unmapped end ends nothing");
        chat.update(3.0, &chunk("again", 1, 10));
        assert_eq!(chat.turns[0].items.len(), 3);
        assert!(matches!(
            &chat.turns[0].items[1].kind,
            Kind::Notice { tone: Tone::Warning, .. }
        ));
    }

    // A frame naming another session than the one held makes no turn
    // here; one naming the held session lands as usual.
    #[test]
    fn a_frame_of_another_session_makes_no_turn_here() {
        let mut chat = Chat::default();
        chat.session = Some("s-new".to_string());
        chat.turns.push(Turn::new(0.0, TurnState::Running));
        chat.ids.insert(1, 0);
        chat.live = Some(0);
        let frame = |session: &str, seq: u64| {
            json!({
                "method": "session/update",
                "params": { "sessionId": session, "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": "a1",
                    "content": { "type": "text", "text": "words" },
                    "_meta": { "unharnessed": { "promptTurnId": 1, "eventSequence": seq } },
                } },
            })
        };
        chat.received(0.0, &frame("s-old", 1));
        assert!(chat.turns[0].items.is_empty(), "a stale session's frame is dropped");
        chat.received(1.0, &frame("s-new", 2));
        assert_eq!(chat.turns[0].items.len(), 1);
    }

    // A side question dismissed while its start was in flight opens no
    // turn when the start arrives: its answer must not pour into the
    // main transcript promptless.
    #[test]
    fn a_side_start_after_dismiss_in_flight_opens_no_turn() {
        let mut chat = Chat::default();
        chat.siding(1);
        chat.sent(0.0, &json!({
            "id": 1, "method": "session/prompt",
            "params": { "sessionId": "s1", "prompt": [
                { "type": "text", "text": "why?" },
            ] },
        }));
        assert_eq!(chat.turns.len(), 1);
        assert!(chat.dismiss_side());
        chat.update(1.0, &json!({
            "sessionUpdate": "session_info_update",
            "_meta": { "unharnessed": {
                "promptTurnId": 7, "eventSequence": 1,
                "turnStart": { "origin": "side" },
            } },
        }));
        assert!(chat.turns.is_empty());
        assert!(!chat.ids.contains_key(&7));
        chat.update(2.0, &chunk("side answer", 7, 2));
        assert!(chat.turns.is_empty());
    }

    // The same tool call frame twice is one cell, and a harness tag in
    // its title does not reach the screen through it.
    #[test]
    fn a_tool_call_sent_twice_is_one_cell() {
        let tag = format!("<{}acp tokens=\"1\" type=\"tool:bash\">m00001<{}acp>", " ", " /");
        let mut chat = Chat::default();
        chat.turns.push(Turn::new(0.0, TurnState::Running));
        chat.ids.insert(1, 0);
        chat.live = Some(0);
        let frame = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "c1",
            "title": format!("run {tag} now"),
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "ls" },
            "_meta": { "unharnessed": { "promptTurnId": 1, "eventSequence": 1 } },
        });
        chat.update(0.0, &frame);
        let frame = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "c1",
            "title": "run",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "ls" },
            "_meta": { "unharnessed": { "promptTurnId": 1, "eventSequence": 2 } },
        });
        chat.update(1.0, &frame);
        assert_eq!(chat.turns[0].items.len(), 1);
        assert!(matches!(
            &chat.turns[0].items[0].kind,
            Kind::Tool { title, .. } if title == "run  now"
        ));
    }

    // A finished turn takes no more frames: its agent id is let go when
    // it ends, so the map does not grow for the life of the session.
    #[test]
    fn an_ended_turn_lets_go_of_its_agent_id() {
        let mut chat = Chat::default();
        chat.turns.push(turn("one"));
        chat.ids.insert(3, 0);
        chat.end(1.0, 0, TurnState::Done);
        assert!(chat.ids.is_empty());
    }

    // Words of a thought after its end are a new thought, not more of
    // the one already folded away.
    #[test]
    fn thought_words_after_its_end_start_a_new_thought() {
        let mut chat = Chat::default();
        chat.turns.push(Turn::new(0.0, TurnState::Running));
        chat.stream(0.0, 0, true, "t1", "one");
        chat.settle(1.0);
        chat.stream(2.0, 0, true, "t1", "two");
        assert_eq!(chat.turns[0].items.len(), 2);
        assert!(chat
            .turns[0]
            .items
            .iter()
            .all(|item| matches!(item.kind, Kind::Thought { .. })));
    }

    // A compaction under way in a turn a steer joins is unmarked with
    // that turn, so it neither blocks the next mark nor has its card
    // rewritten by the next turn's outcome.
    #[test]
    fn a_steer_join_unmarks_the_compaction_of_the_turn_it_ends() {
        let mut chat = Chat::default();
        chat.turns.push(Turn::new(0.0, TurnState::Running));
        chat.live = Some(0);
        chat.ids.insert(1, 0);
        chat.mark(0.0);
        assert!(chat.compacting.is_some());
        chat.joined(1.0, Some(1), None);
        assert!(chat.compacting.is_none());
        assert_eq!(chat.turns.len(), 2);
        assert!(!chat.turns[0]
            .items
            .iter()
            .any(|item| matches!(item.kind, Kind::Compaction { .. })));
    }

    // The model in use, named from its wire pair when no listed model
    // carries that value: the bar shows the model and its provider, not
    // the pair as written.
    #[test]
    fn choose_reads_a_pair_no_listed_model_names() {
        let mut chat = Chat::default();
        chat.choose("[\"prov\",\"model-x\"]");
        assert_eq!(chat.model.as_deref(), Some("model-x"));
        assert_eq!(chat.maker.as_deref(), Some("prov"));
        assert_eq!(chat.chosen.as_deref(), Some("[\"prov\",\"model-x\"]"));
        chat.choose("bare-id");
        assert_eq!(chat.model.as_deref(), Some("bare-id"));
        assert_eq!(chat.maker, None);
    }

    fn running_commands(chat: &mut Chat) {
        chat.kernel.changed(0.0, &json!({ "commands": [
            { "id": "bg:1", "command": "sleep 9", "status": "running",
              "killed": false, "ports": [1234] },
            { "id": "bg:2", "command": "sleep 8", "status": "running",
              "killed": false, "ports": [1235] },
        ] }));
    }

    // A kill the agent answers `killed: false` (still running) puts the
    // command back to running on the panel; `true` leaves it stopped.
    #[test]
    fn a_kill_answer_says_whether_it_killed() {
        use crate::kernel::Phase;
        let mut chat = Chat::default();
        running_commands(&mut chat);
        for (id, command, killed, want) in [(5, "bg:1", false, Phase::Running), (6, "bg:2", true, Phase::Killed)] {
            chat.sent(0.0, &json!({
                "id": id, "method": "_unharnessed/kernel/kill",
                "params": { "id": command },
            }));
            chat.received(1.0, &json!({ "id": id, "result": { "killed": killed } }));
            let row = chat.kernel.commands.iter().find(|row| row.id == command).expect("the row");
            assert_eq!(row.phase, want, "{command} killed={killed}");
        }
    }

    // Lines that cannot be read are said once and asked again with a
    // growing backoff, not every second for ever; lines that come back
    // clear the failure.
    #[test]
    fn a_tail_failure_is_said_once_and_backed_off() {
        let mut chat = Chat::default();
        running_commands(&mut chat);
        chat.asked.insert(9, Asked::Tail("bg:1".to_string()));
        chat.received(0.0, &json!({ "id": 9, "error": { "message": "wedged" } }));
        let said = chat.turns.iter().flat_map(|turn| &turn.items).filter(|item| {
            matches!(&item.kind, Kind::Notice { text, .. } if text.contains("could not be read"))
        }).count();
        assert_eq!(said, 1);
        assert!(chat.tail_backoff.get("bg:1").is_some_and(|(_, until)| *until > 0.0));
        chat.asked.insert(10, Asked::Tail("bg:1".to_string()));
        chat.received(1.0, &json!({ "id": 10, "error": { "message": "wedged" } }));
        let said = chat.turns.iter().flat_map(|turn| &turn.items).filter(|item| {
            matches!(&item.kind, Kind::Notice { text, .. } if text.contains("could not be read"))
        }).count();
        assert_eq!(said, 1, "not said again");
        chat.asked.insert(11, Asked::Tail("bg:1".to_string()));
        chat.received(2.0, &json!({ "id": 11, "result": { "tail": "out\n" } }));
        assert!(!chat.tail_backoff.contains_key("bg:1"));
    }

}
