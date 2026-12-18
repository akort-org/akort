//! Import wizard: preview, stage and commit import manifests and their items.

use gpui::{AnyElement, Context};

use crate::layout::LayoutRects;
use crate::session::DesktopSession;

pub fn render_import_wizard(
    session: &DesktopSession,
    layout: &LayoutRects,
    _cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let manifests = session.import_manifests().len();
    let items = session.snapshot.import_items.len();
    crate::views::placeholder(
        "Import",
        format!("{manifests} import manifests · {items} items"),
        layout.type_bump,
    )
}
