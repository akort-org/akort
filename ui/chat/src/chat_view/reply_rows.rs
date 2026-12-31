//! What the rows of a conversation know of the replies they belong to.

use std::cell::Ref;

use akort_client::ThreadWindow;
use gpui::SharedString;

use super::replies::{Replies, ReplySource, goes_on_from};
use super::rows::{ChatRows, RowId};

/// Whether every reply of a conversation is loaded from its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyStart {
    Loaded,
    /// Rows are held back until it comes.
    Awaited,
    /// It cannot be loaded, so rows are shown as plain source.
    Missing,
}

impl ChatRows {
    /// The replies as they are now, also for a copy of the rows made before.
    pub(crate) fn replies(&self) -> Ref<'_, Replies> {
        self.replies.borrow()
    }

    pub(crate) fn reply_start(&self) -> ReplyStart {
        let replies = self.replies();
        if replies.waiting() > 0 {
            ReplyStart::Awaited
        } else if replies.has_source() {
            ReplyStart::Missing
        } else {
            ReplyStart::Loaded
        }
    }

    /// Indices in `window` of the messages that wait for the start of their reply, first to last.
    pub(super) fn waiting_in(&self, window: &ThreadWindow) -> Vec<usize> {
        let waiting = self.replies().held_back();
        let indices = waiting.iter().filter_map(|id| window.index_of(id));
        let mut indices: Vec<usize> = indices.collect();
        indices.sort_unstable();
        indices
    }

    fn message_at(&self, position: usize) -> Option<SharedString> {
        match self.row(position)?.id {
            RowId::Item(id) => Some(id),
            _ => None,
        }
    }

    /// Whether the row goes on with the text right above it, and so has neither a header nor a gap.
    pub(crate) fn goes_on_from_above(&self, position: usize) -> bool {
        let replies = self.replies();
        let Some(mut item) = self.message_at(position) else {
            return false;
        };
        for above in (0..position).rev() {
            let Some(row) = self.row(above).filter(|row| row.id != RowId::Older) else {
                break;
            };
            let RowId::Item(above) = row.id else {
                return false;
            };
            if !goes_on_from(&self.window, &above, &item) {
                return false;
            }
            if !replies.is_drawn_above(&above) {
                return true;
            }
            item = above;
        }
        replies.is_cut_off(&item)
    }

    /// Whether the row takes no space, because an earlier one draws all of its text.
    pub(crate) fn is_drawn_above(&self, id: &RowId) -> bool {
        matches!(id, RowId::Item(item) if self.replies().is_drawn_above(item))
    }

    /// The message whose row shows a byte of `item`; `None` while that row is not loaded or held back.
    pub(crate) fn row_showing(&self, item: &str, offset: usize) -> Option<RowId> {
        let shows = self.replies().row_showing(&self.window, item, offset)?;
        Some(RowId::Item(shows.into()))
    }

    /// The message that holds the byte at `position` of what a row shows, and the place in its text.
    pub(crate) fn place_of(&self, item: &str, position: usize) -> (SharedString, usize) {
        self.replies().place_of(item, position)
    }

    pub(crate) fn reply_source(&self, item: &str) -> Option<ReplySource> {
        self.replies().reply_source(&self.window, item)
    }

    /// The source of the code or diff that is open at the end of a row and goes on in later ones.
    pub(crate) fn block_source(&self, item: &str) -> Option<ReplySource> {
        let text = self.replies().block_source(&self.window, item)?;
        Some(ReplySource {
            text,
            is_whole: true,
        })
    }
}
