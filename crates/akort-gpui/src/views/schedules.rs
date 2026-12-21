use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};

use chrono::{DateTime, NaiveDateTime};
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, Global, InteractiveElement,
    IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div,
    px,
};

use crate::components::{
    any, danger_button, disabled_cta, heading, icon, mono, pill_chip, primary_button,
    secondary_button, section_label, text, title,
};
use crate::layout::{LayoutRects, MANAGEMENT_LIST_W};
use crate::session::{DesktopSession, SCHEDULE_CREATE_BUSY_KEY};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, AgentState, Token, size, type_px};
use crate::v1::{
    CronTrigger, FixedTimeTrigger, IntervalTrigger, OnceTrigger, ScheduledTask,
    ScheduledTaskRunStatus, ScheduledTaskTrigger, UpsertScheduledTaskRequest,
    scheduled_task_trigger::Kind,
};

type Cx<'a> = Context<'a, DesktopSession>;
type Labels = HashMap<String, String>;

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const FIELD_META: [(&str, &str); 8] = [
    ("schedules-form-title", "Daily triage or check"),
    ("schedules-form-interval", "15"),
    ("schedules-form-fixed-time", "09:00"),
    ("schedules-form-timezone", "UTC"),
    ("schedules-form-cron", "0 9 * * 1-5"),
    ("schedules-form-once", "YYYY-MM-DD HH:MM"),
    ("schedules-form-prompt", "Prompt to run on schedule"),
    ("schedules-form-max-iters", "Unlimited"),
];
const PRESETS: [(&str, &str); 5] = [
    ("1m", "1"),
    ("5m", "5"),
    ("15m", "15"),
    ("1h", "60"),
    ("24h", "1440"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus {
    Active,
    Paused,
    Completed,
    Failed,
}

impl ScheduleStatus {
    pub const fn spec(self) -> (&'static str, &'static str, Token, Token) {
        use AgentState as A;
        use theme::{DANGER, STATUS_BLUE, STATUS_POSITIVE, STATUS_RED, STATUS_WARN};
        match self {
            Self::Active => (
                "Active",
                "circle-check",
                STATUS_POSITIVE,
                A::Running.color(),
            ),
            Self::Paused => ("Paused", "pause", STATUS_WARN, A::NeedsYou.color()),
            Self::Completed => ("Completed", "check", STATUS_BLUE, A::Waiting.color()),
            Self::Failed => ("Failed", "circle-x", STATUS_RED, DANGER),
        }
    }
}

pub fn count_active_schedules(tasks: &BTreeMap<String, ScheduledTask>) -> usize {
    tasks.values().filter(|t| t.enabled).count()
}

pub fn schedule_status(task: &ScheduledTask) -> ScheduleStatus {
    if task.last_run_status == Some(ScheduledTaskRunStatus::Failed as i32) {
        return ScheduleStatus::Failed;
    }
    if task.enabled {
        return ScheduleStatus::Active;
    }
    let kind = task.trigger.as_ref().and_then(|t| t.kind.as_ref());
    let done = (matches!(kind, Some(Kind::Once(_))) && task.run_count > 0)
        || task
            .max_iterations
            .is_some_and(|m| m > 0 && task.run_count >= m);
    if done {
        ScheduleStatus::Completed
    } else {
        ScheduleStatus::Paused
    }
}

pub fn format_timestamp_ms(ms: Option<i64>) -> String {
    ms.and_then(DateTime::from_timestamp_millis).map_or_else(
        || "—".into(),
        |dt| dt.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

pub fn format_run_count(run_count: u32, max_iterations: Option<u32>) -> String {
    match max_iterations.filter(|&m| m > 0) {
        Some(max) => format!("{run_count} / {max}"),
        None if run_count == 1 => "1 run".into(),
        None => format!("{run_count} runs"),
    }
}

fn non_empty<'a>(raw: &'a str, fb: &'a str) -> &'a str {
    let t = raw.trim();
    if t.is_empty() { fb } else { t }
}

pub fn format_trigger_summary(trigger: Option<&ScheduledTaskTrigger>) -> String {
    match trigger.and_then(|t| t.kind.as_ref()) {
        None => "Unscheduled".into(),
        Some(Kind::Interval(i)) => match i.every_ms {
            ms if ms > 0 && ms.is_multiple_of(3_600_000) => format!("Every {} hr", ms / 3_600_000),
            ms if ms > 0 && ms.is_multiple_of(60_000) => format!("Every {} min", ms / 60_000),
            ms if ms >= 1_000 && ms.is_multiple_of(1_000) => format!("Every {} sec", ms / 1_000),
            ms => format!("Every {ms} ms"),
        },
        Some(Kind::FixedTime(ft)) => {
            let (t, tz) = (
                non_empty(&ft.time_of_day, "00:00"),
                non_empty(&ft.timezone, "UTC"),
            );
            let mut days: Vec<_> = ft
                .weekdays
                .iter()
                .map(|&d| d as usize)
                .filter(|&i| i < 7)
                .collect();
            days.sort_unstable();
            days.dedup();
            if days.is_empty() || days.len() == 7 {
                format!("Daily at {t} {tz}")
            } else {
                format!(
                    "{} at {t} {tz}",
                    days.into_iter()
                        .map(|d| WEEKDAYS[d])
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        Some(Kind::Cron(c)) => format!(
            "Cron: {} ({})",
            c.expression.trim(),
            non_empty(&c.timezone, "UTC")
        ),
        Some(Kind::Once(o)) => format!("Once: {}", format_timestamp_ms(Some(o.run_at_ms))),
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
    const ALL: [Self; 4] = [Self::Interval, Self::FixedTime, Self::Cron, Self::Once];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Interval => "Interval",
            Self::FixedTime => "Fixed time",
            Self::Cron => "Cron",
            Self::Once => "One-shot",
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

#[derive(Default)]
struct ScheduleInputSubscriptions(HashSet<(EntityId, EntityId)>);
impl Global for ScheduleInputSubscriptions {}

pub fn schedule_field_key(session_id: EntityId, idx: usize) -> String {
    format!("schedule:{}:{}", session_id.as_u64(), FIELD_META[idx].0)
}

fn schedule_draft_ref(d: &ScheduleFormDraft, idx: usize) -> &str {
    match idx {
        0 => &d.title,
        1 => &d.interval_minutes,
        2 => &d.fixed_time,
        3 => &d.timezone,
        4 => &d.cron_expression,
        5 => &d.once_datetime,
        6 => &d.prompt,
        _ => &d.max_iterations,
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
        return Err("Cron expression must have 5 ASCII fields".into());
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
    let e = "Time must use 24-hour HH:MM format";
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
        .map_err(|_| "One-shot date must use YYYY-MM-DD HH:MM (UTC)")?;
    Ok(Kind::Once(OnceTrigger { run_at_ms }))
}

pub fn build_upsert_request(
    d: &ScheduleFormDraft,
    fallback_project_id: Option<&str>,
    bound_mission_id: Option<&str>,
) -> Result<UpsertScheduledTaskRequest, String> {
    let title = trim_opt(Some(&d.title)).ok_or("Title is required")?;
    let prompt = trim_opt(Some(&d.prompt)).ok_or("Prompt is required")?;
    let tz = non_empty(&d.timezone, "UTC").to_owned();
    let kind = match d.trigger_kind {
        TriggerKindChoice::Interval => {
            let m = d.interval_minutes.trim().parse::<u64>().unwrap_or(0);
            if m < 1 {
                return Err("Interval must be at least 1 minute".into());
            }
            let every_ms = m.checked_mul(60_000).ok_or("Interval is too large")?;
            Kind::Interval(IntervalTrigger { every_ms })
        }
        TriggerKindChoice::FixedTime => build_fixed_time(d, tz)?,
        TriggerKindChoice::Cron => Kind::Cron(CronTrigger {
            expression: validate_cron_expression(&d.cron_expression)?,
            timezone: tz,
        }),
        TriggerKindChoice::Once => build_once(&d.once_datetime)?,
    };
    let max_iterations = match d.max_iterations.trim() {
        "" => None,
        s => Some(
            s.parse::<u32>()
                .ok()
                .filter(|&v| v >= 1)
                .ok_or("Max iterations must be a positive whole number")?,
        ),
    };
    Ok(UpsertScheduledTaskRequest {
        project_id: trim_opt(Some(&d.project_id)).or_else(|| trim_opt(fallback_project_id)),
        bound_mission_id: d
            .bind_current_thread
            .then(|| trim_opt(bound_mission_id))
            .flatten(),
        title: Some(title),
        prompt: Some(prompt),
        trigger: Some(ScheduledTaskTrigger { kind: Some(kind) }),
        enabled: Some(true),
        fresh_session: Some(d.fresh_session),
        max_iterations,
        ..Default::default()
    })
}

fn field_config(idx: usize) -> TextInputConfig {
    let ((_, ph), mono_f) = (FIELD_META[idx], matches!(idx, 1 | 2 | 4 | 5 | 7));
    let mut cfg = if idx == 6 {
        TextInputConfig::composer(ph)
    } else {
        TextInputConfig::single_line(ph)
    };
    if idx == 6 {
        (cfg.min_lines, cfg.max_lines, cfg.submit_on_enter) = (3, 6, false);
    }
    cfg.monospace = mono_f;
    cfg.font_size = if mono_f { size::MONO_LOG } else { size::CHROME };
    cfg.line_height = if mono_f { size::MONO_LOG_LINE } else { 18.0 };
    cfg
}

pub fn schedule_field_input(
    draft: &ScheduleFormDraft,
    idx: usize,
    cx: &mut Cx,
) -> Entity<TextInput> {
    let sid = cx.entity_id();
    let inp = input_for(&schedule_field_key(sid, idx), field_config(idx), cx);
    let subs = &mut cx.default_global::<ScheduleInputSubscriptions>().0;
    if subs.insert((sid, inp.entity_id())) {
        let init = schedule_draft_ref(draft, idx).to_owned();
        if !init.is_empty() {
            inp.update(cx, |i, cx| i.sync_external(&init, cx));
        }
        cx.subscribe(&inp, move |session, _, ev, cx| {
            if let TextInputEvent::Change(next) = ev {
                let next = next.clone();
                session.mutate_schedule_draft(|d| *field_mut(d, idx) = next, cx);
            }
        })
        .detach();
    }
    inp
}

fn field_mut(d: &mut ScheduleFormDraft, idx: usize) -> &mut String {
    match idx {
        0 => &mut d.title,
        1 => &mut d.interval_minutes,
        2 => &mut d.fixed_time,
        3 => &mut d.timezone,
        4 => &mut d.cron_expression,
        5 => &mut d.once_datetime,
        6 => &mut d.prompt,
        _ => &mut d.max_iterations,
    }
}

pub fn sync_schedule_form_inputs(draft: &ScheduleFormDraft, cx: &mut Cx) {
    let sid = cx.entity_id();
    for idx in 0..FIELD_META.len() {
        let inp = input_for(&schedule_field_key(sid, idx), field_config(idx), cx);
        let val = schedule_draft_ref(draft, idx).to_owned();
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

fn error_card(id: &'static str, font_size: f32, err: &str) -> AnyElement {
    any(card(10.0)
        .id(id)
        .bg(theme::STATUS_RED)
        .border_color(theme::DANGER)
        .child(
            row(8.0)
                .child(icon("circle-x", 14.0, theme::DANGER))
                .child(text(font_size, theme::DANGER, err.to_owned())),
        ))
}

fn row(g: f32) -> Div {
    div().flex().flex_row().items_center().gap(px(g))
}
fn col(g: f32) -> Div {
    div().flex().flex_col().gap(px(g))
}
fn wrap(g: f32, els: impl IntoIterator<Item = AnyElement>) -> Div {
    row(g).flex_wrap().children(els)
}
fn card(p: f32) -> Div {
    div()
        .p(px(p))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
}
fn scroll(id: &'static str, g: f32) -> Stateful<Div> {
    col(g)
        .id(id)
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .p(px(20.0))
}

fn click(
    el: Stateful<Div>,
    cx: &mut Cx,
    f: impl Fn(&mut DesktopSession, &mut Cx) + 'static,
) -> AnyElement {
    any(el.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| f(s, cx))))
}

fn chip(
    id: impl Into<SharedString>,
    lbl: impl Into<SharedString>,
    on: bool,
    cx: &mut Cx,
    f: impl Fn(&mut ScheduleFormDraft) + 'static,
) -> AnyElement {
    click(
        pill_chip(lbl, on).id(id.into()).cursor_pointer(),
        cx,
        move |s, cx| s.mutate_schedule_draft(&f, cx),
    )
}

fn status_pill(status: ScheduleStatus, bump: f32) -> Div {
    let (lbl, glyph, fill, col) = status.spec();
    row(4.0)
        .flex_none()
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(5.0))
        .bg(fill)
        .font_family(theme::FONT_SANS)
        .text_size(type_px(size::TRAY_LABEL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(col)
        .child(icon(glyph, 12.0, col))
        .child(lbl)
}

fn group(lbl: &'static str, bump: f32, ctrl: impl IntoElement) -> AnyElement {
    any(col(6.0)
        .child(text(size::CHROME_SMALL + bump, theme::MUTED, lbl).font_weight(FontWeight::MEDIUM))
        .child(ctrl))
}

fn inp_group(
    draft: &ScheduleFormDraft,
    lbl: &'static str,
    idx: usize,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let h = if idx == 6 { 80.0 } else { 34.0 };
    group(
        lbl,
        bump,
        div()
            .w_full()
            .min_h(px(h))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::INPUT_EDGE)
            .child(schedule_field_input(draft, idx, cx)),
    )
}

fn sec_click(
    id: &'static str,
    lbl: impl Into<SharedString>,
    cx: &mut Cx,
    f: impl Fn(&mut DesktopSession, &mut Cx) + 'static,
) -> AnyElement {
    click(secondary_button(id, lbl), cx, f)
}

pub fn render_schedules(s: &DesktopSession, layout: &LayoutRects, cx: &mut Cx) -> AnyElement {
    let (bump, master) = (layout.type_bump, layout.management_list.is_some());
    let list_w = layout.management_list.map_or(MANAGEMENT_LIST_W, |r| r.w);
    let (projects, labels) = project_catalog(s);
    let mut tasks: Vec<_> = s.snapshot.scheduled_tasks.values().collect();
    tasks.sort_by_key(|t| (!t.enabled, t.title.to_lowercase(), t.id.clone()));
    let active = count_active_schedules(&s.snapshot.scheduled_tasks);
    let sel = s
        .selected_schedule_id
        .as_deref()
        .and_then(|id| s.snapshot.scheduled_tasks.get(id))
        .or_else(|| master.then(|| tasks.first().copied()).flatten());

    let right = if s.schedule_form_open {
        render_form(s, &projects, bump, cx)
    } else if let Some(task) = sel {
        render_detail(s, task, &labels, bump, cx)
    } else if master {
        let sub = "Schedule interval, fixed-time, cron, or one-shot prompts.";
        let cta = sec_click("schedules-empty-create", "Create schedule", cx, |s, cx| {
            s.set_schedule_form_open(true, cx)
        });
        any(col(10.0)
            .items_center()
            .justify_center()
            .size_full()
            .p(px(24.0))
            .child(icon("clock", 28.0, theme::TERTIARY))
            .child(heading(size::HEADING + bump, "Automate recurring work"))
            .child(text(size::CHROME + bump, theme::MUTED, sub))
            .child(cta))
    } else {
        render_list(&tasks, None, &labels, layout.window.w, bump, cx)
    };

    let mut rcol = col(0.0).flex_1().min_w_0().h_full().bg(theme::BG);
    if !master && (s.schedule_form_open || sel.is_some()) {
        let back = sec_click("schedules-portrait-back", "All schedules", cx, |s, cx| {
            (s.schedule_form_open, s.selected_schedule_id) = (false, None);
            cx.notify();
        });
        rcol = rcol.child(row(8.0).px(px(16.0)).pt(px(12.0)).child(back));
    }
    let body = if master {
        let sel_id = sel.map(|t| t.id.as_str());
        let l = render_list(&tasks, sel_id, &labels, list_w, bump, cx);
        row(0.0)
            .items_stretch()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(l)
            .child(rcol.child(right))
    } else {
        rcol.child(right)
    };
    let next_open = !s.schedule_form_open;
    let cta_el = if next_open {
        primary_button("schedules-header-new", "New schedule")
    } else {
        secondary_button("schedules-header-cancel", "Close form")
    };
    let cta = click(cta_el, cx, move |s, cx| {
        s.set_schedule_form_open(next_open, cx)
    });
    let title_bar = row(10.0)
        .child(icon("clock", 16.0, theme::INK))
        .child(heading(size::HEADING + bump, "Schedules"))
        .child(pill_chip(format!("{active} active"), false));
    let hdr = row(10.0)
        .justify_between()
        .flex_none()
        .h(px(48.0))
        .px(px(16.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(title_bar)
        .child(cta);
    any(col(0.0).size_full().bg(theme::BG).child(hdr).child(body))
}

fn col_card(p: f32, g: f32) -> Div {
    card(p).flex().flex_col().gap(px(g))
}

fn render_task_row(
    t: &ScheduledTask,
    sel: bool,
    labels: &Labels,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let (sc, ss, sm, st, id) = (
        size::CHROME + bump,
        size::CHROME_SMALL + bump,
        size::MONO_COUNTER + bump,
        size::TRAY_LABEL + bump,
        t.id.clone(),
    );
    let top = row(6.0)
        .justify_between()
        .child(title(sc, t.title.clone()).min_w_0().truncate())
        .child(status_pill(schedule_status(t), bump));
    let next_s = format!("Next: {}", format_timestamp_ms(t.next_run_at_ms));
    let runs_s = format_run_count(t.run_count, t.max_iterations);
    let trig = text(ss, theme::BODY, format_trigger_summary(t.trigger.as_ref())).truncate();
    let (bg, edge) = if sel {
        (theme::RAISED, theme::PRIMARY)
    } else {
        (theme::PANEL, theme::CARD_EDGE)
    };
    let proj = labels
        .get(&t.project_id)
        .map_or(non_empty(&t.project_id, "Workspace"), String::as_str);
    let c = col_card(10.0, 6.0)
        .id(SharedString::from(format!("schedule-row-{}", t.id)))
        .bg(bg)
        .border_color(edge)
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .child(top)
        .child(trig)
        .child(
            row(6.0)
                .justify_between()
                .child(mono(sm, theme::TERTIARY, next_s))
                .child(mono(sm, theme::MUTED, runs_s)),
        )
        .child(text(st, theme::TERTIARY, proj.to_owned()));
    click(c, cx, move |s, cx| s.select_schedule(id.clone(), cx))
}

fn render_list(
    tasks: &[&ScheduledTask],
    sel_id: Option<&str>,
    labels: &Labels,
    w: f32,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let empty_msg = "Create a recurring or one-shot task to run automatically.";
    let rows: Vec<AnyElement> = if tasks.is_empty() {
        vec![any(col_card(14.0, 6.0)
            .child(title(size::CHROME + bump, "No schedules yet"))
            .child(text(
                size::CHROME_SMALL + bump,
                theme::MUTED,
                empty_msg,
            )))]
    } else {
        tasks
            .iter()
            .map(|t| render_task_row(t, sel_id == Some(t.id.as_str()), labels, bump, cx))
            .collect()
    };
    any(col(8.0)
        .id("schedules-master-list")
        .flex_none()
        .w(px(w))
        .h_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .overflow_y_scroll()
        .p(px(10.0))
        .children(rows))
}

fn render_detail(
    s: &DesktopSession,
    t: &ScheduledTask,
    labels: &Labels,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let sc = size::CHROME + bump;
    let tlbl = if t.enabled { "Pause" } else { "Resume" };
    let mut mode = match t.bound_mission_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => format!(
            "Bound to {}",
            s.snapshot.missions.get(id).map_or(id, |m| &m.title)
        ),
        None => "New thread".into(),
    };
    if t.fresh_session {
        mode.push_str(" · Fresh session");
    }
    let acts = if s.schedule_busy_ids.contains(&t.id) {
        let d = |id, l| any(disabled_cta(id, l, "Action in flight"));
        [
            d("schedule-toggle-busy", tlbl),
            d("schedule-run-busy", "Run now"),
            d("schedule-delete-busy", "Delete"),
        ]
    } else {
        let (tc, rid, did) = (t.clone(), t.id.clone(), t.id.clone());
        [
            sec_click("schedule-toggle-btn", tlbl, cx, move |s, cx| {
                s.toggle_scheduled_task_enabled(&tc, cx)
            }),
            sec_click("schedule-run-btn", "Run now", cx, move |s, cx| {
                s.run_scheduled_task_now(rid.clone(), cx)
            }),
            click(
                danger_button("schedule-delete-btn", "Delete"),
                cx,
                move |s, cx| s.delete_scheduled_task(did.clone(), cx),
            ),
        ]
    };
    let head = row(10.0)
        .child(heading(size::HEADING + bump, t.title.clone()))
        .child(status_pill(schedule_status(t), bump));
    let top = row(12.0)
        .flex_wrap()
        .justify_between()
        .child(head)
        .child(wrap(8.0, acts));
    let mut pane = scroll("schedules-detail-pane", 16.0).child(top);
    if let Some(err) = t.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
        pane = pane.child(error_card("schedule-detail-error", sc, err));
    }
    let cells = [
        ("TRIGGER", format_trigger_summary(t.trigger.as_ref())),
        ("NEXT RUN", format_timestamp_ms(t.next_run_at_ms)),
        ("LAST RUN", format_timestamp_ms(t.last_run_at_ms)),
        ("RUNS", format_run_count(t.run_count, t.max_iterations)),
        (
            "PROJECT",
            labels
                .get(&t.project_id)
                .map_or(non_empty(&t.project_id, "Workspace"), String::as_str)
                .to_owned(),
        ),
        ("SESSION", mode),
    ]
    .map(|(k, v)| {
        any(col(3.0)
            .min_w(px(160.0))
            .child(section_label(k))
            .child(text(sc, theme::INK, v)))
    });
    pane = pane.child(card(14.0).child(wrap(16.0, cells)));
    if let Some(mid) = t
        .last_run_mission_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    {
        let m_id = mid.to_owned();
        let lbl = s.snapshot.missions.get(mid).map_or_else(
            || "Open last run".into(),
            |m| format!("Open last run · {}", m.title),
        );
        pane = pane.child(row(8.0).child(sec_click(
            "schedule-open-last-run",
            lbl,
            cx,
            move |s, cx| s.select_mission(m_id.clone(), cx),
        )));
    }
    let body = card(14.0)
        .w_full()
        .child(text(sc, theme::BODY, t.prompt.clone()));
    any(pane.child(col(8.0).child(section_label("PROMPT")).child(body)))
}

fn fallback_project_id<'a>(
    s: &'a DesktopSession,
    projects: &'a [(String, String)],
) -> Option<&'a str> {
    s.active_mission()
        .map(|m| m.project_id.as_str())
        .filter(|id| !id.is_empty())
        .or_else(|| projects.first().map(|(id, _)| id.as_str()))
}

pub fn submit_schedule_form(s: &mut DesktopSession, cx: &mut Cx) {
    let (projects, _) = project_catalog(s);
    let fbp = fallback_project_id(s, &projects).map(str::to_owned);
    let bound = s.active_mission().map(|_| s.active_mission_id.clone());
    match build_upsert_request(&s.schedule_form_draft, fbp.as_deref(), bound.as_deref()) {
        Ok(req) => s.upsert_scheduled_task(req, "Schedule created", true, cx),
        Err(err) => {
            s.schedule_form_error = Some(err);
            cx.notify();
        }
    }
}

fn render_form(
    s: &DesktopSession,
    projects: &[(String, String)],
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let (d, am) = (&s.schedule_form_draft, s.active_mission());
    let fbp = fallback_project_id(s, projects);
    let selp = non_empty(&d.project_id, fbp.unwrap_or(""));
    let val = build_upsert_request(d, fbp, am.map(|_| s.active_mission_id.as_str()));
    let mut form = scroll("schedules-create-form", 14.0)
        .child(heading(size::HEADING + bump, "New schedule"))
        .child(inp_group(d, "Title", 0, bump, cx));
    if !projects.is_empty() {
        let chips = projects.iter().map(|(p, n)| {
            let pc = p.clone();
            chip(
                format!("schedule-proj-{p}"),
                n.clone(),
                selp == p.as_str(),
                cx,
                move |st| st.project_id = pc.clone(),
            )
        });
        form = form.child(group("Project", bump, wrap(6.0, chips)));
    }
    let kinds: Vec<_> = TriggerKindChoice::ALL
        .iter()
        .map(|&k| {
            chip(
                format!("schedule-kind-{k:?}"),
                k.label(),
                d.trigger_kind == k,
                cx,
                move |st| st.trigger_kind = k,
            )
        })
        .collect();
    let bind = match am {
        Some(m) => chip(
            "schedule-toggle-bind",
            format!("Bind to current thread ({})", m.title),
            d.bind_current_thread,
            cx,
            |st| st.bind_current_thread = !st.bind_current_thread,
        ),
        None => any(pill_chip("New thread", true).id("schedule-bind-new-thread")),
    };
    let fresh = chip(
        "schedule-toggle-fresh",
        "Fresh session",
        d.fresh_session,
        cx,
        |st| st.fresh_session = !st.fresh_session,
    );
    form = form
        .child(group("Trigger", bump, wrap(6.0, kinds)))
        .child(render_trigger_fields(d, bump, cx))
        .child(inp_group(d, "Prompt", 6, bump, cx))
        .child(group("Thread & session", bump, wrap(8.0, [bind, fresh])))
        .child(inp_group(d, "Max iterations (optional)", 7, bump, cx));
    if let Err(err) = &val {
        form = form.child(text(size::CHROME_SMALL + bump, theme::DANGER, err.clone()));
    }
    if let Some(err) = s.schedule_form_error.as_deref() {
        form = form.child(error_card(
            "schedule-form-error",
            size::CHROME_SMALL + bump,
            err,
        ));
    }
    let busy = s.schedule_busy_ids.contains(SCHEDULE_CREATE_BUSY_KEY);
    let submit = match val {
        Ok(_) if !busy => click(
            primary_button("schedule-submit-btn", "Create schedule"),
            cx,
            submit_schedule_form,
        ),
        Ok(_) => any(disabled_cta(
            "schedule-submit-busy",
            "Creating…",
            "Saving schedule",
        )),
        Err(r) => any(disabled_cta(
            "schedule-submit-disabled",
            "Create schedule",
            r,
        )),
    };
    let cancel = sec_click("schedule-cancel-btn", "Cancel", cx, |s, cx| {
        s.set_schedule_form_open(false, cx)
    });
    any(form.child(row(8.0).pt(px(4.0)).child(cancel).child(submit)))
}

fn render_trigger_fields(d: &ScheduleFormDraft, bump: f32, cx: &mut Cx) -> AnyElement {
    match d.trigger_kind {
        TriggerKindChoice::Interval => {
            let iv = schedule_field_input(d, 1, cx);
            let chips: Vec<_> = PRESETS
                .iter()
                .map(|&(l, m)| {
                    let iv_ref = iv.clone();
                    let id = SharedString::from(format!("schedule-preset-{l}"));
                    let b = pill_chip(l, d.interval_minutes.trim() == m)
                        .id(id)
                        .cursor_pointer();
                    click(b, cx, move |s, cx| {
                        s.mutate_schedule_draft(|st| st.interval_minutes = m.to_owned(), cx);
                        iv_ref.update(cx, |i, cx| i.sync_external(m, cx));
                    })
                })
                .collect();
            any(col(8.0)
                .child(inp_group(d, "Interval (minutes)", 1, bump, cx))
                .child(wrap(6.0, chips)))
        }
        TriggerKindChoice::FixedTime => {
            let days: Vec<_> = WEEKDAYS
                .iter()
                .enumerate()
                .map(|(i, &l)| {
                    chip(
                        format!("schedule-day-{i}"),
                        l,
                        d.fixed_weekdays[i],
                        cx,
                        move |st| st.fixed_weekdays[i] = !st.fixed_weekdays[i],
                    )
                })
                .collect();
            any(col(8.0)
                .child(inp_group(d, "Time of day (HH:MM)", 2, bump, cx))
                .child(group("Weekdays (empty = daily)", bump, wrap(6.0, days)))
                .child(inp_group(d, "Timezone", 3, bump, cx)))
        }
        TriggerKindChoice::Cron => any(col(8.0)
            .child(inp_group(d, "Cron expression (5 fields)", 4, bump, cx))
            .child(inp_group(d, "Timezone", 3, bump, cx))),
        TriggerKindChoice::Once => inp_group(d, "Run at (UTC)", 5, bump, cx),
    }
}
