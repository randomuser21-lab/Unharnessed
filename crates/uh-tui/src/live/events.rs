use super::{
    io, message, Came, Click, Cow, Duration, Event, Goal, Instant, KeyEventKind, MouseEvent,
    MouseEventKind, PathBuf, Phase, Pick, Receiver, RecvTimeoutError, Session, SystemTime, Told,
    TryRecvError, BATCH, FRAME, FRAME_LEAST, IDLE, SAID, SETTLE,
};

impl Session {
    /// Something came; answers whether the session goes on.
    pub(super) fn take(&mut self, came: Came) -> bool {
        // Every arrival draws at once: a key must show as it is typed.
        self.fresh = true;
        // Only a Screen key or a paste into the message box is input alone;
        // the rest changes what the screen holds, so it keeps the pace of
        // what moves after it. A mouse does too: `moving` covers a click
        // that is still animating.
        let content = !matches!(came, Came::Screen(Event::Key(_) | Event::Paste(_)));
        match came {
            Came::Screen(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                return self.key(key)
            }
            Came::Screen(Event::Mouse(mouse)) => return self.mouse(mouse),
            Came::Screen(Event::Paste(text)) => self.paste(&text),
            Came::Screen(_) => {}
            // What an agent let go of still says is no longer the session's.
            Came::Agent(run, _) if run != self.run => {}
            Came::Agent(_, Told::Frame(frame)) => self.frame(&frame),
            Came::Agent(_, Told::Said(line)) => {
                self.said.push(line);
                let extra = self.said.len().saturating_sub(SAID);
                self.said.drain(..extra);
            }
            Came::Agent(_, Told::Closed) => return self.closed(),
            Came::Left(run) => self.left(run),
            Came::Files(files) => self.listed(files),
            Came::Clip(read, asked, at) => self.clipped(read, asked, at),
            Came::Gone => return false,
        }
        if content {
            self.stirred = self.now();
        }
        true
    }

    /// The mouse: over the models' menu the wheel moves its rows; a click
    /// beside an open menu closes it. Answers whether the session goes on.
    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> bool {
        if let Some(Pick::Models(models)) = &mut self.desk.ui.pick {
            let by = match mouse.kind {
                MouseEventKind::ScrollUp => -3,
                MouseEventKind::ScrollDown => 3,
                _ => 0,
            };
            if by != 0 {
                let count = models.shown(&self.chat).len();
                models.roll(by, count);
                return true;
            }
        }
        match self.desk.mouse(mouse) {
            Some(Click::Stop) => self.halt(),
            Some(Click::Spot(spot)) => return self.spot(spot),
            Some(Click::Away) => self.desk.ui.pick = None,
            Some(Click::Edit(turn)) => self.edit(turn),
            Some(Click::Copy(text)) => crate::clipboard::write(&text),
            Some(Click::Fold(_)) | None => {}
        }
        true
    }

    /// What was pasted goes where what is typed does. A field is one
    /// line: a key copied with its line's end comes without it.
    pub(super) fn paste(&mut self, text: &str) {
        let line = Cow::from(text);
        let line = if line.contains(['\r', '\n']) {
            Cow::Owned(line.replace(['\r', '\n'], ""))
        } else {
            line
        };
        let ui = &mut self.desk.ui;
        if let Some(connect) = &mut ui.connect {
            if let Some(field) = connect.field(&self.chat.providers) {
                field.insert(&line);
            }
        } else if let Some(history) = &mut ui.history {
            history.query.insert(&line);
            history.searched();
        } else if let Some(Pick::Models(models)) = &mut ui.pick {
            models.query.insert(&line);
            models.searched();
        } else {
            ui.pick = None;
            // Files dropped on the terminal come as their paths: the images among them join the message.
            let home = std::env::var_os("HOME").map(PathBuf::from);
            match message::images(text, home.as_deref()) {
                Some(paths) => {
                    let shrinks = self.shrinks();
                    let read = paths.iter().map(|path| message::read(path, shrinks));
                    self.attach(read.collect());
                }
                // Cmd+V on an image alone: the terminal pastes the text it found, none.
                None if text.is_empty() => self.clip(None),
                None if message::named(text) => self.clip(Some(text.to_string())),
                None => self.desk.paste(text),
            }
        }
    }

    /// The session on the screen, until the user leaves.
    pub(super) fn play(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        comes: &Receiver<Came>,
    ) -> io::Result<()> {
        loop {
            self.tick();
            let now = self.now();
            self.desk.ui.wall = now;
            // One reading of the wall clock feeds both the clock's second and
            // the wait until it turns: two `now` calls per idle loop is one
            // syscall too many.
            let wall = SystemTime::now();
            let clock = (wall.duration_since(SystemTime::UNIX_EPOCH))
                .map_or(0, |since| since.as_secs().cast_signed());
            // A second that turned since the last draw is the only thing
            // that can change the screen while nothing is lively.
            let turned = self.drawn_clock != Some(clock);
            self.drawn_clock = Some(clock);
            self.desk.ui.clock = clock;
            // The saved conversations are being read: their screen says so, turning.
            let reading = self.desk.ui.history.is_some() && self.chat.history.is_none();
            // A command left running breathes on the panel, and so does an
            // active goal: both keep moving with no agent working, but a slow
            // breath needs only the old idle pace, not a full frame rate.
            let breathing = (self.chat.kernel.commands.iter())
                .any(|command| command.phase == Phase::Running)
                || self.chat.goal.as_ref().is_some_and(Goal::going);
            // The screen can differ only when something arrived, when the
            // clock's second turned, or while something is still on its way: a
            // fold or the panel moving, a message fading in, a command or a
            // goal breathing, a spinner turning, or a turn at work (its
            // "Working" line breathes and shines even between frames).
            let animated = self.desk.moving()
                || breathing
                || reading
                || self.chat.busy()
                || self.chat.providers.signing_in()
                || now - self.stirred < SETTLE;
            // No rebuild when nothing moved: the diff in `draw` already kept
            // unchanged frames off the terminal, now it also keeps the whole
            // screen from being laid out four times for one visible change.
            if self.fresh || turned || animated {
                self.desk.draw(terminal, &self.chat, now)?;
            }
            // The frame a key or a paste asked for is drawn; only what
            // changes the screen keeps the pace after it.
            self.fresh = false;
            let drawn = Instant::now();
            let wait = if breathing {
                Duration::from_millis(IDLE)
            } else if animated {
                Duration::from_millis(FRAME)
            } else {
                Self::next_tick(wall)
            };
            match comes.recv_timeout(wait) {
                Ok(came) => {
                    if !self.take(came) {
                        return Ok(());
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            // Everything that waits is taken before the next frame, and
            // what comes in the moment after the last one: a pointer on its
            // way sends many moves, a streaming answer many frames.
            // The deadline is fixed once: a non-blocking take needs no clock,
            // and the budget is read only when the queue runs dry, so a flood
            // drains without a syscall per frame.
            let deadline = drawn + Duration::from_millis(FRAME_LEAST);
            for _ in 0..BATCH {
                let came = match comes.try_recv() {
                    Ok(came) => came,
                    Err(TryRecvError::Empty) => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        match comes.recv_timeout(left) {
                            Ok(came) => came,
                            Err(_) => break,
                        }
                    }
                    Err(TryRecvError::Disconnected) => break,
                };
                if !self.take(came) {
                    return Ok(());
                }
            }
        }
    }
}
