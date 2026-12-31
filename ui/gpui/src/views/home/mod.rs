//! The Command Center page: what needs you, what runs and what happened, in every project or in one.

mod cards;
mod composer;
mod exposure;
#[cfg(test)]
mod page_tests;
mod pulse;
mod recent;
mod rows;
#[cfg(test)]
mod rows_tests;
#[cfg(test)]
mod tests;
mod threads;
mod triage;
mod work;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, EntityId, Focusable as _, Global,
    InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, point, px,
};

use crate::views::command_center::arming::Arming;
use crate::views::command_center::exposure::ExposureFrame;
use crate::views::command_center::rows::{RECENT_COLUMN_MIN_MAIN_W, RECENT_COLUMN_W};
use crate::views::overlays::ThreadMode;
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutMode, LayoutRects};
use akort_ui_kit::repaint;
use akort_ui_kit::theme;
use akort_ui_session::command_center::{OngoingItem, PulseCache, needs_items};
use akort_ui_session::favicon_cache::{FaviconCache, FaviconSurface};
use akort_ui_session::project_index::{ProjectIndex, project_index};
use akort_ui_session::session::{CommandCenterView, DesktopSession};
use akort_ui_session::worktree_offer::WorktreeForm;
use akort_ui_work::needs_you;

use cards::Cards;
pub use composer::{composer_error, composer_input, composer_project_id};
pub use exposure::PageReporter;
use exposure::{PageExposure, Part};
pub use pulse::{HostPulse, ProviderQuota, host_pulse, provider_quotas};
use rows::{Head, HomeList, Row, Rows, page_row};
pub use threads::{MAX_THREADS_PER_PROJECT, ThreadState, thread_state, thread_summary};
use triage::Need;
pub use triage::{MAX_TRIAGE_CARDS, requests_for_project};

const PAGE_W: f32 = 912.0;
const PAGE_PAD: f32 = 24.0;
const TWO_COLUMN_MIN: f32 = 900.0;
const GAP: f32 = 16.0;

#[derive(Default)]
struct HomeState {
    composer_project: Option<String>,
    /// The project shown when the draft was typed, so a changing default cannot move it.
    draft_project: Option<String>,
    worktree: WorktreeForm,
    thread_mode: ThreadMode,
    error: Option<String>,
    expanded_projects: Rc<HashSet<String>>,
    cards: Option<Rc<Cards>>,
    input_sub: Option<(EntityId, Subscription)>,
    /// The scroll area of Overview; its virtual list scrolls inside of it.
    overview_scroll: ScrollHandle,
    pinned_scroll: ScrollHandle,
    /// Overview goes to the top when it is drawn next.
    to_top: bool,
    pulse: PulseCache,
    recent: recent::RecentState,
    exposure: PageExposure,
    arming: Arming,
    /// Element id of the row under the pointer.
    hovered: Option<String>,
}

#[derive(Default)]
struct HomeStore {
    sessions: HashMap<EntityId, HomeState>,
}

impl Global for HomeStore {}

fn page_state(session: EntityId, cx: &mut App) -> &mut HomeState {
    let store = cx.default_global::<HomeStore>();
    store.sessions.entry(session).or_default()
}

fn state<'a>(cx: &'a mut Context<DesktopSession>) -> &'a mut HomeState {
    let session = cx.entity_id();
    page_state(session, cx)
}

/// Shows the top of Overview, wherever it was scrolled to.
pub fn scroll_to_top(cx: &mut Context<DesktopSession>) {
    state(cx).to_top = true;
    cx.notify();
}

/// The selected filter, or `None` once its project is archived or gone.
fn live_filter<'a>(index: &ProjectIndex, selected: Option<&'a str>) -> Option<&'a str> {
    selected.filter(|id| index.active.iter().any(|p| p.project.id == *id))
}

/// The one way to change the filter on the page. The composer follows it, and so do all lists.
fn select_project(
    session: &mut DesktopSession,
    project: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    session.center.project = project;
    let page = state(cx);
    page.composer_project = None;
    page.draft_project = None;
    page.recent.scroll_to_top();
    cx.notify();
}

/// Shows all projects again once the filtered one is gone; the composer keeps asking for a project.
fn drop_dead_filter(
    session: &DesktopSession,
    index: &ProjectIndex,
    cx: &mut Context<DesktopSession>,
) {
    let selected = session.center.project.as_deref();
    if !session.projects_loaded || live_filter(index, selected) == selected {
        return;
    }
    let gone = session.center.project.clone();
    let session = cx.weak_entity();
    cx.defer(move |cx| {
        session
            .update(cx, |session, cx| {
                if session.center.project != gone {
                    return;
                }
                let name = gone
                    .as_ref()
                    .and_then(|id| session.snapshot.projects.get(id))
                    .map_or("This project", |project| project.name.as_str());
                let detail = format!("{name} is archived or was removed.");
                select_project(session, None, cx);
                state(cx).composer_project = gone;
                session.push_info_toast("Showing all projects", Some(detail.into()), cx);
            })
            .ok();
    });
}

fn row() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}

fn col() -> Div {
    div().flex().flex_col().min_w_0()
}

fn main_width(layout: &LayoutRects) -> f32 {
    layout.window.w - layout.rail.map_or(0.0, |r| r.w)
}

/// Whether Overview has room for Recent beside it.
fn has_recent_column(layout: &LayoutRects) -> bool {
    main_width(layout) >= RECENT_COLUMN_MIN_MAIN_W
}

/// Width left for the page column of Overview.
fn content_width(layout: &LayoutRects) -> f32 {
    let recent = if has_recent_column(layout) {
        RECENT_COLUMN_W
    } else {
        0.0
    };
    (main_width(layout) - recent - 2.0 * PAGE_PAD).min(PAGE_W)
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
    /// What needs the owner, as far as it is shown as cards, and how much there is.
    needs: Vec<Need>,
    needs_count: usize,
    jobs: Vec<OngoingItem>,
    exposure: ExposureFrame,
    /// The session's `overview_scroll`.
    scroll: ScrollHandle,
    to_top: bool,
}

impl HomePage {
    fn of(
        session: &DesktopSession,
        layout: &LayoutRects,
        index: Arc<ProjectIndex>,
        cx: &mut Context<DesktopSession>,
    ) -> Self {
        let filter = session.center.project.clone();
        let needs = needs_items(session, &session.page_needs_scope(), MAX_TRIAGE_CARDS);
        let jobs = work::background_jobs(session, cx);
        let state = state(cx);
        let cards = Cards::refresh(
            state.cards.take(),
            index,
            filter.as_deref(),
            &triage::asking_threads(session),
            session,
        );
        state.cards = Some(Rc::clone(&cards));

        let has_projects = !cards.index.active.is_empty();
        let has_threads = !cards.projects().is_empty();
        let heads = [
            (Head::Top, true),
            (Head::Outcomes, !session.answer_outcomes().is_empty()),
            (Head::Composer, has_projects),
            (Head::Needs, needs.total > 0 || has_threads),
            (Head::Background, !jobs.is_empty()),
            (Head::Threads, has_threads),
        ];
        let scroll = state.overview_scroll.clone();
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
            needs: triage::shown_needs(session, needs.items),
            needs_count: needs.total,
            jobs,
            exposure: state.exposure.begin(Part::Requests, scroll.clone(), 0.0),
            scroll,
            to_top: std::mem::take(&mut state.to_top),
        }
    }

    /// Nothing to list below the blocks, so an empty state fills the rest.
    fn is_quiet(&self) -> bool {
        self.rows.cards.index.active.is_empty() || !self.rows.heads.contains(&Head::Needs)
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
            Head::Top => render_top_row(session, index, bump, cx),
            Head::Outcomes => col()
                .gap(px(PAGE_PAD))
                .children(needs_you::render_answer_outcomes(session, bump, cx))
                .into_any_element(),
            Head::Composer => composer::render_composer(session, index, &self.layout, cx),
            Head::Needs if self.needs_count == 0 => triage::render_caught_up(bump),
            Head::Needs => triage::render_triage(session, self, cx),
            Head::Background => work::render_background(&self.jobs, bump, cx),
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

    /// The page without anything to list: a few blocks, the last one filling the rest.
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

/// Fills the management area; the header has the title and the views.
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
    exposure::start_render(session, cx);
    if session.main_window_overlay_open() {
        state(cx).arming.disarm();
    }
    let index = project_index(session);
    drop_dead_filter(session, &index, cx);
    let bump = layout.type_bump;
    let view = session.center.view;
    let body = match view {
        CommandCenterView::Overview => render_overview(session, layout, index, cx),
        CommandCenterView::NeedsYou => {
            let pills = project_pills(session, &index, cx);
            work::render_needs(session, layout, pills, cx)
        }
        CommandCenterView::Ongoing => {
            let pills = project_pills(session, &index, cx);
            work::render_ongoing(session, pills, bump, cx)
        }
        CommandCenterView::Recent => page_column()
            .h_full()
            .pt(px(PAGE_PAD))
            .gap(px(16.0))
            .children(project_pills(session, &index, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(recent::render_recent(session, bump, cx)),
            )
            .into_any_element(),
    };
    exposure::finish_render(session, cx);
    div()
        .id("home-page")
        .relative()
        .size_full()
        .bg(theme::BG)
        .capture_any_mouse_down(cx.listener(|_, _, _, cx| state(cx).arming.press()))
        .capture_any_mouse_up(cx.listener(|_, _, window, cx| release_press(window, cx)))
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|_, _, window, cx| release_press(window, cx)),
        )
        .on_mouse_down_out(cx.listener(|_, _, window, cx| {
            if state(cx).arming.disarm() {
                repaint::panel(window, cx);
            }
        }))
        .child(body)
        .child(exposure::visit(cx))
        .into_any_element()
}

/// The click itself is handled after the capture phase, so the press ends when the event is done.
fn release_press(window: &mut Window, cx: &mut Context<DesktopSession>) {
    let session = cx.entity_id();
    window.defer(cx, move |window, cx| {
        if page_state(session, cx).arming.release() {
            repaint::panel(window, cx);
        }
    });
}

fn render_overview(
    session: &DesktopSession,
    layout: &LayoutRects,
    index: Arc<ProjectIndex>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let page = HomePage::of(session, layout, index, cx);
    let composer = composer_input(cx).focus_handle(cx);
    let has_composer = page.rows.heads.contains(&Head::Composer);
    let arrival = has_composer
        .then(|| composer::focus_on_arrival(composer.clone(), !session.home_owns_input()));
    let mut main = div()
        .id("home-scroll")
        .relative()
        .flex_1()
        .min_w_0()
        .h_full()
        .track_scroll(&page.scroll);
    main = if page.is_quiet() {
        if page.to_top {
            page.scroll.set_offset(point(px(0.0), px(0.0)));
        }
        main.overflow_y_scroll()
            .child(page.exposure.viewport_probe())
            .children(arrival)
            .child(page.render_quiet(session, cx))
    } else {
        let probe = page.exposure.viewport_probe();
        main.children(arrival)
            .child(HomeList {
                page: Rc::new(page),
                composer,
                session: cx.entity(),
            })
            .child(probe)
    };
    let recent = has_recent_column(layout).then(|| {
        div()
            .debug_selector(|| "home-recent-column".to_owned())
            .flex_none()
            .w(px(RECENT_COLUMN_W))
            .h_full()
            .p(px(16.0))
            .bg(theme::NAV)
            .border_l_1()
            .border_color(theme::HAIRLINE)
            .child(recent::render_recent(session, layout.type_bump, cx))
    });
    div()
        .flex()
        .flex_row()
        .size_full()
        .child(main)
        .children(recent)
        .into_any_element()
}

fn render_top_row(
    session: &DesktopSession,
    index: &ProjectIndex,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    row()
        .items_start()
        .justify_between()
        .gap(px(12.0))
        .child(row().flex_1().children(project_pills(session, index, cx)))
        .children(pulse::render_pulse(session, bump, cx))
        .into_any_element()
}

/// The filter of the whole page, as high as its lines; `None` while there is nothing to choose from.
fn project_pills(
    session: &DesktopSession,
    index: &ProjectIndex,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let filter = session.center.project.as_deref();
    if index.active.len() < 2 && filter.is_none() {
        return None;
    }
    let mut pills = row()
        .w_full()
        .flex_none()
        .flex_wrap()
        .gap(px(6.0))
        .child(filter_pill("home-filter-all", "All", None, filter, cx));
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
    Some(pills.into_any_element())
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
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            select_project(session, target.clone(), cx);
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
                        s.open_create_project_flow(cx);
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
