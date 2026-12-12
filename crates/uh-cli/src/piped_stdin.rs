//! Piped-stdin read for the initial prompt, ported from
//! `utils/piped-stdin.ts`: read a piped (non-terminal) stdin without ever
//! hanging a non-interactive boot.
//!
//! Daemon workers, agent harnesses, and CI runners spawn this CLI with a
//! stdin pipe they never write to and never close; an unbounded read would
//! hang boot forever, so the read gives up after an idle window. A live
//! producer resets the window on every chunk; a producer that already
//! wrote delivers its buffered bytes the moment the listener attaches.

use std::io::IsTerminal as _;
use std::io::Read as _;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::Mutex;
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

/// A deferred read of piped stdin: the background reader starts now, the
/// idle window runs while the caller does other startup work, and
/// [`DeferredStdinRead::finish`] collects the result (TS `readPipedStdin`
/// split so the wait overlaps the engine build instead of blocking first
/// output).
///
/// The reader thread holds the stdin lock for the process lifetime unless
/// [`DeferredStdinRead::finish`] is called, which joins the thread and
/// releases the lock. The thread parks on the stream after the idle window
/// lapses; nothing else reads stdin in the modes that reach here.
#[derive(Debug)]
pub struct DeferredStdinRead {
    receiver: Mutex<Option<Receiver<Vec<u8>>>>,
    join_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    idle_timeout_ms: u64,
    /// Cached result of the first `finish()` call, for idempotency: the outer
    /// `None` means "not computed yet", the inner `None` is the "no stdin
    /// payload" answer a later call must replay. Both states are load-bearing,
    /// so the nested `Option` is the model, not an accident.
    #[allow(clippy::option_option)]
    cached_result: Mutex<Option<Option<String>>>,
}

/// Start reading a piped stdin in the background without ever hanging the
/// boot. A TTY stdin or `idle_timeout_ms == 0` reads nothing and yields
/// `None`; otherwise the reader thread starts immediately and the idle
/// window is awaited by [`DeferredStdinRead::finish`]. Only one reader is
/// ever spawned per process; a second call returns `None`.
#[must_use]
pub fn spawn_piped_stdin(idle_timeout_ms: u64) -> Option<DeferredStdinRead> {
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
    Some(DeferredStdinRead {
        receiver: Mutex::new(Some(receiver)),
        join_handle: Mutex::new(Some(join_handle)),
        idle_timeout_ms,
        cached_result: Mutex::new(None),
    })
}

impl DeferredStdinRead {
    /// Collect the piped content, giving up with the TS stderr notice when
    /// a non-TTY stdin stays silent past the idle window (an empty read is
    /// `None`). Node decodes the stream as UTF-8 while reading (lossy on
    /// invalid sequences) and returns `data.trim() || undefined`.
    ///
    /// This method joins the reader thread and releases the stdin lock on
    /// the first call. Subsequent calls return the cached result idempotently.
    /// A poisoned lock (from a panic in a previous call) is recovered via
    /// `into_inner` so the read can still complete. If a previous call
    /// panicked after taking the receiver but before caching its result,
    /// a later call returns `None` instead of panicking on the exhausted
    /// slot.
    #[must_use]
    pub fn finish(&mut self) -> Option<String> {
        // Return cached result if available.
        if let Some(cached) = self
            .cached_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return cached.clone();
        }

        let idle_timeout_ms = self.idle_timeout_ms;
        let receiver = self
            .receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(receiver) = receiver else {
            // A previous `finish()` took the receiver but panicked before
            // caching its result, leaving the slot exhausted. There is
            // nothing left to collect from: cache `None` and fail soft
            // instead of panicking here on every later call.
            *self
                .cached_result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(None);
            return None;
        };
        let (data, idle_expired) = collect_from(&receiver, idle_timeout_ms);
        // Join the reader thread to release the stdin lock.
        if let Some(handle) = self
            .join_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
        if idle_expired {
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
            idle_expired,
        );
        let result = (!trimmed.is_empty()).then(|| trimmed.to_string());
        // Cache the result for idempotent subsequent calls.
        *self
            .cached_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
        result
    }
}

/// Read all content from a piped stdin without ever hanging the boot
/// (TS `readPipedStdin`): start the background reader, then collect it.
/// The one-shot form of [`spawn_piped_stdin`] + [`DeferredStdinRead::finish`].
#[cfg(test)]
#[must_use]
pub fn read_piped_stdin(idle_timeout_ms: u64) -> Option<String> {
    spawn_piped_stdin(idle_timeout_ms).and_then(|mut read| read.finish())
}

/// Drain chunks until EOF, the idle window lapses, or the byte cap is
/// reached: the collected bytes and whether the window (not EOF/cap) ended
/// the read. A live producer resets the window on every chunk (TS
/// `scheduleIdleTimeout` re-arms on each `data` event); only silence
/// expires it. The cap bounds memory for a producer that never closes.
fn collect_from(receiver: &Receiver<Vec<u8>>, idle_timeout_ms: u64) -> (Vec<u8>, bool) {
    let idle_window = Duration::from_millis(idle_timeout_ms);
    let mut data = Vec::new();
    loop {
        match receiver.recv_timeout(idle_window) {
            Ok(chunk) => {
                let room = MAX_STDIN_BYTES.saturating_sub(data.len());
                if room == 0 {
                    // Cap reached: stop reading a producer that never ends.
                    return (data, false);
                }
                let take = room.min(chunk.len());
                data.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    // The chunk straddles the cap; keep the prefix and stop.
                    return (data, false);
                }
            }
            Err(RecvTimeoutError::Timeout) => return (data, true),
            Err(RecvTimeoutError::Disconnected) => return (data, false),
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
        let (data, idle_expired) = collect_from(&receiver, 5000);
        assert_eq!(data, b"one two");
        assert!(!idle_expired);
    }

    #[test]
    fn collect_gives_up_after_the_idle_window() {
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(b"first".to_vec()).expect("send");
        // The producer stays open but silent: the window expires.
        let (data, idle_expired) = collect_from(&receiver, 30);
        assert_eq!(data, b"first");
        assert!(idle_expired);
    }

    #[test]
    fn deferred_read_matches_the_one_shot_form() {
        // The seam: spawn + finish must equal the one-shot read. With a
        // zero idle window both read nothing (no thread is spawned), so
        // the two forms agree without racing a real pipe.
        assert_eq!(read_piped_stdin(0), None);
        assert_eq!(spawn_piped_stdin(0).map(|mut read| read.finish()), None);
        // A closed, empty channel surfaces as `None` through the deferred
        // form, exactly as an empty pipe does.
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(sender);
        let mut deferred = DeferredStdinRead {
            receiver: Mutex::new(Some(receiver)),
            join_handle: Mutex::new(None),
            idle_timeout_ms: 5000,
            cached_result: Mutex::new(None),
        };
        assert_eq!(deferred.finish(), None);
        // Idempotent second call.
        assert_eq!(deferred.finish(), None);
        // A receiver already taken by an interrupted first call (exhausted
        // slot, no cached result) must fail soft, not panic.
        let mut exhausted = DeferredStdinRead {
            receiver: Mutex::new(None),
            join_handle: Mutex::new(None),
            idle_timeout_ms: 5000,
            cached_result: Mutex::new(None),
        };
        assert_eq!(exhausted.finish(), None);
        assert_eq!(exhausted.finish(), None);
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
        let (data, idle_expired) = collect_from(&receiver, 60);
        assert!(!idle_expired);
        assert_eq!(data, b"0123");
        producer.join().expect("producer finished");
    }
}
