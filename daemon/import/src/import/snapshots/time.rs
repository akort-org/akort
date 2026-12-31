// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded timestamp parsing and RFC 3339 formatting helpers for snapshots.

use std::fs;

use super::types::MigrationThread;

/// Valid `google.protobuf.Timestamp` millisecond bounds: `0001-01-01T00:00:00Z`..=`9999-12-31T23:59:59.999Z`.
const MIN_TIMESTAMP_MS: i64 = -62_135_596_800_000;
const MAX_TIMESTAMP_MS: i64 = 253_402_300_799_999;

pub(super) fn checked_timestamp_ms(ms: i64) -> Option<i64> {
    if !(MIN_TIMESTAMP_MS..=MAX_TIMESTAMP_MS).contains(&ms) {
        return None;
    }
    let secs = ms.checked_div_euclid(1_000)?;
    let sub_ms = u32::try_from(ms.checked_rem_euclid(1_000)?).ok()?;
    let nanos = sub_ms.checked_mul(1_000_000)?;
    chrono::DateTime::from_timestamp(secs, nanos)?;
    Some(ms)
}

fn timestamp_ms_to_rfc3339(ms: i64) -> Option<String> {
    let ms = checked_timestamp_ms(ms)?;
    let secs = ms.checked_div_euclid(1_000)?;
    let nanos = u32::try_from(ms.checked_rem_euclid(1_000)?)
        .ok()?
        .checked_mul(1_000_000)?;
    chrono::DateTime::from_timestamp(secs, nanos).map(|dt| dt.to_rfc3339())
}

pub(super) fn checked_mtime_ns_to_ms(mtime_ns: i64) -> Option<i64> {
    if mtime_ns <= 0 {
        return None;
    }
    mtime_ns
        .checked_div_euclid(1_000_000)
        .and_then(checked_timestamp_ms)
}

pub(super) fn parse_timestamp_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return checked_timestamp_ms(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return checked_timestamp_ms(dt.and_utc().timestamp_millis());
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .and_then(|dt| checked_timestamp_ms(dt.and_utc().timestamp_millis()));
    }
    if let Ok(epoch) = trimmed.parse::<i64>() {
        if epoch.unsigned_abs() >= 100_000_000_000 {
            return checked_timestamp_ms(epoch);
        }
        if epoch > 0 {
            return epoch.checked_mul(1_000).and_then(checked_timestamp_ms);
        }
    }
    None
}

pub(super) fn file_mtime_ms(file: &fs::File) -> Option<i64> {
    let modified = file.metadata().ok()?.modified().ok()?;
    let dur = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    let secs = i64::try_from(dur.as_secs()).ok()?;
    let ms = secs
        .checked_mul(1_000)?
        .checked_add(i64::from(dur.subsec_millis()))?;
    checked_timestamp_ms(ms)
}

pub(super) fn latest_timestamp_rfc3339(
    candidates: impl IntoIterator<Item = Option<i64>>,
) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .filter_map(checked_timestamp_ms)
        .max()
        .and_then(timestamp_ms_to_rfc3339)
}

pub(super) fn thread_updated_at_ms(thread: &MigrationThread) -> Option<i64> {
    thread
        .updated_at
        .as_deref()
        .and_then(parse_timestamp_ms)
        .or_else(|| thread.created_at.as_deref().and_then(parse_timestamp_ms))
}
