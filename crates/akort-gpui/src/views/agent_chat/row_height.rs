//! Rows that change height while their message stays the same: disclosures, card views, highlights.

use gpui::{App, SharedString};

use crate::views::chat_view::RowId;
use crate::views::chat_view::registry;

/// A message in every conversation that shows its thread.
#[derive(Clone, Debug)]
pub(crate) struct RowRef {
    thread_id: SharedString,
    row: RowId,
}

impl RowRef {
    pub(crate) fn new(thread_id: &str, item_key: &str) -> Self {
        Self {
            thread_id: SharedString::from(thread_id.to_owned()),
            row: RowId::Item(SharedString::from(item_key.to_owned())),
        }
    }

    /// Measures the row again, on screen or not, and redraws the conversations that show it.
    /// Never call it while a list lays out its rows.
    pub(crate) fn height_changed(&self, cx: &mut App) {
        for view in registry::views_of(&self.thread_id, cx) {
            view.update(cx, |view, cx| {
                view.remeasure_row(&self.row);
                cx.notify();
            });
        }
    }
}
