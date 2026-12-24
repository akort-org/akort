//! Tools: what agents can reach, from MCP servers to the browser and GitHub.

use gpui::{Context, Div, ParentElement, Styled, px};

use super::parts::{anchor_target, page_title};
use super::widgets::{col, section};
use super::{bridge, forge};
use crate::routing;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::{DesktopSession, SettingsAnchor};

pub(crate) fn render_tools(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let mcp = routing::mcp::render_mcp(session, bump, cx);
    let browser = section(
        "BROWSER EXTENSION",
        bridge::render_bridge_card(session, bump, cx),
    );
    let github = section("GITHUB", forge::render_forge_card(session, bump, cx));
    let at = SettingsAnchor::Section;
    col()
        .gap(px(24.0))
        .child(page_title("Tools", None, None, bump))
        .child(anchor_target(session, &at("mcp"), mcp, cx))
        .child(anchor_target(session, &at("browser"), browser, cx))
        .child(anchor_target(session, &at("github"), github, cx))
}
