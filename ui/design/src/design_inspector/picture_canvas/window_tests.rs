//! What a window has to paint before Approve unlocks, and what closing the inspector lets go of.

use std::time::Duration;

use gpui::{
    AnyWindowHandle, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext,
    VisualTestContext, Window, div, size,
};

use super::state::{PictureCanvasState, retry_picture};
use super::view::REFUSE_IMAGES;
use crate::design_inspector::loader::DesignLoadError;
use crate::design_inspector::review::approve_block_in;
use crate::design_inspector::test_support::*;
use crate::design_inspector::*;
use akort_client::shadow::atlas::NODE_MAP_VIEW;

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
            // The first render resets what was loaded if no node is selected yet.
            select_node(Some(NODE_MAP_VIEW.to_owned()), cx);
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

    fn window(&mut self) -> AnyWindowHandle {
        self.vcx.update(|window, _| window.window_handle())
    }

    /// Why Approve in `window` would do nothing at this very moment.
    fn block_in(&mut self, window: AnyWindowHandle) -> Option<&'static str> {
        let (key, id) = (self.key.clone(), Some(window.window_id()));
        self.session
            .update(self.vcx, |s, cx| approve_block_in(s, &key, id, cx))
    }

    fn select(&mut self, artboard: &str) {
        self.session
            .update(self.vcx, |_, cx| select_artboard(artboard, cx));
    }

    fn resize(&mut self, width: f32, height: f32) {
        self.vcx.simulate_resize(size(px(width), px(height)));
        self.draw();
    }
}

const NOT_DRAWN: &str = "Wait for the design to be drawn";
const NOT_HERE: &str = "Look at the design in this window first";

#[gpui::test]
fn approve_needs_a_frame_of_the_design_and_not_just_its_picture(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.session.clone().update(bench.vcx, |s, cx| {
        let ui = cx.default_global::<DesignInspectorUiState>();
        let design = Arc::clone(ui.fetch_state.design().unwrap());
        picture_canvas::show_design(s, design, "a", cx);
    });
    bench.vcx.run_until_parked();
    assert!(bench.canvas(|canvas| canvas.has_picture()), "decoded");
    assert_eq!(bench.block(), Some(NOT_DRAWN), "but in no window");

    bench.open(true);
    bench.until_allowed();
    bench.session.clone().update(bench.vcx, |s, cx| {
        let source = AkDesignSource::Inline {
            title: "Other".to_owned(),
            source: "design \"D\" version=1 {}".to_owned(),
            pill: ".akd",
        };
        open_akdesign_source(s, source, cx);
    });
    assert_eq!(bench.block(), Some(NOT_DRAWN), "a preview was opened");
}

#[gpui::test]
fn selecting_another_artboard_blocks_before_the_next_frame(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.open(true);
    bench.until_allowed();
    let window = bench.window();
    let session = bench.session.clone();
    let key = bench.key.clone();
    // Nothing is drawn within one update.
    let (seen, stale) = session.update(bench.vcx, |s, cx| {
        let id = Some(window.window_id());
        let seen = approve_block_in(s, &key, id, cx);
        select_artboard("b", cx);
        let stale = trigger_approve(s, &key, window.window_id(), cx);
        (seen, stale)
    });
    assert_eq!((seen, stale), (None, Err(NOT_DRAWN)));
    bench.until_allowed();
    assert_eq!(bench.block_in(window), None);
}

#[gpui::test]
fn another_revision_of_the_same_bytes_needs_its_own_frame(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.open(true);
    bench.until_allowed();
    let session = bench.session.clone();
    let (key, blocked) = session.update(bench.vcx, |s, cx| {
        let shown = cx
            .default_global::<DesignInspectorUiState>()
            .displayed
            .clone();
        let mut next = shown.expect("a design under review").artifact;
        next.revision += 1;
        let key = put_on_screen(s, next, cx);
        let blocked = approve_block(s, &key, cx);
        (key, blocked)
    });
    assert_eq!(blocked, Some(NOT_DRAWN));
    bench.key = key;
    bench.until_allowed();
}

#[gpui::test]
fn each_window_answers_for_its_own_latest_frame(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.open(true);
    bench.until_allowed();
    let first = bench.window();
    let hosted = bench.session.clone();
    let other = bench
        .vcx
        .open_window(size(px(900.0), px(600.0)), |_, _| Host {
            session: hosted,
            is_open: false,
        });
    let second = AnyWindowHandle::from(other);
    let draw_second = |bench: &mut Bench<'_>, is_open: bool| {
        let host = other.update(bench.vcx, |host, _, cx| {
            host.is_open = is_open;
            cx.notify();
        });
        host.expect("the second window is open");
        let drawn = second.update(bench.vcx, |_, window, cx| window.draw(cx).clear(cx));
        drawn.expect("the second window is open");
        bench.vcx.run_until_parked();
    };
    draw_second(&mut bench, false);
    assert_eq!(
        (bench.block_in(first), bench.block_in(second)),
        (None, Some(NOT_HERE))
    );

    draw_second(&mut bench, true);
    assert_eq!(
        (bench.block_in(first), bench.block_in(second)),
        (None, None)
    );

    // Too small for anything below the header.
    bench.resize(40.0, 10.0);
    assert_eq!(
        (bench.block_in(first), bench.block_in(second)),
        (Some(NOT_HERE), None)
    );

    draw_second(&mut bench, false);
    assert_eq!(bench.block_in(first), Some(NOT_DRAWN), "neither shows it");
    assert_eq!(bench.block_in(second), Some(NOT_DRAWN));

    bench.resize(1_200.0, 800.0);
    bench.until_allowed();
    assert_eq!(
        (bench.block_in(first), bench.block_in(second)),
        (None, Some(NOT_HERE))
    );
    bench.select("b");
    assert_eq!(bench.block_in(second), Some(NOT_DRAWN));
}

#[gpui::test]
fn a_picture_that_cannot_be_painted_is_a_problem_until_a_retry_works(cx: &mut TestAppContext) {
    let (mut bench, _) = Bench::new(cx);
    bench.open(true);
    bench.until_allowed();

    REFUSE_IMAGES.set(true);
    bench.until("the smallest picture to be refused", |bench| {
        bench.canvas(|canvas| !canvas.has_picture() && !canvas.queue.is_busy())
    });
    let failed = "This artboard could not be drawn. Refresh to try again";
    assert_eq!(bench.block(), Some(failed));
    let code = bench.canvas(|canvas| canvas.problem().map(DesignLoadError::code));
    assert_eq!(code, Some("PICTURE_NOT_PAINTED"));

    REFUSE_IMAGES.set(false);
    let session = bench.session.clone();
    session.update(bench.vcx, |s, cx| retry_picture(s, cx));
    assert_eq!(bench.block(), Some(NOT_DRAWN), "no frame shows it yet");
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
