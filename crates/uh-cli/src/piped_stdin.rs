//! Piped-stdin read for the initial prompt: read a piped (non-terminal)
//! stdin without ever hanging a non-interactive boot.
//!
//! Daemon workers, agent harnesses, and CI runners spawn this CLI with a
//! stdin pipe they never write to and never close; an unbounded read would
//! hang boot forever, so the read gives up after an idle window. A live
//! producer resets the window on every chunk; a producer that already
//! wrote delivers its buffered bytes the moment the listener attaches.

use std::io::IsTerminal as _;
use std::io::Read as _;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::time::Duration;

/// Env override for the no-input window of a non-interactive stdin read,
/// in milliseconds. `0` skips the read entirely; values above the cap are
/// clamped (TS `UNHARNESSED_STDIN_TIMEOUT_MS`).
pub const STDIN_IDLE_TIMEOUT_MS_ENV: &str = "UNHARNESSED_STDIN_TIMEOUT_MS";

const DEFAULT_STDIN_IDLE_TIMEOUT_MS: u64 = 250;
const MAX_STDIN_IDLE_TIMEOUT_MS: u64 = 30_000;

/// Hard cap on how many piped bytes a single initial read keeps. A
/// chatty producer that never closes (`yes |`) would otherwise grow the
/// queue without bound; past this many bytes the read stops.
const MAX_STDIN_BYTES: usize = 1 << 20; // 1 MiB
/// Slots in the bounded reader->collector channel. Bounding it applies
/// backpressure to the reader thread so a fast producer cannot outrun the
/// collector and pile up memory.
const STDIN_QUEUE_CAPACITY: usize = 8;

/// TS `resolveStdinIdleTimeoutMs`: absent, empty, or non-numeric/negative
/// values fall back to the default; `0` opts out; the cap clamps.
pub fn resolve_stdin_idle_timeout_ms(raw: Option<&str>) -> u64 {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return DEFAULT_STDIN_IDLE_TIMEOUT_MS;
    };
    match raw.parse::<u64>() {
        Ok(0) => 0,
        Ok(value) => value.min(MAX_STDIN_IDLE_TIMEOUT_MS),
        Err(_) => DEFAULT_STDIN_IDLE_TIMEOUT_MS,
    }
}

/// A piped-stdin read started in the background: the reader thread starts
/// now, the idle window runs while the caller does other startup work, and
/// [`StdinRead::finish`] collects the result (TS `readPipedStdin` split so
/// the wait overlaps the engine build instead of blocking first output).
///
/// The reader thread holds the stdin lock for as long as it lives; the
/// stream parks it after the idle window lapses, and [`StdinRead::finish`]
/// abandons it there (nothing else reads stdin in the modes that reach here).
#[derive(Debug)]
pub struct StdinRead {
    receiver: Receiver<Vec<u8>>,
    join_handle: std::thread::JoinHandle<()>,
    idle_timeout_ms: u64,
}

/// Start reading a piped stdin in the background without ever hanging the
/// boot. A TTY stdin or `idle_timeout_ms == 0` reads nothing and yields
/// `None`; otherwise the reader thread starts immediately and the idle
/// window is awaited by [`StdinRead::finish`]. Only one reader is ever
/// spawned per process; a second call returns `None`.
#[must_use]
pub fn spawn_piped_stdin(idle_timeout_ms: u64) -> Option<StdinRead> {
    // Guard against an already-live reader (process-lifetime singleton).
    static SPAWNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if idle_timeout_ms == 0 || std::io::stdin().is_terminal() {
        tracing::debug!(
            target: "harness.cli",
            event = "cli_stdin",
            read = false,
            reason = if idle_timeout_ms == 0 { "disabled" } else { "tty" },
        );
        return None;
    }
    if SPAWNED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return None;
    }
    let (sender, receiver) = sync_channel::<Vec<u8>>(STDIN_QUEUE_CAPACITY);
    let join_handle = std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0u8; 8192];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if sender.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Some(StdinRead {
        receiver,
        join_handle,
        idle_timeout_ms,
    })
}

impl StdinRead {
    /// Collect the piped content, giving up with the TS stderr notice when
    /// a non-TTY stdin stays silent past the idle window (an empty read is
    /// `None`). Node decodes the stream as UTF-8 while reading (lossy on
    /// invalid sequences) and returns `data.trim() || undefined`.
    ///
    /// The launch finishes its read exactly once, so this consumes the read.
    ///
    /// A reader that reached EOF has ended, and joining it is instant. One
    /// still parked in `read()` (the idle window lapsed, or the byte cap
    /// stopped the collector) is ABANDONED, never joined: joining it would
    /// wait for an EOF that may never come - `model list < <(sleep 30)` hung
    /// the whole CLI for the producer's lifetime - which is exactly the boot
    /// hang this module exists to prevent. The abandoned thread keeps only
    /// its own buffer and the stdin lock, which nothing reads after this
    /// point.
    #[must_use]
    pub fn finish(self) -> Option<String> {
        let Self {
            receiver,
            join_handle,
            idle_timeout_ms,
        } = self;
        let (data, end) = collect_from(&receiver, idle_timeout_ms);
        if end == ReadEnd::Eof {
            let _ = join_handle.join();
        }
        if end == ReadEnd::Idle {
            crate::stderr_line(&format!(
                "stdin did not close within {idle_timeout_ms}ms; continuing without waiting for more piped input"
            ));
        }
        let data = String::from_utf8_lossy(&data);
        let trimmed = data.trim();
        tracing::debug!(
            target: "harness.cli",
            event = "cli_stdin",
            read = true,
            len = trimmed.len(),
            idle_expired = end == ReadEnd::Idle,
        );
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

/// How the collector stopped reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadEnd {
    /// The producer closed the pipe: the reader thread has finished.
    Eof,
    /// The idle window lapsed with the pipe still open: the reader thread is
    /// still blocked in its read.
    Idle,
    /// The byte cap was reached with the pipe still open: the reader thread is
    /// blocked in its next read (or in a send nobody drains).
    Capped,
}

/// Drain chunks until EOF, the idle window lapses, or the byte cap is
/// reached: the collected bytes and how the read ended. A live producer
/// resets the window on every chunk (TS `scheduleIdleTimeout` re-arms on each
/// `data` event); only silence expires it. The cap bounds memory for a
/// producer that never closes.
fn collect_from(receiver: &Receiver<Vec<u8>>, idle_timeout_ms: u64) -> (Vec<u8>, ReadEnd) {
    // Absolute bound on top of the idle window: a producer trickling
    // 1 byte per window would otherwise reset the idle timer forever
    // (toward the 1MiB cap over days). Total = 40 idle windows, clamped
    // to [idle, 30s].
    let idle_window = Duration::from_millis(idle_timeout_ms);
    let total = idle_window
        .saturating_mul(40)
        .min(Duration::from_secs(30))
        .max(idle_window);
    collect_from_with_deadline(receiver, idle_timeout_ms, total)
}

fn collect_from_with_deadline(
    receiver: &Receiver<Vec<u8>>,
    idle_timeout_ms: u64,
    total: Duration,
) -> (Vec<u8>, ReadEnd) {
    let idle_window = Duration::from_millis(idle_timeout_ms);
    let deadline = std::time::Instant::now() + total;
    let mut data = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return (data, ReadEnd::Idle);
        }
        match receiver.recv_timeout(idle_window.min(remaining)) {
            Ok(chunk) => {
                let room = MAX_STDIN_BYTES.saturating_sub(data.len());
                if room == 0 {
                    // Cap reached: stop reading a producer that never ends.
                    return (data, ReadEnd::Capped);
                }
                let take = room.min(chunk.len());
                data.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    // The chunk straddles the cap; keep the prefix and stop.
                    return (data, ReadEnd::Capped);
                }
            }
            Err(RecvTimeoutError::Timeout) => return (data, ReadEnd::Idle),
            Err(RecvTimeoutError::Disconnected) => return (data, ReadEnd::Eof),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_resolves_from_the_env_like_ts() {
        assert_eq!(resolve_stdin_idle_timeout_ms(None), 250);
        assert_eq!(resolve_stdin_idle_timeout_ms(Some("")), 250);
        assert_eq!(resolve_stdin_idle_timeout_ms(Some("junk")), 250);
        assert_eq!(resolve_stdin_idle_timeout_ms(Some("-5")), 250);
        assert_eq!(resolve_stdin_idle_timeout_ms(Some("0")), 0);
        assert_eq!(resolve_stdin_idle_timeout_ms(Some("1200")), 1200);
        assert_eq!(resolve_stdin_idle_timeout_ms(Some("999999")), 30_000);
    }

    #[test]
    fn collect_drains_until_eof() {
        let (sender, receiver) = std::sync::mpsc::channel();
        for chunk in [b"one ".to_vec(), b"two".to_vec()] {
            sender.send(chunk).expect("send");
        }
        drop(sender);
        let (data, end) = collect_from(&receiver, 5000);
        assert_eq!(data, b"one two");
        assert_eq!(end, ReadEnd::Eof);
    }

    #[test]
    fn collect_gives_up_after_the_idle_window() {
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(b"first".to_vec()).expect("send");
        // The producer stays open but silent: the window expires.
        let (data, end) = collect_from(&receiver, 30);
        assert_eq!(data, b"first");
        assert_eq!(end, ReadEnd::Idle);
    }

    #[test]
    fn an_empty_pipe_reads_nothing() {
        // A zero idle window reads nothing at all (no thread is spawned).
        assert!(spawn_piped_stdin(0).is_none());
        // A closed, empty channel surfaces as `None`, exactly as an empty
        // pipe does.
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(sender);
        let read = StdinRead {
            receiver,
            join_handle: std::thread::spawn(|| {}),
            idle_timeout_ms: 5000,
        };
        assert_eq!(read.finish(), None);
    }

    #[test]
    fn a_live_producer_resets_the_window() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            for tick in 0..4 {
                std::thread::sleep(Duration::from_millis(20));
                if sender.send(vec![b'0' + tick as u8]).is_err() {
                    return;
                }
            }
        });
        // Chunks every 20ms keep the 60ms window alive across the run.
        let (data, end) = collect_from(&receiver, 60);
        assert_eq!(end, ReadEnd::Eof);
        assert_eq!(data, b"0123");
        producer.join().expect("producer finished");
    }

    #[test]
    fn slow_drip_hits_the_absolute_deadline_not_forever() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            for _ in 0..50 {
                std::thread::sleep(Duration::from_millis(20));
                if sender.send(b"x".to_vec()).is_err() {
                    return;
                }
            }
        });
        // Idle window 60ms would never lapse on a 20ms drip; the 120ms
        // absolute deadline must stop the collect well before the drip ends.
        let started = std::time::Instant::now();
        let (data, end) = collect_from_with_deadline(&receiver, 60, Duration::from_millis(120));
        assert!(started.elapsed() < Duration::from_millis(600), "deadline must bound the drip");
        assert_eq!(end, ReadEnd::Idle);
        assert!(!data.is_empty() && data.len() < 50);
        drop(receiver);
        let _ = producer.join();
    }

}
