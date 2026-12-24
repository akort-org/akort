//! Schedule wording, the form draft and the text inputs that show it.

use std::collections::{BTreeMap, HashMap, hash_map::Entry};

use chrono::DateTime;
use gpui::{Context, EntityId};

use crate::session::DesktopSession;
use crate::v1::{
    ScheduledTask, ScheduledTaskRunStatus, ScheduledTaskTrigger, scheduled_task_trigger::Kind,
};
use akort_ui_kit::components::Tone;
use akort_ui_kit::text_input::{TextInputConfig, input_for};
use akort_ui_kit::theme::size;

#[doc(hidden)]
pub type Cx<'a> = Context<'a, DesktopSession>;
#[doc(hidden)]
pub type Labels = HashMap<String, String>;

#[doc(hidden)]
pub const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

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

/// The daemon refuses to run or resume a schedule in this state.
fn is_exhausted(task: &ScheduledTask) -> bool {
    let kind = task.trigger.as_ref().and_then(|t| t.kind.as_ref());
    (matches!(kind, Some(Kind::Once(_))) && task.run_count >= 1)
        || task.max_iterations.is_some_and(|max| task.run_count >= max)
}

/// A one-off that ran, or a schedule that used up its runs.
pub fn is_finished(task: &ScheduledTask) -> bool {
    !task.enabled && is_exhausted(task)
}

/// Why "Run now" is unavailable.
pub fn run_blocked(task: &ScheduledTask) -> Option<&'static str> {
    is_exhausted(task).then_some("This schedule is complete. Create a new one to run it again")
}

/// Why a paused schedule cannot be switched back on.
pub fn resume_blocked(task: &ScheduledTask, now_ms: i64) -> Option<&'static str> {
    let kind = task.trigger.as_ref().and_then(|t| t.kind.as_ref());
    let missed = matches!(kind, Some(Kind::Once(once)) if once.run_at_ms <= now_ms);
    run_blocked(task).or_else(|| missed.then_some("Its time has passed. Create a new schedule"))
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
#[doc(hidden)]
pub fn format_short_ms(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(|dt| dt.format("%-d %b, %H:%M UTC").to_string())
}

pub fn format_run_count(run_count: u32, max_iterations: Option<u32>) -> String {
    match max_iterations.filter(|&m| m > 0) {
        Some(max) => format!("{run_count} / {max}"),
        None if run_count == 1 => "1 run".into(),
        None => format!("{run_count} runs"),
    }
}

#[doc(hidden)]
pub fn non_empty<'a>(raw: &'a str, fb: &'a str) -> &'a str {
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
    #[doc(hidden)]
    pub const ALL: [Self; 4] = [Self::Interval, Self::FixedTime, Self::Cron, Self::Once];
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
    #[doc(hidden)]
    pub const ALL: [Self; 8] = [
        Self::Title,
        Self::Interval,
        Self::FixedTime,
        Self::Timezone,
        Self::Cron,
        Self::Once,
        Self::Prompt,
        Self::MaxRuns,
    ];

    #[doc(hidden)]
    pub fn value(self, d: &ScheduleFormDraft) -> &str {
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

    #[doc(hidden)]
    pub fn value_mut(self, d: &mut ScheduleFormDraft) -> &mut String {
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

const FIELD_META: [(&str, &str); 8] = [
    ("schedules-form-title", "Morning triage"),
    ("schedules-form-interval", "15"),
    ("schedules-form-fixed-time", "09:00"),
    ("schedules-form-timezone", "UTC"),
    ("schedules-form-cron", "0 9 * * 1-5"),
    ("schedules-form-once", "2027-01-15 09:00"),
    (
        "schedules-form-prompt",
        "Review new issues and suggest an owner for each",
    ),
    ("schedules-form-max-iters", "No limit"),
];

pub fn schedule_field_key(session_id: EntityId, idx: usize) -> String {
    format!("schedule:{}:{}", session_id.as_u64(), FIELD_META[idx].0)
}

#[doc(hidden)]
pub fn field_config(idx: usize) -> TextInputConfig {
    let (field, placeholder) = (ScheduleField::ALL[idx], FIELD_META[idx].1);
    let mono = matches!(field, ScheduleField::Cron);
    let mut cfg = if field == ScheduleField::Prompt {
        TextInputConfig::composer(placeholder)
    } else {
        TextInputConfig::single_line(placeholder)
    };
    if field == ScheduleField::Prompt {
        (cfg.min_lines, cfg.max_lines, cfg.submit_on_enter) = (3, 8, false);
    }
    cfg.monospace = mono;
    cfg.font_size = if mono {
        size::MONO_LOG
    } else {
        size::NODE_TITLE
    };
    cfg.line_height = if mono { size::MONO_LOG_LINE } else { 18.0 };
    cfg
}

pub fn sync_schedule_form_inputs(draft: &ScheduleFormDraft, cx: &mut Cx) {
    let sid = cx.entity_id();
    for (idx, field) in ScheduleField::ALL.into_iter().enumerate() {
        let inp = input_for(&schedule_field_key(sid, idx), field_config(idx), cx);
        let val = field.value(draft).to_owned();
        inp.update(cx, |i, cx| i.sync_external(&val, cx));
    }
}

pub fn project_catalog(s: &DesktopSession) -> (Vec<(String, String)>, Labels) {
    let (mut list, mut labels) = (Vec::new(), HashMap::new());
    let mut add_if_absent = |id: String, name: String| {
        if !id.is_empty()
            && let Entry::Vacant(slot) = labels.entry(id.clone())
        {
            slot.insert(name.clone());
            list.push((id, name));
        }
    };
    for p in s.all_projects() {
        let id = p.r#ref.as_ref().map_or("", |r| r.id.trim()).to_owned();
        let name = non_empty(&p.name, &id).to_owned();
        add_if_absent(id, name);
    }
    for m in s.snapshot.missions.values() {
        let id = m.project_id.trim().to_owned();
        add_if_absent(id.clone(), id);
    }
    (list, labels)
}

#[cfg(test)]
mod tests {
    use super::format_short_ms;

    #[test]
    fn list_timestamps_name_their_timezone() {
        assert_eq!(
            format_short_ms(1_797_847_200_000).as_deref(),
            Some("21 Dec, 10:00 UTC")
        );
    }
}
