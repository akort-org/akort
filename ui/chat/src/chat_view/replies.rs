//! Joins the rows of a long reply: what each row shows, and what it hands to the next one.
//!
//! Every row keeps its place in the list. The unfinished end of a row is shown at the start of the next one,
//! which goes on in the block that was open there.

#[cfg(test)]
pub(super) mod counters;
mod cut;
mod pictures;
mod places;
mod step;
#[cfg(test)]
mod tests;
mod update;

use std::collections::{BTreeSet, HashMap};

use akort_client::ThreadWindow;
use akort_proto::{live_row_id, parse_live_row_id};
use gpui::SharedString;

use crate::agent_chat::rich_text::{BodyText, Carry};
use crate::v1::transcript_item::Body;
use step::Row;

pub(crate) use places::{Layout, ReplySource};

/// What is known about a text row of a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Known {
        carry_in: Carry,
        moved_in: MovedText,
        /// Where its own text ends in this row; the rest is shown in the next one.
        cut: usize,
        carry_out: Carry,
    },
    /// The start of the reply is not loaded, so nothing about it is known.
    Unknown,
    /// Shown as plain source, because the start could not be loaded.
    Source,
}

/// The end of a row that the next one shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MovedText {
    pub(crate) text: SharedString,
    /// The message that holds it, and where in its text; unset when nothing moves.
    pub(crate) item: SharedString,
    pub(crate) offset: usize,
}

/// The attempt and the number of a live row; the rows of an attempt sort by number.
type Key = (String, u64);

fn key_of(id: &str) -> Option<Key> {
    parse_live_row_id(id).map(|(attempt, n)| (attempt.to_owned(), n))
}

fn id_of((attempt, n): &Key) -> String {
    live_row_id(attempt, *n)
}

fn key_before((attempt, n): &Key) -> Option<Key> {
    let before = n.checked_sub(1).filter(|n| *n > 0)?;
    Some((attempt.clone(), before))
}

fn key_after((attempt, n): &Key) -> Option<Key> {
    Some((attempt.clone(), n.checked_add(1)?))
}

/// The text of a row, when it is one.
fn text_of<'a>(window: &'a ThreadWindow, id: &str) -> Option<&'a str> {
    match &window.row(window.index_of(id)?)?.body {
        Some(Body::Text(text)) => Some(&text.text),
        _ => None,
    }
}

/// Whether both are text rows of `window` and `item` goes on with the text of `above`.
pub(super) fn goes_on_from(window: &ThreadWindow, above: &str, item: &str) -> bool {
    let before = key_of(item).and_then(|key| key_before(&key));
    let is_next = before.is_some_and(|before| id_of(&before) == above);
    is_next && [above, item].iter().all(|id| text_of(window, id).is_some())
}

/// The text rows of live replies. It follows the window; messages of any other kind have no entry.
#[derive(Debug, Default)]
pub(crate) struct Replies {
    rows: HashMap<String, Row>,
    /// The first loaded row of each reply whose start is missing.
    lacking: BTreeSet<Key>,
    /// The whole source of each finished picture that spans rows, by the row that opens it.
    pictures: HashMap<SharedString, SharedString>,
    /// The rows that are [`Part::Unknown`], and those that are [`Part::Source`].
    waiting: BTreeSet<Key>,
    sources: BTreeSet<Key>,
    /// The first loaded row, when the one it goes on from stood right above it and was trimmed.
    cut_off: Option<String>,
    /// Messages read since the last `take_read`.
    #[cfg(any(test, feature = "test-support"))]
    read: usize,
}

impl Replies {
    /// `None` for a message that is no text row of a live reply.
    pub(crate) fn part(&self, item: &str) -> Option<&Part> {
        self.rows.get(item).map(|row| &row.part)
    }

    /// What the row of a message shows of `text`, its own text; `None` while the row is held back.
    pub(crate) fn body<'a>(&'a self, item: &str, text: &'a str) -> Option<BodyText<'a>> {
        let alone = BodyText::from(text);
        let Some(row) = self.rows.get(item) else {
            return Some(alone);
        };
        match &row.part {
            Part::Unknown => None,
            Part::Source => Some(BodyText {
                is_source: true,
                ..alone
            }),
            Part::Known {
                carry_in,
                moved_in,
                cut,
                carry_out,
            } => {
                let own = text.get(..*cut).unwrap_or_else(|| {
                    tracing::error!(
                        code = "chat_reply_out_of_step",
                        item,
                        cut,
                        "a reply row is cut behind its text"
                    );
                    text
                });
                let opened = carry_out.open.picture_opener();
                let opened = opened.filter(|opener| ***opener == *item);
                Some(BodyText {
                    moved: &moved_in.text,
                    own,
                    carry: carry_in,
                    goes_on: self.after(item).is_some(),
                    is_drawn_above: self.drawn_above(row).is_some(),
                    picture: opened.and_then(|opener| self.pictures.get(opener)),
                    is_source: false,
                })
            }
        }
    }

    /// The row whose text this one goes on with. It needs no header, and no gap when that row stands right above.
    pub(crate) fn before(&self, item: &str) -> Option<String> {
        self.rows.get(item)?;
        let before = id_of(&key_before(&key_of(item)?)?);
        self.rows.contains_key(&before).then_some(before)
    }

    /// The row that goes on with the text of this one.
    pub(crate) fn after(&self, item: &str) -> Option<String> {
        self.rows.get(item)?;
        let after = id_of(&key_after(&key_of(item)?)?);
        self.rows.contains_key(&after).then_some(after)
    }

    /// The rows that wait for the start of their reply, in the order of the reply.
    pub(crate) fn held_back(&self) -> Vec<String> {
        self.waiting.iter().map(id_of).collect()
    }

    /// How many rows wait for the start of their reply.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Whether any row is shown as plain source, which wants the notice with "Load more".
    pub(crate) fn has_source(&self) -> bool {
        !self.sources.is_empty()
    }

    /// Whether the row goes on with a text that stood right above it until the front was trimmed.
    pub(crate) fn is_cut_off(&self, item: &str) -> bool {
        self.cut_off.as_deref() == Some(item)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn take_read(&mut self) -> usize {
        std::mem::take(&mut self.read)
    }

    /// Shows the held-back rows as plain source, because the start of their reply cannot be loaded.
    /// Returns the rows to measure.
    pub(crate) fn show_source(&mut self) -> Vec<String> {
        let held_back = self.held_back();
        if held_back.is_empty() {
            return held_back;
        }
        tracing::warn!(
            code = "chat_reply_start_missing",
            rows = held_back.len(),
            "the start of a reply is not loaded; its rows are shown as plain source"
        );
        for key in std::mem::take(&mut self.waiting) {
            self.put(&key, Part::Source.into());
        }
        held_back
    }

    /// Puts a row in place of the one before, which it returns.
    fn put(&mut self, key: &Key, row: Row) -> Option<Row> {
        self.waiting.remove(key);
        self.sources.remove(key);
        match row.part {
            Part::Unknown => self.waiting.insert(key.clone()),
            Part::Source => self.sources.insert(key.clone()),
            Part::Known { .. } => false,
        };
        self.rows.insert(id_of(key), row)
    }

    /// The loaded rows of a reply from `first` on.
    fn rows_from(&self, first: &Key) -> impl Iterator<Item = String> + '_ {
        let keys = std::iter::successors(Some(first.clone()), key_after);
        let ids = keys.map(|key| id_of(&key));
        ids.take_while(move |id| self.rows.contains_key(id))
    }

    /// The row that draws the block with which this one begins, unless it draws that itself.
    fn drawn_above(&self, row: &Row) -> Option<&SharedString> {
        let Part::Known { carry_in, .. } = &row.part else {
            return None;
        };
        let opener = carry_in.open.picture_opener()?;
        self.pictures
            .get_key_value(opener)
            .map(|(opener, _)| opener)
    }
}
