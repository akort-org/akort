//! Design inspector: a node's DesignGate, its artifact revisions and owner decisions.

use gpui::{AnyElement, Context};

use crate::layout::LayoutRects;
use crate::session::DesktopSession;

pub fn render_design_inspector(
    session: &DesktopSession,
    layout: &LayoutRects,
    _cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let gates = session.snapshot.design_gates.len();
    let artifacts = session.snapshot.design_artifacts.len();
    crate::views::placeholder(
        "Design",
        format!("{gates} design gates · {artifacts} design artifacts"),
        layout.type_bump,
    )
}
