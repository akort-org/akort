//! Reusable primitives. Each returns an unfinished `Div` so callers add children, ids and handlers.

mod badge;
mod button;
mod checkbox;
mod icon;
mod layout;
mod surface;
mod switch;
mod text;
mod tooltip;

pub use badge::{
    Tone, count_pill, keycap, pill_chip, reconnecting_badge, role_tile, state_pill,
    state_pill_scaled, status_badge, status_badge_animated, tone_pill,
};
pub use button::{
    danger_button, disabled_cta, disabled_segment, ghost_button, icon_button, large_primary_button,
    large_secondary_button, primary_button, primary_keycap, secondary_button, segment, segmented,
};
pub use checkbox::{checkbox, checkbox_compact};
pub use icon::{icon, icon_path, running_icon};
pub use layout::{empty_state, hairline_h, hairline_v, page_column, progress_bar};
pub use surface::{card, input_shell, l5_surface, l6_surface, scrim, sub_card};
pub use switch::{switch, switch_compact, switch_locked, switch_unavailable};
pub use text::{any, heading, metadata, mono, section_label, text, title};
pub use tooltip::{text_tooltip, tooltip_with_shortcut};

use gpui::{Div, Styled, div, px};

pub use crate::form::{rows_card, setting_row};
use crate::theme;

fn sans(size: f32) -> Div {
    div().font_family(theme::FONT_SANS).text_size(px(size))
}
