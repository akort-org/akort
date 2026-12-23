//! The header credential cards share.

use super::widgets::{row, title_block};
use super::*;

/// Header row of a credential card: title, explanation and one state pill.
pub(super) fn credential_header(
    title: &'static str,
    detail: &'static str,
    pill: Div,
    bump: f32,
) -> Div {
    row()
        .justify_between()
        .gap(px(16.0))
        .px(px(16.0))
        .py(px(12.0))
        .child(title_block(title, Some(detail.into()), bump))
        .child(pill)
}
