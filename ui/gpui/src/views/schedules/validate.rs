//! Form fields and their checks, which mirror what the daemon accepts.

use akort_proto::{
    MAX_SCHEDULE_CRON_BYTES, MAX_SCHEDULE_PROMPT_BYTES, MAX_SCHEDULE_TIMEZONE_BYTES,
    MAX_SCHEDULE_TITLE_BYTES, MIN_SCHEDULE_INTERVAL_MS,
};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Utc};

use super::model::{ScheduleFormDraft, TriggerKindChoice, non_empty};
use crate::v1::{
    CronTrigger, FixedTimeTrigger, IntervalTrigger, OnceTrigger, ScheduledTaskTrigger,
    UpsertScheduledTaskRequest, scheduled_task_trigger::Kind,
};

/// The daemon keeps its interval ceiling and cron horizon private; these match `schedule_calc.rs`.
const MAX_INTERVAL_MS: u64 = (i64::MAX as u64) / 2;
const MAX_CRON_SEARCH_YEARS: i32 = 8;
const CRON_SHAPE: &str = "Use five fields: minute hour day month weekday";

/// The values a cron field selects, one bit each.
fn cron_mask(raw: &str, min: u8, max: u8) -> Result<u64, String> {
    let num = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u8>().ok())
            .flatten()
            .ok_or_else(|| "Cron field contains an invalid number".to_owned())
    };
    let mut mask = 0u64;
    for part in raw.split(',') {
        if part.is_empty() {
            return Err("Cron field has an empty list item".into());
        }
        let (base, step) = match part.split_once('/') {
            Some((base, step)) => (base, Some(num(step)?)),
            None => (part, None),
        };
        if step == Some(0) {
            return Err("Cron step value must be at least 1".into());
        }
        let (first, last) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let (a, b) = (num(a)?, num(b)?);
            if a < min || b > max || a > b {
                return Err(format!("Cron range {a}-{b} is outside {min}-{max}"));
            }
            (a, b)
        } else {
            let value = num(base)?;
            if step.is_some() || !(min..=max).contains(&value) {
                return Err(format!("Cron value is invalid for {min}-{max}"));
            }
            (value, value)
        };
        for value in (first..=last).step_by(step.unwrap_or(1).into()) {
            mask |= 1 << value;
        }
    }
    Ok(mask)
}

/// Whether any day in the daemon's search horizon matches, using cron's day-of-month or weekday union.
fn cron_day_exists(
    days: (&str, u64),
    months: u64,
    weekdays: (&str, u64),
    today: NaiveDate,
) -> bool {
    let either = !days.0.starts_with('*') && !weekdays.0.starts_with('*');
    let weekday_mask = weekdays.1 | (weekdays.1 >> 7);
    today
        .iter_days()
        .take_while(|date| date.year() <= today.year() + MAX_CRON_SEARCH_YEARS)
        .any(|date| {
            let day = days.1 & (1 << date.day()) != 0;
            let weekday = weekday_mask & (1 << date.weekday().num_days_from_sunday()) != 0;
            months & (1 << date.month()) != 0
                && if either {
                    day || weekday
                } else {
                    day && weekday
                }
        })
}

fn validate_cron_expression(raw: &str, today: NaiveDate) -> Result<String, String> {
    let bad = raw
        .bytes()
        .any(|b| !b.is_ascii() || matches!(b, b'\n' | b'\r' | 0));
    let fields: Vec<_> = raw.split_ascii_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields[..] else {
        return Err(CRON_SHAPE.into());
    };
    if bad {
        return Err(CRON_SHAPE.into());
    }
    let expression = fields.join(" ");
    if let Some(problem) = too_long(&expression, MAX_SCHEDULE_CRON_BYTES) {
        return Err(problem);
    }
    cron_mask(minute, 0, 59)?;
    cron_mask(hour, 0, 23)?;
    let days = cron_mask(day, 1, 31)?;
    let months = cron_mask(month, 1, 12)?;
    let weekdays = cron_mask(weekday, 0, 7)?;
    if !cron_day_exists((day, days), months, (weekday, weekdays), today) {
        return Err("No date ever matches this expression".into());
    }
    Ok(expression)
}

/// The daemon counts bytes, so the hint counts the characters that fall past the limit.
fn too_long(text: &str, max_bytes: usize) -> Option<String> {
    let excess = text
        .char_indices()
        .filter(|(at, ch)| at + ch.len_utf8() > max_bytes)
        .count();
    let plural = if excess == 1 { "" } else { "s" };
    (excess > 0).then(|| format!("Too long: remove at least {excess} character{plural}"))
}

fn trim_opt(o: Option<&str>) -> Option<String> {
    o.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_fixed_time(d: &ScheduleFormDraft, timezone: String) -> Result<Kind, String> {
    let e = "Use 24-hour time, like 09:00";
    let (hs, ms) = d.fixed_time.trim().split_once(':').ok_or(e)?;
    let p = |s: &str, hi: u8| s.parse::<u8>().ok().filter(|&v| s.len() == 2 && v <= hi);
    let (hh, mm) = (p(hs, 23).ok_or(e)?, p(ms, 59).ok_or(e)?);
    let weekdays = d
        .fixed_weekdays
        .iter()
        .enumerate()
        .filter_map(|(i, &o)| o.then_some(i as u32))
        .collect();
    Ok(Kind::FixedTime(FixedTimeTrigger {
        time_of_day: format!("{hh:02}:{mm:02}"),
        weekdays,
        timezone,
    }))
}

fn build_once(raw: &str, now: DateTime<Utc>) -> Result<Kind, String> {
    let r = raw.trim();
    let run_at_ms = NaiveDateTime::parse_from_str(r, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(r, "%Y-%m-%dT%H:%M"))
        .map(|t| t.and_utc().timestamp_millis())
        .or_else(|_| DateTime::parse_from_rfc3339(r).map(|t| t.timestamp_millis()))
        .map_err(|_| {
            format!(
                "Use a date and time like {}-01-15 09:00 (UTC)",
                now.year() + 1
            )
        })?;
    if run_at_ms <= now.timestamp_millis() {
        return Err(format!(
            "Pick a time in the future. It is now {} UTC",
            now.format("%Y-%m-%d %H:%M")
        ));
    }
    Ok(Kind::Once(OnceTrigger { run_at_ms }))
}

/// Form fields in input order; the index doubles as the text input index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleField {
    Title,
    Interval,
    FixedTime,
    Timezone,
    Cron,
    Once,
    Prompt,
    MaxRuns,
}

impl ScheduleField {
    pub(super) const ALL: [Self; 8] = [
        Self::Title,
        Self::Interval,
        Self::FixedTime,
        Self::Timezone,
        Self::Cron,
        Self::Once,
        Self::Prompt,
        Self::MaxRuns,
    ];

    pub(super) fn value(self, d: &ScheduleFormDraft) -> &str {
        match self {
            Self::Title => &d.title,
            Self::Interval => &d.interval_minutes,
            Self::FixedTime => &d.fixed_time,
            Self::Timezone => &d.timezone,
            Self::Cron => &d.cron_expression,
            Self::Once => &d.once_datetime,
            Self::Prompt => &d.prompt,
            Self::MaxRuns => &d.max_iterations,
        }
    }

    pub(super) fn value_mut(self, d: &mut ScheduleFormDraft) -> &mut String {
        match self {
            Self::Title => &mut d.title,
            Self::Interval => &mut d.interval_minutes,
            Self::FixedTime => &mut d.fixed_time,
            Self::Timezone => &mut d.timezone,
            Self::Cron => &mut d.cron_expression,
            Self::Once => &mut d.once_datetime,
            Self::Prompt => &mut d.prompt,
            Self::MaxRuns => &mut d.max_iterations,
        }
    }
}

type FieldResult<T> = Result<T, (ScheduleField, String)>;

fn required(
    d: &ScheduleFormDraft,
    field: ScheduleField,
    missing: &str,
    max_bytes: usize,
) -> FieldResult<String> {
    let value = trim_opt(Some(field.value(d))).ok_or_else(|| (field, missing.to_owned()))?;
    match too_long(&value, max_bytes) {
        Some(problem) => Err((field, problem)),
        None => Ok(value),
    }
}

fn title_of(d: &ScheduleFormDraft) -> FieldResult<String> {
    let missing = "Give the schedule a name";
    required(d, ScheduleField::Title, missing, MAX_SCHEDULE_TITLE_BYTES)
}

fn prompt_of(d: &ScheduleFormDraft) -> FieldResult<String> {
    let missing = "Describe what should happen on each run";
    required(d, ScheduleField::Prompt, missing, MAX_SCHEDULE_PROMPT_BYTES)
}

/// The draft's timezone, checked only for the triggers that use one.
fn timezone_of(d: &ScheduleFormDraft) -> FieldResult<String> {
    let tz = non_empty(&d.timezone, "UTC");
    let used = matches!(
        d.trigger_kind,
        TriggerKindChoice::FixedTime | TriggerKindChoice::Cron
    );
    let known = tz.len() <= MAX_SCHEDULE_TIMEZONE_BYTES
        && (tz.eq_ignore_ascii_case("local") || jiff::tz::TimeZone::get(tz).is_ok());
    if used && !known {
        let hint = "Unknown timezone. Use a name like Europe/Berlin or UTC";
        return Err((ScheduleField::Timezone, hint.into()));
    }
    Ok(tz.to_owned())
}

fn trigger_kind(d: &ScheduleFormDraft, timezone: String, now: DateTime<Utc>) -> FieldResult<Kind> {
    let (field, kind) = match d.trigger_kind {
        TriggerKindChoice::Interval => (
            ScheduleField::Interval,
            match d.interval_minutes.trim().parse::<u64>().unwrap_or(0) {
                0 => Err("Enter a whole number of minutes, 1 or more".into()),
                m => m
                    .checked_mul(MIN_SCHEDULE_INTERVAL_MS)
                    .filter(|&every_ms| every_ms <= MAX_INTERVAL_MS)
                    .map(|every_ms| Kind::Interval(IntervalTrigger { every_ms }))
                    .ok_or_else(|| "Interval is too large".into()),
            },
        ),
        TriggerKindChoice::FixedTime => (ScheduleField::FixedTime, build_fixed_time(d, timezone)),
        TriggerKindChoice::Cron => (
            ScheduleField::Cron,
            validate_cron_expression(&d.cron_expression, now.date_naive()).map(|expression| {
                Kind::Cron(CronTrigger {
                    expression,
                    timezone,
                })
            }),
        ),
        TriggerKindChoice::Once => (ScheduleField::Once, build_once(&d.once_datetime, now)),
    };
    kind.map_err(|message| (field, message))
}

pub(super) fn build_trigger(d: &ScheduleFormDraft) -> FieldResult<ScheduledTaskTrigger> {
    let kind = trigger_kind(d, timezone_of(d)?, Utc::now())?;
    Ok(ScheduledTaskTrigger { kind: Some(kind) })
}

fn parse_max_runs(d: &ScheduleFormDraft) -> FieldResult<Option<u32>> {
    match d.max_iterations.trim() {
        "" => Ok(None),
        s => s
            .parse::<u32>()
            .ok()
            .filter(|&v| v >= 1)
            .map(Some)
            .ok_or_else(|| {
                (
                    ScheduleField::MaxRuns,
                    "Enter a whole number, 1 or more".to_owned(),
                )
            }),
    }
}

/// Every field problem at once, so the form can show each one beside its input.
pub fn form_errors(d: &ScheduleFormDraft) -> Vec<(ScheduleField, String)> {
    [
        title_of(d).err(),
        prompt_of(d).err(),
        timezone_of(d).err(),
        trigger_kind(d, String::new(), Utc::now()).err(),
        parse_max_runs(d).err(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

pub fn build_upsert_request(
    d: &ScheduleFormDraft,
    fallback_project_id: Option<&str>,
    bound_mission_id: Option<&str>,
) -> Result<UpsertScheduledTaskRequest, String> {
    let build = || -> FieldResult<UpsertScheduledTaskRequest> {
        Ok(UpsertScheduledTaskRequest {
            project_id: trim_opt(Some(&d.project_id)).or_else(|| trim_opt(fallback_project_id)),
            bound_mission_id: d
                .bind_current_thread
                .then(|| trim_opt(bound_mission_id))
                .flatten(),
            title: Some(title_of(d)?),
            prompt: Some(prompt_of(d)?),
            trigger: Some(build_trigger(d)?),
            enabled: Some(true),
            fresh_session: Some(d.fresh_session),
            max_iterations: parse_max_runs(d)?,
            ..Default::default()
        })
    };
    build().map_err(|(_, message)| message)
}
