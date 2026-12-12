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
//! as it starts, for how it takes images, and the screen over them
//! (`/settings`) reads and writes them through the same client. A message
//! goes with the images
//! attached to it (files dropped on the terminal, the paths a terminal types for them
//! taken as such; the clipboard's image, at Ctrl+V or at a Cmd+V the
//! terminal pastes nothing for); one that takes an
//! earlier message's place goes once the agent went back to before that
//! one.

use std::borrow::Cow;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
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
mod setting;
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
/// How long a letter of what the terminal writes at once waits for the
/// next, and for how long it is held so: some terminals type the
/// path of a file dropped on it, in pieces of 50 characters 5 ms apart.
const RUN_GAP: Duration = Duration::from_millis(25);
const RUN_MOST: Duration = Duration::from_millis(400);
/// Past this, a clipboard read that still holds the flag is forgotten: the
/// next paste starts a new one, even if its thread never answered. Longer
/// than the tool's own wait so a timed-out read reports why first.
const CLIP_STALE: Duration = Duration::from_secs(8);
/// How long a send waits for room in the session's queue before it looks again
/// at whether the session is leaving. The screen drains that queue many times a
/// second while it plays, so a send retries long before a frame is stale; once
/// the session has left nothing drains it any more and the frame is dropped
/// rather than parked. It is the bound on how long a join can wait on a full
/// queue.
const TELL_WAIT: Duration = Duration::from_millis(5);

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
    Clip(Result<Clip, String>, Option<String>, Instant),
    /// The images a paste named (or the clipboard's) were read and coded:
    /// each as it is, or why it is not one, in the order they were pasted.
    Images(Vec<Result<Attached, String>>),
    /// The terminal can no longer be read.
    Gone,
}

/// Where what comes to the session is told from, and how: a send waits for room
/// in the queue while the screen reads it — which is what keeps a flood of
/// frames bounded — and never waits once the session has stopped reading, since
/// from then on nothing drains that queue and a sender waiting for room would
/// park for good the join of the thread it is on.
#[derive(Clone)]
struct Tell {
    frames: SyncSender<Came>,
    /// The session has left: nothing drains the queue any more.
    left: Arc<AtomicBool>,
}

impl Tell {
    fn new(frames: SyncSender<Came>, left: Arc<AtomicBool>) -> Self {
        Self { frames, left }
    }

    /// Whether the session has left: no frame waits for room from then on.
    fn leaving(&self) -> bool {
        self.left.load(Ordering::Acquire)
    }

    /// Sends `came`; answers whether it was put on the queue. A frame that is
    /// not is one nobody would have read: the session is gone, or it left while
    /// this waited for room. The wait is never open-ended — every try is
    /// followed by a wait of `TELL_WAIT` at most before the flag is read again —
    /// so no queue can hold a sender for good, however full it is.
    fn send(&self, came: Came) -> bool {
        let mut came = came;
        loop {
            if self.leaving() {
                return false;
            }
            match self.frames.try_send(came) {
                Ok(()) => return true,
                Err(TrySendError::Full(back)) => {
                    came = back;
                    // Full: the screen is a frame behind. Wait for the room it
                    // will make, and for no longer than a look at `left`.
                    std::thread::sleep(TELL_WAIT);
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
    }
}

/// What the images read on a thread of its own are made of.
enum Job {
    /// The image files a paste named, in their order, and whether the agent
    /// expects large ones shrunk.
    Paths(Vec<PathBuf>, bool),
    /// The bytes the clipboard held, and the name they are to carry.
    Bytes(String, Vec<u8>, bool),
}

/// The most image reads that may wait for the one thread that does them. A
/// clipboard job carries the whole image, so an unbounded queue is memory the
/// user can paste into existence; past this many, a paste is refused and said.
const READING_MOST: usize = 8;

/// Where the session is with the agent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Nothing asked yet: the session is built before its first request, and
    /// no answer can be meant for it. A stage carrying an id here would be a
    /// placeholder matching a real request one day.
    Fresh,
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

    /// The first request: who the client is. A new agent holds no conversation,
    /// so what the screen kept of the last one goes here, as the agent starts —
    /// not with the handshake, which says hello more than once.
    pub(super) fn begin(&mut self) {
        self.chat = Chat::default();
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

/// Reads the images the session asks for, one job at a time and in the order
/// they came, and tells each back as a message the loop handles: reading a
/// file and coding it to base64 is work the screen must not wait on. One
/// thread reads, so a paste loop cannot start fifty of them, and a job's
/// images join the message in the order they were pasted. It ends when the
/// session's queue is dropped.
fn reading(jobs: &mpsc::Receiver<Job>, tell: &Tell) {
    while let Ok(job) = jobs.recv() {
        let read = match job {
            Job::Paths(paths, shrinks) => (paths.into_iter())
                .map(|path| message::read(&path, shrinks))
                .collect(),
            Job::Bytes(name, bytes, shrinks) => {
                vec![message::attach(&name, &bytes, shrinks)]
            }
        };
        if !tell.send(Came::Images(read)) {
            return;
        }
    }
}

/// The terminal read from a thread of its own, until `left` says the
/// session is over: the session then waits for the terminal and for the
/// agent at once.
fn reader(tell: Tell) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut next = None;
        while !tell.leaving() {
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
                if !tell.send(Came::Screen(event)) {
                    return;
                }
                continue;
            }
            let mut events = vec![event];
            next = at_once(&mut events, home.as_deref());
            for event in events {
                if !tell.send(Came::Screen(event)) {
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
        let jobs = self.reading.images.get_or_insert_with(|| {
            let (jobs, queue) = mpsc::sync_channel(READING_MOST);
            let tell = self.tell.clone();
            std::thread::spawn(move || reading(&queue, &tell));
            jobs
        });
        // The thread is gone only if the session is: then nothing is read, and
        // a full queue is a paste the reader has not caught up with.
        jobs.try_send(job).is_ok()
    }
}

/// Builds the session the live loop drives: the UI it was handed, the agent
/// it started, all in the state `run` seeds.
fn new_session(start: Start, agent: Agent, tell: Tell, comes: Receiver<Came>, ui: Ui) -> Session {
    Session {
        desk: Desk::new(ui),
        chat: Chat::default(),
        agent: Some(agent),
        stage: Stage::Fresh,
        // The launch no longer opens the saved conversations by itself: the
        // CLI's resume selector names the conversation, and `/history` is
        // the way to the screen.
        owed: false,
        commands: Arc::default(),
        edit: None,
        pending_side: None,
        comes,
        closing: false,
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
    session.begin();
    session.list();
    let played = session.play(&mut terminal);
    // The terminal is the shell's again before the agent is waited for.
    desk::leave();
    // The conversation is closed on purpose while what the agent says still
    // reaches the queue: `session/close`'s answer comes through it.
    session.let_go();
    // Nothing drains the queue from here on, so every sender is told to give up
    // rather than wait for room that will never come: this is what makes the
    // joins below — the terminal's reader, then the agents let go of — unable to
    // park on a full queue.
    left.store(true, Ordering::Release);
    let _ = reader.join();
    farewell(session.leaving.drain(..).map(|leaving| leaving.thread));
    if let Some(lines) = session.failed {
        for line in lines {
            eprintln!("{line}");
        }
        return 1;
    }
    // Its file is written at its first prompt.
    if session
        .chat
        .saved
        .as_ref()
        .is_some_and(|(_, file)| Path::new(file).exists())
    {
        println!("To come back to this conversation: /resume in this terminal.");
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use super::{Came, Paths, Tell};

    /// A queue with no room left: one frame in it, and a capacity of one. The
    /// session it belongs to is still playing.
    fn full() -> (mpsc::Receiver<Came>, Arc<AtomicBool>, Tell) {
        let (frames, comes) = mpsc::sync_channel::<Came>(1);
        frames.send(Came::Gone).expect("room for one frame");
        let left = Arc::new(AtomicBool::new(false));
        (comes, Arc::clone(&left), Tell::new(frames, left))
    }

    // How leaving could park the process for good: a sender waits for room in
    // the queue the screen drained, the screen stops draining, and the join
    // that follows waits for that sender forever. A full queue here, and the
    // send still answers.
    #[test]
    fn a_full_queue_parks_no_send_once_the_session_has_left() {
        let (comes, left, tell) = full();
        let (done, went) = mpsc::channel();
        let sending = thread::spawn(move || {
            let sent = tell.send(Came::Files(Arc::new(Paths::default())));
            let _ = done.send(sent);
        });
        // While the screen plays, the frame waits for room: it is not dropped.
        assert!(
            went.recv_timeout(Duration::from_millis(50)).is_err(),
            "a playing screen keeps its frames"
        );
        // Left: nothing drains the queue any more, and the send ends all the same.
        left.store(true, Ordering::Release);
        let sent = went
            .recv_timeout(Duration::from_secs(5))
            .expect("the sender is parked on a full queue");
        assert!(!sent, "a frame lost while leaving is nobody's");
        sending.join().unwrap();
        // The frame the test put there is still the only one: the send gave up
        // rather than wait for room that never came.
        assert!(
            matches!(
                comes.recv_timeout(Duration::from_millis(100)),
                Ok(Came::Gone)
            ),
            "the queue is as leaving left it"
        );
        assert!(comes.try_recv().is_err(), "nothing else was queued");
    }

    // The other half: while the screen plays, a full queue holds the frame
    // back — it is not dropped — and it lands as soon as room comes.
    #[test]
    fn a_send_waits_for_room_while_the_screen_plays() {
        let (comes, _left, tell) = full();
        let (done, went) = mpsc::channel();
        let sending = thread::spawn(move || {
            let _ = done.send(tell.send(Came::Files(Arc::new(Paths::default()))));
        });
        assert!(
            went.recv_timeout(Duration::from_millis(50)).is_err(),
            "a frame that fits nowhere waits instead of being dropped"
        );
        // The loop takes one frame: room comes, and the waiting frame lands.
        assert!(
            comes.recv_timeout(Duration::from_secs(1)).is_ok(),
            "one frame left"
        );
        assert!(
            went.recv_timeout(Duration::from_secs(5))
                .expect("room came"),
            "the frame is sent once there is room"
        );
        sending.join().unwrap();
        assert!(
            matches!(
                comes.recv_timeout(Duration::from_secs(1)),
                Ok(Came::Files(_))
            ),
            "the frame that waited is on the queue"
        );
    }
}
