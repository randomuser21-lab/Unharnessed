//! Small shared helpers.

use std::io::{self, BufRead};
use std::time::{SystemTime, UNIX_EPOCH};

/// Bytes of one line retained by [`read_line_bounded`]: a session file is
/// a JSONL where a single line can be a whole tool result, so scans must
/// never allocate a line without bound. Lines past the cap are truncated
/// for the caller (and skipped to their newline), which is safe for the
/// marker scans that use this.
pub(crate) const MAX_SCAN_LINE_BYTES: usize = 1024 * 1024;

/// Read one line (without its trailing newline) into `out`, retaining at
/// most [`MAX_SCAN_LINE_BYTES`] bytes. Returns `false` only at EOF with
/// nothing read; a final line without a newline still returns `true`.
pub(crate) fn read_line_bounded(reader: &mut impl BufRead, out: &mut String) -> io::Result<bool> {
    out.clear();
    let mut read_any = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        read_any = true;
        let (chunk, consumed) = match buf.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&buf[..end], end + 1),
            None => (buf, buf.len()),
        };
        if out.len() < MAX_SCAN_LINE_BYTES {
            let room = MAX_SCAN_LINE_BYTES - out.len();
            let take = chunk.len().min(room);
            out.push_str(&String::from_utf8_lossy(&chunk[..take]));
        }
        let newline = consumed <= buf.len() && buf.get(consumed - 1) == Some(&b'\n');
        reader.consume(consumed);
        if newline {
            break;
        }
    }
    if out.ends_with('\r') {
        out.pop();
    }
    Ok(read_any)
}

/// Milliseconds since the Unix epoch.
#[must_use]
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// RFC 3339 / ISO 8601 UTC timestamp, matching `new Date().toISOString()`.
#[must_use]
pub fn now_iso() -> String {
    iso_from_unix_ms(now_ms())
}

/// RFC 3339 UTC timestamp from epoch milliseconds (no external time crate;
/// civil-from-days algorithm from Howard Hinnant, used by chrono).
#[must_use]
pub fn iso_from_unix_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let millis = (ms % 1000) as u32;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_line_reads_short_and_unterminated_lines() {
        use std::io::BufReader;
        let mut reader = BufReader::new(&b"one\ntwo\r\nthree"[..]);
        let mut line = String::new();
        assert!(read_line_bounded(&mut reader, &mut line).unwrap());
        assert_eq!(line, "one");
        assert!(read_line_bounded(&mut reader, &mut line).unwrap());
        assert_eq!(line, "two");
        assert!(read_line_bounded(&mut reader, &mut line).unwrap());
        assert_eq!(line, "three");
        assert!(!read_line_bounded(&mut reader, &mut line).unwrap());
    }

    #[test]
    fn bounded_line_truncates_and_skips_to_the_newline() {
        use std::io::BufReader;
        let mut data = vec![b'a'; MAX_SCAN_LINE_BYTES + 10];
        data.push(b'\n');
        data.extend_from_slice(b"next\n");
        let mut reader = BufReader::new(&data[..]);
        let mut line = String::new();
        assert!(read_line_bounded(&mut reader, &mut line).unwrap());
        assert_eq!(line.len(), MAX_SCAN_LINE_BYTES);
        assert!(read_line_bounded(&mut reader, &mut line).unwrap());
        assert_eq!(line, "next");
    }

    #[test]
    fn iso_matches_known_dates() {
        assert_eq!(iso_from_unix_ms(0), "1970-01-01T00:00:00.000Z");
        // 2026-09-16T00:00:00Z = 1789555200
        assert_eq!(
            iso_from_unix_ms(1_789_516_800_000),
            "2026-09-16T00:00:00.000Z"
        );
        // Leap-day boundary: 2024-02-29T23:59:59.999Z = 1709251199
        assert_eq!(
            iso_from_unix_ms(1_709_251_199_999),
            "2024-02-29T23:59:59.999Z"
        );
    }
}
