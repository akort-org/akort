//! Recent on the page: the column beside Overview, and the view of its own.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use akort_client::{ActivityFeed, ActivityMarks};
use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    ScrollStrategy, StatefulInteractiveElement, Styled, UniformListScrollHandle, div, px,
    uniform_list,
};

use crate::v1;
use crate::views::command_center::arming::Armed;
use crate::views::command_center::exposure::{ExposureFrame, ExposureReport};
use crate::views::command_center::rows::{
    self, EVENT_ROW_H, EventCallbacks, ROW_BTN_H, RowFlags, SectionAction,
};
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::command_center::{RecentFilter, RecentItem, RecentQuery, RecentView, recent};
use akort_ui_session::session::{DesktopSession, DeviceLogEntry, RecentOnScreen, RecentSurface};

use super::exposure::Part;
use super::pulse::now_unix_secs;
use super::work::{action_callback, hoverable, is_hovered};
use super::{col, row, state};

const ROW_GAP: f32 = 4.0;
/// From the top of one event to the top of the next.
const ROW_STRIDE: f32 = EVENT_ROW_H + ROW_GAP;

const FILTERS: [(RecentFilter, &str, &str); 4] = [
    (RecentFilter::All, "All", "home-recent-filter-all"),
    (
        RecentFilter::Failures,
        "Failures",
        "home-recent-filter-failures",
    ),
    (
        RecentFilter::Finished,
        "Finished",
        "home-recent-filter-finished",
    ),
    (RecentFilter::Routes, "Routes", "home-recent-filter-routes"),
];

#[derive(Default)]
pub(super) struct RecentState {
    filter: RecentFilter,
    scroll: UniformListScrollHandle,
    latest: Option<Latest>,
    /// The query of the last drawn list.
    drawn: Option<RecentQuery>,
}

/// The last projection and everything it was made from.
struct Latest {
    activity: Arc<ActivityFeed>,
    marks: Arc<ActivityMarks>,
    log: Arc<Vec<DeviceLogEntry>>,
    projects: Arc<BTreeMap<String, v1::Project>>,
    query: RecentQuery,
    view: Rc<RecentView>,
}

impl Latest {
    fn is_of(&self, session: &DesktopSession, query: &RecentQuery) -> bool {
        Arc::ptr_eq(&self.activity, &session.snapshot.activity)
            && Arc::ptr_eq(&self.marks, &session.center.marks)
            && Arc::ptr_eq(&self.log, &session.center.log)
            && Arc::ptr_eq(&self.projects, &session.snapshot.projects)
            && self.query == *query
    }

    fn of(session: &DesktopSession, query: RecentQuery) -> Self {
        Self {
            activity: Arc::clone(&session.snapshot.activity),
            marks: Arc::clone(&session.center.marks),
            log: Arc::clone(&session.center.log),
            projects: Arc::clone(&session.snapshot.projects),
            view: Rc::new(recent::view(session, &query)),
            query,
        }
    }
}

impl RecentState {
    /// The page lists every event, so nothing is cut off.
    fn query(&self, session: &DesktopSession) -> RecentQuery {
        RecentQuery {
            project: session.center.project.clone(),
            filter: self.filter,
            limit: None,
        }
    }

    fn view(&mut self, session: &DesktopSession) -> Rc<RecentView> {
        let query = self.query(session);
        let latest = self.latest.take().filter(|old| old.is_of(session, &query));
        let latest = latest.unwrap_or_else(|| Latest::of(session, query));
        Rc::clone(&self.latest.insert(latest).view)
    }

    fn set_filter(&mut self, filter: RecentFilter) {
        self.filter = filter;
        self.scroll_to_top();
    }

    pub(super) fn scroll_to_top(&self) {
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }
}

/// Where the rows of the list were in a painted frame, as the session wants to know it.
pub(super) fn on_screen(
    session: &DesktopSession,
    report: &ExposureReport,
    cx: &mut Context<DesktopSession>,
) -> RecentOnScreen {
    let first = report.first_event;
    RecentOnScreen {
        surface: RecentSurface::Page,
        query: state(cx).recent.query(session),
        first_row_top: first.map(|event| px(event.top)),
        row_height: px(EVENT_ROW_H),
        row_stride: px(ROW_STRIDE),
        row_width: px(first.map_or(0.0, |event| event.width)),
        visible_width: px(first.map_or(0.0, |event| event.visible_width)),
        visible: report
            .visible_range
            .map(|range| (px(range.top), px(range.bottom))),
        window_active: report.window_active,
        covered: report.covered,
    }
}

/// Events that Clear would dismiss, also those the filters hide.
fn clearable(session: &DesktopSession) -> usize {
    let marks = &session.center.marks;
    let rows = session.snapshot.activity.rows.keys();
    rows.filter(|id| !marks.is_dismissed(id)).count() + session.center.log.len()
}

/// Fills its container: heading, filters, notes and the events in a scroll area of their own.
pub(super) fn render_recent(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let count = clearable(session);
    let page = state(cx);
    let view = page.recent.view(session);
    let filter = page.recent.filter;
    let scroll = page.recent.scroll.clone();
    let base = scroll.0.borrow().base_handle.clone();
    let query = page.recent.query(session);
    if page.recent.drawn.as_ref() != Some(&query) {
        page.recent.drawn = Some(query);
        // The same rows under another filter would not be reported again, nor would the new query.
        page.exposure.forget_report(Part::Recent);
    }
    let frame = page.exposure.begin(Part::Recent, base, ROW_STRIDE);
    let since = view.showing_since.clone();
    let body = if view.items.is_empty() {
        col()
            .size_full()
            .child(render_empty(session, &view, filter, count > 0))
            .children(since.map(|text| render_note("home-recent-since", text, bump)))
            .into_any_element()
    } else {
        render_list(view.clone(), scroll, frame.clone(), bump, cx)
    };
    let shows_filters = count > 0 || filter != RecentFilter::All;
    col()
        .debug_selector(|| "home-recent".to_owned())
        .size_full()
        .gap(px(12.0))
        .child(render_header(count, bump, cx))
        .children(shows_filters.then(|| render_filters(filter, cx)))
        .children(render_load_failure(session, &view, bump, cx))
        .children(
            view.refused_note
                .clone()
                .map(|text| render_note("home-recent-refused", text, bump)),
        )
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(body)
                .child(frame.viewport_probe()),
        )
        .into_any_element()
}

fn render_header(count: usize, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let unseen = match state(cx).arming.shown() {
        Some(Armed::Clear(unseen)) => Some(unseen.count()),
        _ => None,
    };
    let label = match unseen {
        None => "Clear".to_owned(),
        Some(1) => format!("Clear {count}, 1 unread failure?"),
        Some(n) => format!("Clear {count}, {n} unread failures?"),
    };
    let action = (count > 0).then(|| SectionAction {
        id: "home-recent-clear".into(),
        label: label.into(),
        danger: unseen.is_some(),
        on_click: Box::new(cx.listener(|session, _: &ClickEvent, _, cx| {
            let confirmed = state(cx).arming.confirmed_clear();
            if let Err(unseen) = session.clear_recent(confirmed.as_ref(), cx) {
                state(cx).arming.arm(Armed::Clear(unseen));
            }
            cx.notify();
        })),
    });
    rows::section_header("home-recent-header", "RECENT", None, action, bump)
}

fn render_filters(active: RecentFilter, cx: &mut Context<DesktopSession>) -> AnyElement {
    let pills = FILTERS.map(|(filter, label, id)| {
        components::pill_chip(label, filter == active)
            .id(id)
            .debug_selector(move || id.to_owned())
            .cursor_pointer()
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                state(cx).recent.set_filter(filter);
                cx.notify();
            }))
    });
    row()
        .flex_none()
        .flex_wrap()
        .gap(px(4.0))
        .children(pills)
        .into_any_element()
}

fn render_note(id: &'static str, text: String, bump: f32) -> AnyElement {
    div()
        .debug_selector(move || id.to_owned())
        .flex_none()
        .px(px(8.0))
        .py(px(6.0))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            text,
        ))
        .into_any_element()
}

fn render_load_failure(
    session: &DesktopSession,
    view: &RecentView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let label = view.load_failed_label?;
    let mut line = row()
        .debug_selector(|| "home-recent-load-failed".to_owned())
        .flex_none()
        .justify_between()
        .gap(px(8.0))
        .px(px(8.0))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::DANGER,
            label,
        ));
    line = if session.can_reload_activity() {
        line.child(
            components::secondary_button("home-recent-retry", "Retry")
                .debug_selector(|| "home-recent-retry".to_owned())
                .flex_none()
                .h(px(ROW_BTN_H))
                .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                    session.reload_activity();
                    cx.notify();
                })),
        )
    } else {
        line.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Trying again…",
        ))
    };
    Some(line.into_any_element())
}

/// Says "All quiet" only when the journal is known and nothing is hidden by a filter.
fn render_empty(
    session: &DesktopSession,
    view: &RecentView,
    filter: RecentFilter,
    has_others: bool,
) -> AnyElement {
    if view.load_failed {
        return div().flex_1().into_any_element();
    }
    if session.snapshot.activity.loads == 0 {
        return components::empty_state(
            "loader",
            "Loading events",
            "They appear here as soon as this computer answers.",
        )
        .into_any_element();
    }
    if !has_others {
        return rows::empty_state("Failures, finished runs and route changes appear here.");
    }
    let heading = match filter {
        RecentFilter::All => "No events",
        RecentFilter::Failures => "No failures",
        RecentFilter::Finished => "Nothing finished",
        RecentFilter::Routes => "No route changes",
    };
    let body = if session.center.project.is_some() {
        "Other projects or filters may have some."
    } else {
        "Other events are under All."
    };
    components::empty_state("circle-check", heading, body).into_any_element()
}

fn render_list(
    view: Rc<RecentView>,
    scroll: UniformListScrollHandle,
    frame: ExposureFrame,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let session = cx.entity();
    let events = view.items.len();
    let count = events + usize::from(view.showing_since.is_some());
    uniform_list("home-recent-rows", count, move |range, _, cx| {
        session.update(cx, |_, cx| {
            let now_ms = now_unix_secs().saturating_mul(1_000);
            range
                .map(|index| {
                    let content = match view.items.get(index) {
                        Some(item) => render_event(index, item, now_ms, &frame, bump, cx),
                        None => view
                            .showing_since
                            .clone()
                            .map(|text| render_note("home-recent-since", text, bump)),
                    };
                    div().w_full().h(px(ROW_STRIDE)).children(content)
                })
                .collect::<Vec<_>>()
        })
    })
    .size_full()
    .track_scroll(&scroll)
    .into_any_element()
}

/// `index` is the row's place in the whole list, which tells where a new row would land.
fn render_event(
    index: usize,
    item: &RecentItem,
    now_ms: i64,
    frame: &ExposureFrame,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let id = rows::event_element_id(item)?;
    let flags = RowFlags {
        hovered: is_hovered(&id, cx),
        reduce_motion: cx.reduce_motion(),
        ..Default::default()
    };
    let keys = item.keys.clone();
    let on_click = item.jump.clone().map(|jump| {
        Box::new(cx.listener(move |session, _: &ClickEvent, _, cx| {
            session.jump(jump.clone(), cx);
        })) as rows::ClickCallback
    });
    let callbacks = EventCallbacks {
        on_click,
        on_action: Some(action_callback(cx)),
        on_dismiss: Some(Box::new(cx.listener(
            move |session, _: &ClickEvent, _, cx| session.dismiss_event(&keys, cx),
        ))),
    };
    let content = rows::event_row(item, now_ms, flags, bump, callbacks)?;
    let tracked = frame.track_event(index, &item.keys, content);
    Some(hoverable(id, tracked, cx))
}
