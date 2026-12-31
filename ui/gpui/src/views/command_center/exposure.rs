use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, IntoElement, ParentElement, Pixels, ScrollHandle, Styled, Window,
    canvas, div, px,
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

#[derive(Default)]
pub(crate) struct ExposureTracker {
    last: Rc<RefCell<Option<ExposureReport>>>,
}

impl ExposureTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&self) {
        *self.last.borrow_mut() = None;
    }

    pub(crate) fn begin_frame(
        &self,
        scroll: ScrollHandle,
        covered: bool,
        on_report: ExposureCallback,
    ) -> ExposureFrame {
        ExposureFrame {
            state: Rc::new(RefCell::new(FrameState {
                scroll,
                covered,
                report: ExposureReport {
                    covered,
                    ..ExposureReport::default()
                },
                scheduled: false,
                on_report,
                last: Rc::clone(&self.last),
            })),
        }
    }
}

struct FrameState {
    scroll: ScrollHandle,
    covered: bool,
    report: ExposureReport,
    scheduled: bool,
    on_report: ExposureCallback,
    last: Rc<RefCell<Option<ExposureReport>>>,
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

    pub(crate) fn track_event(&self, keys: &[EventKey], content: AnyElement) -> AnyElement {
        let keys = keys.to_vec();
        let state = Rc::clone(&self.state);
        wrap_with_probe(content, move |bounds, window, cx| {
            record_row(&state, RowKind::Event(&keys), bounds, window, cx);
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
    Event(&'a [EventKey]),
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
        let viewport = update_viewport(&mut frame, window);
        if matches!(kind, RowKind::Event(_)) && f32::from(row_bounds.size.height) > 0.0 {
            let top = f32::from(row_bounds.top());
            frame.report.first_event_top = Some(
                frame
                    .report
                    .first_event_top
                    .map_or(top, |prev| prev.min(top)),
            );
        }
        if frame.report.window_active && !frame.covered && is_half_visible(viewport, row_bounds) {
            match kind {
                RowKind::Request(id) => {
                    frame.report.exposed.requests.insert(id.to_owned());
                }
                RowKind::Event(keys) => {
                    for key in keys {
                        frame.report.exposed.events.insert(key.clone());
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

fn update_viewport(frame: &mut FrameState, window: &Window) -> Bounds<Pixels> {
    let viewport = frame.scroll.bounds();
    frame.report.window_active = window.is_window_active();
    frame.report.covered = frame.covered;
    if f32::from(viewport.size.width) > 0.0 && f32::from(viewport.size.height) > 0.0 {
        frame.report.visible_range = Some(VisibleRange {
            top: f32::from(viewport.top()),
            bottom: f32::from(viewport.bottom()),
        });
    } else {
        frame.report.visible_range = None;
    }
    viewport
}

fn schedule_flush(state: Rc<RefCell<FrameState>>, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        let (report, callback, last) = {
            let frame = state.borrow();
            (
                frame.report.clone(),
                Rc::clone(&frame.on_report),
                Rc::clone(&frame.last),
            )
        };
        if should_emit(&last, &report) {
            callback(report, window, cx);
        }
    });
}

fn should_emit(last: &RefCell<Option<ExposureReport>>, next: &ExposureReport) -> bool {
    let mut slot = last.borrow_mut();
    if slot.as_ref() == Some(next) {
        return false;
    }
    *slot = Some(next.clone());
    true
}

pub(crate) fn is_half_visible(viewport: Bounds<Pixels>, row: Bounds<Pixels>) -> bool {
    let view_w = f32::from(viewport.size.width);
    let view_h = f32::from(viewport.size.height);
    let row_w = f32::from(row.size.width);
    let row_h = f32::from(row.size.height);
    if view_w <= 0.0 || view_h <= 0.0 || row_w <= 0.0 || row_h <= 0.0 {
        return false;
    }
    let shown = (f32::from(row.bottom()).min(f32::from(viewport.bottom()))
        - f32::from(row.top()).max(f32::from(viewport.top())))
    .max(0.0);
    shown * 2.0 >= row_h.min(view_h)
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
    shown * 2.0 >= row_height.min(view_h)
}

#[cfg(test)]
mod tests {
    use gpui::{point, size};

    use super::*;

    fn rect(top: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(0.0), px(top)), size(px(300.0), px(height)))
    }

    #[test]
    fn half_visible_requires_at_least_half_inside_viewport() {
        let viewport = rect(100.0, 200.0);
        assert!(is_half_visible(viewport, rect(100.0, 44.0)));
        assert!(is_half_visible(viewport, rect(78.0, 44.0)));
        assert!(!is_half_visible(viewport, rect(77.0, 44.0)));
        assert!(is_half_visible(viewport, rect(278.0, 44.0)));
        assert!(!is_half_visible(viewport, rect(279.0, 44.0)));
        assert!(!is_half_visible(rect(100.0, 0.0), rect(100.0, 44.0)));
        assert!(!is_half_visible(viewport, rect(100.0, 0.0)));
    }

    #[test]
    fn row_slot_visible_predicts_landing_index() {
        let range = VisibleRange {
            top: 100.0,
            bottom: 300.0,
        };
        assert!(row_slot_visible(100.0, 0, 48.0, 44.0, &range));
        assert!(row_slot_visible(100.0, 3, 48.0, 44.0, &range));
        assert!(!row_slot_visible(100.0, 5, 48.0, 44.0, &range));
        assert!(!row_slot_visible(10.0, 0, 48.0, 44.0, &range));
    }

    #[test]
    fn unchanged_report_does_not_emit_twice() {
        let last = RefCell::new(None);
        let mut first = ExposureReport {
            window_active: true,
            visible_range: Some(VisibleRange {
                top: 0.0,
                bottom: 400.0,
            }),
            ..ExposureReport::default()
        };
        first.exposed.events.insert(EventKey::Device(1));
        assert!(should_emit(&last, &first));
        assert!(!should_emit(&last, &first));
        first.exposed.events.insert(EventKey::Device(2));
        assert!(should_emit(&last, &first));
    }
}
