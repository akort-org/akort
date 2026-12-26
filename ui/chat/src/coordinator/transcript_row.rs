//! One transcript item of the Coordinator conversation, with its media and citation highlight.

use super::*;
use crate::chat_view::ChatView;
pub(super) use crate::thread_chat::row::item_time;
use crate::thread_chat::row::{RowContext, RowSurface};

/// What every row of the conversation needs to know about its thread.
#[derive(Clone, Copy)]
pub(super) struct ThreadScope<'a> {
    pub(super) session: &'a DesktopSession,
    pub(super) root_id: &'a str,
    pub(super) thread_id: &'a str,
    pub(super) bump: f32,
}

impl<'a> ThreadScope<'a> {
    /// `view` keeps the selection and the sideways scroll of code.
    pub(super) fn turns(&self, view: &'a Entity<ChatView>) -> TurnScope<'a> {
        self.row(view).turns()
    }

    fn row(&self, view: &'a Entity<ChatView>) -> RowContext<'a> {
        RowContext {
            session: self.session,
            surface: RowSurface::Coordinator(self.root_id),
            thread_id: self.thread_id,
            window_id: self.session.main_window_id,
            view,
            bump: self.bump,
        }
    }
}

/// `body_override` replaces the item's own body; `None` means the item has nothing to show.
pub(super) fn render_transcript_row(
    scope: ThreadScope<'_>,
    view: &Entity<ChatView>,
    key: &str,
    item: &v1::TranscriptItem,
    body_override: Option<AnyElement>,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    scope.row(view).render_item(key, item, body_override, cx)
}
