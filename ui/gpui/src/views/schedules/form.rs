//! The new-schedule form: what runs, when, and how.

use gpui::{Entity, FontWeight};

use super::model::WEEKDAYS;
use super::validate::{ScheduleField as F, build_trigger};
use super::*;
use crate::components::{card, disabled_cta, heading, input_shell, pill_chip, title};
use crate::session::SCHEDULE_CREATE_BUSY_KEY;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};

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
const PRESETS: [(&str, &str); 5] = [
    ("1m", "1"),
    ("5m", "5"),
    ("15m", "15"),
    ("1h", "60"),
    ("24h", "1440"),
];

#[derive(Default)]
struct ScheduleInputSubscriptions(HashSet<(EntityId, EntityId)>);
impl Global for ScheduleInputSubscriptions {}

pub fn schedule_field_key(session_id: EntityId, idx: usize) -> String {
    format!("schedule:{}:{}", session_id.as_u64(), FIELD_META[idx].0)
}

fn field_config(idx: usize) -> TextInputConfig {
    let (field, placeholder) = (F::ALL[idx], FIELD_META[idx].1);
    let mono = matches!(field, F::Cron);
    let mut cfg = if field == F::Prompt {
        TextInputConfig::composer(placeholder)
    } else {
        TextInputConfig::single_line(placeholder)
    };
    if field == F::Prompt {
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

pub fn schedule_field_input(
    draft: &ScheduleFormDraft,
    idx: usize,
    cx: &mut Cx,
) -> Entity<TextInput> {
    let sid = cx.entity_id();
    let field = F::ALL[idx];
    let inp = input_for(&schedule_field_key(sid, idx), field_config(idx), cx);
    let subs = &mut cx.default_global::<ScheduleInputSubscriptions>().0;
    if subs.insert((sid, inp.entity_id())) {
        let init = field.value(draft).to_owned();
        if !init.is_empty() {
            inp.update(cx, |i, cx| i.sync_external(&init, cx));
        }
        cx.subscribe(&inp, move |session, _, ev, cx| {
            if let TextInputEvent::Change(next) = ev {
                let next = next.clone();
                session.mutate_schedule_draft(|d| *field.value_mut(d) = next, cx);
            }
        })
        .detach();
    }
    inp
}

pub fn sync_schedule_form_inputs(draft: &ScheduleFormDraft, cx: &mut Cx) {
    let sid = cx.entity_id();
    for (idx, field) in F::ALL.into_iter().enumerate() {
        let inp = input_for(&schedule_field_key(sid, idx), field_config(idx), cx);
        let val = field.value(draft).to_owned();
        inp.update(cx, |i, cx| i.sync_external(&val, cx));
    }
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

/// The daemon only binds a schedule to a thread of the schedule's own project.
fn thread_conflict(s: &DesktopSession, projects: &[(String, String)]) -> Option<String> {
    let d = &s.schedule_form_draft;
    let mission = s.active_mission().filter(|_| d.bind_current_thread)?;
    let project = non_empty(
        &d.project_id,
        fallback_project_id(s, projects).unwrap_or(""),
    );
    (mission.project_id != project).then(|| {
        format!(
            "{} belongs to another project. Choose that project, or start a new thread for each run.",
            mission.title
        )
    })
}

pub fn submit_schedule_form(s: &mut DesktopSession, cx: &mut Cx) {
    let (projects, _) = project_catalog(s);
    s.schedules_ui.form_submitted = true;
    s.schedule_form_error = None;
    if thread_conflict(s, &projects).is_some() {
        cx.notify();
        return;
    }
    let fbp = fallback_project_id(s, &projects).map(str::to_owned);
    let bound = s.active_mission().map(|_| s.active_mission_id.clone());
    match build_upsert_request(&s.schedule_form_draft, fbp.as_deref(), bound.as_deref()) {
        Ok(req) => s.upsert_scheduled_task(req, "Schedule created", true, cx),
        Err(reason) => {
            tracing::debug!(%reason, "schedule form is incomplete");
            cx.notify();
        }
    }
}

struct Form<'a> {
    draft: &'a ScheduleFormDraft,
    errors: Vec<(F, String)>,
    submitted: bool,
    bump: f32,
}

impl Form<'_> {
    /// Empty fields stay quiet until the first submit.
    fn error(&self, field: F) -> Option<String> {
        let shown = self.submitted || !field.value(self.draft).trim().is_empty();
        self.errors
            .iter()
            .find(|(f, _)| *f == field && shown)
            .map(|(_, message)| message.clone())
    }

    fn label(&self, label: &'static str) -> Div {
        text(size::CHROME_SMALL + self.bump, theme::BODY, label).font_weight(FontWeight::MEDIUM)
    }

    fn input(&self, label: &'static str, field: F, cx: &mut Cx) -> Div {
        let error = self.error(field);
        let mut shell = input_shell().child(div().flex_1().min_w_0().child(schedule_field_input(
            self.draft,
            field as usize,
            cx,
        )));
        if field == F::Prompt {
            shell = shell.items_start().min_h(px(84.0)).py(px(10.0));
        }
        if error.is_some() {
            shell = shell.border_color(theme::DANGER);
        }
        col(6.0)
            .flex_1()
            .child(self.label(label))
            .child(shell)
            .children(error.map(|e| {
                text(size::CHROME_SMALL + self.bump, theme::DANGER, e)
                    .debug_selector(move || format!("schedule-error-{field:?}"))
            }))
    }

    fn switch_row(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        hint: &'static str,
        on: bool,
        cx: &mut Cx,
        flip: impl Fn(&mut ScheduleFormDraft) + 'static,
    ) -> AnyElement {
        let item = row(16.0)
            .id(id)
            .justify_between()
            .cursor_pointer()
            .child(
                col(2.0)
                    .flex_1()
                    .child(title(size::NODE_TITLE + self.bump, label).truncate())
                    .child(text(size::CHROME_SMALL + self.bump, theme::MUTED, hint)),
            )
            .child(switch_compact(on));
        click(item, cx, move |s, cx| s.mutate_schedule_draft(&flip, cx))
    }
}

fn section(label: &'static str, bump: f32) -> Div {
    card()
        .gap(px(16.0))
        .p(px(16.0))
        .child(title(size::NODE_TITLE + bump, label))
}

fn chip(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on: bool,
    cx: &mut Cx,
    f: impl Fn(&mut ScheduleFormDraft) + 'static,
) -> AnyElement {
    click(
        pill_chip(label, on).id(id.into()).cursor_pointer(),
        cx,
        move |s, cx| s.mutate_schedule_draft(&f, cx),
    )
}

pub(super) fn render_form(
    s: &DesktopSession,
    projects: &[(String, String)],
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let form = Form {
        draft: &s.schedule_form_draft,
        errors: form_errors(&s.schedule_form_draft),
        submitted: s.schedules_ui.form_submitted,
        bump,
    };
    let d = form.draft;

    let mut what = section("What to run", bump)
        .child(form.input("Name", F::Title, cx))
        .child(form.input("Prompt", F::Prompt, cx));
    if !projects.is_empty() {
        let fallback = fallback_project_id(s, projects).unwrap_or("");
        let selected = non_empty(&d.project_id, fallback);
        let chips: Vec<_> = projects
            .iter()
            .map(|(id, name)| {
                let pick = id.clone();
                chip(
                    format!("schedule-proj-{id}"),
                    name.clone(),
                    selected == id.as_str(),
                    cx,
                    move |d| d.project_id = pick.clone(),
                )
            })
            .collect();
        what = what.child(
            col(6.0)
                .child(form.label("Project"))
                .child(row(6.0).flex_wrap().children(chips)),
        );
    }

    let mut options = section("Options", bump);
    if let Some(mission) = s.active_mission() {
        options = options.child(form.switch_row(
            "schedule-toggle-bind",
            format!("Continue in {}", mission.title),
            "Off starts a new thread for each run.",
            d.bind_current_thread,
            cx,
            |d| d.bind_current_thread = !d.bind_current_thread,
        ));
    }
    options = options
        .child(form.switch_row(
            "schedule-toggle-fresh",
            "Start with a fresh session",
            "The agent does not remember earlier runs.",
            d.fresh_session,
            cx,
            |d| d.fresh_session = !d.fresh_session,
        ))
        .child(form.input("Stop after this many runs", F::MaxRuns, cx));

    let busy = s.schedule_busy_ids.contains(SCHEDULE_CREATE_BUSY_KEY);
    let submit = if busy {
        any(disabled_cta(
            "schedule-submit-busy",
            "Creating…",
            "Saving schedule",
        ))
    } else {
        click(
            primary_button("schedule-submit-btn", "Create schedule"),
            cx,
            submit_schedule_form,
        )
    };
    let cancel = click(
        secondary_button("schedule-cancel-btn", "Cancel"),
        cx,
        |s, cx| s.set_schedule_form_open(false, cx),
    );

    let mut content = col(16.0)
        .child(heading(size::HEADING + bump, "New schedule"))
        .child(what)
        .child(render_when(&form, cx))
        .child(options);
    let conflict = thread_conflict(s, projects).filter(|_| form.submitted);
    let rejected = s.schedule_form_error.clone();
    if let Some(err) = conflict.or(rejected.filter(|_| form.errors.is_empty())) {
        content = content.child(error_note("schedule-form-error", bump, &err));
    }
    pane(
        "schedules-create-form",
        content.child(row(8.0).justify_end().child(cancel).child(submit)),
    )
}

fn render_when(form: &Form<'_>, cx: &mut Cx) -> Div {
    let (d, bump) = (form.draft, form.bump);
    let kinds: Vec<_> = TriggerKindChoice::ALL
        .into_iter()
        .map(|kind| {
            let item = segment(
                SharedString::from(format!("schedule-kind-{kind:?}")),
                kind.label(),
                d.trigger_kind == kind,
            );
            click(item, cx, move |s, cx| {
                s.mutate_schedule_draft(|d| d.trigger_kind = kind, cx)
            })
        })
        .collect();
    let preview = build_trigger(d).ok();
    let (tint, line) = match &preview {
        Some(trigger) => (theme::INK, format_trigger_summary(Some(trigger))),
        None => (
            theme::TERTIARY,
            "Finish the fields above to see when it runs".to_owned(),
        ),
    };
    section("When to run", bump)
        .child(row(0.0).child(segmented(kinds)))
        .child(render_trigger_fields(form, cx))
        .child(
            row(8.0)
                .px(px(12.0))
                .min_h(px(36.0))
                .rounded(px(radius::INPUT))
                .bg(theme::RAISED)
                .child(icon("clock", 14.0, theme::MUTED))
                .child(
                    text(size::NODE_TITLE + bump, tint, line)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                ),
        )
}

fn render_trigger_fields(form: &Form<'_>, cx: &mut Cx) -> Div {
    let d = form.draft;
    let pair = || row(12.0).items_start();
    match d.trigger_kind {
        TriggerKindChoice::Interval => {
            let input = schedule_field_input(d, F::Interval as usize, cx);
            let chips: Vec<_> = PRESETS
                .iter()
                .map(|&(label, minutes)| {
                    let input = input.clone();
                    let item = pill_chip(label, d.interval_minutes.trim() == minutes)
                        .id(SharedString::from(format!("schedule-preset-{label}")))
                        .cursor_pointer();
                    click(item, cx, move |s, cx| {
                        s.mutate_schedule_draft(|d| d.interval_minutes = minutes.to_owned(), cx);
                        input.update(cx, |i, cx| i.sync_external(minutes, cx));
                    })
                })
                .collect();
            col(8.0)
                .child(form.input("Minutes between runs", F::Interval, cx))
                .child(row(6.0).flex_wrap().children(chips))
        }
        TriggerKindChoice::FixedTime => {
            let days: Vec<_> = WEEKDAYS
                .iter()
                .enumerate()
                .map(|(i, &label)| {
                    chip(
                        format!("schedule-day-{i}"),
                        label,
                        d.fixed_weekdays[i],
                        cx,
                        move |d| d.fixed_weekdays[i] = !d.fixed_weekdays[i],
                    )
                })
                .collect();
            col(16.0)
                .child(
                    pair()
                        .child(form.input("Time", F::FixedTime, cx))
                        .child(form.input("Timezone", F::Timezone, cx)),
                )
                .child(
                    col(6.0)
                        .child(form.label("Days (none selected means every day)"))
                        .child(row(6.0).flex_wrap().children(days)),
                )
        }
        TriggerKindChoice::Cron => pair()
            .child(form.input("Cron expression", F::Cron, cx))
            .child(form.input("Timezone", F::Timezone, cx)),
        TriggerKindChoice::Once => col(0.0).child(form.input("Date and time (UTC)", F::Once, cx)),
    }
}
