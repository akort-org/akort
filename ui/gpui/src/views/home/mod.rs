//! Home: what needs you and what is running, across every project.

mod cards;
mod composer;
mod pulse;
mod rows;
#[cfg(test)]
mod rows_tests;
#[cfg(test)]
mod tests;
mod threads;
mod triage;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, EntityId, Focusable as _, Global, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription,
    div, px,
};

use crate::v1;
use crate::views::overlays::ThreadMode;
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutMode, LayoutRects};
use akort_ui_kit::theme;
use akort_ui_session::favicon_cache::{FaviconCache, FaviconSurface};
use akort_ui_session::project_index::{ProjectIndex, project_index};
use akort_ui_session::projects_cache;
use akort_ui_session::session::DesktopSession;
use akort_ui_work::needs_you;

use cards::Cards;
pub use composer::{composer_error, composer_input, composer_project_id};
pub use pulse::{HostPulse, ProviderQuota, host_pulse, provider_quotas};
use rows::{Head, HomeList, Row, Rows, page_row};
pub use threads::{MAX_THREADS_PER_PROJECT, ThreadState, thread_state, thread_summary};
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
    thread_mode: ThreadMode,
    error: Option<String>,
    expanded_projects: Rc<HashSet<String>>,
    cards: Option<Rc<Cards>>,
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
fn live_filter<'a>(index: &ProjectIndex, selected: Option<&'a str>) -> Option<&'a str> {
    selected.filter(|id| index.active.iter().any(|p| p.project.id == *id))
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

fn page_column() -> Div {
    components::page_column(PAGE_W + 2.0 * PAGE_PAD).px(px(PAGE_PAD))
}

/// Everything the rows of one frame are built from.
struct HomePage {
    layout: LayoutRects,
    filter: Option<String>,
    rows: Rows,
    /// The requests shown as cards, and how many there are.
    requests: Vec<v1::OwnerRequest>,
    request_count: usize,
}

impl HomePage {
    fn of(
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> Self {
        let index = project_index(session);
        let state = state(cx);
        let filter = live_filter(&index, state.project_filter.as_deref()).map(str::to_owned);
        let HomeRequests { requests, asking } = HomeRequests::project(session, filter.as_deref());
        let cards = Cards::refresh(
            state.cards.take(),
            index,
            filter.as_deref(),
            &asking,
            session,
        );
        state.cards = Some(Rc::clone(&cards));

        let has_projects = !cards.index.active.is_empty();
        let has_threads = !cards.projects().is_empty();
        let heads = [
            (Head::Top, true),
            (Head::Outcomes, !session.answer_outcomes().is_empty()),
            (Head::Composer, has_projects),
            (
                Head::Requests,
                has_projects && (has_threads || !requests.is_empty()),
            ),
            (Head::Threads, has_threads),
        ];
        Self {
            layout: *layout,
            filter,
            rows: Rows {
                heads: heads
                    .into_iter()
                    .filter_map(|(head, shown)| shown.then_some(head))
                    .collect(),
                cards,
                two_column: is_two_column(layout),
                expanded: Rc::clone(&state.expanded_projects),
                bump: layout.type_bump,
            },
            request_count: requests.len(),
            requests: requests
                .into_iter()
                .take(MAX_TRIAGE_CARDS)
                .cloned()
                .collect(),
        }
    }

    fn render_head(
        &self,
        head: Head,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let bump = self.rows.bump;
        let index = &*self.rows.cards.index;
        match head {
            Head::Top => render_top_row(session, index, self.filter.as_deref(), bump, cx),
            Head::Outcomes => col()
                .gap(px(PAGE_PAD))
                .children(needs_you::render_answer_outcomes(session, bump, cx))
                .into_any_element(),
            Head::Composer => composer::render_composer(session, index, &self.layout, cx),
            Head::Requests if self.requests.is_empty() => triage::render_caught_up(bump),
            Head::Requests => triage::render_triage(
                session,
                index,
                &self.requests,
                self.request_count,
                self.rows.two_column,
                bump,
                cx,
            ),
            Head::Threads => threads::render_threads_header(self.rows.cards.thread_count),
        }
    }

    fn render_row(
        &self,
        ix: usize,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        match self.rows.at(ix) {
            Row::Head(head) => page_row(PAGE_PAD, self.render_head(head, session, cx)),
            Row::Cards { projects, half } => page_row(
                GAP,
                threads::render_card_row(session, &self.rows, projects, half, cx),
            ),
            Row::End => div().h(px(PAGE_PAD)).into_any_element(),
        }
    }

    /// The page without requests or threads: a few blocks, the last one filling the rest.
    fn render_quiet(
        &self,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let index = &*self.rows.cards.index;
        let mut page = page_column()
            .min_h_full()
            .py(px(PAGE_PAD))
            .gap(px(PAGE_PAD));
        for head in &self.rows.heads {
            page = page.child(self.render_head(*head, session, cx));
        }
        page.child(if index.active.is_empty() {
            render_no_projects(session, cx)
        } else {
            render_quiet_page(index, self.filter.as_deref())
        })
        .into_any_element()
    }
}

/// Fills the management area; the chrome already owns the "Home" title.
pub fn render_home(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    let _reader = akort_ui_kit::scale_counters::project_list_read_by(
        akort_ui_kit::scale_counters::Surface::Home,
    );
    cx.default_global::<FaviconCache>()
        .begin_render_pass(FaviconSurface::Page);
    let page = HomePage::of(session, layout, cx);
    let composer = composer_input(cx).focus_handle(cx);
    let has_composer = page.rows.heads.contains(&Head::Composer);
    let arrival = has_composer
        .then(|| composer::focus_on_arrival(composer.clone(), !session.home_owns_input()));
    let root = div()
        .id("home-scroll")
        .relative()
        .size_full()
        .bg(theme::BG)
        .children(arrival);
    if !page.rows.heads.contains(&Head::Requests) {
        return root
            .overflow_y_scroll()
            .child(page.render_quiet(session, cx))
            .into_any_element();
    }
    root.child(HomeList {
        page: Rc::new(page),
        composer,
        session: cx.entity(),
    })
    .into_any_element()
}

fn render_top_row(
    session: &DesktopSession,
    index: &ProjectIndex,
    filter: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut pills = row().flex_1().flex_wrap().gap(px(6.0));
    if index.active.len() > 1 {
        pills = pills.child(filter_pill("home-filter-all", "All", None, filter, cx));
        for threads in &index.active {
            let project = &threads.project;
            pills = pills.child(filter_pill(
                format!("home-filter-{}", project.id),
                project.name.clone(),
                Some(project.id.clone()),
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
        row()
            .flex_wrap()
            .justify_center()
            .gap(px(8.0))
            .mt(px(8.0))
            .child(
                components::primary_button("home-add-project", "Add project")
                    .debug_selector(|| "home-add-project".to_owned())
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        projects_cache::open_create_project_flow(s, cx);
                    })),
            )
            .child(
                components::secondary_button("home-set-up-akort", "Set up Akort")
                    .debug_selector(|| "home-set-up-akort".to_owned())
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_up_akort(cx))),
            ),
    )
    .into_any_element()
}

fn render_quiet_page(index: &ProjectIndex, filter: Option<&str>) -> AnyElement {
    let project = filter.and_then(|id| {
        let mut projects = index.active.iter().map(|threads| &threads.project);
        projects.find(|project| project.id == id)
    });
    let body = match project {
        Some(project) => format!("No threads in {} yet. Start one above.", project.name),
        None => "No threads yet. Start one above.".to_owned(),
    };
    components::empty_state("check", "You're all caught up", body).into_any_element()
}
