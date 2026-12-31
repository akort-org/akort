//! Where a quoted byte is stored, which row shows it, and the source of a whole reply.

use akort_client::ThreadWindow;
use gpui::SharedString;

use super::step::{HandsOn, Row};
use super::{Part, Replies, id_of, key_before, key_of, text_of};

/// The text of a reply as the agent wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReplySource {
    pub(crate) text: String,
    /// False when the start of the reply is not loaded.
    pub(crate) is_whole: bool,
}

/// What decides where the text of a row stands in it, besides its own text.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    received: Option<HandsOn>,
    drawn_above: Option<SharedString>,
    has_picture: bool,
}

impl Replies {
    pub(crate) fn layout_of(&self, item: &str) -> Layout {
        let row = self.rows.get(item);
        Layout {
            received: row.and_then(Row::received),
            drawn_above: row.and_then(|row| self.drawn_above(row)).cloned(),
            has_picture: self.pictures.contains_key(item),
        }
    }

    /// Whether the row still shows its text up to `position`, as far as this follows its message.
    pub(crate) fn shows_up_to(&self, item: &str, position: usize) -> bool {
        match self.part(item) {
            Some(Part::Known { moved_in, cut, .. }) => position <= moved_in.text.len() + cut,
            _ => true,
        }
    }

    /// The message and the byte in its text that stand at `position` of what the row of `item` shows.
    pub(crate) fn place_of(&self, item: &str, position: usize) -> (SharedString, usize) {
        if let Some(Part::Known { moved_in, .. }) = self.part(item) {
            return match position.checked_sub(moved_in.text.len()) {
                Some(offset) => (item.to_owned().into(), offset),
                None => (moved_in.item.clone(), moved_in.offset + position),
            };
        }
        (item.to_owned().into(), position)
    }

    /// The message whose row shows a byte of `item`; `None` while that row is not loaded or held back.
    pub(crate) fn row_showing(
        &self,
        window: &ThreadWindow,
        item: &str,
        offset: usize,
    ) -> Option<String> {
        window.index_of(item)?;
        let Some(row) = self.rows.get(item) else {
            return Some(item.to_owned());
        };
        let (moved_in, cut) = match &row.part {
            Part::Unknown => return None,
            Part::Source => return Some(item.to_owned()),
            Part::Known { moved_in, cut, .. } => (moved_in, *cut),
        };
        let (shows, row, position) = match self.after(item).filter(|_| offset >= cut) {
            Some(after) => {
                let row = &self.rows[&after];
                (after, row, offset - cut)
            }
            None => (item.to_owned(), row, moved_in.text.len() + offset),
        };
        let is_drawn_above = row.carried_end.is_none_or(|end| position < end);
        let opener = self.drawn_above(row).filter(|_| is_drawn_above);
        Some(opener.map_or(shows, ToString::to_string))
    }

    /// Whether the row shows nothing, because an earlier one draws all of it. It takes no space.
    pub(crate) fn is_drawn_above(&self, item: &str) -> bool {
        let Some(row) = self.rows.get(item) else {
            return false;
        };
        let Part::Known { moved_in, cut, .. } = &row.part else {
            return false;
        };
        let shown = moved_in.text.len() + cut;
        self.drawn_above(row).is_some() && row.carried_end.is_none_or(|end| end >= shown)
    }

    /// The source of the whole reply that a row belongs to, for its Copy button.
    pub(crate) fn reply_source(&self, window: &ThreadWindow, item: &str) -> Option<ReplySource> {
        self.rows.get(item)?;
        let mut first = item.to_owned();
        while let Some(before) = self.before(&first) {
            first = before;
        }
        let first = key_of(&first)?;
        let before = key_before(&first).map(|before| id_of(&before));
        let is_whole = before.is_none_or(|before| window.index_of(&before).is_some());
        let texts = self.rows_from(&first);
        let texts: Option<Vec<&str>> = texts.map(|id| text_of(window, &id)).collect();
        Some(ReplySource {
            text: texts?.concat(),
            is_whole,
        })
    }
}
