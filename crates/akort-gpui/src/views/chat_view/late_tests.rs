//! Content that arrives after its row was measured.

use std::collections::HashSet;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, Pixels, Render, SharedString, TestAppContext, VisualTestContext,
    Window, div, px, size,
};

use super::{ended, waits_for, waits_for_slot};
use crate::views::chat_view::model::{ChatModel, ChatStyle};
use crate::views::chat_view::registry::{Surface, open};
use crate::views::chat_view::rows::RowId;
use crate::views::chat_view::test_host::Screen;
use crate::views::chat_view::test_rows::{THREAD, TestThread, id, text};
use crate::views::chat_view::view::{ChatView, RowScope};
use crate::views::scale_counters;

const ROW_H: f32 = 40.0;
const LOADED_H: f32 = 140.0;

/// Loads that ended, by key.
#[derive(Default)]
struct Loaded(HashSet<&'static str>);

impl gpui::Global for Loaded {}

/// Two conversations side by side; the message with the text "image" has one.
struct Host {
    model: ChatModel,
    left: Option<Entity<ChatView>>,
    right: Option<Entity<ChatView>>,
    frames: usize,
}

fn row(scope: &RowScope, is_left: bool, cx: &mut gpui::App) -> AnyElement {
    let index = scope.row.item.expect("only messages");
    let item = scope.rows.window().row(index).expect("loaded");
    let mut height = ROW_H;
    for key in ["image", "full"] {
        if **item == expected(key, item.ordinal) {
            if cx.default_global::<Loaded>().0.contains(key) {
                height = LOADED_H;
            } else if key == "image" {
                waits_for(key, cx);
            } else {
                waits_for_slot(cx);
            }
        }
    }
    let RowId::Item(name) = &scope.row.id else {
        panic!("only messages");
    };
    let name = format!("{}{name}", if is_left { "left-" } else { "right-" });
    div()
        .h(px(height))
        .debug_selector(|| name)
        .into_any_element()
}

fn expected(body: &str, ordinal: u64) -> crate::v1::TranscriptItem {
    crate::v1::TranscriptItem {
        thread_id: THREAD.to_owned(),
        ordinal,
        ..text(body)
    }
}

impl Render for Host {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames += 1;
        let window_id = window.window_handle().window_id();
        let mut pane = |surface, is_left: bool| {
            let view = open(surface, window_id, THREAD, |_, _, _| 0.0, cx);
            view.update(cx, |view, _| view.sync(&self.model));
            let list = view
                .read(cx)
                .render_rows(move |scope, _, cx| Some(row(&scope, is_left, cx)));
            (view, div().w(px(400.0)).h_full().child(list))
        };
        let (left, left_pane) = pane(Surface::Coordinator, true);
        let (right, right_pane) = pane(Surface::InlineAgent, false);
        (self.left, self.right) = (Some(left), Some(right));
        div()
            .size_full()
            .flex()
            .flex_row()
            .child(left_pane)
            .child(right_pane)
    }
}

struct Fixture {
    host: Entity<Host>,
    vcx: VisualTestContext,
}

/// The message with content still to load, just above the screen once the reader is at `TOP`.
const LATE: usize = 28;
const TOP: usize = 30;

impl Fixture {
    fn open(body: &'static str, cx: &mut TestAppContext) -> Self {
        let mut thread = TestThread::new(0);
        let mut made = 0;
        thread.append(100, |_| {
            made += 1;
            text(if made == LATE + 1 { body } else { "words" })
        });
        let model = ChatModel {
            window: thread.window(),
            style: ChatStyle::default(),
            ..Default::default()
        };
        let handle = cx.open_window(size(px(800.0), px(600.0)), |_, _| Host {
            model,
            left: None,
            right: None,
            frames: 0,
        });
        let host = handle.root(cx).expect("the window has a root");
        let mut vcx = VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();
        let top = RowId::Item(name(TOP));
        host.update(&mut vcx, |host, cx| {
            for view in [&host.left, &host.right].into_iter().flatten() {
                assert!(view.read(cx).scroll_to_row(&top));
            }
            cx.notify();
        });
        vcx.run_until_parked();
        let mut fixture = Self { host, vcx };
        assert_eq!(
            fixture.waiting(),
            [1, 1],
            "the row is built above the screen"
        );
        assert_eq!(fixture.y("left", TOP), Some(px(0.0)));
        fixture
    }

    fn waiting(&self) -> [usize; 2] {
        self.host.read_with(&self.vcx, |host, cx| {
            [&host.left, &host.right]
                .map(|view| view.as_ref().expect("drawn").read(cx).waiting_rows())
        })
    }

    /// Rows built by one more frame.
    fn redraw(&mut self) -> usize {
        scale_counters::take();
        self.host.update(&mut self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
        let counts = scale_counters::take();
        counts.rows(scale_counters::Surface::Coordinator).built
            + counts.rows(scale_counters::Surface::AgentChat).built
    }

    fn frames(&self) -> usize {
        self.host.read_with(&self.vcx, |host, _| host.frames)
    }

    fn end(&mut self, key: &'static str, is_loaded: bool) {
        self.vcx.update(|_, cx| {
            if is_loaded {
                cx.default_global::<Loaded>().0.insert(key);
            }
            ended(key, cx);
        });
    }

    fn y(&mut self, side: &str, index: usize) -> Option<Pixels> {
        let name: &'static str = Box::leak(format!("{side}-{}", name(index)).into_boxed_str());
        self.vcx.debug_bounds(name).map(|bounds| bounds.top())
    }

    fn scroll(&mut self, delta: f32) {
        self.vcx.update(|window, cx| {
            window.dispatch_event(Screen::wheel(delta), cx);
        });
        self.vcx.run_until_parked();
    }
}

fn name(index: usize) -> SharedString {
    id(1_000_000 + u64::try_from(index).expect("small")).into()
}

#[gpui::test]
fn only_the_waiting_row_is_measured_again_and_scrolling_back_does_not_jump(
    cx: &mut TestAppContext,
) {
    let mut fixture = Fixture::open("image", cx);
    let plain = fixture.redraw();
    assert_eq!(fixture.redraw(), plain);
    fixture.end("image", true);
    assert_eq!(fixture.redraw(), plain + 2, "one row in each conversation");
    assert_eq!(fixture.waiting(), [0, 0]);
    assert_eq!(fixture.redraw(), plain);

    assert_eq!(fixture.y("left", TOP), Some(px(0.0)), "nothing moved");
    fixture.scroll(60.0);
    assert_eq!(fixture.y("left", TOP), Some(px(60.0)));
    fixture.scroll(40.0);
    assert_eq!(fixture.y("left", TOP), Some(px(100.0)), "no jump");
    assert_eq!(fixture.y("left", LATE), Some(px(100.0 - ROW_H - LOADED_H)));
}

#[gpui::test]
fn a_load_that_never_ends_costs_no_frame_and_no_extra_row(cx: &mut TestAppContext) {
    let mut fixture = Fixture::open("image", cx);
    let plain = fixture.redraw();
    let frames = fixture.frames();
    for _ in 0..10 {
        let clock = fixture.vcx.executor();
        clock.advance_clock(std::time::Duration::from_secs(10));
        fixture.vcx.run_until_parked();
    }
    assert_eq!(fixture.frames(), frames);
    assert_eq!(fixture.redraw(), plain);
    fixture.end("another image", false);
    assert_eq!(fixture.redraw(), plain, "the load of another row");
    assert_eq!(fixture.waiting(), [1, 1]);
}

#[gpui::test]
fn a_row_that_found_no_free_slot_is_built_again_when_any_load_ends(cx: &mut TestAppContext) {
    let mut fixture = Fixture::open("full", cx);
    let plain = fixture.redraw();
    fixture.end("another image", false);
    assert_eq!(fixture.redraw(), plain + 2);
    assert_eq!(fixture.waiting(), [1, 1], "still no slot");
}

#[gpui::test]
fn a_row_that_leaves_the_window_is_forgotten(cx: &mut TestAppContext) {
    let mut fixture = Fixture::open("image", cx);
    fixture.host.update(&mut fixture.vcx, |host, cx| {
        host.model.window = TestThread::new(3).window();
        cx.notify();
    });
    fixture.vcx.run_until_parked();
    assert_eq!(fixture.waiting(), [0, 0]);
}
