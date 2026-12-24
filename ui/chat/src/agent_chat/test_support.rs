//! What window tests need of the agent chat's layout and timing.

use std::time::Duration;

use super::{citations, transcript};
use crate::chat_view::{ChatRows, ChatStyle};

#[doc(hidden)]
pub use super::message::{GROUP_GAP, TURN_GAP};

#[doc(hidden)]
pub const HIGHLIGHT_DURATION: Duration = citations::HIGHLIGHT_DURATION;

#[doc(hidden)]
pub fn row_gap(rows: &ChatRows, position: usize, style: ChatStyle) -> f32 {
    transcript::row_gap(rows, position, style)
}
