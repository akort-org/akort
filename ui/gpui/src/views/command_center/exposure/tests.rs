use std::collections::BTreeSet;

use gpui::{
    AnyView, AppContext as _, Context, Entity, InteractiveElement, Render,
    StatefulInteractiveElement, StyleRefinement, TestAppContext, VisualTestContext, point, size,
};

use super::*;

const ROW_HEIGHT: f32 = 40.0;
const LIST_WIDTH: f32 = 200.0;
/// Two and a half rows, so that the third is just half visible.
const LIST_HEIGHT: f32 = 100.0;

type Step = Box<dyn FnOnce(&mut Window, &mut App)>;

/// The cached region that draws the rows.
struct List {
    tracker: ExposureTracker,
    scroll: ScrollHandle,
    rows: u64,
    renders: usize,
    /// Runs once, while this row is laid out, or an untracked element above all rows.
    during_layout: Option<(Option<u64>, Step)>,
}

impl Render for List {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let frame = self.tracker.begin_frame(self.scroll.clone(), ROW_HEIGHT);
        let (place, step) = self.during_layout.take().unzip();
        let mut step = step;
        let mut content = |at: Option<u64>| {
            let step = step.take_if(|_| place == Some(at));
            canvas(
                move |_, window, cx| {
                    if let Some(step) = step {
                        step(window, cx);
                    }
                },
                |_, _, _, _| {},
            )
            .w_full()
        };
        let heading = content(None).h(px(0.0));
        div()
            .id("list")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(frame.viewport_probe())
            .child(heading)
            .children((0..self.rows).map(|row| {
                let content = content(Some(row)).h(px(ROW_HEIGHT)).into_any_element();
                frame.track_event(row as usize, &[EventKey::Device(row)], content)
            }))
    }
}

/// The uncached root: it places the list, and the reporter beside it.
struct Host {
    list: Entity<List>,
    tracker: ExposureTracker,
    open: bool,
    covered: bool,
    covers: Covers,
    clip_width: f32,
    /// Runs once, after the whole frame painted and before its report is delivered.
    before_delivery: Option<Step>,
    reports: Rc<RefCell<Vec<ExposureReport>>>,
}

impl Render for Host {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let root = div().size_full();
        if !self.open {
            return root;
        }
        let list = AnyView::from(self.list.clone())
            .cached(StyleRefinement::default().size_full())
            .into_any_element();
        let height = px(LIST_HEIGHT).min(window.viewport_size().height);
        let area = div().w(px(LIST_WIDTH)).h(height).child(list);
        let clip = div()
            .w(px(self.clip_width))
            .h(height)
            .overflow_hidden()
            .child(area.flex_none());
        let reports = Rc::clone(&self.reports);
        let reporter = self
            .tracker
            .reporter(self.covered, &self.covers, move |report, _, _| {
                reports.borrow_mut().push(report);
            });
        let before_delivery = self.before_delivery.take();
        // Deferred calls run in order, so this one comes before that of the reporter.
        let hook = canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                if let Some(step) = before_delivery {
                    window.defer(cx, step);
                }
            },
        );
        root.child(clip).child(hook).child(reporter)
    }
}

struct Fixture<'a> {
    host: Entity<Host>,
    list: Entity<List>,
    tracker: ExposureTracker,
    scroll: ScrollHandle,
    reports: Rc<RefCell<Vec<ExposureReport>>>,
    vcx: &'a mut VisualTestContext,
}

impl<'a> Fixture<'a> {
    /// Opens a list of ten rows in an active window, under a dialog, with no report pending.
    fn covered(cx: &'a mut TestAppContext) -> Self {
        let tracker = ExposureTracker::new();
        let scroll = ScrollHandle::new();
        let reports = Rc::new(RefCell::new(Vec::new()));
        let (host, vcx) = cx.add_window_view(|_, cx| Host {
            list: cx.new(|_| List {
                tracker: tracker.clone(),
                scroll: scroll.clone(),
                rows: 10,
                renders: 0,
                during_layout: None,
            }),
            tracker: tracker.clone(),
            open: true,
            covered: true,
            covers: Covers::default(),
            clip_width: LIST_WIDTH,
            before_delivery: None,
            reports: reports.clone(),
        });
        vcx.update(|window, _| window.activate_window());
        vcx.run_until_parked();
        let last = reports.borrow().last().cloned();
        let last = last.expect("a covered frame reports that nothing is exposed");
        assert!(last.window_active && last.covered);
        for report in reports.borrow_mut().drain(..) {
            assert_eq!(report.exposed, ExposedRows::default());
        }
        let list = host.read_with(vcx, |host, _| host.list.clone());
        Self {
            host,
            list,
            tracker,
            scroll,
            reports,
            vcx,
        }
    }

    /// Changes the root and lets it draw; the list is not notified.
    fn change(&mut self, change: impl FnOnce(&mut Host)) {
        self.host.update(self.vcx, |host, cx| {
            change(host);
            cx.notify();
        });
        self.vcx.run_until_parked();
    }

    fn repaint_list(&mut self) {
        self.list.update(self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
    }

    fn renders(&mut self) -> usize {
        self.list.read_with(self.vcx, |list, _| list.renders)
    }

    fn take_reports(&self) -> Vec<ExposureReport> {
        std::mem::take(&mut self.reports.borrow_mut())
    }
}

fn events(rows: std::ops::Range<u64>) -> BTreeSet<EventKey> {
    rows.map(EventKey::Device).collect()
}

/// Rows 0 and 1 were never reported, and the frame after the scroll was.
fn assert_scrolled_by_two_rows(reports: &[ExposureReport]) {
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].exposed.events, events(2..5));
    let first = reports[0].first_event.expect("event rows were painted");
    assert_eq!(first.top, -2.0 * ROW_HEIGHT);
}

fn rect(left: f32, top: f32, width: f32, height: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(left), px(top)), size(px(width), px(height)))
}

#[gpui::test]
fn uncovering_and_closing_before_the_next_frame_reports_nothing(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    fixture.change(|host| {
        host.covered = false;
        host.open = false;
    });
    assert_eq!(fixture.take_reports(), []);
}

#[gpui::test]
fn uncovering_reports_once_from_the_next_frame_without_a_repaint(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    let renders = fixture.renders();

    fixture.change(|host| host.covered = false);
    let reports = fixture.take_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].exposed.events, events(0..3));
    assert!(reports[0].window_active && !reports[0].covered);

    fixture.change(|_| {});
    assert_eq!(fixture.take_reports(), [], "an equal frame reports nothing");
    assert_eq!(fixture.renders(), renders, "the list was only replayed");
}

#[gpui::test]
fn an_inactive_window_exposes_nothing(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    fixture.change(|host| host.covered = false);
    fixture.take_reports();

    fixture.vcx.deactivate_window();
    let reports = fixture.take_reports();
    assert_eq!(reports.len(), 1);
    assert!(!reports[0].window_active);
    assert_eq!(reports[0].exposed, ExposedRows::default());
}

#[gpui::test]
fn a_scroll_between_paint_and_delivery_drops_the_old_rows(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    let scroll = fixture.scroll.clone();
    fixture.change(|host| {
        host.covered = false;
        host.before_delivery = Some(Box::new(move |_, _| {
            scroll.set_offset(point(px(0.0), px(-2.0 * ROW_HEIGHT)));
        }));
    });
    assert_scrolled_by_two_rows(&fixture.take_reports());
}

#[gpui::test]
fn a_scroll_during_layout_drops_the_frame_and_repaints(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    for place in [None, Some(0), Some(1), Some(9)] {
        let renders = fixture.renders();
        let (host, list) = (fixture.host.clone(), fixture.list.clone());
        let scroll = fixture.scroll.clone();
        let reveal: Step = Box::new(move |_, _| {
            scroll.set_offset(point(px(0.0), px(-2.0 * ROW_HEIGHT)));
        });
        // One update, so that the uncovered frame is the one that scrolls.
        fixture.vcx.update(|_, cx| {
            host.update(cx, |host, cx| {
                host.covered = false;
                cx.notify();
            });
            list.update(cx, |list, cx| {
                list.during_layout = Some((place, reveal));
                cx.notify();
            });
        });
        fixture.vcx.run_until_parked();
        assert_scrolled_by_two_rows(&fixture.take_reports());
        assert_eq!(fixture.renders(), renders + 2, "one repaint: {place:?}");

        fixture.scroll.set_offset(point(px(0.0), px(0.0)));
        fixture.change(|host| host.covered = true);
        fixture.take_reports();
    }
}

#[gpui::test]
fn a_resize_between_paint_and_delivery_drops_the_old_rows(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    fixture.change(|host| {
        host.covered = false;
        host.before_delivery = Some(Box::new(|window, cx| {
            window.resize(size(px(LIST_WIDTH), px(ROW_HEIGHT)));
            window.bounds_changed(cx);
        }));
    });
    let reports = fixture.take_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].exposed.events, events(0..1));
}

#[gpui::test]
fn invalidating_or_closing_beats_a_queued_report(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    let supersede: [fn(&ExposureTracker); 2] =
        [ExposureTracker::invalidate_geometry, ExposureTracker::clear];
    for supersede in supersede {
        let tracker = fixture.tracker.clone();
        fixture.change(|host| {
            host.covered = false;
            host.before_delivery = Some(Box::new(move |_, _| supersede(&tracker)));
        });
        assert_eq!(fixture.take_reports(), []);

        fixture.change(|host| host.covered = true);
        fixture.repaint_list();
        fixture.take_reports();
    }
}

#[gpui::test]
fn a_list_cut_off_sideways_reports_the_visible_width(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    fixture.change(|host| {
        host.covered = false;
        host.clip_width = LIST_WIDTH / 4.0;
    });
    let reports = fixture.take_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].exposed.events, events(0..0));
    let first = reports[0].first_event.expect("event rows were painted");
    assert_eq!(first.width, LIST_WIDTH);
    let visible = reports[0].visible.expect("the area has a size");
    assert_eq!(visible.size.width, px(LIST_WIDTH / 4.0));
}

#[gpui::test]
fn a_list_without_rows_still_reports_its_scroll_area(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    fixture.list.update(fixture.vcx, |list, _| list.rows = 0);
    fixture.repaint_list();
    fixture.take_reports();

    fixture.change(|host| host.covered = false);
    let reports = fixture.take_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].first_event, None);
    let visible = reports[0].visible.expect("the area has a size");
    assert_eq!(
        (visible.top(), visible.bottom()),
        (px(0.0), px(LIST_HEIGHT))
    );
}

#[test]
fn a_row_counts_when_half_of_its_full_area_is_visible() {
    let clip = rect(0.0, 100.0, 300.0, 200.0);
    let row = |top| rect(0.0, top, 300.0, 44.0);
    assert!(is_row_on_screen(row(100.0), clip, &[]));
    assert!(is_row_on_screen(row(78.0), clip, &[]));
    assert!(!is_row_on_screen(row(77.0), clip, &[]));
    assert!(is_row_on_screen(row(278.0), clip, &[]));
    assert!(!is_row_on_screen(row(279.0), clip, &[]));
    assert!(!is_row_on_screen(row(400.0), clip, &[]));

    // An 8 px slice that fills its scroll area is still not half of a 44 px row.
    assert!(!is_row_on_screen(
        row(100.0),
        rect(0.0, 100.0, 300.0, 8.0),
        &[]
    ));

    assert!(is_row_on_screen(
        row(100.0),
        rect(0.0, 0.0, 150.0, 600.0),
        &[]
    ));
    assert!(!is_row_on_screen(
        row(100.0),
        rect(0.0, 0.0, 149.0, 600.0),
        &[]
    ));
    assert!(!is_row_on_screen(rect(0.0, 100.0, 300.0, 0.0), clip, &[]));
}

#[test]
fn row_zero_top_derives_from_scrolled_uniform_list_index() {
    assert_eq!(row_zero_top(540.0, 10, 44.0), 100.0);
    assert_eq!(row_zero_top(100.0, 10, 44.0), -340.0);
}

#[gpui::test]
fn a_redraw_elsewhere_checks_no_row_again(cx: &mut TestAppContext) {
    let mut fixture = Fixture::covered(cx);
    let checks = |fixture: &Fixture| fixture.tracker.state.borrow().row_checks;
    fixture.change(|host| host.covered = false);
    assert_eq!(fixture.take_reports().len(), 1);
    let known = checks(&fixture);
    for _ in 0..3 {
        fixture.change(|_| {});
    }
    assert_eq!(checks(&fixture), known);

    fixture.repaint_list();
    assert_eq!(checks(&fixture), known + 1, "it was painted again");
    assert_eq!(fixture.take_reports(), [], "with the same rows");
    fixture.change(|_| {});
    assert_eq!(checks(&fixture), known + 1);

    fixture.change(|host| host.covered = true);
    assert_eq!(checks(&fixture), known + 2);
    assert_eq!(fixture.take_reports().len(), 1);
}
