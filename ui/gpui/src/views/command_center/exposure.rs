#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, IntoElement, ParentElement, Pixels, Point, ScrollHandle, Styled,
    Window, canvas, div, point, px, size,
};

use akort_ui_session::command_center::EventKey;
use akort_ui_session::session::ExposedRows;

pub(crate) type ExposureCallback = Rc<dyn Fn(ExposureReport, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VisibleRange {
    pub top: f32,
    pub bottom: f32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ExposureReport {
    pub exposed: ExposedRows,
    pub first_event_top: Option<f32>,
    pub visible_range: Option<VisibleRange>,
    pub window_active: bool,
    pub covered: bool,
}

#[derive(Clone)]
struct PaintedSnapshot {
    generation: u64,
    scroll: Option<ScrollHandle>,
    scroll_offset: Point<Pixels>,
    viewport: Bounds<Pixels>,
    visible_range: Option<VisibleRange>,
    first_event_top: Option<f32>,
    visible_requests: BTreeSet<String>,
    visible_events: BTreeSet<EventKey>,
}

#[derive(Default)]
struct TrackerState {
    generation: u64,
    last_emitted: Option<ExposureReport>,
    snapshot: Option<PaintedSnapshot>,
}

#[derive(Default)]
pub(crate) struct ExposureTracker {
    state: Rc<RefCell<TrackerState>>,
}

impl ExposureTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state.borrow_mut();
        state.generation = state.generation.wrapping_add(1);
        state.last_emitted = None;
        state.snapshot = None;
    }

    /// Drops cached painted geometry after a list change, scroll, or resize.
    pub(crate) fn invalidate_geometry(&self) {
        self.state.borrow_mut().snapshot = None;
    }

    pub(crate) fn begin_frame(
        &self,
        scroll: ScrollHandle,
        event_stride: f32,
        covered: bool,
        on_report: ExposureCallback,
    ) -> ExposureFrame {
        let generation = {
            let mut state = self.state.borrow_mut();
            // New frame invalidates prior geometry until this frame paints.
            state.snapshot = None;
            state.generation
        };
        ExposureFrame {
            state: Rc::new(RefCell::new(FrameState {
                generation,
                scroll,
                event_stride,
                covered,
                window_active: false,
                viewport: Bounds::default(),
                visible_range: None,
                first_event_top: None,
                min_event_index: None,
                visible_requests: BTreeSet::new(),
                visible_events: BTreeSet::new(),
                scheduled: false,
                on_report,
                tracker: Rc::clone(&self.state),
            })),
        }
    }

    /// Re-evaluates the last painted geometry when cover or window activity changes without a repaint.
    pub(crate) fn update_visibility(
        &self,
        window_active: bool,
        covered: bool,
    ) -> Option<ExposureReport> {
        let mut state = self.state.borrow_mut();
        let snapshot = state.snapshot.as_ref()?;
        if snapshot.generation != state.generation || !snapshot_geometry_fresh(snapshot) {
            state.snapshot = None;
            return None;
        }
        let report = report_from_snapshot(snapshot, window_active, covered);
        if state.last_emitted.as_ref() == Some(&report) {
            return None;
        }
        state.last_emitted = Some(report.clone());
        Some(report)
    }
}

struct FrameState {
    generation: u64,
    scroll: ScrollHandle,
    event_stride: f32,
    covered: bool,
    window_active: bool,
    viewport: Bounds<Pixels>,
    visible_range: Option<VisibleRange>,
    first_event_top: Option<f32>,
    min_event_index: Option<usize>,
    visible_requests: BTreeSet<String>,
    visible_events: BTreeSet<EventKey>,
    scheduled: bool,
    on_report: ExposureCallback,
    tracker: Rc<RefCell<TrackerState>>,
}

#[derive(Clone)]
pub(crate) struct ExposureFrame {
    state: Rc<RefCell<FrameState>>,
}

impl ExposureFrame {
    pub(crate) fn track_request(&self, request_id: String, content: AnyElement) -> AnyElement {
        let state = Rc::clone(&self.state);
        wrap_with_probe(content, move |bounds, window, cx| {
            record_row(&state, RowKind::Request(&request_id), bounds, window, cx);
        })
    }

    pub(crate) fn track_event(
        &self,
        index: usize,
        keys: &[EventKey],
        content: AnyElement,
    ) -> AnyElement {
        let keys = keys.to_vec();
        let state = Rc::clone(&self.state);
        wrap_with_probe(content, move |bounds, window, cx| {
            record_row(
                &state,
                RowKind::Event { index, keys: &keys },
                bounds,
                window,
                cx,
            );
        })
    }

    pub(crate) fn viewport_probe(&self) -> AnyElement {
        let state = Rc::clone(&self.state);
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                record_viewport(&state, window, cx);
            },
        )
        .absolute()
        .size(px(0.0))
        .into_any_element()
    }
}

enum RowKind<'a> {
    Request(&'a str),
    Event { index: usize, keys: &'a [EventKey] },
}

fn wrap_with_probe(
    content: AnyElement,
    on_paint: impl FnOnce(Bounds<Pixels>, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .relative()
        .w_full()
        .child(content)
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    on_paint(bounds, window, cx);
                },
            )
            .absolute()
            .inset_0(),
        )
        .into_any_element()
}

fn record_viewport(state: &Rc<RefCell<FrameState>>, window: &mut Window, cx: &mut App) {
    let should_schedule = {
        let mut frame = state.borrow_mut();
        update_viewport(&mut frame, window);
        let schedule = !frame.scheduled;
        frame.scheduled = true;
        schedule
    };
    if should_schedule {
        schedule_flush(Rc::clone(state), window, cx);
    }
}

fn record_row(
    state: &Rc<RefCell<FrameState>>,
    kind: RowKind<'_>,
    row_bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let should_schedule = {
        let mut frame = state.borrow_mut();
        let (viewport, mask) = update_viewport(&mut frame, window);
        if let RowKind::Event { index, .. } = kind
            && f32::from(row_bounds.size.height) > 0.0
            && frame.min_event_index.is_none_or(|prev| index < prev)
        {
            frame.min_event_index = Some(index);
            frame.first_event_top = Some(row_zero_top(
                f32::from(row_bounds.top()),
                index,
                frame.event_stride,
            ));
        }
        if is_half_visible(viewport, mask, row_bounds) {
            match kind {
                RowKind::Request(id) => {
                    frame.visible_requests.insert(id.to_owned());
                }
                RowKind::Event { keys, .. } => {
                    for key in keys {
                        frame.visible_events.insert(key.clone());
                    }
                }
            }
        }
        let schedule = !frame.scheduled;
        frame.scheduled = true;
        schedule
    };
    if should_schedule {
        schedule_flush(Rc::clone(state), window, cx);
    }
}

fn update_viewport(frame: &mut FrameState, window: &Window) -> (Bounds<Pixels>, Bounds<Pixels>) {
    let viewport = frame.scroll.bounds();
    let mask = window.content_mask().bounds;
    frame.window_active = window.is_window_active();
    frame.viewport = viewport;
    let clip = rect_intersection(viewport, mask);
    if f32::from(clip.size.width) > 0.0 && f32::from(clip.size.height) > 0.0 {
        frame.visible_range = Some(VisibleRange {
            top: f32::from(clip.top()),
            bottom: f32::from(clip.bottom()),
        });
    } else {
        frame.visible_range = None;
    }
    (viewport, mask)
}

fn schedule_flush(state: Rc<RefCell<FrameState>>, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        let (snapshot, window_active, covered, callback, tracker) = {
            let frame = state.borrow();
            let snapshot = PaintedSnapshot {
                generation: frame.generation,
                scroll: Some(frame.scroll.clone()),
                scroll_offset: frame.scroll.offset(),
                viewport: frame.viewport,
                visible_range: frame.visible_range,
                first_event_top: frame.first_event_top,
                visible_requests: frame.visible_requests.clone(),
                visible_events: frame.visible_events.clone(),
            };
            (
                snapshot,
                frame.window_active,
                frame.covered,
                Rc::clone(&frame.on_report),
                Rc::clone(&frame.tracker),
            )
        };
        if let Some(report) = commit_snapshot(&tracker, snapshot, window_active, covered) {
            callback(report, window, cx);
        }
    });
}

fn commit_snapshot(
    tracker: &RefCell<TrackerState>,
    snapshot: PaintedSnapshot,
    window_active: bool,
    covered: bool,
) -> Option<ExposureReport> {
    let mut state = tracker.borrow_mut();
    if snapshot.generation != state.generation {
        return None;
    }
    let report = report_from_snapshot(&snapshot, window_active, covered);
    state.snapshot = Some(snapshot);
    if state.last_emitted.as_ref() == Some(&report) {
        return None;
    }
    state.last_emitted = Some(report.clone());
    Some(report)
}

fn snapshot_geometry_fresh(snapshot: &PaintedSnapshot) -> bool {
    let Some(scroll) = snapshot.scroll.as_ref() else {
        return true;
    };
    scroll.offset() == snapshot.scroll_offset && scroll.bounds() == snapshot.viewport
}

fn report_from_snapshot(
    snapshot: &PaintedSnapshot,
    window_active: bool,
    covered: bool,
) -> ExposureReport {
    let exposed = if window_active && !covered {
        ExposedRows {
            requests: snapshot.visible_requests.clone(),
            events: snapshot.visible_events.clone(),
        }
    } else {
        ExposedRows::default()
    };
    ExposureReport {
        exposed,
        first_event_top: snapshot.first_event_top,
        visible_range: snapshot.visible_range,
        window_active,
        covered,
    }
}

fn rect_intersection(a: Bounds<Pixels>, b: Bounds<Pixels>) -> Bounds<Pixels> {
    let left = f32::from(a.left()).max(f32::from(b.left()));
    let top = f32::from(a.top()).max(f32::from(b.top()));
    let right = f32::from(a.right()).min(f32::from(b.right()));
    let bottom = f32::from(a.bottom()).min(f32::from(b.bottom()));
    Bounds::new(
        point(px(left), px(top)),
        size(px((right - left).max(0.0)), px((bottom - top).max(0.0))),
    )
}

pub(crate) fn row_zero_top(row_top: f32, index: usize, row_stride: f32) -> f32 {
    row_top - index as f32 * row_stride
}

pub(crate) fn is_half_visible(
    viewport: Bounds<Pixels>,
    mask: Bounds<Pixels>,
    row: Bounds<Pixels>,
) -> bool {
    let row_w = f32::from(row.size.width);
    let row_h = f32::from(row.size.height);
    if row_w <= 0.0 || row_h <= 0.0 {
        return false;
    }
    let clip = rect_intersection(viewport, mask);
    let shown = rect_intersection(clip, row);
    let shown_area = f32::from(shown.size.width) * f32::from(shown.size.height);
    shown_area * 2.0 >= row_w * row_h
}

pub(crate) fn row_slot_visible(
    first_event_top: f32,
    index: usize,
    row_stride: f32,
    row_height: f32,
    range: &VisibleRange,
) -> bool {
    let view_h = range.bottom - range.top;
    if row_height <= 0.0 || view_h <= 0.0 {
        return false;
    }
    let row_top = first_event_top + index as f32 * row_stride;
    let row_bottom = row_top + row_height;
    let shown = (row_bottom.min(range.bottom) - row_top.max(range.top)).max(0.0);
    shown * 2.0 >= row_height
}
