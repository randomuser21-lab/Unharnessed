use super::{
    history, json, typed_query, Agent, Came, Chat, Event, KeyCode, KeyEvent, KeyModifiers, Launch,
    Leaving, Session, Stage, Told, Value, CLOSE_WAIT, EXIT_WAIT,
};
use crate::history::History;
use std::time::Instant;

/// `session/close` (`crates/uh-daemon/src/acp/handler.rs`): the conversation
/// is left on purpose, so the agent flushes its kernel snapshot and fences the
/// session before anything else happens to it.
const CLOSE: &str = "session/close";

impl Session {
    /// An agent starts with `args`: the session's, from now on.
    pub(super) fn launch(&mut self, args: Vec<String>) {
        // What the agent let go of last said is its own, not the next one's:
        // a launch reached through `left` (not `turn_to`, which clears too)
        // must not leave those lines to be shown as this agent's last words.
        self.said.clear();
        self.run += 1;
        let (run, tell) = (self.run, self.tell.clone());
        let launch = Launch {
            args,
            ..self.start.launch.clone()
        };
        let agent = Agent::start(&launch, move |told| {
            let _ = tell.send(Came::Agent(run, told));
        });
        match agent {
            Ok(agent) => {
                self.agent = Some(agent);
                self.begin();
            }
            Err(error) => {
                let now = self.now();
                let how = format!("The agent could not start: {error}");
                self.chat.stopped(now, &how, &[]);
                self.stage = Stage::Over;
            }
        }
    }

    /// The session's agent is let go of: it is asked to close the conversation
    /// first, then its input closes, it saves its kernel and exits, on a thread
    /// of its own; until then it holds its conversation.
    pub(super) fn let_go(&mut self) {
        let waited = if std::mem::replace(&mut self.closing, true) {
            Vec::new()
        } else {
            self.close()
        };
        self.closing = false;
        if let Some(agent) = self.agent.take() {
            let held = (self.chat.saved.as_ref()).map(|(id, _)| id.clone());
            let (run, tell) = (self.run, self.tell.clone());
            let thread = std::thread::spawn(move || {
                let saved = agent.stop(EXIT_WAIT).is_some();
                let _ = tell.send(Came::Left(run));
                saved
            });
            self.leaving.push(Leaving { run, held, thread });
        }
        // What came while the answer was waited for is taken now, once this
        // agent is no longer the session's: a frame was the leaving
        // conversation's (dropped), what else belongs to the session and
        // would be lost otherwise — the folder listed, the clipboard read.
        // Three kinds are put back on the queue for the loop to take after
        // `turn_to` has registered what comes next: a leaving agent's
        // `Left` (`left` reads `next`, which is not registered yet here —
        // taking it now would let an unsaved kernel lose the switch it was
        // waited for), what was typed or pasted while the answer was waited
        // for (it belongs to the message box that is there then, not lost
        // with the menu that is gone), and `Gone` (the terminal's reader is
        // dead; `take` answering false ends the loop, which ignoring it
        // here would never do). What the queue held is put back, so the
        // bounded send cannot park: it never holds more than it held.
        for came in waited {
            match came {
                Came::Left(_) | Came::Gone => {
                    let _ = self.tell.send(came);
                }
                Came::Screen(Event::Key(_) | Event::Paste(_)) => {
                    let _ = self.tell.send(came);
                }
                Came::Screen(_) | Came::Agent(_, Told::Frame(_)) => {}
                came => {
                    let _ = self.take(came);
                }
            }
        }
    }

    /// The open conversation is closed on purpose — another one opens, or the
    /// screen is left: the agent is asked to close it, and its answer is waited
    /// for, bounded. Until now the client closed the agent's input at once and
    /// killed it after `EXIT_WAIT`, which is how a kernel snapshot was lost; an
    /// agent that does not answer in `CLOSE_WAIT` is left as it always was, so
    /// this wait can never park the screen or the exit. Answers what came while
    /// the answer was waited for, for `let_go` to take once the agent is no
    /// longer the session's.
    fn close(&mut self) -> Vec<Came> {
        let mut waited = Vec::new();
        let Some(session) = self.open().map(ToOwned::to_owned) else {
            return waited;
        };
        if self.agent.is_none() {
            return waited;
        }
        let id = self.ask(CLOSE, &json!({ "sessionId": session }));
        let deadline = Instant::now() + CLOSE_WAIT;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.comes.recv_timeout(left) {
                // The answer ends the wait: this run's response to this
                // request — a frame of another run, an agent-to-client
                // request that happens to carry this id, or a frame with
                // neither result nor error is not it, and the wait goes on
                // to its bound instead of stopping without the flush.
                Ok(Came::Agent(run, Told::Frame(frame)))
                    if run == self.run
                        && frame.get("method").is_none()
                        && (frame.get("result").is_some() || frame.get("error").is_some())
                        && frame.get("id").and_then(Value::as_i64) == Some(id) =>
                {
                    return waited;
                }
                Ok(came) => waited.push(came),
                Err(_) => break,
            }
        }
        waited
    }

    /// An agent let go of has exited: the conversation that waited for it starts.
    pub(super) fn left(&mut self, run: u64) {
        let Some(at) = self.leaving.iter().position(|leaving| leaving.run == run) else {
            return;
        };
        let leaving = self.leaving.remove(at);
        let saved = leaving.thread.join().unwrap_or(false);
        let held =
            |id: &String| (self.leaving.iter()).any(|leaving| leaving.held.as_ref() == Some(id));
        if !saved {
            // Killed before it saved its kernel: a conversation that waited
            // for it must not open on a kernel that was never written. The
            // session waited for that agent and has none left, so it goes on
            // with a new chat (what waits in the message box comes back to
            // it) rather than wait for a conversation that will never come.
            let waited = self
                .next
                .as_ref()
                .is_some_and(|(id, _)| leaving.held.as_ref() == Some(id));
            let now = self.now();
            if waited {
                self.turn_to(None);
                self.chat.told(
                    now,
                    "The conversation that was waiting was not opened: the agent did not save its kernel. This is a new chat.",
                );
            } else {
                self.chat.told(now, "The agent did not save its kernel.");
            }
            return;
        }
        if self.next.as_ref().is_some_and(|(id, _)| !held(id)) {
            if let Some((_, args)) = self.next.take() {
                self.launch(args);
            }
        }
    }

    /// The session leaves its conversation for another: a new one, or the
    /// saved one of that id and file. Its agent is let go of and another
    /// starts; what waited to be sent comes back to the message box, and
    /// what is written there stays.
    pub(super) fn turn_to(&mut self, saved: Option<(String, String)>) {
        self.unqueue();
        self.let_go();
        self.desk.ui.over = None;
        self.desk.fresh();
        self.chat = Chat::default();
        self.said.clear();
        (self.next, self.owed) = (None, false);
        self.edit = None;
        self.pending_side = None;
        self.start.first = None;
        self.start.images.clear();
        self.start.resumes = saved.is_some();
        let Some((id, file)) = saved else {
            return self.launch(self.start.fresh.clone());
        };
        let mut args = self.start.saved.clone();
        args.push(format!("--unharnessed-resume={file}"));
        // The agent that leaves it holds its file until it has exited.
        if (self.leaving.iter()).any(|leaving| leaving.held.as_ref() == Some(&id)) {
            self.stage = Stage::Waiting;
            self.next = Some((id, args));
            let now = self.now();
            (self.chat).told(now, "Waiting for this conversation's kernel to be saved…");
        } else {
            self.launch(args);
        }
    }

    /// A new conversation, unless this one is: nothing was asked in it yet.
    /// A switch to a saved conversation may be parked on the kernel its old
    /// agent still holds: that conversation must not open after this one.
    pub(super) fn new_chat(&mut self) {
        let parked = self.next.is_some();
        // An empty conversation is a new one only once a session is open:
        // while it is still opening (its turns not replayed yet) `/new`
        // must switch, not be swallowed as already-new.
        let new = self.stage == Stage::Open && self.chat.turns.is_empty() && !self.chat.busy();
        if parked || !new {
            // Also clears `next` and starts a fresh agent: in `Waiting` there
            // is no agent to leave, so only clearing it would leave none.
            self.turn_to(None);
            if parked {
                let now = self.now();
                self.chat.told(
                    now,
                    "The conversation that was waiting was not opened: this is a new chat.",
                );
            }
        } else {
            self.desk.ui.over = None;
            (self.desk.ui.history, self.desk.ui.pick) = (None, None);
        }
    }

    /// The read-only plan panel opens over the conversation, or closes.
    pub(super) fn toggle_todo(&mut self) {
        let ui = &mut self.desk.ui;
        ui.todo = !ui.todo;
        // Opened: it shows the plan as it stands now, whatever was read
        // when it was last open.
        if ui.todo {
            self.chat.plan.opened();
        }
        (ui.pick, ui.slash, ui.menu) = (None, None, None);
    }

    /// The saved conversations' screen opens, on what the agent now lists
    /// of them; an agent that ended is replaced first, on a new conversation.
    pub(super) fn history(&mut self) {
        if self.stage == Stage::Over {
            self.turn_to(None);
        }
        self.desk.ui.over = None;
        self.desk.ui.pick = None;
        self.desk.ui.history = Some(History::default());
        self.relist();
    }

    /// The folder's saved conversations are asked for, now or once the session is open.
    pub(super) fn relist(&mut self) {
        if self.open().is_some() {
            let id = self.ask("session/list", &json!({ "cwd": self.start.cwd }));
            // What it asks: the folder's saved ones, for the history screen —
            // recorded with its id, not inferred from its `cwd` later.
            self.chat.listing(id);
        } else {
            self.owed = true;
        }
    }

    /// A saved conversation takes the screen; the one that is there already stays.
    pub(super) fn resume(&mut self, id: &str) {
        let saved = (self.chat.history.iter().flatten()).find(|chat| chat.id == id);
        let Some(saved) = saved.cloned() else {
            return;
        };
        if saved.current {
            self.desk.ui.history = None;
        } else {
            self.turn_to(Some((saved.id, saved.path)));
        }
    }

    /// What deletes a saved conversation: its row asks once more, then it is.
    pub(super) fn forget(&mut self, id: &str) {
        let Some(history) = &mut self.desk.ui.history else {
            return;
        };
        if history.asking.as_deref() == Some(id) {
            history.asking = None;
            self.ask(history::DELETE, &json!({ "sessionId": id }));
        } else {
            history.ask(id);
        }
    }

    /// A key on the saved conversations' screen; answers whether the
    /// session goes on. The arrows choose a row, Enter opens it, Delete
    /// asks to delete it and Enter then does; Esc steps back; what is typed
    /// filters the rows.
    pub(super) fn history_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.desk.page();
        let saved = self.chat.history.as_deref().unwrap_or_default();
        let Some(history) = &mut self.desk.ui.history else {
            return true;
        };
        let on = history
            .on(saved)
            .map(|chat| (chat.id.clone(), chat.current));
        // Where Delete has nothing of the filter to delete, it is the row's.
        let ended = history.query.caret() == history.query.text().len();
        match key.code {
            KeyCode::Char('q') if ctrl => return false,
            KeyCode::Esc | KeyCode::Char('c') if key.code == KeyCode::Esc || ctrl => {
                if history.asking.take().is_some() {
                } else if !history.query.is_empty() {
                    history.query.take();
                    history.searched();
                } else {
                    self.desk.ui.history = None;
                }
            }
            KeyCode::Enter => match (history.asking.clone(), on) {
                (Some(id), _) => self.forget(&id),
                (None, Some((id, _))) => self.resume(&id),
                (None, None) => {}
            },
            KeyCode::Delete if ended => {
                if let Some((id, false)) = on {
                    self.forget(&id);
                }
            }
            KeyCode::Up => history.step(-1, saved),
            KeyCode::Down => history.step(1, saved),
            KeyCode::PageUp => self.desk.scroll(-page),
            KeyCode::PageDown => self.desk.scroll(page),
            _ => {
                if typed_query(&mut history.query, key) {
                    history.searched();
                }
            }
        }
        true
    }
}
