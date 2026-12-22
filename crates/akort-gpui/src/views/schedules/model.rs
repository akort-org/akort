//! Schedule wording, form draft and validation; no rendering.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDateTime};

use crate::components::Tone;
use crate::v1::{
    CronTrigger, FixedTimeTrigger, IntervalTrigger, OnceTrigger, ScheduledTask,
    ScheduledTaskRunStatus, ScheduledTaskTrigger, UpsertScheduledTaskRequest,
    scheduled_task_trigger::Kind,
};

pub(super) const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus {
    Active,
    Paused,
    Completed,
    Failed,
}

impl ScheduleStatus {
    pub const fn spec(self) -> (&'static str, Tone) {
        match self {
            Self::Active => ("Active", Tone::Positive),
            Self::Paused => ("Paused", Tone::Neutral),
            Self::Completed => ("Completed", Tone::Info),
            Self::Failed => ("Failed", Tone::Danger),
        }
    }
}

pub fn count_active_schedules(tasks: &BTreeMap<String, ScheduledTask>) -> usize {
    tasks.values().filter(|t| t.enabled).count()
}

/// A one-off that ran, or a schedule that used up its runs.
pub fn is_finished(task: &ScheduledTask) -> bool {
    let kind = task.trigger.as_ref().and_then(|t| t.kind.as_ref());
    !task.enabled
        && ((matches!(kind, Some(Kind::Once(_))) && task.run_count > 0)
            || task
                .max_iterations
                .is_some_and(|m| m > 0 && task.run_count >= m))
}

pub fn schedule_status(task: &ScheduledTask) -> ScheduleStatus {
    if task.last_run_status == Some(ScheduledTaskRunStatus::Failed as i32) {
        ScheduleStatus::Failed
    } else if task.enabled {
        ScheduleStatus::Active
    } else if is_finished(task) {
        ScheduleStatus::Completed
    } else {
        ScheduleStatus::Paused
    }
}

pub fn format_timestamp_ms(ms: Option<i64>) -> String {
    ms.and_then(DateTime::from_timestamp_millis).map_or_else(
        || "—".into(),
        |dt| dt.format("%a %-d %b %Y, %H:%M UTC").to_string(),
    )
}

/// The list-row form of [`format_timestamp_ms`].
pub(super) fn format_short_ms(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(|dt| dt.format("%-d %b, %H:%M").to_string())
}

pub fn format_run_count(run_count: u32, max_iterations: Option<u32>) -> String {
    match max_iterations.filter(|&m| m > 0) {
        Some(max) => format!("{run_count} / {max}"),
        None if run_count == 1 => "1 run".into(),
        None => format!("{run_count} runs"),
    }
}

pub(super) fn non_empty<'a>(raw: &'a str, fb: &'a str) -> &'a str {
    let t = raw.trim();
    if t.is_empty() { fb } else { t }
}

fn every(n: u64, unit: &str) -> String {
    if n == 1 {
        format!("Every {unit}")
    } else {
        format!("Every {n} {unit}s")
    }
}

fn day_phrase(weekdays: &[u32]) -> String {
    let mut days: Vec<usize> = weekdays
        .iter()
        .map(|&d| d as usize)
        .filter(|&d| d < 7)
        .collect();
    days.sort_unstable();
    days.dedup();
    match days.as_slice() {
        [] | [0, 1, 2, 3, 4, 5, 6] => "Every day".into(),
        [1, 2, 3, 4, 5] => "Every weekday".into(),
        [0, 6] => "Every weekend day".into(),
        some => format!(
            "Every {}",
            some.iter()
                .map(|&d| WEEKDAYS[d])
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Weekday numbers of a cron day field, or `None` when it uses steps.
fn cron_days(field: &str) -> Option<Vec<u32>> {
    if field == "*" {
        return Some(Vec::new());
    }
    let mut days = Vec::new();
    for part in field.split(',') {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b) = (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?);
        days.extend((a..=b.min(7)).map(|d| d % 7));
    }
    Some(days)
}

/// Plain words for the common cron shapes; anything else keeps its expression visible.
fn cron_phrase(expression: &str, tz: &str) -> Option<String> {
    let fields: Vec<_> = expression.split_ascii_whitespace().collect();
    let [minute, hour, dom, month, dow] = fields[..] else {
        return None;
    };
    if (dom, month) != ("*", "*") {
        return None;
    }
    if (hour, dow) == ("*", "*") {
        if minute == "*" {
            return Some("Every minute".into());
        }
        if let Some(step) = minute.strip_prefix("*/") {
            let step = step.parse::<u64>().ok()?;
            return (step > 0 && step < 60 && 60 % step == 0).then(|| every(step, "minute"));
        }
        let minute = minute.parse::<u8>().ok()?;
        return Some(format!("Every hour at :{minute:02}"));
    }
    let (hour, minute) = (hour.parse::<u8>().ok()?, minute.parse::<u8>().ok()?);
    let days = cron_days(dow)?;
    Some(format!(
        "{} at {hour:02}:{minute:02} {tz}",
        day_phrase(&days)
    ))
}

/// One human sentence for a trigger, shared by the list, detail, preview and palette.
pub fn format_trigger_summary(trigger: Option<&ScheduledTaskTrigger>) -> String {
    match trigger.and_then(|t| t.kind.as_ref()) {
        None => "Unscheduled".into(),
        Some(Kind::Interval(i)) => match i.every_ms {
            ms if ms > 0 && ms.is_multiple_of(86_400_000) => every(ms / 86_400_000, "day"),
            ms if ms > 0 && ms.is_multiple_of(3_600_000) => every(ms / 3_600_000, "hour"),
            ms if ms > 0 && ms.is_multiple_of(60_000) => every(ms / 60_000, "minute"),
            ms if ms > 0 && ms.is_multiple_of(1_000) => every(ms / 1_000, "second"),
            ms => format!("Every {ms} ms"),
        },
        Some(Kind::FixedTime(ft)) => format!(
            "{} at {} {}",
            day_phrase(&ft.weekdays),
            non_empty(&ft.time_of_day, "00:00"),
            non_empty(&ft.timezone, "UTC")
        ),
        Some(Kind::Cron(c)) => {
            let tz = non_empty(&c.timezone, "UTC");
            cron_phrase(&c.expression, tz)
                .unwrap_or_else(|| format!("Custom schedule {} {tz}", c.expression.trim()))
        }
        Some(Kind::Once(o)) => format!("Once on {}", format_timestamp_ms(Some(o.run_at_ms))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TriggerKindChoice {
    #[default]
    Interval,
    FixedTime,
    Cron,
    Once,
}

impl TriggerKindChoice {
    pub(super) const ALL: [Self; 4] = [Self::Interval, Self::FixedTime, Self::Cron, Self::Once];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Interval => "Repeat",
            Self::FixedTime => "At a time",
            Self::Cron => "Cron",
            Self::Once => "Once",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScheduleFormDraft {
    pub title: String,
    pub project_id: String,
    pub trigger_kind: TriggerKindChoice,
    pub interval_minutes: String,
    pub fixed_time: String,
    pub fixed_weekdays: [bool; 7],
    pub timezone: String,
    pub cron_expression: String,
    pub once_datetime: String,
    pub prompt: String,
    pub bind_current_thread: bool,
    pub fresh_session: bool,
    pub max_iterations: String,
}

impl Default for ScheduleFormDraft {
    fn default() -> Self {
        Self {
            title: String::new(),
            project_id: String::new(),
            trigger_kind: TriggerKindChoice::Interval,
            interval_minutes: "15".into(),
            fixed_time: "09:00".into(),
            fixed_weekdays: [false; 7],
            timezone: "UTC".into(),
            cron_expression: String::new(),
            once_datetime: String::new(),
            prompt: String::new(),
            bind_current_thread: false,
            fresh_session: false,
            max_iterations: String::new(),
        }
    }
}
fn validate_cron_field(raw: &str, min: u8, max: u8) -> Result<(), String> {
    let num = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u8>().ok())
            .flatten()
            .ok_or_else(|| "Cron field contains an invalid number".to_owned())
    };
    for part in raw.split(',') {
        if part.is_empty() {
            return Err("Cron field has an empty list item".into());
        }
        let (base, stepped) = match part.split_once('/') {
            Some((b, s)) if num(s)? >= 1 => (b, true),
            Some(_) => return Err("Cron step value must be at least 1".into()),
            None => (part, false),
        };
        if base == "*" {
            continue;
        }
        if let Some((a, b)) = base.split_once('-') {
            let (a, b) = (num(a)?, num(b)?);
            if a < min || b > max || a > b {
                return Err(format!("Cron range {a}-{b} is outside {min}-{max}"));
            }
        } else if stepped || !(min..=max).contains(&num(base)?) {
            return Err(format!("Cron value is invalid for {min}-{max}"));
        }
    }
    Ok(())
}

fn validate_cron_expression(raw: &str) -> Result<String, String> {
    let bad = raw
        .bytes()
        .any(|b| !b.is_ascii() || matches!(b, b'\n' | b'\r' | 0));
    let fields: Vec<_> = raw.split_ascii_whitespace().collect();
    if bad || fields.len() != 5 {
        return Err("Use five fields: minute hour day month weekday".into());
    }
    for (f, (lo, hi)) in fields
        .iter()
        .zip([(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)])
    {
        validate_cron_field(f, lo, hi)?;
    }
    Ok(fields.join(" "))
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

fn build_once(raw: &str) -> Result<Kind, String> {
    let r = raw.trim();
    let run_at_ms = NaiveDateTime::parse_from_str(r, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(r, "%Y-%m-%dT%H:%M"))
        .map(|t| t.and_utc().timestamp_millis())
        .or_else(|_| DateTime::parse_from_rfc3339(r).map(|t| t.timestamp_millis()))
        .map_err(|_| "Use a date and time like 2026-12-21 10:00 (UTC)")?;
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

fn required(d: &ScheduleFormDraft, field: ScheduleField, message: &str) -> FieldResult<String> {
    trim_opt(Some(field.value(d))).ok_or_else(|| (field, message.to_owned()))
}

pub(super) fn build_trigger(d: &ScheduleFormDraft) -> FieldResult<ScheduledTaskTrigger> {
    let tz = non_empty(&d.timezone, "UTC").to_owned();
    let (field, kind) = match d.trigger_kind {
        TriggerKindChoice::Interval => (
            ScheduleField::Interval,
            match d.interval_minutes.trim().parse::<u64>().unwrap_or(0) {
                0 => Err("Enter a whole number of minutes, 1 or more".into()),
                m => m
                    .checked_mul(60_000)
                    .map(|every_ms| Kind::Interval(IntervalTrigger { every_ms }))
                    .ok_or_else(|| "Interval is too large".into()),
            },
        ),
        TriggerKindChoice::FixedTime => (ScheduleField::FixedTime, build_fixed_time(d, tz)),
        TriggerKindChoice::Cron => (
            ScheduleField::Cron,
            validate_cron_expression(&d.cron_expression).map(|expression| {
                Kind::Cron(CronTrigger {
                    expression,
                    timezone: tz,
                })
            }),
        ),
        TriggerKindChoice::Once => (ScheduleField::Once, build_once(&d.once_datetime)),
    };
    kind.map(|kind| ScheduledTaskTrigger { kind: Some(kind) })
        .map_err(|message| (field, message))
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

const TITLE_REQUIRED: &str = "Give the schedule a name";
const PROMPT_REQUIRED: &str = "Describe what should happen on each run";

/// Every field problem at once, so the form can show each one beside its input.
pub fn form_errors(d: &ScheduleFormDraft) -> Vec<(ScheduleField, String)> {
    [
        required(d, ScheduleField::Title, TITLE_REQUIRED).err(),
        required(d, ScheduleField::Prompt, PROMPT_REQUIRED).err(),
        build_trigger(d).err(),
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
            title: Some(required(d, ScheduleField::Title, TITLE_REQUIRED)?),
            prompt: Some(required(d, ScheduleField::Prompt, PROMPT_REQUIRED)?),
            trigger: Some(build_trigger(d)?),
            enabled: Some(true),
            fresh_session: Some(d.fresh_session),
            max_iterations: parse_max_runs(d)?,
            ..Default::default()
        })
    };
    build().map_err(|(_, message)| message)
}
