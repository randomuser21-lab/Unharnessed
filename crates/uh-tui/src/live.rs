//! The live session: the terminal UI over a running agent, as its ACP
//! client. It starts the agent, opens a session on it (the saved
//! conversation it was launched on, when there is one), then the message
//! box sends, the conversation streams back, and the kernel's panel asks
//! for what it shows, and stops a server at a click. A message's `@`
//! mentions go with it as links, a command goes under the name the agent
//! knows it by (the `/` menu offers the agent's and the screen's own), and
//! a message can be sent into the turn that runs. A command waits, goes on and ends from the message box, with
//! commands the user does not have to write. The menus of the
//! session's model and reasoning effort act through it too, and the
//! saved conversations' screen: opening one, or a new one, lets go of the
//! agent (it saves its kernel and exits on its own) and starts another on
//! it, one conversation at a time. The agent's effective settings are read
//! as it starts, for how it takes images; the TUI writes none of them. A message
//! goes with the images
//! attached to it (files dropped on the terminal, the paths a terminal types for them
//! taken as such; the clipboard's image, at Ctrl+V or at a Cmd+V the
//! terminal pastes nothing for); one that takes an
//! earlier message's place goes once the agent went back to before that
//! one.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

// `KeyCode`, `KeyEventKind` and `KeyModifiers` are the live modules' own: they
// read them here rather than each naming crossterm.
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use serde_json::{json, Value};

use crate::agent::{Agent, Launch, Outcome, Told};
use crate::chat::{self, Chat, KILL, REWIND, STEER};
use crate::clipboard::{self, Clip};
use crate::connect::Spot;
use crate::desk::{self, Click, Desk, FRAME, FRAME_LEAST};
use crate::draft::Draft;
use crate::files;
use crate::history;
use crate::kernel::{Phase, TAIL_LINES};
use crate::mention::{self, Paths};
use crate::message::{self, Attached, Message, MOST, UNNAMED};
use crate::pick::{self, Models, Pick};
use crate::providers;
use crate::settings;
use crate::slash::{self, Command};
use crate::view::{Edited, Editing, Ui};

mod events;
mod keys;
mod menus;
mod protocol;
mod queue;
mod skills;
mod switch;

/// How often the screen is drawn again while something breathes but the
/// agent is idle: a command left running.
const IDLE: u64 = 250;
/// How long after something happened the screen keeps the pace of what
/// moves: a turn's card fades in over `FADE_IN` (0.32 s) and the pace covers
/// that and no more — a screen that only looks busy is not laid out again.
const SETTLE: f64 = 0.4;
/// The most frames taken between two drawings.
const BATCH: usize = 2000;
/// How long the agent has to save its kernel and exit once its input
/// closed, and after how long the wait is told.
const EXIT_WAIT: Duration = Duration::from_secs(40);
const EXIT_QUIET: Duration = Duration::from_millis(1200);
/// How long the agent has to answer `session/close` on a deliberate leave
/// before its input is closed on it as before: the request flushes the kernel
/// snapshot and fences the session, and the answer says it is written. Bounded
/// well under the daemon's own teardown, so leaving never parks on it.
const CLOSE_WAIT: Duration = Duration::from_millis(3000);
/// How many of the agent's last error lines are kept, to show if it stops.
const SAID: usize = 20;
/// Past this, a clipboard read that still holds the flag is forgotten: the
/// next paste starts a new one, even if its thread never answered. Longer
/// than the tool's own wait so a timed-out read reports why first.
const CLIP_STALE: Duration = Duration::from_secs(8);

/// An image sent with a message.
#[derive(Clone, Debug)]
pub struct Image {
    pub mime: String,
    /// Its bytes, in base64.
    pub data: String,
}

/// How a live session starts.
#[derive(Clone, Debug)]
pub struct Start {
    pub launch: Launch,
    /// The agent's arguments for another conversation than the launch's:
    /// a new one, and a saved one (the internal
    /// `--unharnessed-resume=<file>` selector is added to them).
    pub fresh: Vec<String>,
    pub saved: Vec<String>,
    /// The session's folder.
    pub cwd: String,
    /// The agent was launched on a saved conversation: it comes back first.
    pub resumes: bool,
    /// The message the launch came with, and its images: sent first. Then
    /// the launch's other messages, each in its turn.
    pub first: Option<String>,
    pub images: Vec<Image>,
    pub then: Vec<String>,
    /// Opens an address in the user's browser: a port a server of the
    /// agent's listens on.
    pub open: fn(&str),
}

/// What reaches the session: from the terminal, or from the agent.
enum Came {
    Screen(Event),
    /// From the agent started `n`th.
    Agent(u64, Told),
    /// The agent started `n`th, let go of, has exited.
    Left(u64),
    /// The session's folder was listed: its files, ranked on the thread that
    /// listed them.
    Files(Arc<Paths>),
    /// The clipboard was read: its image, or why there is none; and the
    /// paste that asked, a file's name, written when the clipboard does
    /// not hold that file.
    Clip(Result<Clip, String>, Option<String>, Instant, u64),
    /// The images a paste named (or the clipboard's) were read and coded:
    /// each as it is, or why it is not one, in the order they were pasted.
    Images(Vec<Result<Attached, String>>, u64),
    /// The terminal can no longer be read.
    Gone,
}

/// Where what comes to the session is told from, and how: a send waits for room
/// in the queue while the screen reads it — which is what keeps a flood of
/// frames bounded — and ends once nothing reads that queue any more. `std`
/// gives the second half for nothing: a send on a dropped receiver is handed
/// its frame back at once. So the receiver is dropped before anything that
/// sends is joined (`run`), and no queue holds a sender for good.
#[derive(Clone)]
struct Tell {
    frames: SyncSender<Came>,
    /// The session has left: the terminal's reader stops reading it.
    left: Arc<AtomicBool>,
}

impl Tell {
    fn new(frames: SyncSender<Came>, left: Arc<AtomicBool>) -> Self {
        Self { frames, left }
    }

    /// Whether the session has left: the terminal is no one's to read.
    fn leaving(&self) -> bool {
        self.left.load(Ordering::Acquire)
    }

    /// Sends `came`; answers whether it was put on the queue. A frame that is
    /// not is one nobody would have read: the session is gone.
    fn send(&self, came: Came) -> bool {
        self.frames.send(came).is_ok()
    }
}

/// What the images read on a thread of its own are made of.
enum Job {
    /// The image files a paste named, in their order, whether the agent
    /// expects large ones shrunk, and the draft generation that asked:
    /// a read that finishes for a draft since sent or left behind is
    /// not attached to whatever draft is there now.
    Paths(Vec<PathBuf>, bool, u64),
    /// The bytes the clipboard held, the name they are to carry, whether
    /// the agent expects large ones shrunk, and that generation.
    Bytes(String, Vec<u8>, bool, u64),
}

/// The most frames held for an agent that stopped reading, to go when
/// it reads again: past them a frame is refused and said in the open,
/// not recorded as sent and lost.
const PENDING_MOST: usize = 64;

/// The most image reads that may wait for the one thread that does them. A
/// clipboard job carries the whole image, so an unbounded queue is memory the
/// user can paste into existence; past this many, a paste is refused and said.
const READING_MOST: usize = 8;

/// Where the session is with the agent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// `initialize` asked: its request.
    Starting(i64),
    /// The saved conversation the agent holds is looked for (`session/list`).
    Finding(i64),
    /// `session/new` or `session/load` asked.
    Opening(i64),
    Open,
    /// The conversation to open is held by the agent that leaves it: its
    /// own agent starts once that one has exited.
    Waiting,
    /// The agent ended.
    Over,
}

/// A message that is to take an earlier one's place: the agent goes back
/// to before that one first.
struct Edit {
    /// The earlier message's turn, and where the conversation stood before it.
    turn: usize,
    to: String,
    message: Message,
    /// The agent was asked to go back.
    asked: bool,
}

struct Leaving {
    /// It was started `n`th.
    run: u64,
    /// The saved conversation it holds until it has exited.
    held: Option<String>,
    /// Waits for it to exit; answers whether it did by itself.
    thread: JoinHandle<bool>,
}

struct Session {
    desk: Desk,
    chat: Chat,
    agent: Option<Agent>,
    stage: Stage,
    start: Start,
    /// The last request's id.
    asked: i64,
    clock: Instant,
    /// A key or a paste came: one frame at once, so what is typed shows.
    /// Cleared once that frame is drawn.
    fresh: bool,
    /// When something that changes the screen last happened: what came in
    /// keeps the pace of what moves for `SETTLE` after it.
    stirred: f64,
    /// The wall-clock second the screen was last drawn for. While nothing is
    /// lively this is the only thing that can change on the screen, so no
    /// need to rebuild until it moves on.
    drawn_clock: Option<i64>,
    /// What the agent last wrote for whoever reads its errors.
    said: Vec<String>,
    /// Why the agent ended before a session opened.
    failed: Option<Vec<String>>,
    /// Where what comes is told: the folder's files come from a thread of their own.
    tell: Tell,
    /// What is being read on a thread of its own.
    reading: Reading,
    /// How many agents were started: the last one is the session's.
    run: u64,
    /// The agents let go of that have not exited yet.
    leaving: Vec<Leaving>,
    /// The conversation an agent waits to start on, and its arguments.
    next: Option<(String, Vec<String>)>,
    /// The saved conversations are to be listed once the session is open.
    owed: bool,
    /// The agent's commands the `/` menu was last made from.
    commands: Arc<Vec<Command>>,
    /// The message that waits for the agent to go back to an earlier one.
    edit: Option<Edit>,
    /// A side question (`/btw`) asked while the agent works: it goes by
    /// itself once the agent is free again.
    pending_side: Option<String>,
    /// What comes from the agent and the threads around it: the screen's
    /// loop reads it, and so does the bounded wait for `session/close`.
    comes: Receiver<Came>,
    /// `session/close` is under way: a leave asked of the same session while
    /// its answer is waited for does not ask it again.
    closing: bool,
    /// Frames the agent's writer has not taken yet, in their order with
    /// the run they belong to: recorded as sent only once taken.
    pending_out: VecDeque<(u64, Value)>,
    /// A frame not sent was already said in the open for this stretch.
    out_warned: bool,
    /// The draft generation image reads ask for: sent, left behind by a
    /// new conversation or cleared, a read that finishes after is not
    /// attached to the draft that replaced it.
    attach_gen: u64,
    /// Where the effort menu's arrows have taken the level, ahead of
    /// the agent's answer: repeated arrows keep walking from here.
    effort_at: Option<usize>,
}

/// What the session reads on threads of their own, while it does.
#[derive(Default)]
struct Reading {
    /// The session's folder, listed.
    folder: bool,
    clipboard: bool,
    /// When the clipboard read began, to forget one that never answered.
    clip_at: Option<Instant>,
    /// Where a paste's images are read, once one was; the thread behind it
    /// reads them one at a time, in the order they were pasted, and ends with
    /// the session (its queue goes with it).
    images: Option<mpsc::SyncSender<Job>>,
    /// That thread, kept so one that died is seen and replaced rather
    /// than refusing every later paste for good.
    images_thread: Option<JoinHandle<()>>,
}

impl Session {
    pub(super) fn now(&self) -> f64 {
        self.clock.elapsed().as_secs_f64()
    }

    /// How long until the wall clock's second turns over: what the screen
    /// shows of the time while nothing else moves. Waking then keeps the
    /// clock right without rebuilding four times for one visible change.
    pub(super) fn next_tick(wall: SystemTime) -> Duration {
        let frac = wall
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0.0, |since| since.as_secs_f64().fract());
        Duration::from_secs_f64((1.0 - frac).max(0.001))
    }

    /// A frame to the agent: the conversation reads it.
    /// A frame to the agent: the conversation reads it once the agent's
    /// writer has taken it, never before. A frame its full queue
    /// refused waits here in its order and is tried again as the loop
    /// goes (and before the next frame), said in the open the first
    /// time; one whose agent is gone is not sent and is said there too.
    /// With no agent (the screen's own state in tests) it is read at
    /// once, as before.
    pub(super) fn out(&mut self, frame: &Value) {
        if self.agent.is_none() {
            let now = self.now();
            self.chat.sent(now, frame);
            return;
        }
        self.flush_out();
        if self.pending_out.len() >= PENDING_MOST {
            self.out_notice(frame, 2);
            return;
        }
        let run = self.run;
        self.pending_out.push_back((run, frame.clone()));
        self.flush_out();
    }

    /// Sends what waits for the agent, in order, as far as its writer
    /// takes it: each frame is read by the conversation when taken.
    pub(super) fn flush_out(&mut self) {
        loop {
            let Some((run, frame)) = self.pending_out.front().cloned() else {
                return;
            };
            if run != self.run {
                // Another agent's frame: it goes nowhere now.
                self.pending_out.pop_front();
                continue;
            }
            let outcome = match &self.agent {
                Some(agent) => agent.send(&frame),
                None => return,
            };
            match outcome {
                Outcome::Sent => {
                    self.pending_out.pop_front();
                    self.out_warned = false;
                    let now = self.now();
                    self.chat.sent(now, &frame);
                }
                Outcome::Full => {
                    self.out_notice(&frame, 0);
                    return;
                }
                Outcome::Gone => {
                    self.pending_out.pop_front();
                    self.out_notice(&frame, 1);
                }
            }
        }
    }

    /// A frame was not sent: says so where it can be seen at once, not
    /// only in what is kept for the agent's death. `kind`: 0 kept for
    /// an agent that stopped reading, 1 its agent is gone, 2 the held
    /// frames themselves are full.
    fn out_notice(&mut self, frame: &Value, kind: u8) {
        if self.out_warned {
            return;
        }
        self.out_warned = true;
        let method = frame
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("agent");
        let text = match kind {
            1 => format!("A frame for the agent ({method}) was not sent: the agent is gone."),
            2 => format!(
                "The agent is not reading: a frame for it ({method}) was not sent, and too many already wait to hold it."
            ),
            _ => format!(
                "The agent is not reading: a frame for it ({method}) was not sent yet; it goes when the agent reads again."
            ),
        };
        let now = self.now();
        self.chat.told(now, &text);
        self.said.push(text);
        let extra = self.said.len().saturating_sub(SAID);
        self.said.drain(..extra);
    }

    pub(super) fn ask(&mut self, method: &str, params: &Value) -> i64 {
        self.asked += 1;
        let frame =
            json!({ "jsonrpc": "2.0", "id": self.asked, "method": method, "params": params });
        self.out(&frame);
        self.asked
    }

    pub(super) fn notify(&mut self, method: &str, params: &Value) {
        self.out(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// The first request: who the client is. A new agent holds no conversation,
    /// so what the screen kept of the last one goes here, as the agent starts —
    /// not with the handshake, which says hello more than once.
    pub(super) fn begin(&mut self) {
        self.chat = Chat::default();
        // A new agent starts the saying fresh: what the last one's
        // errors said, its unsent frames and its menu do not carry
        // over to be laid at this one's door.
        self.said.clear();
        self.pending_out.clear();
        self.out_warned = false;
        self.attach_gen = self.attach_gen.wrapping_add(1);
        self.effort_at = None;
        self.desk.ui.pick = None;
        let id = self.ask(
            "initialize",
            &json!({
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                "clientInfo": { "name": "unharnessed-tui", "title": "Unharnessed terminal UI", "version": env!("CARGO_PKG_VERSION") },
            }),
        );
        self.stage = Stage::Starting(id);
    }

    /// The open session's id.
    pub(super) fn open(&self) -> Option<&str> {
        (self.stage == Stage::Open)
            .then_some(self.chat.session.as_deref())
            .flatten()
    }

    pub(super) fn open_session(&mut self, saved: Option<&str>) {
        let mut params = json!({ "cwd": self.start.cwd });
        let method = match saved {
            Some(id) => {
                params["sessionId"] = json!(id);
                "session/load"
            }
            None => "session/new",
        };
        let id = self.ask(method, &params);
        self.stage = Stage::Opening(id);
    }
}

/// Reads the images the session asks for, one job at a time and in the order
/// they came, and tells each back as a message the loop handles: reading a
/// file and coding it to base64 is work the screen must not wait on. One
/// thread reads, so a paste loop cannot start fifty of them, and a job's
/// images join the message in the order they were pasted. It ends when the
/// session's queue is dropped.
fn reading(jobs: &mpsc::Receiver<Job>, tell: &Tell) {
    while let Ok(job) = jobs.recv() {
        let (read, gen) = match job {
            Job::Paths(paths, shrinks, gen) => {
                // Only as many as a message carries are read and coded:
                // past them is said, not encoded into memory and
                // thrown away at the draft.
                let total = paths.len();
                let mut read: Vec<Result<Attached, String>> = (paths.into_iter())
                    .take(MOST)
                    .map(|path| message::read(&path, shrinks))
                    .collect();
                if total > MOST {
                    read.push(Err(format!(
                        "A message carries {MOST} images at most: {} more were not read.",
                        total - MOST
                    )));
                }
                (read, gen)
            }
            Job::Bytes(name, bytes, shrinks, gen) => {
                (vec![message::attach(&name, &bytes, shrinks)], gen)
            }
        };
        if !tell.send(Came::Images(read, gen)) {
            return;
        }
    }
}

/// The terminal read from a thread of its own, until `left` says the
/// session is over: the session then waits for the terminal and for the
/// agent at once.
fn reader(tell: Tell) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !tell.leaving() {
            // The timeout only bounds how often the `left` flag is checked:
            // input wakes `poll` at once, so a longer wait costs nothing but a
            // slower shutdown.
            let read = match event::poll(Duration::from_millis(1000)) {
                Ok(false) => continue,
                Ok(true) => {
                    // The session is leaving: what is typed from here
                    // is the shell's, once the screen is given back.
                    // It is not read, so it stays in the terminal for
                    // the shell rather than being read and dropped.
                    if tell.leaving() {
                        break;
                    }
                    event::read()
                }
                Err(error) => Err(error),
            };
            let Ok(event) = read else {
                let _ = tell.send(Came::Gone);
                break;
            };
            if !tell.send(Came::Screen(event)) {
                return;
            }
        }
    })
}

/// A key that edits `query`; answers whether it changed what is written.
fn typed_query(query: &mut Draft, key: KeyEvent) -> bool {
    // An edit that changes a field's text changes its length (the keys
    // that only move the caret do not): comparing lengths keeps a long
    // paste from being copied whole at every keystroke.
    let was = query.text().len();
    desk::edit(query, key, false);
    query.text().len() != was
}

impl Session {
    /// Reads the images of `job` (a paste's files, or the clipboard's bytes)
    /// on the thread that does that, and lands them on the loop as a message:
    /// a large one takes a moment to read and code, and the frame and the
    /// keyboard keep their pace meanwhile. The jobs wait in the order they
    /// were asked in, so the images are attached in the order they were
    /// pasted, and only one is read at a time.
    /// Answers whether the job was taken: a paste loop that outruns the reader
    /// is refused rather than queued without a bound, since a clipboard job
    /// holds the whole image.
    fn read_images(&mut self, job: Job) -> bool {
        let mut job = job;
        // At most one respawn per call: a reader that died (or whose
        // queue reports it gone) is replaced and the job tried again.
        for _ in 0..2 {
            let died =
                (self.reading.images_thread.as_ref()).is_some_and(|thread| thread.is_finished());
            if died {
                self.reading.images = None;
                if let Some(thread) = self.reading.images_thread.take() {
                    let _ = thread.join();
                }
            }
            if self.reading.images.is_none() {
                let (jobs, queue) = mpsc::sync_channel(READING_MOST);
                let tell = self.tell.clone();
                let thread = std::thread::spawn(move || reading(&queue, &tell));
                self.reading.images = Some(jobs);
                self.reading.images_thread = Some(thread);
            }
            let sender = self.reading.images.as_ref().expect("just spawned");
            match sender.try_send(job) {
                Ok(()) => return true,
                Err(mpsc::TrySendError::Full(_)) => return false,
                Err(mpsc::TrySendError::Disconnected(returned)) => {
                    job = returned;
                    self.reading.images = None;
                    if let Some(thread) = self.reading.images_thread.take() {
                        let _ = thread.join();
                    }
                }
            }
        }
        false
    }
}

/// Builds the session the live loop drives: the UI it was handed, the agent
/// it started, all in the state `run` seeds.
fn new_session(start: Start, agent: Agent, tell: Tell, comes: Receiver<Came>, ui: Ui) -> Session {
    Session {
        desk: Desk::new(ui),
        chat: Chat::default(),
        agent: Some(agent),
        // No request yet: the session asks its first (`Session::begin`) before
        // anything can be answered, and no id is 0.
        stage: Stage::Starting(0),
        // The launch no longer opens the saved conversations by itself: the
        // CLI's resume selector names the conversation, and `/history` is
        // the way to the screen.
        owed: false,
        commands: Arc::default(),
        edit: None,
        pending_side: None,
        comes,
        closing: false,
        pending_out: VecDeque::new(),
        out_warned: false,
        attach_gen: 0,
        effort_at: None,
        start,
        asked: 0,
        clock: Instant::now(),
        fresh: false,
        stirred: 0.0,
        drawn_clock: None,
        said: Vec::new(),
        failed: None,
        tell,
        reading: Reading::default(),
        run: 1,
        leaving: Vec::new(),
        next: None,
    }
}

/// Runs a live session in the terminal; answers the process's exit code.
#[must_use]
pub fn run(start: Start) -> i32 {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        eprintln!(
            "Error: the terminal UI needs a terminal; use -p/--print, --mode json, or --mode acp"
        );
        return 1;
    }
    let (frames, comes) = mpsc::sync_channel::<Came>(4096);
    let left = Arc::new(AtomicBool::new(false));
    let tell = Tell::new(frames, Arc::clone(&left));
    let agent = Agent::start(&start.launch, {
        let tell = tell.clone();
        move |told| {
            let _ = tell.send(Came::Agent(1, told));
        }
    });
    let agent = match agent {
        Ok(agent) => agent,
        Err(error) => {
            eprintln!(
                "Error: the agent could not start ({}): {error}",
                start.launch.program.display()
            );
            return 1;
        }
    };
    let mut terminal = match desk::enter() {
        Ok(terminal) => terminal,
        Err(error) => {
            // The agent is already started: put it down as `stop`
            // would, rather than abandoning it when this process
            // goes (or keeping a live agent if the caller goes on).
            let _ = agent.stop(Duration::from_millis(500));
            eprintln!("Error: {error}");
            return 1;
        }
    };
    let reader = reader(tell.clone());
    let mut ui = Ui {
        commands: Arc::new(slash::with_own(&[])),
        ..Ui::default()
    };
    for text in &start.then {
        ui.wait(Message::of(text));
    }
    let mut session = new_session(start, agent, tell, comes, ui);
    // A panic in the loop (a draw, a frame) takes the ordinary way
    // out below — terminal given back, the conversation closed on
    // purpose, the reader and the agents waited for — and is then
    // raised again, rather than skipping that cleanup on the unwind.
    let played = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        session.begin();
        session.list();
        session.play(&mut terminal)
    }));
    let (played, panicked) = match played {
        Ok(played) => (played, None),
        Err(payload) => (Ok(()), Some(payload)),
    };
    // The terminal stops being read first: what is typed from here is
    // the shell's, and the reader leaves it there unread. Then the
    // terminal is the shell's again before the agent is waited for.
    left.store(true, Ordering::Release);
    desk::leave();
    // The conversation is closed on purpose while what the agent says still
    // reaches the queue: `session/close`'s answer comes through it.
    session.let_go();
    // Nothing drains the queue from here on, and the queue itself goes
    // with `session`, so every sender still waiting for room is handed
    // its frame back instead of parking the joins below — the
    // terminal's reader, then the agents let go of.
    let Session {
        leaving,
        failed,
        chat,
        ..
    } = session;
    let mut reader = Some(reader);
    while reader.as_ref().is_some_and(|reader| !reader.is_finished()) {
        if desk::signalled() != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if reader.as_ref().is_some_and(|reader| reader.is_finished()) {
        let _ = reader.take().expect("present").join();
    }
    farewell(leaving.into_iter().map(|leaving| leaving.thread));
    let failed_lines = failed;
    if let Some(payload) = panicked {
        std::panic::resume_unwind(payload);
    }
    if let Some(lines) = failed_lines {
        for line in &lines {
            // The agent's own words, made safe for this terminal:
            // nothing it wrote reaches the shell raw.
            eprintln!("{}", crate::text::clean(&*crate::acp::prose(line)));
        }
        return 1;
    }
    // Its file is written at its first prompt.
    if chat
        .saved
        .as_ref()
        .is_some_and(|(_, file)| Path::new(file).exists())
    {
        println!("To come back to this conversation: /resume in this terminal.");
    }
    // Ended by a signal: the session closed on purpose above, and the
    // process answers with the signal's own exit code.
    let signalled = desk::signalled();
    if signalled != 0 {
        return 128 + signalled;
    }
    match played {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

/// The agents let go of, each on its thread `going`, save their kernel
/// and exit: the session waits for them. A wait that lasts is told. A
/// signal meanwhile is not waited out: the handler only records it, so
/// the wait ends and the process answers with the signal's code — the
/// threads are left to the process's exit, which closes the agents'
/// inputs as their own way out.
fn farewell(going: impl Iterator<Item = JoinHandle<bool>>) {
    let threads: Vec<JoinHandle<bool>> = going.collect();
    let (done, waits) = mpsc::channel::<()>();
    let teller = std::thread::spawn(move || {
        if waits.recv_timeout(EXIT_QUIET) == Err(RecvTimeoutError::Timeout) {
            eprintln!("Waiting for the agent to save its kernel\u{2026}");
        }
    });
    let mut interrupted = false;
    loop {
        if threads.iter().all(|thread| thread.is_finished()) {
            break;
        }
        if desk::signalled() != 0 {
            interrupted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = done.send(());
    let _ = teller.join();
    if !interrupted {
        for thread in threads {
            let _ = thread.join();
        }
    }
}

/// The images of a head message with the ones already written, the most a
/// message carries kept: the head's first, then what was written.
fn merge_images(mut head: Vec<Attached>, ui: &mut Ui) {
    head.append(&mut ui.images);
    head.truncate(MOST);
    ui.images = head;
}
