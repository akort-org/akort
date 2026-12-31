//! A window that draws one conversation; the text of a message, a number, is the height of its row.

use std::sync::Arc;

use akort_client::{OlderState, StoreSnapshot};
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Edges, Entity, ListOffset, Modifiers, Pixels, PlatformInput, ScrollDelta,
    ScrollEvent, SharedString, TestAppContext, VisualTestContext, Window, div, point, px, size,
};

use super::model::{ChatModel, ChatStyle};
use super::registry::Surface;
use super::rows::{ChatRows, RowId};
use super::test_rows::{THREAD, TestThread, text};
use super::view::{ChatView, RowScope, Tail};
use crate::v1::{self, transcript_item::Body};

pub(super) const OLDER_H: f32 = 28.0;
const VIEWPORT_H: f32 = 600.0;

pub(super) fn style(bump: f32) -> ChatStyle {
    ChatStyle {
        bump,
        compact: false,
        padding: Edges {
            top: px(16.0),
            right: px(16.0),
            bottom: px(20.0),
            left: px(16.0),
        },
    }
}

/// Tools sit close together, and nothing stands above the first row.
fn gap(rows: &ChatRows, position: usize, _: ChatStyle) -> f32 {
    let is_tool = |position: usize| {
        let index = rows.row(position).and_then(|row| row.item);
        let item = index.and_then(|index| rows.window().row(index));
        item.is_some_and(|item| matches!(item.body, Some(Body::Tool(_))))
    };
    match position.checked_sub(1) {
        None => 0.0,
        Some(previous) if is_tool(previous) && is_tool(position) => 4.0,
        Some(_) => 20.0,
    }
}

pub(super) fn sized(height: usize) -> v1::TranscriptItem {
    text(&height.to_string())
}

pub(super) fn tool(height: usize) -> v1::TranscriptItem {
    let summary = v1::ToolSummary {
        summary: height.to_string(),
        ..Default::default()
    };
    v1::TranscriptItem {
        body: Some(Body::Tool(summary)),
        ..Default::default()
    }
}

fn height_of(rows: &ChatRows, index: usize) -> f32 {
    let body = rows.window().row(index).and_then(|item| item.body.as_ref());
    let height = match body {
        Some(Body::Text(text)) => text.text.parse(),
        Some(Body::Tool(tool)) => tool.summary.parse(),
        _ => Ok(40.0),
    };
    height.expect("the content is a height")
}

pub(super) struct Host {
    pub(super) view: Entity<ChatView>,
    pub(super) model: ChatModel,
    pub(super) tail: Tail,
    pub(super) frames: usize,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames += 1;
        let (view, model) = (self.view.clone(), self.model.clone());
        self.tail = view.update(cx, |view, _| view.sync(&model));
        let bump = model.style.bump;
        let list = view
            .read(cx)
            .render_rows(move |scope, _, _| Some(row(&scope, bump)));
        div().size_full().child(list)
    }
}

pub(super) fn selector(row: &RowId) -> String {
    match row {
        RowId::Item(id) => id.to_string(),
        RowId::Outgoing(id) => format!("outgoing-{id}"),
        other => format!("{other:?}"),
    }
}

fn row(scope: &RowScope, bump: f32) -> AnyElement {
    let height = match (&scope.row.id, scope.row.item) {
        (RowId::Older, _) => OLDER_H,
        (RowId::Outgoing(_), _) => 90.0,
        (_, Some(index)) => height_of(&scope.rows, index),
        _ => 40.0,
    };
    let name = selector(&scope.row.id);
    div()
        .h(px(height + bump))
        .debug_selector(|| name)
        .into_any_element()
}

pub(super) struct Screen {
    pub(super) thread: TestThread,
    pub(super) older: OlderState,
    pub(super) host: Entity<Host>,
    pub(super) view: Entity<ChatView>,
    pub(super) vcx: VisualTestContext,
}

impl Screen {
    /// Draws a thread of `count` messages with older ones unloaded, following its end.
    pub(super) fn new(count: usize, surface: Surface, cx: &mut TestAppContext) -> Self {
        let mut thread = TestThread::new(0);
        thread.append(count, |ordinal| sized(varied(ordinal)));
        let older = older(true);
        let model = model(&thread, &older);
        let view = cx.new(|_| ChatView::new(surface, gap));
        let handle = cx.open_window(size(px(800.0), px(VIEWPORT_H)), {
            let view = view.clone();
            move |_, _| Host {
                view,
                model,
                tail: Tail {
                    is_at_end: false,
                    unread: 0,
                },
                frames: 0,
            }
        });
        let host = handle.root(cx).expect("the window has a root");
        let vcx = VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();
        Self {
            thread,
            older,
            host,
            view,
            vcx,
        }
    }

    pub(super) fn model(&self) -> ChatModel {
        let held = self.host.read_with(&self.vcx, |host, _| host.model.clone());
        let next = model(&self.thread, &self.older);
        ChatModel {
            window: next.window,
            ..held
        }
    }

    /// Shows the edited thread, and checks that the first frame that has it is the only one.
    pub(super) fn show(&mut self) -> Tail {
        let model = self.model();
        self.show_model(model)
    }

    pub(super) fn show_model(&mut self, model: ChatModel) -> Tail {
        let before = self.host.read_with(&self.vcx, |host, _| host.frames);
        self.host.update(&mut self.vcx, |host, cx| {
            host.model = model;
            cx.notify();
        });
        self.vcx.run_until_parked();
        let (tail, frames) = self
            .host
            .read_with(&self.vcx, |host, _| (host.tail, host.frames));
        assert_eq!(frames, before + 1, "one change draws one frame");
        tail
    }

    pub(super) fn redraw(&mut self) -> Tail {
        let model = self.host.read_with(&self.vcx, |host, _| host.model.clone());
        self.show_model(model)
    }

    pub(super) fn wheel(delta: f32) -> PlatformInput {
        PlatformInput::Scroll(ScrollEvent {
            position: point(px(300.0), px(300.0)),
            delta: ScrollDelta::Pixels(point(px(0.0), px(delta))),
            modifiers: Modifiers::none(),
            ..Default::default()
        })
    }

    pub(super) fn scroll(&mut self, delta: f32) {
        self.vcx.update(|window, cx| {
            window.dispatch_event(Self::wheel(delta), cx);
        });
        self.vcx.run_until_parked();
    }

    /// Scrolls `offset` below the very top of the list.
    pub(super) fn scroll_to_top(&mut self, offset: f32) {
        let list = self
            .view
            .read_with(&self.vcx, |view, _| view.list().clone());
        list.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.0),
        });
        self.redraw();
        if offset > 0.0 {
            self.scroll(-offset);
        }
    }

    pub(super) fn y(&mut self, name: &str) -> Option<Pixels> {
        let name: &'static str = Box::leak(name.to_owned().into_boxed_str());
        self.vcx.debug_bounds(name).map(|bounds| bounds.top())
    }

    /// The messages in the viewport, top to bottom, each with the y of its content.
    pub(super) fn visible(&mut self) -> Vec<(String, Pixels)> {
        let ids: Vec<String> = self
            .thread
            .ordinals
            .iter()
            .map(|o| (self.thread.name)(*o))
            .collect();
        let mut rows: Vec<(String, Pixels)> = ids
            .into_iter()
            .filter_map(|id| Some((id.clone(), self.y(&id)?)))
            .filter(|(_, y)| *y >= px(0.0) && *y < px(VIEWPORT_H))
            .collect();
        rows.sort_by(|a, b| a.1.partial_cmp(&b.1).expect("no NaN"));
        rows
    }
}

/// Heights from 24 to 330, so that no two neighbours are alike.
pub(super) fn varied(ordinal: u64) -> usize {
    let step = usize::try_from(ordinal * 7 % 19).expect("small");
    24 + step * 17
}

pub(super) fn older(has_more: bool) -> OlderState {
    let mut older = OlderState::default();
    older.has_more = has_more;
    older
}

fn model(thread: &TestThread, older: &OlderState) -> ChatModel {
    let mut snapshot = StoreSnapshot {
        transcript: Arc::clone(&thread.transcripts),
        ..Default::default()
    };
    snapshot.set_thread_older(THREAD, older.clone());
    ChatModel::of(&snapshot, THREAD, style(0.0))
}

pub(super) fn sent(request: &str) -> Vec<SharedString> {
    vec![SharedString::from(request.to_owned())]
}
