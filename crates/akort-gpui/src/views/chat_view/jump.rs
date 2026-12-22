//! Takes the reader to the message that a citation quotes.

use gpui::{App, Entity, SharedString};

use super::registry;
use super::rows::RowId;
use super::view::ChatView;
use crate::views::agent_chat::citations::{
    TranscriptCitationUiState, schedule_highlight_expiry_refresh,
};

/// What became of the jump that waited for a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CitationJump {
    /// No jump waited.
    None,
    /// The message starts at the top of the next layout and is highlighted.
    Jumped,
    /// The conversation does not hold this message; the jump no longer waits, so the caller decides what follows.
    NotLoaded(SharedString),
}

/// Performs the jump that waits for `thread_id`, if any. Call it after `sync` and before `render_rows`.
///
/// A jump notifies the view after this draw, because only a layout tells whether the end is still on screen.
pub(crate) fn jump_to_citation(
    thread_id: &str,
    view: &Entity<ChatView>,
    cx: &mut App,
) -> CitationJump {
    if !cx.has_global::<TranscriptCitationUiState>() {
        return CitationJump::None;
    }
    let ui = cx.global_mut::<TranscriptCitationUiState>();
    let Some(source) = ui.take_pending_jump(thread_id) else {
        return CitationJump::None;
    };
    let id = SharedString::from(source);
    let row = RowId::Item(id.clone());
    if !view.read(cx).scroll_to_row(&row) {
        return CitationJump::NotLoaded(id);
    }
    cx.global_mut::<TranscriptCitationUiState>()
        .mark_highlighted(thread_id, &id);
    // The highlight has a border and padding.
    for view in registry::views_of(thread_id, cx) {
        view.read(cx).remeasure_row(&row);
    }
    schedule_highlight_expiry_refresh(cx);
    // A notify made while gpui draws is lost.
    let view = view.clone();
    cx.defer(move |cx| view.update(cx, |_, cx| cx.notify()));
    CitationJump::Jumped
}
