//! State that changes while a region draws, after the region has read it.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, Entity, Global, IntoElement, Render, TestAppContext, Window, div, px,
    size,
};

use super::super::{Region, RegionBody};
use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::DesktopSession;
use akort_ui_session::test_support::test_session;

#[derive(Clone, Copy, Default)]
struct Shown(u32);

impl Global for Shown {}

/// Changes what it shows after reading it, on the first draw only.
struct Probe(Rc<RefCell<Vec<u32>>>);

impl RegionBody for Probe {
    type Key = u32;
    const KEY_COVERS_UI: bool = true;

    fn key(&self, _: &DesktopSession, cx: &App) -> u32 {
        cx.try_global::<Shown>().map_or(0, |shown| shown.0)
    }

    fn render(
        &self,
        _: &DesktopSession,
        _: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let shown = cx.default_global::<Shown>().0;
        self.0.borrow_mut().push(shown);
        if shown == 0 {
            cx.set_global(Shown(1));
            cx.notify();
        }
        div().into_any_element()
    }
}

struct Host(Entity<Region<Probe>>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let style = gpui::StyleRefinement::default();
        gpui::AnyView::from(self.0.clone()).cached(gpui::Styled::size_full(style))
    }
}

#[gpui::test]
fn a_change_made_while_drawing_is_drawn_next(cx: &mut TestAppContext) {
    let session = test_session(cx, true);
    let drawn = Rc::new(RefCell::new(Vec::new()));
    let probe = Probe(drawn.clone());
    cx.open_window(size(px(400.0), px(300.0)), {
        let session = session.clone();
        move |_, cx| Host(Region::open(&session, probe, cx))
    });
    cx.run_until_parked();
    assert_eq!(*drawn.borrow(), [0, 1]);

    session.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(*drawn.borrow(), [0, 1], "an equal key skips the notify");
}
