//! The sink's unit battery: the filter precedence, the level hint, the ISO
//! stamp, and the rotation cases the wave-a findings list names (fill ->
//! rotate, keep=0, restart over a full live file, a line longer than the cap, a
//! lowered keep, an unwritable directory, the env parsing).

use std::path::PathBuf;

use crate::filter::Filter;
use crate::timestamp::format_iso;
use crate::writer::{env_u64, keep_from_env, Writer};
use tracing::level_filters::LevelFilter;

#[test]
fn filter_defaults_to_info_and_honours_off() {
    assert_eq!(Filter::parse("").default, LevelFilter::INFO);
    assert_eq!(Filter::parse("trace").default, LevelFilter::TRACE);
    assert!(Filter::parse("off").is_off());
    assert!(!Filter::parse("bogus").is_off());
}

#[test]
fn filter_longest_target_prefix_wins() {
    let filter = Filter::parse("info,uh_core::kernel=debug");
    assert!(filter.level_enabled(tracing::Level::DEBUG, "uh_core::kernel"));
    assert!(filter.level_enabled(tracing::Level::DEBUG, "uh_core::kernel::manager"));
    assert!(!filter.level_enabled(tracing::Level::DEBUG, "uh_core::session"));
    assert!(filter.level_enabled(tracing::Level::INFO, "uh_core::session"));
}

#[test]
fn max_level_ignores_off_directives() {
    assert_eq!(
        Filter::parse("info,uh_core=off").max_level(),
        LevelFilter::INFO
    );
    assert_eq!(
        Filter::parse("info,uh_core=debug").max_level(),
        LevelFilter::DEBUG
    );
    assert_eq!(
        Filter::parse("off,uh_core=debug").max_level(),
        LevelFilter::DEBUG
    );
}

#[test]
fn iso_stamp_is_utc_epoch() {
    assert_eq!(format_iso(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(format_iso(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
}

#[test]
fn iso_stamp_formats_a_clock_before_1970() {
    // Finding #31: a pre-epoch clock saturated to 1970-01-01, which is
    // indistinguishable from a real epoch and chronologically wrong.
    assert_eq!(format_iso(-1), "1969-12-31T23:59:59.999Z");
    assert_eq!(format_iso(-86_400_000), "1969-12-31T00:00:00.000Z");
    assert_eq!(format_iso(-2_208_988_800_000), "1900-01-01T00:00:00.000Z");
}

#[test]
fn iso_stamp_uses_the_js_extended_year_outside_four_digits() {
    // Finding #33: `{year:04}` emitted "10000-01-01" where
    // `Date.prototype.toISOString` emits "+010000-01-01".
    assert_eq!(format_iso(253_402_300_799_999), "9999-12-31T23:59:59.999Z");
    assert_eq!(
        format_iso(253_402_300_800_000),
        "+010000-01-01T00:00:00.000Z"
    );
}

// ---------------------------------------------------------------------------
// Rotation
// ---------------------------------------------------------------------------

/// A private log directory, removed when the test ends. The battery runs in
/// one process, so the test name keeps the directories apart.
struct LogDir {
    dir: PathBuf,
}

impl LogDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("uh-log-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a writable temp dir");
        Self { dir }
    }

    fn live(&self) -> PathBuf {
        self.dir.join(crate::LOG_FILE)
    }

    fn archive(&self, index: u32) -> PathBuf {
        self.live()
            .with_file_name(format!("{}.{index}", crate::LOG_FILE))
    }

    fn write(into: &std::path::Path, bytes: usize) {
        std::fs::write(into, "x".repeat(bytes)).expect("a writable log file");
    }

    fn size(into: &std::path::Path) -> u64 {
        std::fs::metadata(into).map_or(0, |meta| meta.len())
    }

    /// Every byte the sink left on disk, live file and archives alike.
    fn total(&self) -> u64 {
        std::fs::read_dir(&self.dir)
            .expect("a readable log dir")
            .flatten()
            .map(|entry| entry.metadata().map_or(0, |meta| meta.len()))
            .sum()
    }
}

impl Drop for LogDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A line of exactly `width` bytes, newline included.
fn line(index: usize, width: usize) -> String {
    let head = format!("{{\"n\":{index}}}");
    let mut line = head.clone();
    line.push_str(&"x".repeat(width.saturating_sub(head.len() + 1)));
    line.push('\n');
    line
}

#[test]
fn rotation_keeps_every_generation_until_the_retention_is_full() {
    // Findings #1/#6/#21: counting the archives re-rotated on every line and
    // evicted a whole generation after `keep` lines, so most of what was
    // written vanished long before the retention was full.
    let log = LogDir::new("rotation");
    let writer = Writer::with_limits(log.live(), 100, 3);
    for index in 0..10 {
        writer.append(&line(index, 30));
    }
    assert_eq!(writer.lost_lines(), 0);
    assert_eq!(log.total(), 300, "10 lines of 30 bytes, none evicted");
    for index in 1..=3 {
        assert!(log.archive(index).exists(), "archive .{index} retained");
    }
}

#[test]
fn keep_zero_drops_the_live_file_instead_of_growing_it() {
    // Finding #2: with no archive the rename range was empty, so the live file
    // was never truncated and the cap never applied.
    let log = LogDir::new("keep-zero");
    let writer = Writer::with_limits(log.live(), 100, 0);
    for index in 0..10 {
        writer.append(&line(index, 30));
    }
    assert_eq!(writer.lost_lines(), 0);
    assert!(!log.archive(1).exists(), "no archive is wanted");
    assert!(
        LogDir::size(&log.live()) <= 130,
        "the cap applies to the live file"
    );
}

#[test]
fn restart_over_a_full_live_file_rotates_once() {
    // Findings #1/#6/#21 at the restart seam: a full live file must cost one
    // rotation, not one per line.
    let log = LogDir::new("restart");
    LogDir::write(&log.live(), 100);
    let writer = Writer::with_limits(log.live(), 100, 3);
    // Two lines: 60 bytes, below the cap, so the restart costs exactly one
    // rotation. With the counter resuming at the archives' total it cost one
    // per line instead, evicting the freshly inherited archive each time.
    for index in 0..2 {
        writer.append(&line(index, 30));
    }
    assert_eq!(writer.lost_lines(), 0);
    assert_eq!(
        LogDir::size(&log.archive(1)),
        100,
        "the old live file is the archive"
    );
    assert!(!log.archive(2).exists(), "one rotation, not one per line");
    assert_eq!(
        LogDir::size(&log.live()),
        60,
        "the live file restarted small"
    );
}

#[test]
fn a_line_longer_than_the_cap_does_not_evict_an_archive() {
    // Finding #7: the rotation ran before the live file was opened, so a giant
    // record rotated the archives away even with nothing to rotate.
    let log = LogDir::new("giant-line");
    LogDir::write(&log.archive(1), 40);
    let writer = Writer::with_limits(log.live(), 100, 2);
    writer.append(&line(0, 500));
    assert_eq!(writer.lost_lines(), 0);
    assert_eq!(
        LogDir::size(&log.archive(1)),
        40,
        "the archive is untouched"
    );
    assert_eq!(
        LogDir::size(&log.live()),
        500,
        "the oversized line is written whole"
    );
}

#[test]
fn a_lowered_keep_purges_the_archives_past_it() {
    // Finding #5: `.3`..`.N` survived a lowered UNHARNESSED_LOG_KEEP forever.
    let log = LogDir::new("purge");
    for index in 1..=3 {
        LogDir::write(&log.archive(index), 10);
    }
    let writer = Writer::with_limits(log.live(), 100, 1);
    writer.append(&line(0, 30));
    assert!(log.archive(1).exists(), ".1 is still wanted");
    assert!(!log.archive(2).exists(), ".2 is past the retention");
    assert!(!log.archive(3).exists(), ".3 is past the retention");
}

#[test]
fn an_unwritable_directory_counts_every_lost_line() {
    // Findings #3/#24: a failing open dropped the line with no signal.
    let log = LogDir::new("unwritable");
    let blocker = log.dir.join("blocker");
    LogDir::write(&blocker, 1);
    let writer = Writer::with_limits(blocker.join(crate::LOG_FILE), 100, 3);
    for index in 0..5 {
        writer.append(&line(index, 30));
    }
    assert_eq!(writer.lost_lines(), 5);
}

#[test]
fn env_overrides_are_parsed_strictly() {
    // The `UNHARNESSED_LOG_KEEP` / `UNHARNESSED_LOG_MAX_BYTES` parser: every
    // bogus shape falls back to the default instead of a saturated value.
    std::env::set_var("UH_LOG_TEST_U64", " 4096 ");
    assert_eq!(env_u64("UH_LOG_TEST_U64", 7), 4096, "surrounding spaces");
    std::env::set_var("UH_LOG_TEST_U64", "0");
    assert_eq!(env_u64("UH_LOG_TEST_U64", 7), 0, "zero is a value");
    std::env::set_var("UH_LOG_TEST_U64", "-1");
    assert_eq!(env_u64("UH_LOG_TEST_U64", 7), 7, "a negative is bogus");
    std::env::set_var("UH_LOG_TEST_U64", "18446744073709551616");
    assert_eq!(env_u64("UH_LOG_TEST_U64", 7), 7, "an overflow is bogus");
    std::env::set_var("UH_LOG_TEST_U64", "");
    assert_eq!(env_u64("UH_LOG_TEST_U64", 7), 7, "an empty value is bogus");
    std::env::remove_var("UH_LOG_TEST_U64");
    assert_eq!(env_u64("UH_LOG_TEST_U64", 7), 7, "unset");
}

#[test]
fn the_archive_count_is_clamped() {
    // Finding #8: an overflowing keep saturated to u32::MAX and the rotation
    // looped ~4 billion times under the sink lock.
    assert_eq!(keep_from_env(0), 0);
    assert_eq!(keep_from_env(5), 5);
    assert_eq!(keep_from_env(u64::from(u32::MAX)), crate::MAX_KEEP);
    assert_eq!(keep_from_env(u64::MAX), 5, "an overflow is the default");
}

#[test]
fn a_symlink_planted_at_the_live_path_is_refused() {
    // Finding: open() followed a pre-planted symlink at harness.jsonl, so
    // log records (with tool paths/arguments) landed in the link target.
    let log = LogDir::new("symlink-refused");
    let target = log.dir.join("target.txt");
    std::fs::write(&target, "sentinel").expect("a writable target file");
    std::os::unix::fs::symlink(&target, log.live()).expect("plant the symlink");
    let writer = Writer::with_limits(log.live(), 100, 3);
    writer.append(&line(0, 30));
    assert_eq!(writer.lost_lines(), 1, "the refused line is counted lost");
    assert_eq!(
        std::fs::read_to_string(&target).expect("target still readable"),
        "sentinel",
        "nothing was appended through the symlink"
    );
}

#[test]
fn a_blocked_flock_drops_the_line_instead_of_hanging() {
    // Finding: a peer stopped (SIGSTOP) mid-append held the flock forever
    // and every tracing caller blocked on it under the sink mutex. The
    // append now tries the lock once, drops and counts the line, and the
    // next append after the peer releases goes through.
    let log = LogDir::new("flock-blocked");
    let writer = Writer::with_limits(log.live(), 1000, 3);
    writer.append(&line(0, 30));
    assert_eq!(writer.lost_lines(), 0);
    let holder = std::fs::OpenOptions::new()
        .write(true)
        .open(log.live())
        .expect("open the live file");
    holder.lock().expect("take the flock as the peer");
    writer.append(&line(1, 30));
    assert_eq!(writer.lost_lines(), 1, "blocked append is dropped, not waited on");
    holder.unlock().expect("release the flock");
    writer.append(&line(2, 30));
    assert_eq!(writer.lost_lines(), 1, "appending resumes after the release");
    assert_eq!(LogDir::size(&log.live()), 60, "lines 0 and 2 landed");
}
