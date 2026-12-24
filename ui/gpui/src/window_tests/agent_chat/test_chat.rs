//! A main window with an inline agent chat, and pop-outs of the same thread beside it.

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, Pixels, PlatformInput, Point, ScrollDelta, ScrollEvent,
    SharedString, TestAppContext, VisualTestContext, point, px, size,
};

use crate::views::popout::PopoutView;
use crate::window_tests::scale::ScaleApp;
use akort_ui_chat::agent_chat::test_support::row_gap;
use akort_ui_chat::chat_view::test_support::{self as conversations, ChatView, RowId, Surface};
use akort_ui_session::session::WindowKey;
use akort_ui_session::test_support::scale::{
    Scale, coordinator_id, mission_id, put_row, row_id, thread_id,
};

/// Less than the list measures ahead of scrolling.
const STEP: f32 = 300.0;
const TRANSCRIPT: &str = "agent-chat-transcript";

fn selector(name: &str) -> &'static str {
    Box::leak(name.to_owned().into_boxed_str())
}

/// One window that shows an agent chat.
pub(super) struct Screen {
    pub(super) vcx: VisualTestContext,
    surface: Surface,
}

impl Screen {
    pub(super) fn bounds(&mut self, name: &str) -> Option<Bounds<Pixels>> {
        self.vcx.debug_bounds(selector(name))
    }

    /// The top of a message, when its row is drawn.
    pub(super) fn y(&mut self, ordinal: usize) -> Option<Pixels> {
        self.y_in(0, ordinal)
    }

    pub(super) fn y_in(&mut self, thread: usize, ordinal: usize) -> Option<Pixels> {
        let row = format!("agent-chat-row-{}", row_id(thread, ordinal));
        self.bounds(&row).map(|row| row.top())
    }

    /// The messages of thread 0 that are drawn, first to last, with their tops.
    pub(super) fn drawn(&mut self, count: usize) -> Vec<(usize, Pixels)> {
        let rows = 0..count;
        rows.filter_map(|ordinal| Some((ordinal, self.y(ordinal)?)))
            .collect()
    }

    /// Turns the wheel step by step; the list knows only the rows near the screen.
    pub(super) fn scroll(&mut self, y: f32) {
        let at = self.bounds(TRANSCRIPT).expect("the chat is drawn").center();
        let mut left = y;
        while left != 0.0 {
            let step = left.clamp(-STEP, STEP);
            self.scroll_at(at, 0.0, step);
            left -= step;
        }
    }

    pub(super) fn scroll_at(&mut self, position: Point<Pixels>, x: f32, y: f32) {
        self.vcx.update(|window, cx| {
            let wheel = ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(x), px(y))),
                modifiers: Modifiers::none(),
                ..Default::default()
            };
            window.dispatch_event(PlatformInput::Scroll(wheel), cx);
        });
        self.vcx.run_until_parked();
    }

    pub(super) fn press(&mut self, at: Point<Pixels>) {
        self.vcx
            .simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        self.vcx.run_until_parked();
    }

    pub(super) fn drag_to(&mut self, at: Point<Pixels>) {
        self.vcx
            .simulate_mouse_move(at, Some(MouseButton::Left), Modifiers::none());
        self.vcx.run_until_parked();
    }

    pub(super) fn release(&mut self, at: Point<Pixels>) {
        self.vcx
            .simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        self.vcx.run_until_parked();
    }

    /// The view that draws thread `thread` here.
    pub(super) fn view(&mut self, thread: usize) -> Entity<ChatView> {
        let surface = self.surface;
        self.vcx.update(|window, cx| {
            let window_id = window.window_handle().window_id();
            conversations::open(surface, window_id, &thread_id(thread), row_gap, cx)
        })
    }

    pub(super) fn show_row(&mut self, ordinal: usize) {
        let view = self.view(0);
        let row = RowId::Item(SharedString::from(row_id(0, ordinal)));
        self.vcx.update(|window, cx| {
            assert!(view.read(cx).scroll_to_row(&row));
            window.refresh();
        });
        self.vcx.run_until_parked();
    }
}

pub(super) struct Chat {
    pub(super) app: ScaleApp,
    pub(super) inline: Screen,
}

impl Chat {
    /// Thread 0, with `rows` messages of one line, open in the panel.
    pub(super) fn open(rows: usize, cx: &mut TestAppContext) -> Self {
        let scale = Scale {
            visible_rows: rows,
            other_rows: rows,
            agents: 4,
            threads: 3,
            projects: 1,
        };
        let app = ScaleApp::open(scale, cx);
        let inline = Screen {
            vcx: app.vcx.clone(),
            surface: Surface::InlineAgent,
        };
        let mut chat = Self { app, inline };
        chat.open_agent(&coordinator_id(0));
        chat
    }

    pub(super) fn open_agent(&mut self, agent_id: &str) {
        self.app
            .act(|session, cx| assert!(session.open_agent_inline_by_id(agent_id, cx)));
    }

    pub(super) fn put(&mut self, ordinal: usize, text: &str) {
        self.app
            .publish(|snapshot| put_row(snapshot, 0, ordinal, text.to_owned()));
    }

    pub(super) fn pop_out(&mut self, cx: &mut TestAppContext) -> Screen {
        self.pop_out_of_height(700.0, cx)
    }

    pub(super) fn pop_out_of_height(&mut self, height: f32, cx: &mut TestAppContext) -> Screen {
        let key = WindowKey::agent(mission_id(0), coordinator_id(0));
        let session = self.app.session.clone();
        let window = cx.open_window(size(px(900.0), px(height)), move |window, cx| {
            PopoutView::new(session, key, window, cx)
        });
        let vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        Screen {
            vcx,
            surface: Surface::Popout,
        }
    }
}
