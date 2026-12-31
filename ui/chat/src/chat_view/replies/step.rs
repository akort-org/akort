//! One row, computed from what the row before it hands on.

use gpui::SharedString;

use super::cut::cut;
use super::{MovedText, Part};
use crate::agent_chat::rich_text::{Carry, read_text};

/// What a row leaves to the next one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HandsOn {
    pub(super) moved: MovedText,
    pub(super) carry: Carry,
}

/// A text row of a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) part: Part,
    moved_out: MovedText,
    /// Where, in the text the row shows, the verbatim block ended that was open before it.
    pub(super) carried_end: Option<usize>,
}

impl From<Part> for Row {
    fn from(part: Part) -> Self {
        Self {
            part,
            moved_out: MovedText::default(),
            carried_end: None,
        }
    }
}

impl Row {
    /// `None` for a row about which nothing is known.
    pub(super) fn hands_on(&self) -> Option<HandsOn> {
        let Part::Known { carry_out, .. } = &self.part else {
            return None;
        };
        Some(HandsOn {
            moved: self.moved_out.clone(),
            carry: carry_out.clone(),
        })
    }

    pub(super) fn received(&self) -> Option<HandsOn> {
        let Part::Known {
            carry_in, moved_in, ..
        } = &self.part
        else {
            return None;
        };
        Some(HandsOn {
            moved: moved_in.clone(),
            carry: carry_in.clone(),
        })
    }
}

pub(super) fn step(received: HandsOn, item: &str, text: &str, has_next: bool) -> Row {
    #[cfg(test)]
    super::counters::computed();
    let HandsOn { moved, carry } = received;
    let cut = if has_next {
        cut(&moved.text, &carry, text)
    } else {
        text.len()
    };
    let shown = [&*moved.text, &text[..cut]].concat();
    let item: SharedString = item.to_owned().into();
    let reading = read_text(&shown, &carry, &item, has_next);
    let (carry_out, carried_end) = (reading.carry_out(&carry), reading.carried_end);
    let moved_out = if cut < text.len() {
        MovedText {
            text: text[cut..].to_owned().into(),
            item,
            offset: cut,
        }
    } else {
        MovedText::default()
    };
    Row {
        part: Part::Known {
            carry_in: carry,
            moved_in: moved,
            cut,
            carry_out,
        },
        moved_out,
        carried_end,
    }
}
