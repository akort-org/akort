//! Home: what needs you and what is running, across every project.

use gpui::{AnyElement, Context, IntoElement, ParentElement, Styled, div, px};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::DesktopSession;
use crate::theme;

/// Fills the management area; the chrome already owns the "Home" title.
pub fn render_home(
    _session: &DesktopSession,
    layout: &LayoutRects,
    _cx: &mut Context<DesktopSession>,
) -> AnyElement {
    div()
        .size_full()
        .bg(theme::BG)
        .child(
            components::page_column(1080.0)
                .p(px(24.0))
                .child(components::heading(
                    theme::size::HEADING + layout.type_bump,
                    "Home",
                )),
        )
        .into_any_element()
}
