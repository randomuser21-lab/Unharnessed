//! The live session: the terminal UI over a running agent, as its ACP
//! client. It starts the agent, opens a session on it (the saved
//! conversation it was launched on, when there is one), then the message
//! box sends, the conversation streams back, and the kernel's panel asks
//! for what it shows, and stops a server at a click. A message's `@`
//! mentions go with it as links, a command goes under the name the agent
//! knows it by (the `/` menu offers the agent's and the screen's own), and
//! a message can be sent into the turn that runs. A goal waits, goes on and ends from the message box, with
//! commands the user does not have to write. The providers' screen
//! acts through it too: a key
//! saved, a credential removed, a sign-in started, answered and stopped.
//! So do the menus of the session's model and reasoning effort, and the
//! saved conversations' screen: opening one, or a new one, lets go of the
//! agent (it saves its kernel and exits on its own) and starts another on
//! it, one conversation at a time. The agent's effective settings are read
//! as it starts, for how it takes images. A message goes with the images
//! attached to it (files dropped on the terminal, the paths a terminal types for them
//! taken as such; the clipboard's image, at Ctrl+V or at a Cmd+V the
//! terminal pastes nothing for); one that takes an
//! earlier message's place goes once the agent went back to before that
//! one.

use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use serde_json::{json, Value};

use crate::agent::{Agent, Launch, Told};
use crate::chat::{self, Chat, KILL, REWIND, STEER};
use crate::clipboard::{self, Clip};
use crate::connect::{self, Act, Connect, Mode, Spot};
use crate::desk::{self, Click, Desk, FRAME, FRAME_LEAST};
use crate::draft::Draft;
use crate::files;
use crate::goal::{Goal, Status};
use crate::history::{self, History};
use crate::kernel::{Phase, TAIL_LINES};
use crate::mention::{self, Paths};
use crate::message::{self, Attached, Message, MOST, UNNAMED};
use crate::pick::{self, Models, Pick};
use crate::providers::{self, Key};
use crate::settings;
use crate::slash::{self, Command};
use crate::view::{Edited, Editing, Ui};

mod events;
mod keys;
mod menus;
mod protocol;
mod queue;
mod switch;

/// How often the screen is drawn again while something breathes but the
/// agent is idle: a command left running, or an active goal.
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
/// How long a button of the goal's waits for the goal to move before it
/// acts again.
const GOAL_WAIT: f64 = 5.0;
/// How many of the agent's last error lines are kept, to show if it stops.
const SAID: usize = 20;
/// How long a letter of what the terminal writes at once waits for the
/// next, and for how long it is held so: some terminals type the
/// path of a file dropped on it, in pieces of 50 characters 5 ms apart.
const RUN_GAP: Duration = Duration::from_millis(25);
const RUN_MOST: Duration = Duration::from_millis(400);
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
    /// a new one, and a saved one (`--resume=<file>` is added to them).
    pub fresh: Vec<String>,
    pub saved: Vec<String>,
    /// The session's folder.
    pub cwd: String,
    /// The agent was launched on a saved conversation: it comes back first.
    pub resumes: bool,
    /// The launch left the conversation to choose (`--resume` alone): the
    /// session opens on the saved ones.
    pub choose: bool,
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
    /// The session's folder was listed: its files.
    Files(Vec<String>),
    /// The clipboard was read: its image, or why there is none; and the
    /// paste that asked, a file's name, written when the clipboard does
    /// not hold that file.
    Clip(Result<Clip, String>, Option<String>, Instant),
    /// The terminal can no longer be read.
    Gone,
}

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
    /// The providers' screen was offered, or there was no need: once per session.
    offered: bool,
    /// Where what comes is told: the folder's files come from a thread of their own.
    tell: mpsc::SyncSender<Came>,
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
    /// The goal's command a button sent (`/goal pause`, `resume`, `clear`):
    /// it goes once nothing runs, before any message.
    control: Option<&'static str>,
    /// When a button of the goal's last acted, where the goal stood, and
    /// what it sent.
    pressed: Option<(f64, Status, &'static str)>,
    /// The agent's commands the `/` menu was last made from.
    commands: Arc<Vec<Command>>,
    /// The message that waits for the agent to go back to an earlier one.
    edit: Option<Edit>,
}

/// What the session reads on threads of their own, while it does.
#[derive(Default)]
struct Reading {
    /// The session's folder, listed.
    folder: bool,
    clipboard: bool,
    /// When the clipboard read began, to forget one that never answered.
    clip_at: Option<Instant>,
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
    pub(super) fn out(&mut self, frame: &Value) {
        let now = self.now();
        self.chat.sent(now, frame);
        if let Some(agent) = &self.agent {
            agent.send(frame);
        }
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

    /// The first request: who the client is.
    pub(super) fn begin(&mut self) {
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
        let mut params = json!({ "cwd": self.start.cwd, "mcpServers": [] });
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

/// The terminal read from a thread of its own, until `left` says the
/// session is over: the session then waits for the terminal and for the
/// agent at once.
fn reader(tell: mpsc::SyncSender<Came>, left: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut next = None;
        while !left.load(Ordering::Relaxed) {
            let read = match next.take() {
                Some(event) => Ok(event),
                // The timeout only bounds how often the `left` flag is
                // checked: input wakes `poll` at once, so a longer wait costs
                // nothing but a slower shutdown.
                None => match event::poll(Duration::from_millis(1000)) {
                    Ok(false) => continue,
                    Ok(true) => event::read(),
                    Err(error) => Err(error),
                },
            };
            let Ok(event) = read else {
                let _ = tell.send(Came::Gone);
                break;
            };
            // A path starts so: what follows at once may be a dropped file's path.
            if !typed(&event).is_some_and(|first| matches!(first, '\'' | '"' | '/')) {
                if tell.send(Came::Screen(event)).is_err() {
                    return;
                }
                continue;
            }
            let mut events = vec![event];
            next = at_once(&mut events, home.as_deref());
            for event in events {
                if tell.send(Came::Screen(event)).is_err() {
                    return;
                }
            }
        }
    })
}

/// A key that edits `query`; answers whether it changed what is written.
fn typed_query(query: &mut Draft, key: KeyEvent) -> bool {
    let was = query.text().to_string();
    desk::edit(query, key, false);
    query.text() != was
}

/// The character a key types: one pressed alone or with Shift.
fn typed(event: &Event) -> Option<char> {
    match event {
        Event::Key(KeyEvent {
            code: KeyCode::Char(typed),
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) if (*modifiers - KeyModifiers::SHIFT).is_empty() => Some(*typed),
        _ => None,
    }
}

/// What the terminal writes at once after the first of `keys`, read into
/// them: the path of a dropped file comes so, typed
/// and not pasted. When they are the paths of images, they turn into the
/// paste the other terminals make of them. Answers what came after them.
fn at_once(keys: &mut Vec<Event>, home: Option<&Path>) -> Option<Event> {
    let mut text: String = keys.iter().filter_map(typed).collect();
    let since = Instant::now();
    let mut after = None;
    while since.elapsed() < RUN_MOST && matches!(event::poll(RUN_GAP), Ok(true)) {
        let Ok(event) = event::read() else {
            break;
        };
        if let Some(typed) = typed(&event) {
            text.push(typed);
            keys.push(event);
        } else {
            after = Some(event);
            break;
        }
    }
    if keys.len() > 1 && message::images(&text, home).is_some() {
        *keys = vec![Event::Paste(text)];
    }
    after
}

/// Builds the session the live loop drives: the UI it was handed, the agent
/// it started, all in the state `run` seeds.
fn new_session(start: Start, agent: Agent, tell: mpsc::SyncSender<Came>, ui: Ui) -> Session {
    Session {
        desk: Desk::new(ui),
        chat: Chat::default(),
        agent: Some(agent),
        stage: Stage::Opening(0),
        owed: start.choose,
        control: None,
        pressed: None,
        commands: Arc::default(),
        edit: None,
        start,
        asked: 0,
        clock: Instant::now(),
        fresh: false,
        stirred: 0.0,
        drawn_clock: None,
        said: Vec::new(),
        failed: None,
        offered: false,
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
    let (tell, comes) = mpsc::sync_channel::<Came>(4096);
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
            eprintln!("Error: {error}");
            return 1;
        }
    };
    let left = Arc::new(AtomicBool::new(false));
    let reader = reader(tell.clone(), Arc::clone(&left));
    let mut ui = Ui {
        commands: Arc::new(slash::with_own(&[])),
        live: true,
        // `--resume` alone: the saved conversations, to choose from.
        history: start.choose.then(History::default),
        ..Ui::default()
    };
    for text in &start.then {
        ui.wait(Message::of(text));
    }
    let mut session = new_session(start, agent, tell, ui);
    session.begin();
    session.list();
    let played = session.play(&mut terminal, &comes);
    // The terminal is the shell's again before the agent is waited for.
    left.store(true, Ordering::Relaxed);
    let _ = reader.join();
    desk::leave();
    session.let_go();
    farewell(session.leaving.drain(..).map(|leaving| leaving.thread));
    if let Some(lines) = session.failed {
        for line in lines {
            eprintln!("{line}");
        }
        return 1;
    }
    // Its file is written at its first prompt.
    if let Some((id, _)) =
        (session.chat.saved.as_ref()).filter(|(_, file)| Path::new(file).exists())
    {
        println!("To come back to this conversation: unharnessed --resume {id}");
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
/// and exit: the session waits for them. A wait that lasts is told. An
/// interrupt meanwhile ends this process only: the agents, each in its own
/// process group, save all the same.
fn farewell(going: impl Iterator<Item = JoinHandle<bool>>) {
    let (done, waits) = mpsc::channel::<()>();
    let teller = std::thread::spawn(move || {
        if waits.recv_timeout(EXIT_QUIET) == Err(RecvTimeoutError::Timeout) {
            eprintln!("Waiting for the agent to save its kernel…");
        }
    });
    for thread in going {
        let _ = thread.join();
    }
    let _ = done.send(());
    let _ = teller.join();
}

/// The images of a head message with the ones already written, the most a
/// message carries kept: the head's first, then what was written.
fn merge_images(mut head: Vec<Attached>, ui: &mut Ui) {
    head.append(&mut ui.images);
    head.truncate(MOST);
    ui.images = head;
}

/// `text` to the user's clipboard, through the terminal (OSC 52): it
/// reaches the machine the terminal is on, whichever one the agent runs
/// on. A terminal that does not take it leaves the clipboard as it was.
fn copy(text: &str) {
    let coded = message::base64(text.as_bytes());
    let mut out = io::stdout();
    let _ = write!(out, "\x1b]52;c;{coded}\x07").and_then(|()| out.flush());
}
