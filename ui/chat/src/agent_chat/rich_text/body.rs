//! The text of one row, with what the rows around it say about it.

use super::*;

/// What a row shows: the end of the row before it, then its own text up to its cut.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BodyText<'a> {
    pub(crate) moved: &'a str,
    pub(crate) own: &'a str,
    /// What the row before it left open.
    pub(crate) carry: &'a Carry,
    /// The next row goes on from here.
    pub(crate) goes_on: bool,
    /// An earlier row draws the block that was open, so this one leaves out its bytes.
    pub(crate) is_drawn_above: bool,
    /// The whole source of the picture that begins here and ends in a later row.
    pub(crate) picture: Option<&'a SharedString>,
    /// Shown as typed, because the start of the reply is not loaded.
    pub(crate) is_source: bool,
}

/// A message that stands by itself.
impl<'a> From<&'a str> for BodyText<'a> {
    fn from(own: &'a str) -> Self {
        Self {
            moved: "",
            own,
            carry: &NOTHING_OPEN,
            goes_on: false,
            is_drawn_above: false,
            picture: None,
            is_source: false,
        }
    }
}

impl<'a> From<&'a String> for BodyText<'a> {
    fn from(own: &'a String) -> Self {
        own.as_str().into()
    }
}

/// All that a prepared message was made from.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PreparedFrom {
    pub(super) source: SharedString,
    carry: Carry,
    goes_on: bool,
    is_drawn_above: bool,
    picture: Option<SharedString>,
    is_source: bool,
}

impl PreparedFrom {
    pub(super) fn is(&self, body: BodyText<'_>) -> bool {
        self.source.strip_prefix(body.moved) == Some(body.own)
            && self.carry == *body.carry
            && self.goes_on == body.goes_on
            && self.is_drawn_above == body.is_drawn_above
            && self.picture.as_ref() == body.picture
            && self.is_source == body.is_source
    }
}

impl From<BodyText<'_>> for PreparedFrom {
    fn from(body: BodyText<'_>) -> Self {
        Self {
            source: [body.moved, body.own].concat().into(),
            carry: body.carry.clone(),
            goes_on: body.goes_on,
            is_drawn_above: body.is_drawn_above,
            picture: body.picture.cloned(),
            is_source: body.is_source,
        }
    }
}

/// Where a block is cut because it goes on in another row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Edges {
    pub(super) is_cut_above: bool,
    pub(super) is_cut_below: bool,
}

impl Edges {
    /// The box around code, a diff or a table: open where the block goes on.
    pub(super) fn frame(self) -> gpui::Div {
        div()
            .w_full()
            .min_w_0()
            .bg(theme::PANEL)
            .border_x_1()
            .border_color(theme::LINE)
            .when(!self.is_cut_above, |el| el.border_t_1().rounded_t(px(8.0)))
            .when(!self.is_cut_below, |el| el.border_b_1().rounded_b(px(8.0)))
            .overflow_hidden()
    }
}

#[cfg(test)]
#[path = "body_tests.rs"]
mod tests;
