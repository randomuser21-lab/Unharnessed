use crate::slash::{self, Own};

use super::{json, merge_images, Edit, Edited, Editing, Message, Session, Stage, Ui, MOST};

/// The most messages held in the line and to rush a turn, together.
const QUEUE_MOST: usize = 32;
/// The most bytes they hold together, text and images' coding.
const QUEUE_BYTES_MOST: usize = 64 * 1024 * 1024;
/// The most a message box holds, as the draft's own bound: what a
/// restoration past it loses is said, not silent.
const DRAFT_MOST: usize = 256 * 1024;

fn message_bytes(message: &Message) -> usize {
    message.text.len()
        + message
            .images
            .iter()
            .map(|image| image.data.len() + image.name.len() + image.mime.len())
            .sum::<usize>()
}

fn queue_full(ui: &Ui, message: &Message) -> bool {
    let count = ui.waiting.len() + ui.rushed.len();
    let held: usize = ui
        .waiting
        .iter()
        .map(|waiting| message_bytes(&waiting.message))
        .sum::<usize>()
        + ui.rushed.iter().map(message_bytes).sum::<usize>();
    count >= QUEUE_MOST || held + message_bytes(message) > QUEUE_BYTES_MOST
}

impl Session {
    /// Enter: the message goes, or waits its turn while the agent works;
    /// `now`, it goes into the turn that runs. On an empty message box,
    /// the first message that waits goes into it. What names something of
    /// the screen's own does that instead. Answers whether the session
    /// goes on.
    pub(super) fn submit(&mut self, now: bool) -> bool {
        let raw = self.desk.ui.draft.text().trim().to_string();
        let own = slash::runs(&raw);
        // A side question carries one and needs the agent: it is asked below,
        // and with no agent it keeps the message below.
        let runs = own.filter(|own| *own != Own::Btw);
        // Without an agent there is no one to send anything to, a side
        // question included: it stays written, and the message box says why,
        // and what does work.
        if self.stage == Stage::Over && runs.is_none() {
            let ui = &mut self.desk.ui;
            ui.said = Some((
                ui.wall,
                "The agent is gone: nothing can be sent. /new starts a new chat.".to_string(),
            ));
            return true;
        }
        // `/btw <question>` (alias `/side`): a side question the agent answers
        // without adding it to the session.
        if let Some(question) = side_question(&raw) {
            return self.ask_side(&question);
        }
        // A normal message replaces any side question on screen.
        self.chat.dismiss_side();
        let text = self.desk.ui.draft.take();
        // Image reads asked for the box as it was attach nowhere now.
        self.attach_gen = self.attach_gen.wrapping_add(1);
        let text = text.trim();
        match own {
            Some(Own::Quit) => return false,
            Some(Own::New) => self.new_chat(),
            Some(Own::History) => self.history(),
            Some(Own::Model) => self.models(),
            Some(Own::Effort) => self.effort(),
            Some(Own::Todo) => self.toggle_todo(),
            Some(Own::Panel) => self.desk.toggle_panel(),
            Some(Own::Skills) => self.skills(),
            // A side question is asked above, before the box is emptied.
            Some(Own::Btw) | None => {}
        }
        if runs.is_some() {
            return true;
        }
        let ui = &mut self.desk.ui;
        if text.is_empty() && ui.images.is_empty() {
            // An emptied message being changed leaves the line (or,
            // sent before, the change is left): Enter is not a dead
            // end against a row that can neither go nor be removed.
            if matches!(
                ui.editing.as_ref().map(|editing| editing.of),
                Some(Edited::Waiting(_))
            ) {
                let id = match ui.editing.as_ref().map(|editing| editing.of) {
                    Some(Edited::Waiting(id)) => id,
                    _ => unreachable!(),
                };
                self.desk.keep();
                self.desk.ui.waiting.retain(|waiting| waiting.id != id);
                return true;
            }
            if ui.editing.is_some() {
                self.desk.keep();
                return true;
            }
            if self.chat.busy() && !ui.waiting.is_empty() {
                ui.rushed.push(ui.waiting.remove(0).message);
            }
            return true;
        }
        let message = Message {
            text: text.to_string(),
            images: std::mem::take(&mut ui.images),
        };
        ui.said = None;
        // The line, and what rushes into a turn, are bounded: a
        // message past the bound stays in the box and is said there,
        // rather than memory growing for as long as the agent works.
        if ui.editing.is_none() && queue_full(ui, &message) {
            let text = message.text.clone();
            ui.draft.insert(&text);
            ui.images = message.images;
            ui.said = Some((
                ui.wall,
                format!(
                    "The line is full ({QUEUE_MOST} messages or {QUEUE_BYTES_MOST} bytes): this one stays in the box until some go."
                ),
            ));
            return true;
        }
        ui.past.keep(text);
        // It takes the place of a message that waits, in the line.
        if let Some(Edited::Waiting(id)) = ui.editing.as_ref().map(|editing| editing.of) {
            self.desk.keep();
            let ui = &mut self.desk.ui;
            if now {
                // Ctrl+Enter on a waiting message being changed
                // rushes its replacement, as it does a fresh one.
                ui.waiting.retain(|waiting| waiting.id != id);
                ui.rushed.push(message);
            } else {
                match ui.waiting.iter_mut().find(|waiting| waiting.id == id) {
                    Some(waiting) => waiting.message = message,
                    None => ui.wait(message),
                }
            }
            return true;
        }
        // It takes an earlier message's place: the agent goes back to
        // before that one first, and what was being written comes back.
        if let Some(turn) = ui.editing.as_ref().and_then(Editing::turn) {
            self.desk.keep();
            let to = (self.chat.turns.get(turn)).and_then(|turn| turn.rewind.clone());
            if let Some(to) = to {
                self.edit = Some(Edit {
                    turn,
                    to,
                    message,
                    asked: false,
                });
                self.desk.ui.top = None;
                return true;
            }
        }
        let ui = &mut self.desk.ui;
        // While the ones that wait are paused, a message sent goes at once.
        if now || (ui.queue.paused && !self.chat.busy()) {
            ui.rushed.push(message);
        } else {
            ui.wait(message);
        }
        ui.top = None;
        true
    }

    /// The messages that waited come back to the message box, before what
    /// is written there: first the ones the running turn had not taken.
    pub(super) fn unqueue(&mut self) {
        // A message that waits being changed: it is as the box has it.
        let held = (self.desk.ui.waiting.iter()).position(|waiting| waiting.held);
        if let Some(at) = held {
            if let Some(changed) = self.desk.keep() {
                if changed.text.trim().is_empty() && changed.images.is_empty() {
                    self.desk.ui.waiting.remove(at);
                } else {
                    self.desk.ui.waiting[at].message = changed;
                }
            }
        }
        let ui = &mut self.desk.ui;
        ui.queue.paused = false;
        let mut parts = self.chat.unsteer();
        // The message that waited to take an earlier one's place comes back as one more.
        parts.extend(self.edit.take().map(|edit| edit.message));
        parts.append(&mut ui.rushed);
        parts.extend(ui.waiting.drain(..).map(|waiting| waiting.message));
        // A side question that had not gone yet comes back as written.
        if let Some(question) = self.pending_side.take() {
            parts.push(Message {
                text: format!("/btw {question}"),
                images: Vec::new(),
            });
        }
        if parts.is_empty() {
            return;
        }
        let mut texts = Vec::new();
        let mut images = Vec::new();
        for message in parts {
            texts.extend((!message.text.is_empty()).then_some(message.text));
            images.extend(message.images);
        }
        let written = ui.draft.take();
        texts.extend((!written.is_empty()).then_some(written));
        let joined = texts.join("\n\n");
        let lost_text = joined.len() > DRAFT_MOST;
        let lost_images = images.len() + ui.images.len() > MOST;
        ui.draft.insert(&joined);
        // Their images with them, before the ones of what is written.
        merge_images(images, ui);
        if lost_text || lost_images {
            ui.said = Some((
                ui.wall,
                "What came back to the box did not all fit: what was left out is past the box's limit."
                    .to_string(),
            ));
        }
        // The menus follow the restored text, not the text it
        // replaced, and browsing the sent messages starts fresh:
        // a stale row picked or Down must not overwrite this.
        self.desk.ui.past.leave();
        self.desk.suggest();
    }

    /// The running turn stops; what waited for its end no longer goes by
    /// itself: it waits on the message box, first what was sent into the
    /// turn and not taken, until one of it is sent or they play again.
    pub(super) fn stop(&mut self) {
        self.pause();
        if let Some(session) = self.open().filter(|_| self.chat.busy()) {
            self.notify("session/cancel", &json!({ "sessionId": session }));
        }
    }

    /// What waited for the running turn, or was on its way into it, waits
    /// until the user sends it. The message that waited to take an earlier
    /// one's place comes back to the message box, before what is written.
    pub(super) fn pause(&mut self) {
        let mut first = self.chat.unsteer();
        let ui = &mut self.desk.ui;
        first.append(&mut ui.rushed);
        ui.wait_first(first);
        ui.queue.paused = !ui.waiting.is_empty();
        if let Some(edit) = self.edit.take() {
            let ui = &mut self.desk.ui;
            let written = ui.draft.take();
            let texts = [edit.message.text, written];
            let texts: Vec<_> = texts.into_iter().filter(|text| !text.is_empty()).collect();
            let joined = texts.join("\n\n");
            let lost_text = joined.len() > DRAFT_MOST;
            let lost_images = edit.message.images.len() + ui.images.len() > MOST;
            ui.draft.insert(&joined);
            merge_images(edit.message.images, ui);
            if lost_text || lost_images {
                ui.said = Some((
                    ui.wall,
                    "What came back to the box did not all fit: what was left out is past the box's limit."
                        .to_string(),
                ));
            }
            self.desk.ui.past.leave();
            self.desk.suggest();
        }
    }

    /// Esc, or the mark at the box's right: the running turn stops.
    pub(super) fn halt(&mut self) {
        self.stop();
    }

    /// Send a side question (`/btw`): the agent answers it off to the side,
    /// leaving the session untouched. The answer shows as a transient follow-up;
    /// Esc returns. Answers whether the session goes on.
    fn ask_side(&mut self, question: &str) -> bool {
        // Nothing is taken from the box until the question is
        // accepted: an empty one, one with images (a side question
        // carries none), and one asked before a session is open all
        // stay written, and are said.
        if question.is_empty() {
            let ui = &mut self.desk.ui;
            ui.said = Some((ui.wall, "Ask a side question: /btw <question>".to_string()));
            return true;
        }
        if !self.desk.ui.images.is_empty() {
            let ui = &mut self.desk.ui;
            ui.said = Some((
                ui.wall,
                "Images do not go with a side question: take them off, or send this as a message."
                    .to_string(),
            ));
            return true;
        }
        // The agent works: the engine runs one turn at a time, so the
        // question waits here and goes by itself once it is free again
        // (see `tick`). A second one asked in between takes its place.
        if self.chat.busy() {
            self.desk.ui.draft.take();
            self.attach_gen = self.attach_gen.wrapping_add(1);
            self.pending_side = Some(question.to_string());
            let wall = self.desk.ui.wall;
            let said = "Side question queued: it goes when the agent finishes.".to_string();
            self.chat.told(wall, &said);
            self.desk.ui.said = Some((wall, said));
            return true;
        }
        let Some(session) = self.open().map(ToOwned::to_owned) else {
            let ui = &mut self.desk.ui;
            ui.said = Some((
                ui.wall,
                "No session is open yet: the side question stays in the box.".to_string(),
            ));
            return true;
        };
        self.desk.ui.draft.take();
        self.attach_gen = self.attach_gen.wrapping_add(1);
        self.send_side(&session, question);
        true
    }

    /// Send a side question now: it takes the place of one already on
    /// screen.
    pub(super) fn send_side(&mut self, session: &str, question: &str) {
        self.chat.dismiss_side();
        self.side(session, question);
    }
}

/// The question of a `/btw` (alias `/side`) line, when it is one.
fn side_question(text: &str) -> Option<String> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((name, args)) => (name, args.trim()),
        None => (rest, ""),
    };
    (name == "btw" || name == "side").then(|| args.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Instant;

    use serde_json::json;

    use super::super::{
        Came, Chat, Desk, KeyCode, KeyEvent, KeyModifiers, Launch, Reading, Session, Stage, Start,
        Tell, Ui,
    };
    use super::*;

    fn session() -> Session {
        // One channel: the session writes to `tell` and reads from `comes`, so
        // the two ends must be the same queue -- two would make every test here
        // pass without exercising the path it claims to.
        let (frames, comes) = mpsc::sync_channel::<Came>(4);
        let mut chat = Chat::default();
        chat.session = Some("s1".to_string());
        Session {
            desk: Desk::new(Ui::default()),
            chat,
            agent: None,
            stage: Stage::Open,
            start: Start {
                launch: Launch {
                    program: PathBuf::from("uh"),
                    args: Vec::new(),
                    dir: PathBuf::from("."),
                },
                fresh: Vec::new(),
                saved: Vec::new(),
                cwd: ".".to_string(),
                resumes: false,
                first: None,
                images: Vec::new(),
                then: Vec::new(),
                open: |_| {},
            },
            asked: 0,
            clock: Instant::now(),
            fresh: false,
            stirred: 0.0,
            drawn_clock: None,
            said: Vec::new(),
            failed: None,
            tell: Tell::new(
                frames,
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ),
            reading: Reading::default(),
            run: 1,
            leaving: Vec::new(),
            next: None,
            owed: false,
            commands: std::sync::Arc::default(),
            edit: None,
            pending_side: None,
            comes,
            closing: false,
            pending_out: std::collections::VecDeque::new(),
            out_warned: false,
            attach_gen: 0,
            effort_at: None,
        }
    }

    fn busy_session() -> (Session, i64) {
        let mut session = session();
        session.prompt(
            "s1",
            &Message {
                text: "main".to_string(),
                images: Vec::new(),
            },
        );
        assert!(session.chat.busy(), "the main prompt must be running");
        let main = session.asked;
        (session, main)
    }

    fn ask(session: &mut Session, text: &str) {
        session.desk.ui.draft.insert(text);
        assert!(session.submit(false));
    }

    fn sides(session: &Session) -> Vec<String> {
        session
            .chat
            .turns
            .iter()
            .filter(|turn| turn.side)
            .filter_map(|turn| turn.prompt.clone())
            .collect()
    }

    fn finish(session: &mut Session, id: i64) {
        session.frame(&json!({ "id": id, "result": { "stopReason": "end_turn" } }));
        assert!(!session.chat.busy(), "the turn must be over");
    }

    // How a side question asked while the agent works could go wrong: refused
    // outright (the bug), sent into the running turn, never sent once it ends,
    // or sent again on every tick. It waits, is said to wait, then goes once.
    #[test]
    fn a_side_question_queued_while_busy_goes_once_the_agent_is_free() {
        let (mut session, main) = busy_session();
        ask(&mut session, "/btw what is this?");
        assert_eq!(session.pending_side.as_deref(), Some("what is this?"));
        assert_eq!(
            sides(&session),
            [] as [String; 0],
            "nothing goes while the agent works"
        );
        let said = session
            .desk
            .ui
            .said
            .as_ref()
            .map_or_default(|(_, text)| text.clone());
        assert!(said.contains("queued"), "the wait is said: {said:?}");
        session.tick();
        assert_eq!(
            sides(&session),
            [] as [String; 0],
            "a tick while busy sends nothing"
        );

        finish(&mut session, main);
        session.tick();
        assert_eq!(sides(&session), ["what is this?"]);
        assert_eq!(session.pending_side, None);
        let side = session.asked;
        finish(&mut session, side);
        session.tick();
        assert_eq!(
            sides(&session),
            ["what is this?"],
            "it goes once, not per tick"
        );
    }

    // How a second side question could be lost behind the first, or both
    // could go: the last one asked is the one that goes, once.
    #[test]
    fn a_second_side_question_replaces_the_queued_one() {
        let (mut session, main) = busy_session();
        ask(&mut session, "/btw first?");
        ask(&mut session, "/side second?");
        finish(&mut session, main);
        session.tick();
        assert_eq!(sides(&session), ["second?"]);
    }

    // How a side question could go astray at the edges: asked while the agent
    // is free it must go at once, not wait; taken back to the message box (the
    // agent ended, or another conversation opens) it must come back as
    // written, not vanish.
    #[test]
    fn a_side_question_goes_at_once_when_free_and_comes_back_when_taken_back() {
        let mut session = session();
        ask(&mut session, "/btw now?");
        assert_eq!(sides(&session), ["now?"]);
        assert_eq!(session.pending_side, None);

        let (mut session, _main) = busy_session();
        ask(&mut session, "/btw later?");
        session.unqueue();
        assert_eq!(session.pending_side, None);
        assert_eq!(session.desk.ui.draft.text(), "/btw later?");
    }

    fn said_text(session: &Session) -> String {
        session
            .desk
            .ui
            .said
            .as_ref()
            .map_or_default(|(_, text)| text.clone())
    }

    fn image() -> crate::message::Attached {
        crate::message::Attached {
            name: "pic.png".to_string(),
            mime: "image/png".to_string(),
            data: "x".into(),
        }
    }

    // How a side question could vanish at its edges: taken from the
    // box before it was accepted (empty, images on it, no session
    // open yet), so nothing of it was anywhere. It stays written.
    #[test]
    fn a_side_question_not_accepted_stays_in_the_box() {
        {
            let mut session = session();
            session.stage = Stage::Starting(9);
            ask(&mut session, "/btw");
            assert_eq!(session.desk.ui.draft.text(), "/btw");
            assert!(said_text(&session).contains("Ask a side question"));

            session.desk.ui.draft.take();
            ask(&mut session, "/btw hi?");
            assert_eq!(session.desk.ui.draft.text(), "/btw hi?");
            assert!(said_text(&session).contains("No session is open"));
            assert_eq!(sides(&session), [] as [String; 0]);
        }

        let mut with_image = session();
        with_image.desk.ui.images.push(image());
        ask(&mut with_image, "/btw hi?");
        assert_eq!(with_image.desk.ui.draft.text(), "/btw hi?");
        assert_eq!(with_image.desk.ui.images.len(), 1);
        assert!(said_text(&with_image).contains("do not go with a side question"));
        assert_eq!(sides(&with_image), [] as [String; 0]);
    }

    // How Ctrl+C on an empty box could never leave: a paused line
    // counted as working, and stopping it again stopped nothing.
    // While a turn runs it still stops the agent.
    #[test]
    fn ctrl_c_leaves_when_nothing_runs_even_with_a_paused_line() {
        let mut session = session();
        session.desk.ui.wait(Message::of("later"));
        session.desk.ui.queue.paused = true;
        assert!(!session.box_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));

        let (mut session, _main) = busy_session();
        assert!(session.box_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    }

    // How the effort arrows could lose steps: each one recomputed
    // from the agent's confirmed level, which has not moved yet
    // between presses. The walk is kept ahead of the answer.
    #[test]
    fn effort_arrows_walk_from_the_last_level_chosen() {
        let mut session = session();
        session.chat.efforts = ["low", "medium", "high", "max"]
            .iter()
            .map(|level| level.to_string())
            .collect();
        session.chat.effort = Some("low".to_string());
        session.effort();
        for _ in 0..3 {
            assert!(session.pick_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)));
            // The confirmed level has not caught up with the walk.
            session.chat.effort = Some("low".to_string());
        }
        assert_eq!(session.effort_at, Some(3));
    }

    // How a waiting message being changed was a dead end: emptying
    // it and Enter left it in the line (and its row could not be
    // removed), and Ctrl+Enter replaced it in place instead of
    // rushing it into the turn.
    #[test]
    fn an_emptied_held_message_leaves_and_ctrl_enter_rushes_its_replacement() {
        let mut session = session();
        session.desk.ui.wait(Message::of("held"));
        let id = session.desk.ui.waiting[0].id;
        session.hold(id);
        session.desk.ui.draft.take();
        assert!(session.submit(false));
        assert!(session.desk.ui.waiting.is_empty());
        assert!(session.desk.ui.editing.is_none());

        let (mut session, _main) = busy_session();
        session.desk.ui.wait(Message::of("held"));
        let id = session.desk.ui.waiting[0].id;
        session.hold(id);
        session.desk.ui.draft.take();
        session.desk.ui.draft.insert("rush me");
        assert!(session.submit(true));
        assert!(session.desk.ui.waiting.is_empty());
        assert_eq!(session.desk.ui.rushed.len(), 1);
        assert_eq!(session.desk.ui.rushed[0].text, "rush me");
    }

    // How the line could grow without bound while the agent works:
    // past the bound a message stays in the box, and is said there.
    #[test]
    fn a_full_line_keeps_the_message_in_the_box() {
        let (mut session, _main) = busy_session();
        for _ in 0..QUEUE_MOST {
            session.desk.ui.wait(Message::of("held"));
        }
        ask(&mut session, "one more");
        assert_eq!(session.desk.ui.waiting.len(), QUEUE_MOST);
        assert_eq!(session.desk.ui.draft.text(), "one more");
        assert!(said_text(&session).contains("line is full"));
    }

    // How /model did nothing with no models listed: the re-read it
    // exists for was asked only when the list was already there.
    #[test]
    fn model_with_no_models_says_so_instead_of_opening_nothing() {
        let mut session = session();
        session.models();
        assert!(session.desk.ui.pick.is_none());
        assert!(said_text(&session).contains("No models are listed"));
    }

    // How a finished image read could land in the wrong message:
    // pasted, then the box sent or cleared before the reading
    // thread answered. A stale read attaches nowhere, and says so.
    #[test]
    fn a_stale_image_read_attaches_nowhere() {
        let mut session = session();
        session.attach(vec![Ok(image())], 1);
        assert!(session.desk.ui.images.is_empty());
        assert!(said_text(&session).contains("not attached"));
        session.attach(vec![Ok(image())], session.attach_gen);
        assert_eq!(session.desk.ui.images.len(), 1);
    }

    // How restored messages could be overwritten by what the box
    // was doing before: browsing the sent messages over the
    // restored text, Down brings an old one back over it.
    #[test]
    fn unqueue_stops_browsing_the_sent_messages() {
        let mut session = session();
        session.desk.ui.past.keep("old");
        assert_eq!(session.desk.ui.past.older("draft"), Some("old"));
        session.desk.ui.wait(Message::of("back"));
        session.unqueue();
        assert!(!session.desk.ui.past.browsing());
        assert!(session.desk.ui.draft.text().contains("back"));
    }
}
