//! Which rows of the page were on screen, merged over its scroll areas, and what ends when the page is left.

use gpui::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement, RenderOnce, ScrollHandle, Styled,
    Subscription, WeakEntity, Window, canvas, div, px,
};

use crate::views::command_center::exposure::{ExposureFrame, ExposureReport, ExposureTracker};
use akort_ui_kit::repaint;
use akort_ui_session::session::{DesktopSession, ExposedRows, RecentSurface};

use super::{page_state, recent, state};

/// The scroll areas of the page. Recent reports first, so that a new row there is known when the others report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Recent,
    /// The paused leads above the full inbox, outside its scroll area.
    Pinned,
    Requests,
}

const PARTS: [Part; 3] = [Part::Recent, Part::Pinned, Part::Requests];

#[derive(Default)]
struct Area {
    tracker: ExposureTracker,
    /// What the last report had on screen.
    rows: ExposedRows,
    is_drawn: bool,
    was_drawn: bool,
}

#[derive(Default)]
pub(super) struct PageExposure {
    areas: [Area; PARTS.len()],
}

impl PageExposure {
    fn area(&mut self, part: Part) -> &mut Area {
        &mut self.areas[part as usize]
    }

    fn start_render(&mut self) {
        for area in &mut self.areas {
            area.was_drawn = std::mem::take(&mut area.is_drawn);
        }
    }

    /// Call where `part` is drawn, once in each render of the page.
    pub(super) fn begin(&mut self, part: Part, scroll: ScrollHandle, stride: f32) -> ExposureFrame {
        let area = self.area(part);
        area.is_drawn = true;
        area.tracker.begin_frame(scroll, stride)
    }

    /// Has the next frame of `part` reported even if it shows the same rows.
    pub(super) fn forget_report(&mut self, part: Part) {
        self.area(part).tracker.clear();
    }

    /// Forgets the areas this render left out and names them.
    fn close_undrawn(&mut self) -> Vec<Part> {
        let mut closed = Vec::new();
        for part in PARTS {
            let area = self.area(part);
            if area.was_drawn && !area.is_drawn {
                area.tracker.clear();
                area.rows = ExposedRows::default();
                closed.push(part);
            }
        }
        closed
    }

    fn rows(&self) -> ExposedRows {
        let mut all = ExposedRows::default();
        for area in &self.areas {
            all.requests.extend(area.rows.requests.iter().cloned());
            all.events.extend(area.rows.events.iter().cloned());
        }
        all
    }
}

pub(super) fn start_render(cx: &mut Context<DesktopSession>) {
    state(cx).exposure.start_render();
}

/// Tells the session about areas that another view of the page has replaced.
pub(super) fn finish_render(cx: &mut Context<DesktopSession>) {
    let closed = state(cx).exposure.close_undrawn();
    if closed.is_empty() {
        return;
    }
    let session = cx.weak_entity();
    cx.defer(move |cx| {
        session
            .update(cx, |session, cx| {
                if closed.contains(&Part::Recent) {
                    session.clear_recent_on_screen(RecentSurface::Page, cx);
                }
                let rows = state(cx).exposure.rows();
                session.note_exposed(rows, cx);
            })
            .ok();
    });
}

fn take_report(
    session: &mut DesktopSession,
    part: Part,
    report: ExposureReport,
    cx: &mut Context<DesktopSession>,
) {
    if part == Part::Recent {
        let list = recent::on_screen(session, &report, cx);
        session.set_recent_on_screen(list);
    }
    let exposure = &mut state(cx).exposure;
    exposure.area(part).rows = report.exposed;
    let rows = exposure.rows();
    session.note_exposed(rows, cx);
}

/// Reports the page's rows. Place it in the uncached root, after the page and only while the page is shown.
#[derive(IntoElement)]
pub struct PageReporter {
    session: Entity<DesktopSession>,
    covered: bool,
}

impl PageReporter {
    /// `covered`: a layer lies over the page in this frame.
    pub fn new(session: &Entity<DesktopSession>, covered: bool) -> Self {
        Self {
            session: session.clone(),
            covered,
        }
    }
}

impl RenderOnce for PageReporter {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { session, covered } = self;
        let exposure = &mut page_state(session.entity_id(), cx).exposure;
        let reporters = PARTS.map(|part| {
            let session = session.downgrade();
            exposure
                .area(part)
                .tracker
                .reporter(covered, move |report, _, cx| {
                    session
                        .update(cx, |session, cx| take_report(session, part, report, cx))
                        .ok();
                })
        });
        div().absolute().size(px(0.0)).children(reporters)
    }
}

/// Alive while the page is on screen.
struct PageVisit {
    _keys: Subscription,
}

impl PageVisit {
    fn open(session: WeakEntity<DesktopSession>, cx: &mut Context<Self>) -> Self {
        let id = session.entity_id();
        let keys = cx.observe_keystrokes(move |_, _, window, cx| {
            if page_state(id, cx).arming.disarm() {
                repaint::panel(window, cx);
            }
        });
        cx.on_release(move |_, cx| {
            let page = page_state(id, cx);
            page.arming.disarm();
            page.hovered = None;
            page.exposure.start_render();
            page.exposure.close_undrawn();
            session
                .update(cx, |session, cx| {
                    session.clear_recent_on_screen(RecentSurface::Page, cx);
                })
                .ok();
        })
        .detach();
        Self { _keys: keys }
    }
}

/// Place in every view of the page; its state goes when the page leaves the screen.
pub(super) fn visit(cx: &mut Context<DesktopSession>) -> AnyElement {
    let session = cx.weak_entity();
    canvas(
        move |_, window, cx| {
            window.use_keyed_state("home-visit", cx, |_, cx| PageVisit::open(session, cx));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size(px(0.0))
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests(ids: &[&str]) -> ExposedRows {
        ExposedRows {
            requests: ids.iter().map(|id| (*id).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn rows_of_all_areas_are_merged_and_a_replaced_area_takes_its_own_along() {
        let mut page = PageExposure::default();
        page.start_render();
        page.begin(Part::Pinned, ScrollHandle::new(), 0.0);
        page.begin(Part::Requests, ScrollHandle::new(), 0.0);
        assert_eq!(page.close_undrawn(), []);
        page.area(Part::Pinned).rows = requests(&["batch"]);
        page.area(Part::Requests).rows = requests(&["request"]);
        assert_eq!(page.rows(), requests(&["batch", "request"]));

        page.start_render();
        page.begin(Part::Requests, ScrollHandle::new(), 0.0);
        assert_eq!(page.close_undrawn(), [Part::Pinned]);
        assert_eq!(page.rows(), requests(&["request"]));

        page.start_render();
        assert_eq!(page.close_undrawn(), [Part::Requests]);
        page.start_render();
        assert_eq!(page.close_undrawn(), []);
        assert_eq!(page.rows(), ExposedRows::default());
    }
}
