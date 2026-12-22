//! Home: what needs you and what is running, across every project.

mod composer;
mod pulse;
#[cfg(test)]
mod tests;
mod threads;
mod triage;

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, ClickEvent, Context, Div, EntityId, Global, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription, div, px,
};

use crate::components;
use crate::favicon_cache::{FaviconCache, FaviconSurface};
use crate::layout::{LayoutMode, LayoutRects};
use crate::session::DesktopSession;
use crate::theme;
use crate::views::needs_you;
use crate::views::onboarding;
use crate::views::sidebar::{ProjectGroup, grouped_projects};

pub use composer::{composer_error, composer_input, composer_project_id};
pub use pulse::{HostPulse, ProviderQuota, host_pulse, provider_quotas};
pub use threads::{
    MAX_THREADS_PER_PROJECT, ThreadState, filter_groups, order_groups, thread_state, thread_summary,
};
use triage::HomeRequests;
pub use triage::{MAX_TRIAGE_CARDS, relative_age, requests_for_project};

const PAGE_W: f32 = 1080.0;
const PAGE_PAD: f32 = 24.0;
const TWO_COLUMN_MIN: f32 = 900.0;
const GAP: f32 = 16.0;

#[derive(Default)]
struct HomeState {
    project_filter: Option<String>,
    composer_project: Option<String>,
    /// The project shown when the draft was typed, so a changing default cannot move it.
    draft_project: Option<String>,
    shared_checkout: bool,
    error: Option<String>,
    expanded_projects: HashSet<String>,
    input_sub: Option<(EntityId, Subscription)>,
}

#[derive(Default)]
struct HomeStore {
    sessions: HashMap<EntityId, HomeState>,
}

impl Global for HomeStore {}

fn state<'a>(cx: &'a mut Context<DesktopSession>) -> &'a mut HomeState {
    let session_id = cx.entity_id();
    cx.default_global::<HomeStore>()
        .sessions
        .entry(session_id)
        .or_default()
}

/// The selected filter, or `None` once its project is archived or gone.
pub fn live_filter<'a>(groups: &[ProjectGroup], selected: Option<&'a str>) -> Option<&'a str> {
    selected.filter(|id| groups.iter().any(|g| g.id == *id))
}

fn row() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}

fn col() -> Div {
    div().flex().flex_col().min_w_0()
}

/// Width left for the page column inside the management area.
fn content_width(layout: &LayoutRects) -> f32 {
    let area = layout.window.w - layout.rail.map_or(0.0, |r| r.w);
    (area - 2.0 * PAGE_PAD).min(PAGE_W)
}

fn is_two_column(layout: &LayoutRects) -> bool {
    layout.mode != LayoutMode::Portrait && content_width(layout) >= TWO_COLUMN_MIN
}

/// Fills the management area; the chrome already owns the "Home" title.
pub fn render_home(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    let _reader = crate::views::scale_counters::project_list_read_by(
        crate::views::scale_counters::Surface::Home,
    );
    cx.default_global::<FaviconCache>()
        .begin_render_pass(FaviconSurface::Page);
    let bump = layout.type_bump;
    let two_column = is_two_column(layout);
    let groups = grouped_projects(session, false).active;
    let selected = state(cx).project_filter.clone();
    let filter = live_filter(&groups, selected.as_deref());

    let mut page = components::page_column(PAGE_W + 2.0 * PAGE_PAD)
        .min_h_full()
        .p(px(PAGE_PAD))
        .gap(px(PAGE_PAD))
        .child(render_top_row(session, &groups, filter, bump, cx));

    page = page.children(needs_you::render_answer_outcomes(session, bump, cx));
    if groups.is_empty() {
        page = page.child(render_no_projects(session, cx));
    } else {
        page = page.child(composer::render_composer(session, &groups, layout, cx));
        let shown = filter_groups(&groups, filter);
        let HomeRequests { requests, asking } = HomeRequests::project(session, filter);
        if requests.is_empty() && shown.is_empty() {
            page = page.child(render_quiet_page(&groups, filter));
        } else {
            page = page.child(if requests.is_empty() {
                triage::render_caught_up(bump)
            } else {
                triage::render_triage(session, &groups, &requests, two_column, bump, cx)
            });
            if !shown.is_empty() {
                page = page.child(threads::render_threads(
                    session, shown, &asking, two_column, bump, cx,
                ));
            }
        }
    }

    div()
        .id("home-scroll")
        .size_full()
        .bg(theme::BG)
        .overflow_y_scroll()
        .child(page)
        .into_any_element()
}

fn render_top_row(
    session: &DesktopSession,
    groups: &[ProjectGroup],
    filter: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut pills = row().flex_1().flex_wrap().gap(px(6.0));
    if groups.len() > 1 {
        pills = pills.child(filter_pill("home-filter-all", "All", None, filter, cx));
        for group in groups {
            pills = pills.child(filter_pill(
                format!("home-filter-{}", group.id),
                group.name.clone(),
                Some(group.id.clone()),
                filter,
                cx,
            ));
        }
    }
    row()
        .items_start()
        .justify_between()
        .gap(px(12.0))
        .child(pills)
        .children(pulse::render_pulse(session, bump, cx))
        .into_any_element()
}

fn filter_pill(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    target: Option<String>,
    filter: Option<&str>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let id: SharedString = id.into();
    let selector = id.to_string();
    components::pill_chip(label, target.as_deref() == filter)
        .id(id)
        .debug_selector(move || selector)
        .cursor_pointer()
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            let st = state(cx);
            st.project_filter = target.clone();
            st.composer_project = None;
            st.draft_project = None;
            cx.notify();
        }))
        .into_any_element()
}

fn render_no_projects(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> AnyElement {
    if let (false, Some(error)) = (session.projects_loaded, &session.projects_error) {
        return components::empty_state("folder", "Couldn't load your projects", error.clone())
            .debug_selector(|| "home-projects-error".to_owned())
            .child(
                components::primary_button("home-projects-retry", "Retry")
                    .debug_selector(|| "home-projects-retry".to_owned())
                    .mt(px(8.0))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_projects(cx))),
            )
            .into_any_element();
    }
    if !session.projects_loaded {
        return components::empty_state(
            "folder",
            "Loading your projects",
            "They appear here as soon as this computer answers.",
        )
        .into_any_element();
    }
    components::empty_state(
        "folder",
        "Add your first project",
        "Pick a folder or repository, then start a thread in it.",
    )
    .child(
        components::primary_button("home-add-project", "Add project")
            .debug_selector(|| "home-add-project".to_owned())
            .mt(px(8.0))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                onboarding::open_create_project_flow(s, cx);
            })),
    )
    .into_any_element()
}

fn render_quiet_page(groups: &[ProjectGroup], filter: Option<&str>) -> AnyElement {
    let project = filter.and_then(|id| groups.iter().find(|g| g.id == id));
    let body = match project {
        Some(group) => format!("No threads in {} yet. Start one above.", group.name),
        None => "No threads yet. Start one above.".to_owned(),
    };
    components::empty_state("check", "You're all caught up", body).into_any_element()
}
