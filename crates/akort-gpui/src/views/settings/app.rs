//! App: layout, updates and what the app runs on.

use gpui::{Context, Div, ParentElement, Styled, px};

use super::general;
use super::parts::page_title;
use super::widgets::col;
use crate::layout::LayoutRects;
use crate::session::DesktopSession;

pub(in crate::views) fn render_app(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    col()
        .gap(px(24.0))
        .child(page_title("App", None, None, bump))
        .child(general::render_sections(session, bump, cx))
}
