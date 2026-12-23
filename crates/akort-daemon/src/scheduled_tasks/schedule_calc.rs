use akort_proto::v1;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use thiserror::Error;

const MAX_CRON_SEARCH_YEARS: i16 = 8;
const MAX_FIXED_TIME_SEARCH_DAYS: usize = 14;
const MAX_INTERVAL_MS: u64 = (i64::MAX as u64) / 2;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScheduleError {
    #[error("missing schedule trigger")]
    MissingTrigger,
    #[error("invalid interval trigger: {0}")]
    InvalidInterval(&'static str),
    #[error("invalid cron expression: {0}")]
    InvalidCron(&'static str),
    #[error("invalid fixed-time trigger: {0}")]
    InvalidFixedTime(&'static str),
    #[error("invalid timezone: {0}")]
    InvalidTimezone(&'static str),
    #[error("one-shot trigger timestamp must be in the future")]
    PastOnceTrigger,
    #[error("schedule produces no future run within search horizon")]
    UnreachableSchedule,
    #[error("timestamp out of supported range")]
    TimestampOutOfRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CronField {
    mask: u64,
    is_wildcard: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CronSchedule {
    minutes: CronField,
    hours: CronField,
    doms: CronField,
    months: CronField,
    dows: CronField,
}

impl CronSchedule {
    fn parse(expression: &str) -> Result<Self, ScheduleError> {
        if expression.len() > akort_proto::MAX_SCHEDULE_CRON_BYTES {
            return Err(ScheduleError::InvalidCron("expression exceeds max length"));
        }
        if expression
            .bytes()
            .any(|b| !b.is_ascii() || b == b'\n' || b == b'\r' || b == 0)
        {
            return Err(ScheduleError::InvalidCron(
                "expression contains invalid characters",
            ));
        }
        let fields: Vec<&str> = expression.split_ascii_whitespace().collect();
        if fields.len() != 5 {
            return Err(ScheduleError::InvalidCron("expected exactly 5 fields"));
        }
        let minutes = parse_cron_field(fields[0], 0, 59, false)?;
        let hours = parse_cron_field(fields[1], 0, 23, false)?;
        let doms = parse_cron_field(fields[2], 1, 31, false)?;
        let months = parse_cron_field(fields[3], 1, 12, false)?;
        let dows = parse_cron_field(fields[4], 0, 7, true)?;
        Ok(Self {
            minutes,
            hours,
            doms,
            months,
            dows,
        })
    }

    fn matches_day(&self, date: Date) -> bool {
        let dom_match = (self.doms.mask & (1u64 << date.day() as u8)) != 0;
        let dow = date.weekday().to_sunday_zero_offset() as u8;
        let dow_match = (self.dows.mask & (1u64 << dow)) != 0;
        // Vixie cron uses union only when neither day field starts with '*'.
        if !self.doms.is_wildcard && !self.dows.is_wildcard {
            dom_match || dow_match
        } else {
            dom_match && dow_match
        }
    }
}

fn parse_u8_strict(raw: &str) -> Result<u8, ScheduleError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ScheduleError::InvalidCron("invalid number"));
    }
    raw.parse::<u8>()
        .map_err(|_| ScheduleError::InvalidCron("number out of range"))
}

fn parse_cron_field(
    raw: &str,
    min: u8,
    max: u8,
    wrap_seven_to_zero: bool,
) -> Result<CronField, ScheduleError> {
    if raw.is_empty() {
        return Err(ScheduleError::InvalidCron("empty field"));
    }
    // Matches Vixie cron entry.c: DOM_STAR/DOW_STAR is set whenever the field begins with '*'.
    let is_wildcard = raw.starts_with('*');
    let mut mask = 0u64;
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(ScheduleError::InvalidCron("empty list item"));
        }
        let (base, step, has_step) = match part.split_once('/') {
            Some((b, s)) => {
                let step = parse_u8_strict(s)?;
                if step == 0 {
                    return Err(ScheduleError::InvalidCron("step must be >= 1"));
                }
                (b, step, true)
            }
            None => (part, 1, false),
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((a_str, b_str)) = base.split_once('-') {
            let a = parse_u8_strict(a_str)?;
            let b = parse_u8_strict(b_str)?;
            if a < min || a > max || b < min || b > max || a > b {
                return Err(ScheduleError::InvalidCron(
                    "range out of bounds or inverted",
                ));
            }
            (a, b)
        } else {
            if has_step {
                return Err(ScheduleError::InvalidCron(
                    "step requires wildcard or range",
                ));
            }
            let val = parse_u8_strict(base)?;
            if val < min || val > max {
                return Err(ScheduleError::InvalidCron("value out of bounds"));
            }
            (val, val)
        };
        let mut v = start;
        while v <= end {
            let bit = if wrap_seven_to_zero && v == 7 { 0 } else { v };
            mask |= 1u64 << bit;
            match v.checked_add(step) {
                Some(next) => v = next,
                None => break,
            }
        }
    }
    if mask == 0 {
        return Err(ScheduleError::InvalidCron("field matched no values"));
    }
    Ok(CronField { mask, is_wildcard })
}

fn next_set_bit(mask: u64, from: u8) -> Option<u8> {
    if from >= 64 {
        return None;
    }
    let shifted = mask >> from;
    if shifted == 0 {
        None
    } else {
        Some(from + shifted.trailing_zeros() as u8)
    }
}

pub fn parse_timezone(raw: &str) -> Result<TimeZone, ScheduleError> {
    if raw.len() > akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES {
        return Err(ScheduleError::InvalidTimezone(
            "timezone exceeds max length",
        ));
    }
    if raw.is_empty() {
        return Ok(TimeZone::UTC);
    }
    if raw.eq_ignore_ascii_case("local") {
        return Ok(TimeZone::system());
    }
    TimeZone::get(raw).map_err(|_| ScheduleError::InvalidTimezone("unknown timezone"))
}

fn parse_fixed_time_of_day(raw: &str) -> Result<(i8, i8), ScheduleError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return Err(ScheduleError::InvalidFixedTime("expected HH:MM"));
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return Err(ScheduleError::InvalidFixedTime("expected HH:MM digits"));
    }
    let hour = ((bytes[0] - b'0') * 10 + (bytes[1] - b'0')) as i8;
    let minute = ((bytes[3] - b'0') * 10 + (bytes[4] - b'0')) as i8;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return Err(ScheduleError::InvalidFixedTime(
            "hour or minute out of range",
        ));
    }
    Ok((hour, minute))
}

fn parse_weekdays(weekdays: &[u32]) -> Result<[bool; 7], ScheduleError> {
    if weekdays.len() > akort_proto::MAX_SCHEDULE_WEEKDAYS {
        return Err(ScheduleError::InvalidFixedTime(
            "weekdays exceeds maximum length",
        ));
    }
    if weekdays.is_empty() {
        return Ok([true; 7]);
    }
    let mut allowed = [false; 7];
    for &day in weekdays {
        if day > 6 {
            return Err(ScheduleError::InvalidFixedTime("weekday must be 0..=6"));
        }
        allowed[day as usize] = true;
    }
    Ok(allowed)
}

pub fn canonicalize_trigger(trigger: &mut v1::ScheduledTaskTrigger) -> Result<(), ScheduleError> {
    if let Some(v1::scheduled_task_trigger::Kind::FixedTime(ft)) = trigger.kind.as_mut() {
        let _ = parse_weekdays(&ft.weekdays)?;
        ft.weekdays.sort_unstable();
        ft.weekdays.dedup();
    }
    Ok(())
}

pub fn validate_trigger(
    trigger: &v1::ScheduledTaskTrigger,
    now_ms: i64,
    require_future_once: bool,
) -> Result<(), ScheduleError> {
    use v1::scheduled_task_trigger::Kind;
    let kind = trigger.kind.as_ref().ok_or(ScheduleError::MissingTrigger)?;
    match kind {
        Kind::Interval(iv) => {
            if iv.every_ms < akort_proto::MIN_SCHEDULE_INTERVAL_MS {
                return Err(ScheduleError::InvalidInterval("interval below minimum"));
            }
            if iv.every_ms > MAX_INTERVAL_MS {
                return Err(ScheduleError::InvalidInterval("interval exceeds maximum"));
            }
            Ok(())
        }
        Kind::Once(once) => {
            if require_future_once && once.run_at_ms <= now_ms {
                return Err(ScheduleError::PastOnceTrigger);
            }
            Ok(())
        }
        Kind::FixedTime(ft) => {
            let _ = parse_fixed_time_of_day(&ft.time_of_day)?;
            let _ = parse_weekdays(&ft.weekdays)?;
            let _ = parse_timezone(&ft.timezone)?;
            let _ = next_run_after_ms(trigger, now_ms)?;
            Ok(())
        }
        Kind::Cron(cron) => {
            let _ = CronSchedule::parse(&cron.expression)?;
            let _ = parse_timezone(&cron.timezone)?;
            let _ = next_run_after_ms(trigger, now_ms)?;
            Ok(())
        }
    }
}

pub fn next_run_after_ms(
    trigger: &v1::ScheduledTaskTrigger,
    after_ms: i64,
) -> Result<Option<i64>, ScheduleError> {
    use v1::scheduled_task_trigger::Kind;
    let kind = trigger.kind.as_ref().ok_or(ScheduleError::MissingTrigger)?;
    match kind {
        Kind::Interval(iv) => {
            if iv.every_ms < akort_proto::MIN_SCHEDULE_INTERVAL_MS {
                return Err(ScheduleError::InvalidInterval("interval below minimum"));
            }
            if iv.every_ms > MAX_INTERVAL_MS {
                return Err(ScheduleError::InvalidInterval("interval exceeds maximum"));
            }
            let next = after_ms
                .checked_add(iv.every_ms as i64)
                .ok_or(ScheduleError::TimestampOutOfRange)?;
            Ok(Some(next))
        }
        Kind::Once(once) => {
            if once.run_at_ms > after_ms {
                Ok(Some(once.run_at_ms))
            } else {
                Ok(None)
            }
        }
        Kind::FixedTime(ft) => next_fixed_time_after_ms(ft, after_ms),
        Kind::Cron(cron) => next_cron_after_ms(cron, after_ms),
    }
}

fn consider_candidate(best: &mut Option<i64>, candidate_ms: i64, after_ms: i64) {
    if candidate_ms > after_ms && best.is_none_or(|cur| candidate_ms < cur) {
        *best = Some(candidate_ms);
    }
}

fn fixed_time_on_date(
    tz: &TimeZone,
    date: Date,
    hour: i8,
    minute: i8,
    allowed: &[bool; 7],
) -> Result<Option<i64>, ScheduleError> {
    let dow = date.weekday().to_sunday_zero_offset() as usize;
    if !allowed[dow] {
        return Ok(None);
    }
    let dt = DateTime::new(date.year(), date.month(), date.day(), hour, minute, 0, 0)
        .map_err(|_| ScheduleError::TimestampOutOfRange)?;
    let ms = tz
        .to_ambiguous_zoned(dt)
        .compatible()
        .map_err(|_| ScheduleError::TimestampOutOfRange)?
        .timestamp()
        .as_millisecond();
    Ok(Some(ms))
}

fn next_fixed_time_after_ms(
    ft: &v1::FixedTimeTrigger,
    after_ms: i64,
) -> Result<Option<i64>, ScheduleError> {
    let (hour, minute) = parse_fixed_time_of_day(&ft.time_of_day)?;
    let allowed = parse_weekdays(&ft.weekdays)?;
    let tz = parse_timezone(&ft.timezone)?;
    let start_zdt = Timestamp::from_millisecond(after_ms)
        .map_err(|_| ScheduleError::TimestampOutOfRange)?
        .to_zoned(tz.clone());
    let anchor = start_zdt.date();
    let tomorrow = anchor
        .tomorrow()
        .map_err(|_| ScheduleError::TimestampOutOfRange)?;

    // Evaluate [D-1, D, D+1] in UTC order so gaps and midnight DST shifts never skip or reorder.
    let mut best = None;
    if let Ok(yesterday) = anchor.yesterday()
        && let Some(ms) = fixed_time_on_date(&tz, yesterday, hour, minute, &allowed)?
    {
        consider_candidate(&mut best, ms, after_ms);
    }
    for date in [anchor, tomorrow] {
        if let Some(ms) = fixed_time_on_date(&tz, date, hour, minute, &allowed)? {
            consider_candidate(&mut best, ms, after_ms);
        }
    }
    if best.is_some() {
        return Ok(best);
    }

    let mut date = tomorrow
        .tomorrow()
        .map_err(|_| ScheduleError::TimestampOutOfRange)?;
    for _ in 0..MAX_FIXED_TIME_SEARCH_DAYS {
        if let Some(ms) = fixed_time_on_date(&tz, date, hour, minute, &allowed)? {
            consider_candidate(&mut best, ms, after_ms);
            if let Ok(next) = date.tomorrow()
                && let Some(next_ms) = fixed_time_on_date(&tz, next, hour, minute, &allowed)?
            {
                consider_candidate(&mut best, next_ms, after_ms);
            }
            if best.is_some() {
                return Ok(best);
            }
        }
        date = date
            .tomorrow()
            .map_err(|_| ScheduleError::TimestampOutOfRange)?;
    }
    Err(ScheduleError::UnreachableSchedule)
}

fn resolve_local_candidates_ms(
    tz: &TimeZone,
    date: Date,
    hour: u8,
    minute: u8,
) -> Result<(i64, Option<i64>), ScheduleError> {
    let dt = DateTime::new(
        date.year(),
        date.month(),
        date.day(),
        hour as i8,
        minute as i8,
        0,
        0,
    )
    .map_err(|_| ScheduleError::TimestampOutOfRange)?;
    let amb = tz.to_ambiguous_zoned(dt);
    let compat = amb
        .clone()
        .compatible()
        .map_err(|_| ScheduleError::TimestampOutOfRange)?
        .timestamp()
        .as_millisecond();
    let later = amb
        .later()
        .map_err(|_| ScheduleError::TimestampOutOfRange)?
        .timestamp()
        .as_millisecond();
    if later != compat {
        Ok((compat.min(later), Some(compat.max(later))))
    } else {
        Ok((compat, None))
    }
}

fn min_cron_candidate_on_date(
    sched: &CronSchedule,
    tz: &TimeZone,
    date: Date,
    after_ms: i64,
) -> Result<Option<i64>, ScheduleError> {
    let month = date.month() as u8;
    if (sched.months.mask & (1u64 << month)) == 0 || !sched.matches_day(date) {
        return Ok(None);
    }
    let mut best = None;
    let mut hour = 0u8;
    while let Some(h) = next_set_bit(sched.hours.mask, hour) {
        let mut minute = 0u8;
        while let Some(m) = next_set_bit(sched.minutes.mask, minute) {
            let (first, second) = resolve_local_candidates_ms(tz, date, h, m)?;
            consider_candidate(&mut best, first, after_ms);
            if let Some(alt) = second {
                consider_candidate(&mut best, alt, after_ms);
            }
            minute = m + 1;
        }
        hour = h + 1;
    }
    Ok(best)
}

fn next_cron_after_ms(cron: &v1::CronTrigger, after_ms: i64) -> Result<Option<i64>, ScheduleError> {
    let sched = CronSchedule::parse(&cron.expression)?;
    let tz = parse_timezone(&cron.timezone)?;
    let start_zdt = Timestamp::from_millisecond(after_ms)
        .map_err(|_| ScheduleError::TimestampOutOfRange)?
        .to_zoned(tz.clone());
    let max_year = start_zdt
        .year()
        .checked_add(MAX_CRON_SEARCH_YEARS)
        .ok_or(ScheduleError::TimestampOutOfRange)?;
    let anchor = start_zdt.date();
    let tomorrow = anchor
        .tomorrow()
        .map_err(|_| ScheduleError::TimestampOutOfRange)?;

    // Enumerate all matching local instants across [D-1, D, D+1] in UTC order for DST folds and gaps.
    let mut best = None;
    if let Ok(yesterday) = anchor.yesterday()
        && let Some(ms) = min_cron_candidate_on_date(&sched, &tz, yesterday, after_ms)?
    {
        consider_candidate(&mut best, ms, after_ms);
    }
    for date in [anchor, tomorrow] {
        if let Some(ms) = min_cron_candidate_on_date(&sched, &tz, date, after_ms)? {
            consider_candidate(&mut best, ms, after_ms);
        }
    }
    if best.is_some() {
        return Ok(best);
    }

    let mut date = tomorrow
        .tomorrow()
        .map_err(|_| ScheduleError::TimestampOutOfRange)?;
    loop {
        if date.year() > max_year {
            return Err(ScheduleError::UnreachableSchedule);
        }
        let month = date.month() as u8;
        if (sched.months.mask & (1u64 << month)) == 0 {
            if let Some(next_month) = next_set_bit(sched.months.mask, month + 1) {
                date = Date::new(date.year(), next_month as i8, 1)
                    .map_err(|_| ScheduleError::TimestampOutOfRange)?;
            } else {
                let first_month =
                    next_set_bit(sched.months.mask, 1).ok_or(ScheduleError::UnreachableSchedule)?;
                let next_year = date
                    .year()
                    .checked_add(1)
                    .ok_or(ScheduleError::TimestampOutOfRange)?;
                date = Date::new(next_year, first_month as i8, 1)
                    .map_err(|_| ScheduleError::TimestampOutOfRange)?;
            }
            continue;
        }
        if !sched.matches_day(date) {
            date = date
                .tomorrow()
                .map_err(|_| ScheduleError::TimestampOutOfRange)?;
            continue;
        }

        let mut found = min_cron_candidate_on_date(&sched, &tz, date, after_ms)?;
        if let Ok(next) = date.tomorrow()
            && let Some(next_ms) = min_cron_candidate_on_date(&sched, &tz, next, after_ms)?
        {
            consider_candidate(&mut found, next_ms, after_ms);
        }
        if found.is_some() {
            return Ok(found);
        }
        date = date
            .tomorrow()
            .map_err(|_| ScheduleError::TimestampOutOfRange)?;
    }
}

#[cfg(test)]
#[path = "schedule_calc_tests.rs"]
mod tests;
