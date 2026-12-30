//! What a window has to paint before Approve unlocks, and what closing the inspector lets go of.

use std::time::Duration;

use gpui::{
    Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, VisualTestContext, Window,
    WindowId, div,
};

use super::state::{PictureCanvasState, record_paint, retry_picture};
use crate::design_inspector::loader::DesignLoadError;
use crate::design_inspector::test_support::*;
use crate::design_inspector::*;

struct Host {
    session: Entity<DesktopSession>,
    is_open: bool,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session = &self.session;
        let body = self
            .is_open
            .then(|| session.update(cx, |s, cx| render_design_inspector_body(s, 0.0, cx)));
        div().size_full().children(body)
    }
}

struct Bench<'a> {
    rt: Runtime,
    session: Entity<DesktopSession>,
    host: Entity<Host>,
    vcx: &'a mut VisualTestContext,
    key: ArtifactCacheKey,
}

impl<'a> Bench<'a> {
    /// A design with two artboards that is loaded, but not yet in any window.
    fn new(cx: &'a mut TestAppContext) -> (Self, std::sync::Weak<loader::LoadedDesign>) {
        let (rt, _store, session) = boot(cx);
        let design = load(&rt, &["a", "b"]);
        let weak = Arc::downgrade(&design);
        let key = session.update(cx, |s, cx| {
            let key = put_on_screen(s, attached(&design), cx);
            let fetch_state = ArtifactFetchState::Loaded {
                key: key.clone(),
                design,
            };
            cx.default_global::<DesignInspectorUiState>().fetch_state = fetch_state;
            key
        });
        let hosted = session.clone();
        let (host, vcx) = cx.add_window_view(|_, _| Host {
            session: hosted,
            is_open: false,
        });
        let bench = Self {
            rt,
            session,
            host,
            vcx,
            key,
        };
        (bench, weak)
    }

    fn draw(&mut self) {
        self.host.update(self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
        self.vcx.update(|window, cx| window.draw(cx).clear(cx));
        self.vcx.run_until_parked();
    }

    fn open(&mut self, is_open: bool) {
        self.host.update(self.vcx, |host, _| host.is_open = is_open);
        self.draw();
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        for _ in 0..4_000 {
            self.draw();
            if done(self) {
                return;
            }
            self.rt
                .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
        panic!("timed out waiting for {what}");
    }

    fn block(&mut self) -> Option<&'static str> {
        let key = self.key.clone();
        self.session
            .update(self.vcx, |s, cx| approve_block(s, &key, cx))
    }

    fn until_allowed(&mut self) {
        self.until("a painted picture", |bench| {
            bench.block().is_none() && !bench.canvas(|canvas| canvas.queue.is_busy())
        });
    }

    fn canvas<T>(&mut self, read: impl FnOnce(&mut PictureCanvasState) -> T) -> T {
        self.vcx
            .update(|_, cx| read(cx.default_global::<PictureCanvasState>()))
    }

    /// Reports for this window what a graphics card out of memory would.
    fn fail_to_paint(&mut self) {
        let weak = self.session.downgrade();
        self.vcx.update(|window, cx| {
            let canvas = cx.default_global::<PictureCanvasState>();
            let picture = canvas.picture.clone().expect("a picture on show");
            let error = Err(DesignLoadError::Paint("no room".to_owned()));
            let window = window.window_handle().window_id();
            record_paint(&weak, &picture, window, error, cx);
        });
    }
}

#[gpui::test]
fn approve_needs_a_window_that_painted_the_current_artboard(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.session.clone().update(bench.vcx, |s, cx| {
        let ui = cx.default_global::<DesignInspectorUiState>();
        let design = Arc::clone(ui.fetch_state.design().unwrap());
        picture_canvas::show_design(s, design, "a", cx);
    });
    bench.vcx.run_until_parked();
    assert!(bench.canvas(|canvas| canvas.has_picture()), "decoded");
    assert!(bench.block().is_some(), "but in no window");

    bench.open(true);
    bench.until_allowed();
    let key = bench.key.clone();
    let elsewhere = bench.session.clone().update(bench.vcx, |s, cx| {
        trigger_approve(s, &key, WindowId::default(), cx)
    });
    assert_eq!(elsewhere, Err("Look at the design in this window first"));

    let session = bench.session.clone();
    session.update(bench.vcx, |_, cx| select_artboard("b", cx));
    let is_blocked = bench.vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        session.update(cx, |s, cx| approve_block(s, &key, cx).is_some())
    });
    assert!(is_blocked, "the other artboard is not drawn yet");
    bench.until_allowed();

    session.update(bench.vcx, |s, cx| {
        let source = AkDesignSource::Inline {
            title: "Other".to_owned(),
            source: "design \"D\" version=1 {}".to_owned(),
            pill: ".akd",
        };
        open_akdesign_source(s, source, cx);
    });
    assert!(bench.block().is_some(), "a preview is on the canvas");
}

#[gpui::test]
fn a_picture_that_cannot_be_painted_is_a_problem_until_a_retry_works(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.open(true);
    bench.until_allowed();

    bench.fail_to_paint();
    assert!(bench.block().is_some());
    let code = bench.canvas(|canvas| canvas.problem().map(DesignLoadError::code));
    assert_eq!(code, Some("PICTURE_NOT_PAINTED"));

    let session = bench.session.clone();
    session.update(bench.vcx, |s, cx| retry_picture(s, cx));
    assert!(bench.block().is_some(), "nothing is painted again yet");
    bench.until_allowed();
}

#[gpui::test]
fn a_sharper_picture_nobody_wants_any_more_is_dropped(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.open(true);
    bench.until_allowed();
    let scale = |canvas: &mut PictureCanvasState| canvas.picture.as_ref().unwrap().map.scale();
    let fitted = bench.canvas(scale);
    assert!(fitted < 4.0);

    bench.canvas(|canvas| canvas.zoom = Some(4.0));
    bench.draw();
    assert!(bench.canvas(|canvas| canvas.queue.is_busy()));
    bench.canvas(|canvas| canvas.zoom = None);
    bench.draw();
    bench.until("the drawing to end", |bench| {
        !bench.canvas(|canvas| canvas.queue.is_busy())
    });
    assert_eq!(bench.canvas(scale), fitted);
    assert!(bench.canvas(|canvas| canvas.problem().is_none()));

    bench.canvas(|canvas| canvas.zoom = Some(4.0));
    bench.until("the sharper picture", |bench| bench.canvas(scale) > fitted);
}

#[gpui::test]
fn closing_the_inspector_lets_go_of_the_design_and_the_work_on_it(cx: &mut TestAppContext) {
    let (mut bench, design) = Bench::new(cx);
    bench.open(true);
    bench.until_allowed();
    assert!(design.upgrade().is_some());
    bench.open(false);
    assert!(
        design.upgrade().is_none(),
        "something still holds the design"
    );
    assert!(bench.block().is_some());

    // It is fetched again when it is back on screen, and that stops when it is closed meanwhile.
    bench.open(true);
    let is_loading = |bench: &mut Bench<'_>| {
        bench.vcx.update(|_, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            let is_loading = matches!(ui.fetch_state, ArtifactFetchState::Loading { .. });
            assert_eq!(is_loading, ui.fetching.is_some());
            is_loading
        })
    };
    assert!(is_loading(&mut bench));
    bench.open(false);
    assert!(!is_loading(&mut bench));
}
