//! Blocks that span rows: a picture put together from all its rows, and the source that Copy takes.

use std::collections::BTreeSet;

use akort_client::ThreadWindow;
use gpui::SharedString;

use super::step::Row;
use super::{Part, Replies, text_of};
use crate::agent_chat::rich_text::{MAX_PICTURE_BYTES, Reading, read_text};

/// The lines of a block from the row that opens it to the one that ends it.
struct Block {
    source: String,
    is_closed: bool,
}

/// The rows that open the pictures this row takes part in.
pub(super) fn openers(row: &Row) -> impl Iterator<Item = &SharedString> {
    let carries = match &row.part {
        Part::Known {
            carry_in,
            carry_out,
            ..
        } => [Some(carry_in), Some(carry_out)],
        Part::Unknown | Part::Source => [None, None],
    };
    let carries = carries.into_iter().flatten();
    carries.filter_map(|carry| carry.open.picture_opener())
}

impl Replies {
    /// The exact source of the code or diff that is open at the end of a row, up to where it ends or the last loaded row.
    pub(crate) fn block_source(&self, window: &ThreadWindow, item: &str) -> Option<String> {
        Some(self.block_from(window, item, usize::MAX)?.source)
    }

    /// Builds the pictures of `openers` again. Returns the rows that look different.
    pub(super) fn update_pictures(
        &mut self,
        window: &ThreadWindow,
        openers: &BTreeSet<SharedString>,
    ) -> Vec<String> {
        let mut changed = Vec::new();
        for opener in openers {
            let is = self.picture_of(window, opener);
            if self.pictures.get(opener) == is.as_ref() {
                continue;
            }
            match is {
                Some(picture) => self.pictures.insert(opener.clone(), picture),
                None => self.pictures.remove(opener),
            };
            changed.extend(self.picture_rows(opener));
        }
        changed
    }

    /// The loaded rows that hold a part of a picture; the one that opens it may be trimmed.
    fn picture_rows(&self, opener: &SharedString) -> Vec<String> {
        let holds_part = |row: &Row| openers(row).any(|held| held == opener);
        let rows = self.rows.iter().filter(|(_, row)| holds_part(row));
        rows.map(|(id, _)| id.clone()).collect()
    }

    fn picture_of(&self, window: &ThreadWindow, opener: &SharedString) -> Option<SharedString> {
        let Part::Known { carry_out, .. } = self.part(opener)? else {
            return None;
        };
        // An unfinished picture is shown as code, so only a finished one is worth reading.
        if carry_out.open.picture_opener() != Some(opener) || !self.is_finished(opener) {
            return None;
        }
        let block = self.block_from(window, opener, MAX_PICTURE_BYTES)?;
        block.is_closed.then(|| block.source.into())
    }

    fn is_finished(&self, opener: &str) -> bool {
        let Some(first) = super::key_of(opener) else {
            return false;
        };
        let mut later = self.rows_from(&first).skip(1);
        later.any(|id| self.rows[&id].carried_end.is_some())
    }

    /// `None` when no block that keeps its lines is open at the end of the row, or it has more than `max` bytes.
    fn block_from(&self, window: &ThreadWindow, item: &str, max: usize) -> Option<Block> {
        let opening = self.rows.get(item)?;
        let Part::Known { carry_out, .. } = &opening.part else {
            return None;
        };
        if !carry_out.open.is_verbatim() {
            return None;
        }
        let shown = self.shown(window, item)?;
        let reading = self.read(opening, &shown)?;
        let begin = reading.parts.last()?.source.start;
        let mut end = reading.parts.last()?.source.end;
        let mut source = shown[begin..].to_owned();
        end -= begin;
        let mut is_closed = false;
        for id in self.rows_from(&super::key_of(item)?).skip(1) {
            let row = &self.rows[&id];
            let shown = self.shown(window, &id)?;
            let reading = self.read(row, &shown)?;
            let part = reading.parts.first().filter(|part| part.joint.is_some());
            if let Some(part) = part {
                end = source.len() + part.source.end;
            }
            source.push_str(&shown);
            is_closed = row.carried_end.is_some();
            if is_closed || source.len() > max.saturating_add(shown.len()) {
                break;
            }
        }
        source.truncate(end);
        (source.len() <= max).then_some(Block { source, is_closed })
    }

    fn shown(&self, window: &ThreadWindow, id: &str) -> Option<String> {
        let Part::Known { moved_in, cut, .. } = self.part(id)? else {
            return None;
        };
        let own = text_of(window, id)?.get(..*cut)?;
        Some([&*moved_in.text, own].concat())
    }

    fn read<'a>(&self, row: &Row, shown: &'a str) -> Option<Reading<'a>> {
        let Part::Known { carry_in, .. } = &row.part else {
            return None;
        };
        let opener = SharedString::default();
        Some(read_text(shown, carry_in, &opener, true))
    }
}
