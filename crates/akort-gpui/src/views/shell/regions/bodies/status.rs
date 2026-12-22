use gpui::{AnyElement, App, Context};

use super::super::keys::SnapshotArcs;
use super::RegionBody;
use crate::layout::LayoutRects;
use crate::session::DesktopSession;
use crate::views::shell::status::render_status;

pub(crate) struct Status;

impl RegionBody for Status {
    type Key = SnapshotArcs;

    fn key(&self, session: &DesktopSession, _: &App) -> SnapshotArcs {
        SnapshotArcs::of(session)
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        render_status(session, layout, cx)
    }
}
