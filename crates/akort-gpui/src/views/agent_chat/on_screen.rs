//! Ties a conversation to the part of the window that draws it, for as long as it is drawn.

use gpui::{App, Entity, EntityId, IntoElement, Styled, Subscription, WindowId, canvas};

use crate::views::chat_view::ChatView;
use crate::views::chat_view::registry::{self, Surface};

/// Element state of the chat, which gpui keeps while the chat is drawn or replayed from its cache.
#[derive(Default)]
struct OnScreen {
    shown: Option<(EntityId, Subscription)>,
}

/// Redraws the chat when its view changes, also from another window, and closes it when it leaves the screen.
pub(crate) fn keep_on_screen(
    view: Entity<ChatView>,
    surface: Surface,
    window_id: Option<WindowId>,
) -> impl IntoElement {
    canvas(
        move |_, window, cx| {
            let drawn_by = window.current_view();
            let held = window.use_keyed_state("chat-on-screen", cx, |_, cx| {
                cx.on_release(move |_, cx| registry::close(surface, window_id, cx))
                    .detach();
                OnScreen::default()
            });
            let is_held = |held: &OnScreen| {
                let shown = held.shown.as_ref();
                shown.is_some_and(|(id, _)| *id == view.entity_id())
            };
            if !is_held(held.read(cx)) {
                let redraw = cx.observe(&view, move |_, cx: &mut App| cx.notify(drawn_by));
                held.update(cx, |held, _| held.shown = Some((view.entity_id(), redraw)));
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size_0()
}
