//! The HTTP `retry-after` parsing family: the header lookup, the
//! seconds-vs-HTTP-date forms, and the civil-date math behind the date form.
use super::now_ms;

pub(super) fn header_value<S: std::hash::BuildHasher>(
    headers: &std::collections::HashMap<String, String, S>,
    name: &str,
) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// Node caps timers at 2^31-1 ms; longer delays overflow setTimeout and
/// fire after ~1ms. Clamp peer-supplied Retry-After waits at the same bound
/// (mirrors `MAX_TIMER_DELAY_MS` in uh-core) instead of letting a huge
/// finite value saturate the float-to-u64 cast to `u64::MAX`.
const MAX_RETRY_AFTER_MS: u64 = 2_147_483_647;

/// Convert a finite, non-negative millisecond value to a wait, clamped to
/// [`MAX_RETRY_AFTER_MS`]. Non-finite values (including a seconds product
/// that overflowed to infinity) and negative values are rejected, so no
/// cast below can saturate.
fn clamped_retry_after_ms(ms: f64) -> Option<u64> {
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    // `ms` is finite and >= 0 and the clamp keeps it in u64 range; the cast
    // only truncates any fractional millisecond, as before.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    Some(ms.min(MAX_RETRY_AFTER_MS as f64) as u64)
}

/// Parse Retry-After / Retry-After-Ms headers into a millisecond wait.
#[must_use]
pub fn parse_retry_after_ms<S: std::hash::BuildHasher>(
    headers: &std::collections::HashMap<String, String, S>,
) -> Option<u64> {
    if let Some(value) = header_value(headers, "retry-after-ms") {
        if let Ok(ms) = value.parse::<f64>() {
            // The wire's retry-after-ms is a lenient header value (finite, non-negative); u64 ms is the wait's unit.
            if let Some(ms) = clamped_retry_after_ms(ms) {
                return Some(ms);
            }
        }
    }
    let raw = header_value(headers, "retry-after")?;
    if let Ok(seconds) = raw.parse::<f64>() {
        // The wire's retry-after is a lenient second count (finite, non-negative); u64 ms is the wait's unit.
        // The product is computed in f64 first: a non-finite product
        // (overflow to infinity) is rejected by the clamp helper.
        if let Some(ms) = clamped_retry_after_ms(seconds * 1000.0) {
            return Some(ms);
        }
    }
    // HTTP-date form: compute the delta against now.
    match parse_http_date(&raw) {
        Some(date_ms) => {
            // Epoch millis fit i64; the max(0) floor keeps the delta non-negative for the u64 wait.
            #[allow(clippy::cast_possible_wrap)]
            let now = now_ms() as i64;
            #[allow(clippy::cast_sign_loss)]
            let wait = date_ms.saturating_sub(now).max(0) as u64;
            // Same clamp as the numeric forms: a far-future HTTP-date
            // (year up to 9999) must not bypass MAX_RETRY_AFTER_MS.
            Some(wait.min(MAX_RETRY_AFTER_MS))
        }
        None => None,
    }
}

fn parse_http_date(raw: &str) -> Option<i64> {
    // Minimal IMF-fixdate parser: "Sun, 06 Nov 1994 08:49:37 GMT".
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 6 {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month = match parts[2].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let time: Vec<&str> = parts[4].split(':').collect();
    if time.len() < 3 {
        return None;
    }
    let (h, m, s): (i64, i64, i64) = (
        time[0].parse().ok()?,
        time[1].parse().ok()?,
        time[2].parse().ok()?,
    );
    // Peer-supplied fields must be in range before any arithmetic: the year
    // is a 4-digit IMF-fixdate year, the day must exist in the given month
    // (leap Februaries included), and the time must be a time of day.
    if !(0..=9999).contains(&year)
        || day < 1
        || day > days_in_month(year, month)
        || !(0..=23).contains(&h)
        || !(0..=59).contains(&m)
        || !(0..=59).contains(&s)
    {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    days.checked_mul(86_400)?
        .checked_add(h.checked_mul(3600)?)?
        .checked_add(m.checked_mul(60)?)?
        .checked_add(s)?
        .checked_mul(1000)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    let y = if m <= 2 { y.checked_sub(1)? } else { y };
    let era = if y >= 0 { y } else { y.checked_sub(399)? } / 400;
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let mp = m.checked_add(9)? % 12;
    let doy = d
        .checked_add(mp.checked_mul(153)?.checked_add(2)? / 5)?
        .checked_sub(1)?;
    let doe = yoe
        .checked_mul(365)?
        .checked_add(yoe / 4)?
        .checked_sub(yoe / 100)?
        .checked_add(doy)?;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn retry_after_http_date_is_clamped() {
        let mut headers = HashMap::new();
        headers.insert("retry-after".to_string(), "Wed, 01 Jan 9999 00:00:00 GMT".to_string());
        assert_eq!(parse_retry_after_ms(&headers), Some(MAX_RETRY_AFTER_MS));
        let mut past = HashMap::new();
        past.insert("retry-after".to_string(), "Sun, 06 Nov 1994 08:49:37 GMT".to_string());
        assert_eq!(parse_retry_after_ms(&past), Some(0));
    }
}
