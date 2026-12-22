//! Schedules: prompts that run by themselves, as a list with one open detail or form.

mod detail;
mod form;
mod list;
mod model;
mod validate;

use std::collections::{HashMap, HashSet, hash_map::Entry};

use gpui::{
    AnyElement, ClickEvent, Context, Div, EntityId, Global, InteractiveElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use crate::components::{
    Tone, any, count_pill, empty_state, icon, primary_button, secondary_button, segment, segmented,
    state_pill, text,
};
use crate::layout::LayoutRects;
use crate::session::DesktopSession;
use crate::theme::{self, radius, size};
use crate::v1::ScheduledTask;

pub use form::{
    schedule_field_input, schedule_field_key, submit_schedule_form, sync_schedule_form_inputs,
};
use model::non_empty;
pub use model::{
    ScheduleFormDraft, ScheduleStatus, TriggerKindChoice, count_active_schedules, format_run_count,
    format_timestamp_ms, format_trigger_summary, is_finished, resume_blocked, run_blocked,
    schedule_status,
};
pub use validate::{ScheduleField, build_upsert_request, form_errors};

type Cx<'a> = Context<'a, DesktopSession>;
type Labels = HashMap<String, String>;

const LIST_W: f32 = 340.0;
const DETAIL_W: f32 = 736.0;
const PAD: f32 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Filter {
    #[default]
    All,
    Active,
    Paused,
    Finished,
}

impl Filter {
    const EACH: [(Self, &'static str, &'static str); 4] = [
        (Self::All, "All", "schedules-filter-all"),
        (Self::Active, "Active", "schedules-filter-active"),
        (Self::Paused, "Paused", "schedules-filter-paused"),
        (Self::Finished, "Completed", "schedules-filter-completed"),
    ];

    fn keeps(self, task: &ScheduledTask) -> bool {
        match self {
            Self::All => true,
            Self::Active => task.enabled,
            Self::Paused => !task.enabled && !is_finished(task),
            Self::Finished => is_finished(task),
        }
    }
}

#[derive(Default)]
struct Filters(HashMap<EntityId, Filter>);
impl Global for Filters {}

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

fn project_name<'a>(task: &'a ScheduledTask, labels: &'a Labels) -> &'a str {
    labels
        .get(&task.project_id)
        .map_or(non_empty(&task.project_id, "No project"), String::as_str)
}

fn row(gap: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(gap))
}

fn col(gap: f32) -> Div {
    div().flex().flex_col().min_w_0().gap(px(gap))
}

fn click(
    el: Stateful<Div>,
    cx: &mut Cx,
    f: impl Fn(&mut DesktopSession, &mut Cx) + 'static,
) -> AnyElement {
    any(el.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| f(s, cx))))
}

/// The track and knob of an on/off switch; the caller adds the id and handler.
fn switch(on: bool) -> Div {
    let (track, knob) = if on {
        (theme::PRIMARY, theme::ON_PRIMARY)
    } else {
        (theme::SURFACE_ACTIVE, theme::MUTED)
    };
    let base = div()
        .flex()
        .flex_none()
        .items_center()
        .w(px(32.0))
        .h(px(18.0))
        .p(px(2.0))
        .rounded(px(radius::PILL))
        .bg(track);
    if on { base.justify_end() } else { base }
        .child(div().size(px(14.0)).rounded(px(radius::PILL)).bg(knob))
}

fn enabled_switch(
    id: impl Into<SharedString>,
    s: &DesktopSession,
    task: &ScheduledTask,
    cx: &mut Cx,
) -> AnyElement {
    let id = id.into();
    let selector = id.clone();
    let base = switch(task.enabled)
        .id(id)
        .debug_selector(move || selector.to_string());
    if s.schedule_busy_ids.contains(&task.id) {
        return any(base.opacity(0.5).cursor_not_allowed());
    }
    let blocked = resume_blocked(task, chrono::Utc::now().timestamp_millis());
    if let Some(reason) = blocked.filter(|_| !task.enabled) {
        return any(base
            .opacity(0.5)
            .cursor_not_allowed()
            .tooltip(crate::components::text_tooltip(reason)));
    }
    let hint = if task.enabled { "Pause" } else { "Resume" };
    let task = task.clone();
    any(base
        .cursor_pointer()
        .tooltip(crate::components::text_tooltip(hint))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            s.toggle_scheduled_task_enabled(&task, cx);
        })))
}

fn status_pill(task: &ScheduledTask) -> Div {
    let (label, tone) = schedule_status(task).spec();
    state_pill(label, tone.fg(), tone.fill())
}

fn error_note(id: &'static str, bump: f32, err: &str) -> AnyElement {
    any(row(8.0)
        .id(id)
        .p(px(12.0))
        .rounded(px(radius::INPUT))
        .bg(theme::STATUS_RED)
        .child(icon("circle-x", 14.0, theme::DANGER))
        .child(
            text(size::CHROME + bump, theme::DANGER, err.to_owned())
                .flex_1()
                .min_w_0(),
        ))
}

fn new_button(id: &'static str, cx: &mut Cx) -> AnyElement {
    click(
        primary_button(id, "New schedule").flex_none(),
        cx,
        |s, cx| s.set_schedule_form_open(true, cx),
    )
}

/// A scrolling pane whose content sits in a centred reading column.
fn pane(id: &'static str, content: Div) -> AnyElement {
    any(div()
        .id(id)
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .overflow_y_scroll()
        .child(
            crate::components::page_column(DETAIL_W + 2.0 * PAD)
                .p(px(PAD))
                .child(content),
        ))
}

pub fn render_schedules(s: &DesktopSession, layout: &LayoutRects, cx: &mut Cx) -> AnyElement {
    let (bump, master) = (layout.type_bump, layout.management_list.is_some());
    let page = col(0.0).size_full().bg(theme::BG);
    let (projects, labels) = project_catalog(s);
    let tasks = &s.snapshot.scheduled_tasks;
    if tasks.is_empty() {
        return any(page.child(if s.schedule_form_open {
            form::render_form(s, &projects, bump, cx)
        } else if s.scheduled_tasks_live_synced() {
            any(empty_state(
                "clock",
                "Put routine work on a schedule",
                "A schedule sends a prompt to an agent by itself, once or on repeat.",
            )
            .child(
                div()
                    .pt(px(8.0))
                    .child(new_button("schedules-empty-create", cx)),
            ))
        } else if let Some(reason) = &s.schedules_ui.list_error {
            let retry = secondary_button("schedules-retry", "Retry")
                .debug_selector(|| "schedules-retry".to_owned());
            any(
                empty_state("circle-x", "Schedules could not be loaded", reason.clone()).child(
                    div().pt(px(8.0)).child(click(retry, cx, |s, cx| {
                        s.refresh_scheduled_tasks(None, cx)
                    })),
                ),
            )
        } else {
            any(empty_state(
                "clock",
                "Loading schedules",
                "They appear here as soon as this computer answers.",
            ))
        }));
    }

    let session_id = cx.entity_id();
    let filter = cx
        .default_global::<Filters>()
        .0
        .get(&session_id)
        .copied()
        .unwrap_or_default();
    let mut shown: Vec<_> = tasks.values().filter(|t| filter.keeps(t)).collect();
    shown.sort_by_key(|t| {
        (
            !t.enabled,
            is_finished(t),
            t.title.to_lowercase(),
            t.id.clone(),
        )
    });
    let selected = s
        .selected_schedule_id
        .as_deref()
        .and_then(|id| tasks.get(id))
        .or_else(|| master.then(|| shown.first().copied()).flatten());
    let selected_id = selected
        .filter(|_| !s.schedule_form_open)
        .map(|t| t.id.as_str());

    let open = if s.schedule_form_open {
        Some(form::render_form(s, &projects, bump, cx))
    } else {
        selected.map(|task| detail::render_detail(s, task, &labels, bump, cx))
    };
    let toolbar = render_toolbar(s, master, open.is_some(), filter, cx);
    let page = page.child(toolbar);
    if !master {
        return any(page.child(
            open.unwrap_or_else(|| list::render_list(s, &shown, None, &labels, None, bump, cx)),
        ));
    }
    let list = list::render_list(s, &shown, selected_id, &labels, Some(LIST_W), bump, cx);
    any(page.child(
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(list)
            .child(open.unwrap_or_else(|| {
                any(empty_state(
                    "clock",
                    "Nothing selected",
                    "Pick a schedule to see when it runs and what it does.",
                ))
            })),
    ))
}

fn render_toolbar(
    s: &DesktopSession,
    master: bool,
    has_open_pane: bool,
    filter: Filter,
    cx: &mut Cx,
) -> AnyElement {
    let mut bar = row(12.0)
        .flex_none()
        .justify_between()
        .h(px(48.0))
        .px(px(16.0))
        .border_b_1()
        .border_color(theme::HAIRLINE);
    if !master && has_open_pane {
        let back = crate::components::ghost_button("schedules-portrait-back", "All schedules");
        bar = bar.child(click(back, cx, |s, cx| {
            (s.schedule_form_open, s.selected_schedule_id) = (false, None);
            cx.notify();
        }));
    } else {
        let tasks = &s.snapshot.scheduled_tasks;
        let items: Vec<_> = Filter::EACH
            .into_iter()
            .map(|(value, label, id)| {
                let count = tasks.values().filter(|t| value.keeps(t)).count();
                let item = segment(id, label, value == filter)
                    .child(count_pill(count, Tone::Neutral).h(px(16.0)));
                click(item, cx, move |_, cx| {
                    let session_id = cx.entity_id();
                    cx.default_global::<Filters>().0.insert(session_id, value);
                    cx.notify();
                })
            })
            .collect();
        bar = bar.child(segmented(items));
    }
    if !s.schedule_form_open {
        bar = bar.child(new_button("schedules-header-new", cx));
    }
    any(bar)
}
