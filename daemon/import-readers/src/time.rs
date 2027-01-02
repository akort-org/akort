// SPDX-License-Identifier: AGPL-3.0-only

//! Times of files and of texts, kept within what a protobuf timestamp can hold.

use std::time::{SystemTime, UNIX_EPOCH};

use akort_import_format::Millis;
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};

/// `0001-01-01T00:00:00Z` to `9999-12-31T23:59:59.999Z`.
const VALID: std::ops::RangeInclusive<Millis> = -62_135_596_800_000..=253_402_300_799_999;
/// A plain number from here on counts milliseconds, a smaller one seconds.
const FIRST_MILLIS: u64 = 100_000_000_000;

fn valid(ms: Millis) -> Option<Millis> {
    VALID.contains(&ms).then_some(ms)
}

/// The time of a file; one before 1970 or at its first moment means that the file system keeps none.
pub fn of_file(modified: SystemTime) -> Option<Millis> {
    let since = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis())
        .ok()
        .filter(|ms| *ms > 0)
        .and_then(valid)
}

/// Reads RFC 3339, SQLite's date and time (in UTC), a plain date, and seconds or milliseconds since 1970.
pub fn parse(raw: &str) -> Option<Millis> {
    let text = raw.trim();
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return valid(time.timestamp_millis());
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(time) = NaiveDateTime::parse_from_str(text, format) {
            return valid(time.and_utc().timestamp_millis());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return valid(date.and_time(NaiveTime::MIN).and_utc().timestamp_millis());
    }
    match text.parse::<i64>().ok()? {
        number if number.unsigned_abs() >= FIRST_MILLIS => valid(number),
        seconds if seconds > 0 => valid(seconds * 1_000),
        _ => None,
    }
}
