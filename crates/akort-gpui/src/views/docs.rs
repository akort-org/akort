//! Docs: generated PR review guides and their staleness.

use gpui::{AnyElement, Context};

use crate::layout::LayoutRects;
use crate::session::DesktopSession;

pub fn render_docs(
    session: &DesktopSession,
    layout: &LayoutRects,
    _cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let entries = session.snapshot.pr_guides.len();
    let stale = session.snapshot.stale_pr_guides.len();
    crate::views::placeholder(
        "Docs",
        format!("{entries} guide entries · {stale} stale PR guides"),
        layout.type_bump,
    )
}
