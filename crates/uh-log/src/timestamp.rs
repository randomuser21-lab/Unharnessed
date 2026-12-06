//! The ISO-8601 UTC millisecond stamp the TS sink writes
//! (`new Date().toISOString()`).

// ---------------------------------------------------------------------------
// Timestamp
// ---------------------------------------------------------------------------

/// The ISO-8601 UTC millisecond stamp the TS sink writes
/// (`new Date().toISOString()`): `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub(crate) fn timestamp() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    format_iso(millis)
}

pub(crate) fn format_iso(millis: u128) -> String {
    let total_seconds = millis / 1000;
    let days = total_seconds / 86_400;
    let seconds_of_day = total_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let millis_part = millis % 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis_part:03}Z",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60,
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: u128) -> (u128, u128, u128) {
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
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
