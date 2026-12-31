//! Which rows a painted frame had on screen: probes in the list record geometry, a reporter outside its cached view reports it.

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, IntoElement, ParentElement, Pixels, Point, ScrollHandle, Styled,
    Window, canvas, div, px,
};

use akort_ui_session::command_center::EventKey;
use akort_ui_session::session::ExposedRows;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VisibleRange {
    pub top: f32,
    pub bottom: f32,
}

/// Where the row at index 0 sits, derived from the first event row that was painted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FirstEvent {
    pub top: f32,
    pub width: f32,
    /// The part of `width` inside the scroll area and every clip around it.
    pub visible_width: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ExposureReport {
    pub exposed: ExposedRows,
    pub first_event: Option<FirstEvent>,
    pub visible_range: Option<VisibleRange>,
    pub window_active: bool,
    pub covered: bool,
}

/// The scroll area as it was when rows were laid out in it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollLayout {
    offset: Point<Pixels>,
    bounds: Bounds<Pixels>,
}

impl ScrollLayout {
    fn of(scroll: &ScrollHandle) -> Self {
        Self {
            offset: scroll.offset(),
            bounds: scroll.bounds(),
        }
    }
}

struct PaintedList {
    scroll: ScrollHandle,
    layout: ScrollLayout,
    visible_range: Option<VisibleRange>,
    first_event: Option<(usize, FirstEvent)>,
    rows: ExposedRows,
}

impl PaintedList {
    fn still_fits(&self) -> bool {
        ScrollLayout::of(&self.scroll) == self.layout
    }
}

#[derive(Default)]
struct TrackerState {
    /// Changes whenever earlier geometry stops being valid.
    revision: u64,
    painted: Option<PaintedList>,
    last_delivered: Option<ExposureReport>,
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

    /// Call in each render of the list.
    pub(crate) fn begin_frame(&self, scroll: ScrollHandle, event_stride: f32) -> ExposureFrame {
        self.invalidate_geometry();
        ExposureFrame {
            revision: self.state.borrow().revision,
            tracker: self.clone(),
            scroll,
            event_stride,
        }
    }

    /// Place after the list and outside every cached view, so that it paints in each frame that shows the list.
    pub(crate) fn reporter(
        &self,
        covered: bool,
        on_report: impl FnOnce(ExposureReport, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let tracker = self.clone();
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                let Some(seen) = tracker.observe(window.is_window_active(), covered) else {
                    return;
                };
                // A notify during a draw schedules no frame, so the owner hears of it after the draw.
                window.defer(cx, move |window, cx| {
                    if let Some(report) = tracker.deliver(seen) {
                        on_report(report, window, cx);
                    }
                });
            },
        )
        .absolute()
        .size(px(0.0))
        .into_any_element()
    }

    fn observe(&self, window_active: bool, covered: bool) -> Option<Observation> {
        let state = self.state.borrow();
        let painted = state.painted.as_ref().filter(|list| list.still_fits())?;
        let exposed = if window_active && !covered {
            painted.rows.clone()
        } else {
            ExposedRows::default()
        };
        Some(Observation {
            revision: state.revision,
            report: ExposureReport {
                exposed,
                first_event: painted.first_event.map(|(_, event)| event),
                visible_range: painted.visible_range,
                window_active,
                covered,
            },
        })
    }

    /// Returns the report unless the list has changed since that frame or the owner has it already.
    fn deliver(&self, seen: Observation) -> Option<ExposureReport> {
        let mut state = self.state.borrow_mut();
        let is_current = seen.revision == state.revision
            && state.painted.as_ref().is_some_and(PaintedList::still_fits);
        if !is_current || state.last_delivered.as_ref() == Some(&seen.report) {
            return None;
        }
        state.last_delivered = Some(seen.report.clone());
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
        self.probe_row(content, move |list, _, is_visible| {
            if is_visible {
                list.rows.requests.insert(request_id);
            }
        })
    }

    pub(crate) fn track_event(
        &self,
        index: usize,
        keys: &[EventKey],
        content: AnyElement,
    ) -> AnyElement {
        let keys = keys.to_vec();
        let stride = self.event_stride;
        self.probe_row(content, move |list, row, is_visible| {
            list.note_event(index, stride, row);
            if is_visible {
                list.rows.events.extend(keys);
            }
        })
    }

    /// Reports the scroll area of a list that draws no row.
    pub(crate) fn viewport_probe(&self) -> AnyElement {
        let frame = self.clone();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let mask = window.content_mask().bounds;
                frame.record(|painted| {
                    painted
                        .get_or_insert_with(|| frame.list(ScrollLayout::of(&frame.scroll), mask));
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
        note: impl FnOnce(&mut PaintedList, PaintedRow, bool) + 'static,
    ) -> AnyElement {
        let frame = self.clone();
        let scroll = self.scroll.clone();
        let probe = canvas(
            move |_, _, _| ScrollLayout::of(&scroll),
            move |bounds, layout, window, _| {
                let mask = window.content_mask().bounds;
                frame.record_row(layout, mask, bounds, note);
            },
        );
        div()
            .relative()
            .w_full()
            .child(content)
            .child(probe.absolute().inset_0())
            .into_any_element()
    }

    fn record_row(
        &self,
        layout: ScrollLayout,
        mask: Bounds<Pixels>,
        bounds: Bounds<Pixels>,
        note: impl FnOnce(&mut PaintedList, PaintedRow, bool),
    ) {
        self.record(|painted| {
            let list = painted.get_or_insert_with(|| self.list(layout, mask));
            // What a row was laid out with wins over what the viewport probe read.
            list.layout = layout;
            let clip = layout.bounds.intersect(&mask);
            list.visible_range = visible_range(clip);
            let is_visible = is_half_visible(clip, bounds);
            note(list, PaintedRow { bounds, clip }, is_visible);
        });
    }

    /// Runs `write` unless a later change has superseded this frame.
    fn record(&self, write: impl FnOnce(&mut Option<PaintedList>)) {
        let mut state = self.tracker.state.borrow_mut();
        if state.revision == self.revision {
            write(&mut state.painted);
        }
    }

    fn list(&self, layout: ScrollLayout, mask: Bounds<Pixels>) -> PaintedList {
        PaintedList {
            scroll: self.scroll.clone(),
            layout,
            visible_range: visible_range(layout.bounds.intersect(&mask)),
            first_event: None,
            rows: ExposedRows::default(),
        }
    }
}

struct PaintedRow {
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
}

impl PaintedList {
    fn note_event(&mut self, index: usize, stride: f32, row: PaintedRow) {
        let is_first = self.first_event.is_none_or(|(first, _)| index < first);
        let size = row.bounds.size;
        if !is_first || size.width <= Pixels::ZERO || size.height <= Pixels::ZERO {
            return;
        }
        let event = FirstEvent {
            top: row_zero_top(f32::from(row.bounds.top()), index, stride),
            width: f32::from(size.width),
            visible_width: f32::from(row.clip.intersect(&row.bounds).size.width),
        };
        self.first_event = Some((index, event));
    }
}

fn visible_range(clip: Bounds<Pixels>) -> Option<VisibleRange> {
    let has_area = clip.size.width > Pixels::ZERO && clip.size.height > Pixels::ZERO;
    has_area.then(|| VisibleRange {
        top: f32::from(clip.top()),
        bottom: f32::from(clip.bottom()),
    })
}

fn row_zero_top(row_top: f32, index: usize, row_stride: f32) -> f32 {
    row_top - index as f32 * row_stride
}

fn is_half_visible(clip: Bounds<Pixels>, row: Bounds<Pixels>) -> bool {
    let area = |bounds: Bounds<Pixels>| {
        f32::from(bounds.size.width).max(0.0) * f32::from(bounds.size.height).max(0.0)
    };
    let row_area = area(row);
    row_area > 0.0 && area(clip.intersect(&row)) * 2.0 >= row_area
}
