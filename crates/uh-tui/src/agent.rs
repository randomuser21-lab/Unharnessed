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
    /// The input is known closed: its closing is told once.
    dead: AtomicBool,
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
        let told = Arc::clone(&tell);
        std::thread::spawn(move || {
            for line in written {
                if input
                    .write_all(line.as_bytes())
                    .and_then(|()| input.flush())
                    .is_err()
                {
                    // The agent is gone from its input's side: say so,
                    // rather than let every later frame vanish into a
                    // queue nobody reads.
                    told(Told::Said(
                        "The agent's input closed: what was sent to it could not be written."
                            .to_string(),
                    ));
                    told(Told::Closed);
                    break;
                }
            }
        });
        let said = Arc::clone(&tell);
        std::thread::spawn(move || {
            // A line that is not UTF-8 is read lossily, not the end of the
            // output, and a long one is cut: the pipe is always drained.
            drain_lines(BufReader::new(errors), SAID_MOST, |line| {
                said(Told::Said(line));
            });
        });
        let stdout_tell = Arc::clone(&tell);
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().filter_map(|line| match line {
                Ok(line) => Some(line),
                Err(error) => {
                    tracing::error!(event = "tui_error", error = %error, "the agent's output is not UTF-8");
                    None
                }
            }) {
                // What is not a frame is not for the conversation.
                if let Ok(frame) = serde_json::from_str::<Value>(&line) {
                    stdout_tell(Told::Frame(frame));
                }
            }
            stdout_tell(Told::Closed);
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
            dead: AtomicBool::new(false),
        })
    }

    /// A frame for the agent, if it is still there to take it: refused,
    /// with a word said where the agent's own are shown, when the queue to
    /// it is full (an agent that stopped reading) or its writer is gone.
    pub fn send(&self, frame: &Value) {
        if self.dead.load(Ordering::Relaxed) {
            return;
        }
        let Some(lines) = &self.lines else {
            return;
        };
        let mut line = frame.to_string();
        line.push('\n');
        match lines.try_send(line) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                tracing::error!(event = "tui_error", "the agent's input queue is full");
                (self.tell)(Told::Said(
                    "The agent is not reading: a frame for it was not sent.".to_string(),
                ));
            }
            Err(TrySendError::Disconnected(_)) => {
                if !self.dead.swap(true, Ordering::Relaxed) {
                    (self.tell)(Told::Closed);
                }
            }
        }
    }

    /// Closes the agent's input: it stops its turn, saves its kernel and
    /// exits. Waits for that up to `patience`, then kills it. Answers how
    /// it ended, when it did by itself.
    #[must_use]
    pub fn stop(mut self, patience: Duration) -> Option<ExitStatus> {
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
        let _ = Command::new("kill")
            .args(["-s", signal, &group])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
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

    use super::{drain_lines, Agent, Launch, Told, QUEUE_MOST};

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
                assert!(refused, "a refused frame is said: {:?}", said.lock().unwrap());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = agent.stop(std::time::Duration::ZERO);
    }

    // How stopping the agent can leave its own behind: a shell it started
    // (and that shell's sleep) in the agent's process group, orphaned to
    // the session's files when only the leader is killed.
    #[test]
    fn stopping_the_agent_signals_its_whole_group() {
        let pid_file = std::env::temp_dir().join(format!("uh-tui-agent-child-{}", std::process::id()));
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
