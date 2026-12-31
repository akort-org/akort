//! Takes the reader to the message that a citation quotes.

use gpui::{App, Entity};

use super::registry;
use super::rows::RowId;
use super::view::ChatView;
use crate::agent_chat::citations::{
    QuotedPlace, TranscriptCitationUiState, schedule_highlight_expiry_refresh,
};

/// The place to jump to in this view, if a jump waits for it.
pub(super) fn take_jump(
    thread_id: &str,
    view: &Entity<ChatView>,
    cx: &mut App,
) -> Option<QuotedPlace> {
    if !cx.has_global::<TranscriptCitationUiState>() {
        return None;
    }
    let ui = cx.global_mut::<TranscriptCitationUiState>();
    ui.take_jump_of(thread_id, view.entity_id())
}

/// Puts the row that shows the place at the top of the next layout and highlights it; false when there is none.
///
/// It notifies the view after this draw, because only a layout tells whether the end is still on screen.
pub(super) fn show_message(
    thread_id: &str,
    view: &Entity<ChatView>,
    place: &QuotedPlace,
    cx: &mut App,
) -> bool {
    let held = view.read(cx);
    let Some(row) = held.rows().row_showing(&place.item, place.offset) else {
        return false;
    };
    let RowId::Item(item) = &row else {
        return false;
    };
    if !held.scroll_to_row(&row) {
        return false;
    }
    cx.default_global::<TranscriptCitationUiState>()
        .mark_highlighted(thread_id, item);
    // The highlight has a border and padding.
    for view in registry::views_of(thread_id, cx) {
        view.read(cx).remeasure_row(&row);
    }
    schedule_highlight_expiry_refresh(cx);
    // A notify made while gpui draws is lost.
    let view = view.clone();
    cx.defer(move |cx| view.update(cx, |_, cx| cx.notify()));
    true
}
