//! The ISO-8601 UTC millisecond stamp the TS sink writes
//! (`new Date().toISOString()`).

// ---------------------------------------------------------------------------
// Timestamp
// ---------------------------------------------------------------------------

/// The ISO-8601 UTC millisecond stamp the TS sink writes
/// (`new Date().toISOString()`): `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub(crate) fn timestamp() -> String {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => format_iso(i64::try_from(since.as_millis()).unwrap_or(i64::MAX)),
        // A clock set before 1970 is not "the epoch": stamp the real instant
        // instead of silently pinning every line to 1970-01-01.
        Err(before) => {
            format_iso(-i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX))
        }
    }
}

/// Signed, so a pre-1970 instant formats instead of saturating at the epoch,
/// and the year is padded the way `Date.prototype.toISOString` pads it: four
/// digits inside 0000..=9999, an explicit sign and six digits outside.
pub(crate) fn format_iso(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let millis_of_day = millis.rem_euclid(86_400_000);
    let seconds_of_day = millis_of_day / 1000;
    let (year, month, day) = civil_from_days(days);
    let millis_part = millis_of_day % 1000;
    format!(
        "{}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis_part:03}Z",
        pad_year(year),
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60,
    )
}

/// `YYYY` inside 0000..=9999, `+YYYYYY` / `-YYYYYY` outside: the extended form
/// JS uses, which the four-digit width broke at year 10000.
fn pad_year(year: i64) -> String {
    if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else if year > 0 {
        format!("+{year:06}")
    } else {
        format!("-{:06}", year.unsigned_abs())
    }
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`, the signed form).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let (month, year_delta) = if month_prime < 10 {
        (month_prime + 3, 0)
    } else {
        (month_prime - 9, 1)
    };
    (year + year_delta, month, day)
}
