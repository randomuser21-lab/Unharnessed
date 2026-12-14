use super::{
    io, message, Came, Click, Cow, Duration, Event, Instant, Job, KeyEventKind, MouseEvent,
    MouseEventKind, PathBuf, Phase, Pick, RecvTimeoutError, Session, SystemTime, Told,
    TryRecvError, BATCH, FRAME, FRAME_LEAST, IDLE, SAID, SETTLE,
};

impl Session {
    /// Something came; answers whether the session goes on.
    pub(super) fn take(&mut self, came: Came) -> bool {
        // What the user did is drawn at once: a key must show as it is typed.
        // A frame of an agent's answer is not: it changes what is on the
        // screen, but the pace (`FRAME`) is what decides when that is laid
        // out, so an answer arriving sixty chunks a second cannot make the
        // loop draw sixty times a second. `stirred` below keeps the pace on it.
        if !matches!(came, Came::Agent(_, Told::Frame(_))) {
            self.fresh = true;
        }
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
            // The same run, let go of or ended: while its conversation
            // waits for the next agent (or there is none), its late
            // frames and words are not the new chat's.
            Came::Agent(_, _) if self.agent.is_none() => {}
            Came::Agent(_, Told::Frame(frame)) => self.frame(&frame),
            Came::Agent(_, Told::Said(line)) => {
                self.said.push(line);
                let extra = self.said.len().saturating_sub(SAID);
                self.said.drain(..extra);
            }
            Came::Agent(_, Told::Closed) => {
                // No menu outlives the agent it acts on.
                (self.desk.ui.pick, self.effort_at) = (None, None);
                return self.closed();
            }
            Came::Left(run) => self.left(run),
            Came::Files(files) => self.listed(files),
            Came::Clip(read, asked, at, gen) => self.clipped(read, asked, at, gen),
            Came::Images(read, gen) => self.attach(read, gen),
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
        let models = match &mut self.desk.ui.pick {
            Some(Pick::Models(models)) => Some(models),
            _ => None,
        };
        if let Some(models) = models {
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
            Some(Click::Fold(_)) | None => {}
        }
        true
    }

    /// What was pasted goes where what is typed does. A field is one
    /// line: what is copied with its line's end comes without it.
    pub(super) fn paste(&mut self, text: &str) {
        let line = Cow::from(text);
        let line = if line.contains(['\r', '\n']) {
            Cow::Owned(line.replace(['\r', '\n'], ""))
        } else {
            line
        };
        let ui = &mut self.desk.ui;
        if let Some(history) = &mut ui.history {
            history.query.insert(&line);
            history.searched();
        } else if let Some(Pick::Models(models)) = &mut ui.pick {
            models.query.insert(&line);
            models.searched();
        } else {
            ui.pick = None;
            // Files dropped on the terminal come as their paths: the images
            // among them join the message, read off the loop.
            let home = std::env::var_os("HOME").map(PathBuf::from);
            match message::images(text, home.as_deref()) {
                Some(paths) => {
                    let shrinks = self.shrinks();
                    if !self.read_images(Job::Paths(paths, shrinks, self.attach_gen)) {
                        let now = self.now();
                        self.chat.told(
                            now,
                            "Too many images are waiting to be read: this one was not attached.",
                        );
                    }
                }
                // Cmd+V on an image alone: the terminal pastes the text it found, none.
                None if text.is_empty() => self.clip(None),
                None if message::named(text) => self.clip(Some(text.to_string())),
                None => self.desk.paste(text),
            }
        }
    }

    /// The session on the screen, until the user leaves.
    pub(super) fn play(&mut self, terminal: &mut ratatui::DefaultTerminal) -> io::Result<()> {
        // When the last frame was drawn, in `now`'s seconds: negative until one
        // is, so that the first frame of the session is drawn at once.
        let mut drawn_at = -1.0;
        loop {
            // Ended from outside (SIGTERM, a hangup): leave by the
            // ordinary way out, in `run`, rather than dying on the spot
            // with the terminal taken.
            if crate::desk::signalled() != 0 {
                return Ok(());
            }
            // What an agent that stopped reading held back goes as
            // soon as it takes frames again.
            self.flush_out();
            self.tick();
            let now = self.now();
            self.desk.ui.wall = now;
            // One reading of the wall clock feeds both the clock's second and
            // the wait until it turns: two `now` calls per idle loop is one
            // syscall too many.
            let wall = SystemTime::now();
            // The clock is drawn on the saved conversations screen alone
            // (`history.rs` dates its rows with it): while it is closed, a
            // second that turned changes nothing on the screen, so the loop
            // neither reads it nor lays a frame out for it.
            let clock = self.desk.ui.history.is_some().then(|| {
                (wall.duration_since(SystemTime::UNIX_EPOCH))
                    .map_or(0, |since| since.as_secs().cast_signed())
            });
            // A second that turned since the last draw is the only thing
            // that can change the screen while nothing is lively.
            let turned = clock.is_some_and(|clock| self.drawn_clock != Some(clock));
            self.drawn_clock = clock;
            if let Some(clock) = clock {
                self.desk.ui.clock = clock;
            }
            // The saved conversations are being read: their screen says so,
            // turning. Only until the agent answered: a read that failed is
            // over too, and the screen says why it did.
            let reading = self.desk.ui.history.is_some()
                && self.chat.history.is_none()
                && self.chat.history_error.is_none();
            // A command left running breathes on the panel, and so does an
            // keep moving with no agent working, but a slow
            // breath needs only the old idle pace, not a full frame rate.
            let breathing =
                (self.chat.kernel.commands.iter()).any(|command| command.phase == Phase::Running);
            // The screen can differ only when something arrived, when the
            // clock's second turned, or while something is still on its way: a
            // fold or the panel moving, a message fading in, a command or a
            // a spinner turning, or a turn at work (its
            // "Working" line breathes and shines even between frames).
            let animated = self.desk.moving()
                || breathing
                || reading
                || self.chat.busy()
                || now - self.stirred < SETTLE;
            // What is moving is drawn at its pace and no oftener: an arrival
            // that only adds text to an answer must not pull the next frame
            // forward, or the loop draws at the agent's event rate instead of
            // the pace it names. What the user did is drawn at once either way.
            let pace = if breathing {
                Duration::from_millis(IDLE)
            } else if animated {
                Duration::from_millis(FRAME)
            } else {
                Duration::ZERO
            };
            let due = !pace.is_zero() && now - drawn_at >= pace.as_secs_f64();
            // No rebuild when nothing moved: the diff in `draw` already kept
            // unchanged frames off the terminal, now it also keeps the whole
            // screen from being laid out four times for one visible change.
            if self.fresh || turned || due {
                // From when this frame *began*: a frame that costs 40 ms must
                // not put the next one 140 ms after it. What a frame costs is
                // the pace's business only when it costs more than the pace.
                drawn_at = now;
                self.desk.draw(terminal, &mut self.chat, now)?;
            }
            // The frame a key or a paste asked for is drawn; only what
            // changes the screen keeps the pace after it.
            self.fresh = false;
            let drawn = Instant::now();
            let wait = if pace.is_zero() {
                // Nothing is moving: only a second can change the screen, and
                // only the saved conversations screen draws one. Else the next
                // thing that changes it is an event, so the loop waits long.
                if self.desk.ui.history.is_some() {
                    Self::next_tick(wall)
                } else {
                    // A second at a time: long enough to cost nothing
                    // idle, short enough that a signal ending the
                    // session is seen promptly (it sets a flag only).
                    Duration::from_secs(1)
                }
            } else if due {
                // The frame was drawn just now; the next is a pace away.
                pace
            } else {
                // Not due yet: wake when it is, or sooner if something comes.
                // Waiting the whole pace here would put the next frame a whole
                // pace past the deadline it already missed.
                let left = pace.as_secs_f64() - (now - drawn_at);
                Duration::from_secs_f64(left.max(0.001))
            };
            match self.comes.recv_timeout(wait) {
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
                let came = match self.comes.try_recv() {
                    Ok(came) => came,
                    Err(TryRecvError::Empty) => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        match self.comes.recv_timeout(left) {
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
