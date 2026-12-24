//! How the session reaches the conversations open on a thread, without knowing their views.

use gpui::{App, Global};

/// `chat_view::registry::open` installs it before it keeps its first view, so "not installed" means "none is open".
#[derive(Clone, Copy)]
pub struct OpenChats {
    pub redraw: fn(&str, &mut App),
    pub show_latest: fn(&str, &mut App),
}

impl Global for OpenChats {}

/// Draws every open conversation of `thread_id` again.
pub(crate) fn redraw(thread_id: &str, cx: &mut App) {
    if let Some(chats) = cx.try_global::<OpenChats>().copied() {
        (chats.redraw)(thread_id, cx);
    }
}

/// Scrolls the open conversations of `thread_id` to their end at the next layout.
pub(crate) fn show_latest(thread_id: &str, cx: &mut App) {
    if let Some(chats) = cx.try_global::<OpenChats>().copied() {
        (chats.show_latest)(thread_id, cx);
    }
}
