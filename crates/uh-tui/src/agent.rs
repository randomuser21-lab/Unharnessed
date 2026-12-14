//! The agent: one `unharnessed --mode acp` process, and the JSON-RPC lines
//! exchanged with it over its input and output. It runs in a process group
//! of its own, so
//! what the terminal sends its foreground programs (an interrupt, a hangup
//! when the window closes) does not reach it: it ends when its input
//! closes, its kernel saved.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

/// How to start the agent.
#[derive(Clone, Debug)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The folder it starts in.
    pub dir: PathBuf,
}

/// What comes from the agent.
#[derive(Debug)]
pub enum Told {
    /// A JSON-RPC frame: an answer, or a notification.
    Frame(Value),
    /// A line it wrote for whoever reads its errors.
    Said(String),
    /// Its output closed: it ended, or is about to.
    Closed,
}

/// The most frames waiting to be written to the agent: past it, a frame
/// is refused (and said) rather than queued without bound behind an
/// agent that stopped reading.
const QUEUE_MOST: usize = 64;
/// The most bytes of one line of the agent's output held: a line past it
/// is let go whole rather than held without bound behind an agent that
/// writes without a line end.
const OUT_MOST: usize = 16 * 1024 * 1024;

/// What became of a frame handed to [`Agent::send`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The agent's writer took it.
    Sent,
    /// Its queue is full: the agent stopped reading. The frame was not
    /// taken; the caller decides what becomes of it, on its own thread,
    /// rather than this one saying so by a send that can wait for room
    /// the caller itself must make (the screen's own loop is the only
    /// reader of the queue a `tell` writes to).
    Full,
    /// The agent is gone: its writer is, or its output closed. The
    /// frame was not taken.
    Gone,
}

/// Says the agent ended, once, whichever of its threads noticed first.
fn tell_closed(tell: &Arc<dyn Fn(Told) + Send + Sync>, claimed: &AtomicBool) {
    if !claimed.swap(true, Ordering::AcqRel) {
        tell(Told::Closed);
    }
}

/// Waits until both flags say their threads are done, up to `patience`:
/// the output's last frames and the errors' last lines are told before
/// the ending they belong to, unless a thread is wedged past the wait.
fn wait_both(first: &AtomicBool, second: &AtomicBool, patience: Duration) {
    let began = Instant::now();
    while !(first.load(Ordering::Acquire) && second.load(Ordering::Acquire)) {
        if began.elapsed() >= patience {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
/// The most bytes of one line of the agent's errors kept: a line past it
/// is cut there, and the rest of it is read and let go.
const SAID_MOST: usize = 8192;

pub struct Agent {
    child: Child,
    /// The lines to write to its input; let go of, the input closes.
    lines: Option<SyncSender<String>>,
    /// What comes from the agent, kept so a frame that cannot be sent says
    /// so where the agent's own words are shown.
    tell: Arc<dyn Fn(Told) + Send + Sync>,
    /// The input is known closed: no frame is offered to it again.
    dead: Arc<AtomicBool>,
    /// The agent's ending was told once, whichever thread noticed.
    closed_told: Arc<AtomicBool>,
    /// A refusal for a full queue was said for this episode of it.
    full_told: Arc<AtomicBool>,
    /// The output and the errors are drained: what they still hold is
    /// told before the ending it belongs to.
    stdout_done: Arc<AtomicBool>,
    stderr_done: Arc<AtomicBool>,
}

impl Drop for Agent {
    /// Let go of without a stop: the input closes, which is the agent's
    /// own way out (it saves and exits on that), and what is still
    /// running is put down with it rather than left to the parent's
    /// exit — a caller that goes on in this process would otherwise
    /// keep a live agent it no longer owns. An agent already reaped
    /// (by `stop`) is left alone: its pid may be another's by now.
    fn drop(&mut self) {
        self.lines = None;
        if matches!(self.child.try_wait(), Ok(None)) {
            kill_group(&self.child, "TERM");
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The lines of a reader made text lossily, one [`Told::Said`] each: a line
/// that is not UTF-8 costs its bad bytes a replacement character, not the
/// rest of the output (whose pipe would then fill and block the agent),
/// and a line longer than `most` bytes is cut there.
fn drain_lines<R: BufRead>(mut reader: R, most: usize, mut say: impl FnMut(String)) {
    let mut line: Vec<u8> = Vec::new();
    let mut over = false;
    let mut emit = |line: &mut Vec<u8>| {
        let text = String::from_utf8_lossy(line).into_owned();
        let text = match text.strip_suffix('\r') {
            Some(stripped) => stripped.to_string(),
            None => text,
        };
        say(text);
        line.clear();
    };
    let mut chunk = [0_u8; 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(got) => {
                for &byte in &chunk[..got] {
                    if byte == b'\n' {
                        emit(&mut line);
                        over = false;
                    } else if !over {
                        if line.len() < most {
                            line.push(byte);
                        } else {
                            over = true;
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if !line.is_empty() || over {
        emit(&mut line);
    }
}

/// The lines of the agent's output, one frame each: what is a JSON
/// object is a frame. What is true of the errors is truer here — a line
/// that is not UTF-8 is read lossily, one past `most` bytes is let go
/// whole (said once, not held), and a line that is no frame is said,
/// cut to what an error line keeps, rather than dropped: a fatal
/// sentence in plain text on the output is the only saying of why it
/// ended there is.
fn drain_frames<R: BufRead>(
    mut reader: R,
    most: usize,
    mut frame: impl FnMut(Value),
    mut other: impl FnMut(String),
) {
    let mut line: Vec<u8> = Vec::new();
    let mut over = false;
    let mut emit = |line: &mut Vec<u8>, over: bool| {
        if over {
            other("The agent wrote a line too large to show, and it was let go.".to_string());
            line.clear();
            return;
        }
        if line.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(line).into_owned();
        line.clear();
        let text = match text.strip_suffix('\r') {
            Some(stripped) => stripped.to_string(),
            None => text,
        };
        if text.trim().is_empty() {
            return;
        }
        match serde_json::from_str::<Value>(&text) {
            Ok(value) if value.is_object() => frame(value),
            _ => {
                let mut shown = text;
                let mut cut = SAID_MOST.min(shown.len());
                while cut > 0 && !shown.is_char_boundary(cut) {
                    cut -= 1;
                }
                shown.truncate(cut);
                other(shown);
            }
        }
    };
    let mut chunk = [0_u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(got) => {
                for &byte in &chunk[..got] {
                    if byte == b'\n' {
                        emit(&mut line, over);
                        over = false;
                    } else if !over {
                        if line.len() < most {
                            line.push(byte);
                        } else {
                            over = true;
                            line.clear();
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if !line.is_empty() || over {
        emit(&mut line, over);
    }
}

impl Agent {
    /// Starts the agent; what comes from it goes to `tell`, from threads of
    /// their own.
    ///
    /// # Errors
    ///
    /// The program could not be started.
    pub fn start(
        launch: &Launch,
        tell: impl Fn(Told) + Send + Sync + Clone + 'static,
    ) -> std::io::Result<Agent> {
        let mut command = Command::new(&launch.program);
        command
            .args(&launch.args)
            .current_dir(&launch.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                tracing::error!(
                    event = "tui_error",
                    error = %error,
                    program = %launch.program.display()
                );
                return Err(error);
            }
        };
        let (Some(mut input), Some(output), Some(errors)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(std::io::Error::other("the agent's pipes are missing"));
        };
        // What comes from the agent, shared: the threads below say through
        // it, and so does a frame `send` could not send.
        let tell: Arc<dyn Fn(Told) + Send + Sync> = Arc::new(tell);
        // Written from a thread: an agent that stops reading holds that
        // thread, not the screen. The queue to it is bounded, so an agent
        // stopped for good cannot grow it without bound behind it.
        let (lines, written) = mpsc::sync_channel::<String>(QUEUE_MOST);
        let dead = Arc::new(AtomicBool::new(false));
        let closed_told = Arc::new(AtomicBool::new(false));
        let stdout_done = Arc::new(AtomicBool::new(false));
        let stderr_done = Arc::new(AtomicBool::new(false));
        let told = Arc::clone(&tell);
        let writer_dead = Arc::clone(&dead);
        let writer_closed = Arc::clone(&closed_told);
        let writer_stdout = Arc::clone(&stdout_done);
        let writer_stderr = Arc::clone(&stderr_done);
        std::thread::spawn(move || {
            for line in written {
                if input
                    .write_all(line.as_bytes())
                    .and_then(|()| input.flush())
                    .is_err()
                {
                    // The agent is gone from its input's side: say so,
                    // rather than let every later frame vanish into a
                    // queue nobody reads. Its ending is told by the
                    // thread that claimed it once the output and the
                    // errors are drained, not ahead of the frames and
                    // lines they still hold.
                    writer_dead.store(true, Ordering::Release);
                    told(Told::Said(
                        "The agent's input closed: what was sent to it could not be written."
                            .to_string(),
                    ));
                    wait_both(&writer_stdout, &writer_stderr, Duration::from_secs(2));
                    tell_closed(&told, &writer_closed);
                    break;
                }
            }
        });
        let said = Arc::clone(&tell);
        let stderr_done_thread = Arc::clone(&stderr_done);
        std::thread::spawn(move || {
            // A line that is not UTF-8 is read lossily, not the end of the
            // output, and a long one is cut: the pipe is always drained.
            drain_lines(BufReader::new(errors), SAID_MOST, |line| {
                said(Told::Said(line));
            });
            stderr_done_thread.store(true, Ordering::Release);
        });
        let stdout_tell = Arc::clone(&tell);
        let stdout_done_thread = Arc::clone(&stdout_done);
        let stdout_stderr = Arc::clone(&stderr_done);
        let stdout_closed = Arc::clone(&closed_told);
        let stdout_dead = Arc::clone(&dead);
        std::thread::spawn(move || {
            // Bounded, lossy, and said when it is no frame (see
            // `drain_frames`): the pipe is always drained.
            let framed = Arc::clone(&stdout_tell);
            let spoken = Arc::clone(&stdout_tell);
            drain_frames(
                BufReader::new(output),
                OUT_MOST,
                move |frame| framed(Told::Frame(frame)),
                move |line| spoken(Told::Said(line)),
            );
            stdout_done_thread.store(true, Ordering::Release);
            stdout_dead.store(true, Ordering::Release);
            // The errors drain with the output: give the last of them
            // their moment to be told before the ending, bounded so an
            // agent that closed its output and writes on cannot hold
            // its own ending hostage.
            wait_both(&stdout_done_thread, &stdout_stderr, Duration::from_secs(1));
            tell_closed(&stdout_tell, &stdout_closed);
        });
        tracing::info!(
            event = "tui_start",
            version = env!("CARGO_PKG_VERSION"),
            cwd = %launch.dir.display()
        );
        Ok(Agent {
            child,
            lines: Some(lines),
            tell,
            dead,
            closed_told,
            full_told: Arc::new(AtomicBool::new(false)),
            stdout_done,
            stderr_done,
        })
    }

    /// A frame for the agent, if it is still there to take it: answers
    /// what became of it, and says so in a thread of its own when the
    /// queue to it is full (an agent that stopped reading) — never on
    /// the caller's thread by a send that waits for the caller, who is
    /// in the live session the only reader of the queue a `tell` writes
    /// to: a full queue on both sides would park the screen on itself.
    /// The frame a full queue refused is the caller's to keep and send
    /// again; one whose writer is gone is gone with the agent.
    pub fn send(&self, frame: &Value) -> Outcome {
        if self.dead.load(Ordering::Relaxed) {
            return Outcome::Gone;
        }
        let Some(lines) = &self.lines else {
            return Outcome::Gone;
        };
        let mut line = frame.to_string();
        line.push('\n');
        match lines.try_send(line) {
            Ok(()) => {
                self.full_told.store(false, Ordering::Relaxed);
                Outcome::Sent
            }
            Err(TrySendError::Full(_)) => {
                tracing::error!(event = "tui_error", "the agent's input queue is full");
                if !self.full_told.swap(true, Ordering::Relaxed) {
                    let tell = Arc::clone(&self.tell);
                    std::thread::spawn(move || {
                        tell(Told::Said(
                            "The agent is not reading: a frame for it was not sent.".to_string(),
                        ));
                    });
                }
                Outcome::Full
            }
            Err(TrySendError::Disconnected(_)) => {
                if !self.dead.swap(true, Ordering::Relaxed) {
                    // The writer thread says its ending itself once the
                    // output is drained; this is only its backstop, for
                    // a writer that went away without saying it. Either
                    // way the ending is told once.
                    let tell = Arc::clone(&self.tell);
                    let claimed = Arc::clone(&self.closed_told);
                    let stdout_done = Arc::clone(&self.stdout_done);
                    let stderr_done = Arc::clone(&self.stderr_done);
                    std::thread::spawn(move || {
                        wait_both(&stdout_done, &stderr_done, Duration::from_secs(2));
                        tell_closed(&tell, &claimed);
                    });
                }
                Outcome::Gone
            }
        }
    }

    /// Closes the agent's input: it stops its turn, saves its kernel and
    /// exits. Waits for that up to `patience`, then kills it. Answers how
    /// it ended, when it did by itself.
    #[must_use]
    pub fn stop(mut self, patience: Duration) -> Option<ExitStatus> {
        self.dead.store(true, Ordering::Release);
        self.lines = None;
        let began = Instant::now();
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                // The agent ended of itself; what it started (a shell, a
                // Python job) is told to end with it, not orphaned.
                kill_group(&self.child, "TERM");
                return Some(status);
            }
            if began.elapsed() >= patience {
                // The group, not the leader alone: the agent's own
                // children would otherwise outlive it, holding its
                // session's files and ports.
                kill_group(&self.child, "TERM");
                let termed = Instant::now();
                loop {
                    if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                        break;
                    }
                    if termed.elapsed() >= Duration::from_millis(500) {
                        kill_group(&self.child, "KILL");
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

/// Signal the agent's whole process group (it leads its own, started
/// with `process_group(0)`): `-<pid>` names the group to `kill`. No
/// group, no `kill` program: nothing is signalled, and the caller still
/// kills the leader itself.
fn kill_group(child: &Child, signal: &str) {
    #[cfg(unix)]
    {
        let group = format!("-{}", child.id());
        // A `PATH` without `kill` must not cost the group its signal:
        // the usual places are tried in turn, and only a program that
        // could not be started at all falls through to the next.
        for program in ["kill", "/bin/kill", "/usr/bin/kill"] {
            let started = Command::new(program)
                .args(["-s", signal, &group])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if started.is_ok() {
                break;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (child, signal);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Mutex;

    use super::{drain_frames, drain_lines, Agent, Launch, Outcome, Told, QUEUE_MOST};

    fn drained(bytes: &[u8], most: usize) -> Vec<String> {
        let mut said = Vec::new();
        drain_lines(Cursor::new(bytes), most, |line| said.push(line));
        said
    }

    // How the agent's errors can fail to be read: a line that is not UTF-8
    // ending the drain (the pipe then fills and blocks the agent), a long
    // line held whole, a last line with no newline lost, an empty line
    // skipped, a carriage return kept at a line's end.
    #[test]
    fn errors_are_drained_lossily_and_cut() {
        assert_eq!(
            drained(b"ok\n\xff\xfe bad\nafter\n", 8192),
            ["ok", "\u{fffd}\u{fffd} bad", "after"]
        );
        assert_eq!(drained(b"abcdefghij\nnext", 4), ["abcd", "next"]);
        assert_eq!(drained(b"a\r\n\nb\n", 8192), ["a", "", "b"]);
        assert_eq!(drained(b"", 8192), Vec::<String>::new());
        assert_eq!(drained(b"no newline", 8192), ["no newline"]);
    }

    fn drained_frames(bytes: &[u8], most: usize) -> (Vec<serde_json::Value>, Vec<String>) {
        let mut frames = Vec::new();
        let mut said = Vec::new();
        drain_frames(
            Cursor::new(bytes),
            most,
            |frame| frames.push(frame),
            |line| said.push(line),
        );
        (frames, said)
    }

    // How the agent's output can fail to be read as frames: a line past
    // the bound held without end (a writer with no line end), a fatal
    // sentence in plain text on the output dropped with the garbage
    // around it, bytes that are not UTF-8 ending the output, a last
    // frame with no line end lost.
    #[test]
    fn output_is_bounded_and_plain_words_are_said() {
        let (frames, said) = drained_frames(b"{\"id\":1}\nnot json\n\xffbad\n\n{\"id\":2}", 8192);
        assert_eq!(
            frames,
            [serde_json::json!({"id": 1}), serde_json::json!({"id": 2})]
        );
        assert_eq!(said, ["not json", "\u{fffd}bad"]);
        let (frames, said) = drained_frames(b"123456789\n{\"id\":3}\n", 8);
        assert_eq!(frames, [serde_json::json!({"id": 3})]);
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("too large"), "said: {said:?}");
    }

    // How a frame for the agent can fail to be sent: a queue without bound
    // behind an agent that stopped reading, a writer gone unreported.
    // A `sleep` stands in for the agent: it holds its input and reads
    // nothing, so the queue fills and a frame is refused and said.
    #[test]
    fn a_frame_for_an_agent_that_stopped_reading_is_refused_and_said() {
        let said = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = std::sync::Arc::clone(&said);
        let agent = Agent::start(
            &Launch {
                program: "sleep".into(),
                args: vec!["30".to_string()],
                dir: std::env::temp_dir(),
            },
            move |told| {
                if let Told::Said(line) = told {
                    recorded.lock().unwrap().push(line);
                }
            },
        )
        .expect("sleep starts");
        let big = serde_json::json!({ "data": "x".repeat(64 * 1024) });
        for _ in 0..(QUEUE_MOST * 4) {
            agent.send(&big);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let refused = said
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("not reading"));
            if refused || std::time::Instant::now() >= deadline {
                assert!(
                    refused,
                    "a refused frame is said: {:?}",
                    said.lock().unwrap()
                );
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = agent.stop(std::time::Duration::ZERO);
    }

    // How a refused frame can be lost by its caller: the refusal was
    // only said into a buffer, and the frame was recorded as sent
    // before it. The send answers, so the caller can hold the frame
    // and send it again once the agent reads.
    #[test]
    fn a_refused_frame_is_answered_as_refused() {
        let agent = Agent::start(
            &Launch {
                program: "sleep".into(),
                args: vec!["30".to_string()],
                dir: std::env::temp_dir(),
            },
            |_| {},
        )
        .expect("sleep starts");
        let big = serde_json::json!({ "data": "x".repeat(64 * 1024) });
        let mut refused = false;
        for _ in 0..(QUEUE_MOST * 4) {
            refused |= agent.send(&big) == Outcome::Full;
        }
        assert!(refused, "a full queue refuses and answers so");
        let _ = agent.stop(std::time::Duration::ZERO);
    }

    // How stopping the agent can leave its own behind: a shell it started
    // (and that shell's sleep) in the agent's process group, orphaned to
    // the session's files when only the leader is killed.
    #[test]
    fn stopping_the_agent_signals_its_whole_group() {
        let pid_file =
            std::env::temp_dir().join(format!("uh-tui-agent-child-{}", std::process::id()));
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let agent = Agent::start(
            &Launch {
                program: "sh".into(),
                args: vec!["-c".to_string(), script],
                dir: std::env::temp_dir(),
            },
            |_| {},
        )
        .expect("sh starts");
        let alive = |pid: u32| {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let child_pid = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    if alive(pid) {
                        break pid;
                    }
                }
            }
            assert!(std::time::Instant::now() < deadline, "the child started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let _ = agent.stop(std::time::Duration::ZERO);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while alive(child_pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = std::fs::remove_file(&pid_file);
        assert!(!alive(child_pid), "the agent's child ended with it");
    }
}
