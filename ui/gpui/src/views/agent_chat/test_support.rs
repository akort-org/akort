//! What window tests need of the agent chat's layout and timing.

use std::time::Duration;

use super::{citations, transcript};
use crate::views::chat_view::{ChatRows, ChatStyle};

pub(crate) use super::message::{GROUP_GAP, TURN_GAP};

pub(crate) const HIGHLIGHT_DURATION: Duration = citations::HIGHLIGHT_DURATION;

pub(crate) fn row_gap(rows: &ChatRows, position: usize, style: ChatStyle) -> f32 {
    transcript::row_gap(rows, position, style)
}
