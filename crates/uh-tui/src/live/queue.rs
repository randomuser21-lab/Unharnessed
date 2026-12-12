use crate::slash::{self, Own};

use super::{json, merge_images, Edit, Edited, Editing, Message, Session, Stage};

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
        let text = text.trim();
        match own {
            Some(Own::Quit) => return false,
            Some(Own::New) => self.new_chat(),
            Some(Own::History) => self.history(),
            Some(Own::Model) => self.models(),
            Some(Own::Effort) => self.effort(),
            Some(Own::Todo) => self.toggle_todo(),
            Some(Own::Panel) => self.desk.toggle_panel(),
            Some(Own::Settings) => self.settings(),
            Some(Own::Skills) => self.skills(),
            // A side question is asked above, before the box is emptied.
            Some(Own::Btw) | None => {}
        }
        if runs.is_some() {
            return true;
        }
        let ui = &mut self.desk.ui;
        if text.is_empty() && ui.images.is_empty() {
            if self.chat.busy() && !ui.waiting.is_empty() && ui.editing.is_none() {
                ui.rushed.push(ui.waiting.remove(0).message);
            }
            return true;
        }
        ui.past.keep(text);
        let message = Message {
            text: text.to_string(),
            images: std::mem::take(&mut ui.images),
        };
        ui.said = None;
        // It takes the place of a message that waits, in the line.
        if let Some(Edited::Waiting(id)) = ui.editing.as_ref().map(|editing| editing.of) {
            self.desk.keep();
            let ui = &mut self.desk.ui;
            match ui.waiting.iter_mut().find(|waiting| waiting.id == id) {
                Some(waiting) => waiting.message = message,
                None => ui.wait(message),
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
        ui.draft.insert(&texts.join("\n\n"));
        // Their images with them, before the ones of what is written.
        merge_images(images, ui);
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
            ui.draft.insert(&texts.join("\n\n"));
            merge_images(edit.message.images, ui);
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
        self.desk.ui.draft.take();
        if question.is_empty() {
            let ui = &mut self.desk.ui;
            ui.said = Some((ui.wall, "Ask a side question: /btw <question>".to_string()));
            return true;
        }
        // The agent works: the engine runs one turn at a time, so the
        // question waits here and goes by itself once it is free again
        // (see `tick`). A second one asked in between takes its place.
        if self.chat.busy() {
            self.pending_side = Some(question.to_string());
            let wall = self.desk.ui.wall;
            let said = "Side question queued: it goes when the agent finishes.".to_string();
            self.chat.told(wall, &said);
            self.desk.ui.said = Some((wall, said));
            return true;
        }
        let Some(session) = self.open().map(ToOwned::to_owned) else {
            return true;
        };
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

    use super::super::{Came, Chat, Desk, Launch, Reading, Session, Stage, Start, Tell, Ui};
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
}
