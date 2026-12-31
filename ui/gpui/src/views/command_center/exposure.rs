//! Which rows a painted frame had on screen: probes in the list record geometry, a reporter outside its cached view reports it.

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, EntityId, IntoElement, ParentElement, Pixels, Point, ScrollHandle,
    Size, Styled, Window, canvas, div, point, px, size,
};

use super::rows::EVENT_ROW_H;
use crate::views::overlays::Covers;
use akort_ui_session::command_center::{EventKey, RecentQuery};
use akort_ui_session::session::{ExposedRows, RecentOnScreen, RecentSurface, is_row_on_screen};

/// Where the row at index 0 sits, derived from the first event row that was painted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FirstEvent {
    pub left: f32,
    pub top: f32,
    pub width: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ExposureReport {
    pub exposed: ExposedRows,
    /// Requests that were built, also if they were covered or less than half visible.
    pub drawn_requests: BTreeSet<String>,
    pub first_event: Option<FirstEvent>,
    /// The scroll area inside every clip around it.
    pub visible: Option<Bounds<Pixels>>,
    /// Banners and toasts over the window.
    pub covers: Vec<Bounds<Pixels>>,
    pub window_active: bool,
    pub covered: bool,
    /// The list was still coming into view, so none of its rows counts.
    pub arriving: bool,
}

impl ExposureReport {
    /// What the session needs to tell where a new row of this Recent list would land.
    pub(crate) fn recent(
        &self,
        surface: RecentSurface,
        query: RecentQuery,
        row_stride: f32,
    ) -> RecentOnScreen {
        let place = |first: FirstEvent| {
            let row = size(px(first.width), px(EVENT_ROW_H));
            Bounds::new(point(px(first.left), px(first.top)), row)
        };
        RecentOnScreen {
            surface,
            query,
            first_row: self.first_event.map(place),
            row_stride: px(row_stride),
            visible: self.visible,
            covers: self.covers.clone(),
            window_active: self.window_active,
            covered: self.covered,
            arriving: self.arriving,
        }
    }
}

/// The scroll area and window as they were while a row was laid out.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ListLayout {
    offset: Point<Pixels>,
    bounds: Bounds<Pixels>,
    viewport: Size<Pixels>,
}

impl ListLayout {
    fn of(scroll: &ScrollHandle, window: &Window) -> Self {
        Self {
            offset: scroll.offset(),
            bounds: scroll.bounds(),
            viewport: window.viewport_size(),
        }
    }
}

struct PaintedList {
    /// The cached view that draws the list.
    view: EntityId,
    scroll: ScrollHandle,
    layout: ListLayout,
    /// The layout changed between two probes, so positions and offset do not belong together.
    is_torn: bool,
    is_arriving: bool,
    visible: Option<Bounds<Pixels>>,
    first_event: Option<(usize, FirstEvent)>,
    rows: Vec<PaintedRow>,
}

struct PaintedRow {
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
    shows: Shows,
}

enum Shows {
    Request(String),
    Events(Vec<EventKey>),
}

impl PaintedList {
    fn still_fits(&self, window: &Window) -> bool {
        !self.is_torn && ListLayout::of(&self.scroll, window) == self.layout
    }

    /// The rows on screen beside `covers`.
    fn exposed(&self, covers: &[Bounds<Pixels>]) -> ExposedRows {
        let mut exposed = ExposedRows::default();
        let on_screen = |row: &&PaintedRow| is_row_on_screen(row.bounds, row.clip, covers);
        for row in self.rows.iter().filter(on_screen) {
            match &row.shows {
                Shows::Request(id) => {
                    exposed.requests.insert(id.clone());
                }
                Shows::Events(keys) => exposed.events.extend(keys.iter().cloned()),
            }
        }
        exposed
    }

    fn drawn_requests(&self) -> BTreeSet<String> {
        let requests = self.rows.iter().filter_map(|row| match &row.shows {
            Shows::Request(id) => Some(id.clone()),
            Shows::Events(_) => None,
        });
        requests.collect()
    }
}

#[derive(Default)]
struct TrackerState {
    /// Changes whenever earlier geometry stops being valid.
    revision: u64,
    /// The frame being drawn is part of the list's entrance.
    is_arriving: bool,
    painted: Option<PaintedList>,
    /// The latest report, and the revision it was last found to hold for.
    last_delivered: Option<(u64, ExposureReport)>,
    #[cfg(test)]
    row_checks: usize,
}

/// What one frame showed, on its way to the owner.
struct Observation {
    revision: u64,
    report: ExposureReport,
}

/// A shared handle: the list's view calls `begin_frame`, its parent places `reporter`.
#[derive(Clone, Default)]
pub(crate) struct ExposureTracker {
    state: Rc<RefCell<TrackerState>>,
}

impl ExposureTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Forgets everything when the list closes, also a report still on its way.
    pub(crate) fn clear(&self) {
        self.invalidate_geometry();
        self.state.borrow_mut().last_delivered = None;
    }

    /// Drops the painted geometry after a list change; nothing is reported until the list paints again.
    pub(crate) fn invalidate_geometry(&self) {
        let mut state = self.state.borrow_mut();
        state.revision = state.revision.wrapping_add(1);
        state.painted = None;
    }

    /// Call from the entrance animation while the list is laid out; without it, a frame counts.
    pub(crate) fn note_entrance(&self, is_over: bool) {
        self.state.borrow_mut().is_arriving = !is_over;
    }

    /// Call in each render of the list.
    pub(crate) fn begin_frame(&self, scroll: ScrollHandle, event_stride: f32) -> ExposureFrame {
        self.invalidate_geometry();
        self.state.borrow_mut().is_arriving = false;
        ExposureFrame {
            revision: self.state.borrow().revision,
            tracker: self.clone(),
            scroll,
            event_stride,
        }
    }

    /// Place after the list and the overlays, outside every cached view, so that it paints in each frame that shows the list.
    /// `covered`: a layer lies over the whole list; `covers`: what lies over parts of the window.
    /// It repaints a list whose scroll or size no longer fits; after `invalidate_geometry` the owner must notify.
    pub(crate) fn reporter(
        &self,
        covered: bool,
        covers: &Covers,
        on_report: impl FnOnce(ExposureReport, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let (tracker, covers) = (self.clone(), covers.clone());
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                let seen = tracker.observe(covered, covers.places(), window);
                // A notify during a draw schedules no frame, so everything follows after the draw.
                window.defer(cx, move |window, cx| {
                    if let Some(report) = seen.and_then(|seen| tracker.deliver(seen, window)) {
                        on_report(report, window, cx);
                    } else if let Some(view) = tracker.outdated_view(window) {
                        cx.notify(view);
                    }
                });
            },
        )
        .absolute()
        .size(px(0.0))
        .into_any_element()
    }

    /// The view to repaint because its rows moved after they were laid out.
    fn outdated_view(&self, window: &Window) -> Option<EntityId> {
        let state = self.state.borrow();
        let outdated = state
            .painted
            .as_ref()
            .filter(|list| !list.still_fits(window));
        outdated.map(|list| list.view)
    }

    fn observe(
        &self,
        covered: bool,
        covers: Vec<Bounds<Pixels>>,
        window: &Window,
    ) -> Option<Observation> {
        let window_active = window.is_window_active();
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        let painted = state
            .painted
            .as_ref()
            .filter(|list| list.still_fits(window))?;
        // A redraw elsewhere in the window changes none of these, and the owner has the report.
        let is_known = |(revision, report): &(u64, ExposureReport)| {
            *revision == state.revision
                && report.window_active == window_active
                && report.covered == covered
                && report.covers == covers
        };
        if state.last_delivered.as_ref().is_some_and(is_known) {
            return None;
        }
        #[cfg(test)]
        {
            state.row_checks += 1;
        }
        let exposed = if window_active && !covered && !painted.is_arriving {
            painted.exposed(&covers)
        } else {
            ExposedRows::default()
        };
        Some(Observation {
            revision: state.revision,
            report: ExposureReport {
                exposed,
                drawn_requests: painted.drawn_requests(),
                first_event: painted.first_event.map(|(_, event)| event),
                visible: painted.visible,
                covers,
                window_active,
                covered,
                arriving: painted.is_arriving,
            },
        })
    }

    /// Returns the report unless the list has changed since that frame or the owner has it already.
    fn deliver(&self, seen: Observation, window: &Window) -> Option<ExposureReport> {
        let mut state = self.state.borrow_mut();
        let is_current = seen.revision == state.revision
            && state
                .painted
                .as_ref()
                .is_some_and(|list| list.still_fits(window));
        if !is_current {
            return None;
        }
        if let Some((revision, report)) = &mut state.last_delivered
            && *report == seen.report
        {
            *revision = seen.revision;
            return None;
        }
        state.last_delivered = Some((seen.revision, seen.report.clone()));
        Some(seen.report)
    }
}

/// Collects the rows of one render of the list.
#[derive(Clone)]
pub(crate) struct ExposureFrame {
    tracker: ExposureTracker,
    revision: u64,
    scroll: ScrollHandle,
    event_stride: f32,
}

impl ExposureFrame {
    pub(crate) fn track_request(&self, request_id: String, content: AnyElement) -> AnyElement {
        self.probe_row(content, None, Shows::Request(request_id))
    }

    pub(crate) fn track_event(
        &self,
        index: usize,
        keys: &[EventKey],
        content: AnyElement,
    ) -> AnyElement {
        self.probe_row(content, Some(index), Shows::Events(keys.to_vec()))
    }

    /// Reports the scroll area, also of a list without rows. Place it first in the scroll area, or beside and after a `uniform_list`.
    pub(crate) fn viewport_probe(&self) -> AnyElement {
        let (frame, painted) = (self.clone(), self.clone());
        canvas(
            move |_, window, _| frame.stamp(window),
            move |_, _, window, _| {
                let mask = window.content_mask().bounds;
                painted.record(|list| {
                    list.visible = non_empty(list.layout.bounds.intersect(&mask));
                });
            },
        )
        .absolute()
        .size(px(0.0))
        .into_any_element()
    }

    fn probe_row(
        &self,
        content: AnyElement,
        event_index: Option<usize>,
        shows: Shows,
    ) -> AnyElement {
        let (frame, painted) = (self.clone(), self.clone());
        let stride = self.event_stride;
        let probe = canvas(
            move |_, window, _| frame.stamp(window),
            move |bounds, _, window, _| {
                let mask = window.content_mask().bounds;
                painted.record(|list| {
                    let clip = list.layout.bounds.intersect(&mask);
                    list.visible = non_empty(clip);
                    if let Some(index) = event_index {
                        list.note_event(index, stride, bounds);
                    }
                    list.rows.push(PaintedRow {
                        bounds,
                        clip,
                        shows,
                    });
                });
            },
        );
        // The probe comes first, because laying out the content may scroll the list.
        div()
            .relative()
            .w_full()
            .child(probe.absolute().inset_0())
            .child(content)
            .into_any_element()
    }

    /// Ties the frame to the layout its first probe sees; a later probe that sees another one spoils the frame.
    fn stamp(&self, window: &Window) {
        let mut state = self.tracker.state.borrow_mut();
        if state.revision != self.revision {
            return;
        }
        let layout = ListLayout::of(&self.scroll, window);
        let is_arriving = state.is_arriving;
        let list = state.painted.get_or_insert_with(|| PaintedList {
            view: window.current_view(),
            scroll: self.scroll.clone(),
            layout,
            is_torn: false,
            is_arriving,
            visible: None,
            first_event: None,
            rows: Vec::new(),
        });
        list.is_torn |= list.layout != layout;
    }

    /// Runs `write` unless a later change has superseded this frame.
    fn record(&self, write: impl FnOnce(&mut PaintedList)) {
        let mut state = self.tracker.state.borrow_mut();
        if state.revision == self.revision
            && let Some(list) = state.painted.as_mut()
        {
            write(list);
        }
    }
}

impl PaintedList {
    fn note_event(&mut self, index: usize, stride: f32, row: Bounds<Pixels>) {
        let is_first = self.first_event.is_none_or(|(first, _)| index < first);
        if !is_first || row.is_empty() {
            return;
        }
        let event = FirstEvent {
            left: f32::from(row.left()),
            top: row_zero_top(f32::from(row.top()), index, stride),
            width: f32::from(row.size.width),
        };
        self.first_event = Some((index, event));
    }
}

fn non_empty(bounds: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    (!bounds.is_empty()).then_some(bounds)
}

fn row_zero_top(row_top: f32, index: usize, row_stride: f32) -> f32 {
    row_top - index as f32 * row_stride
}
