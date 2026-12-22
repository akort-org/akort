use gpui::{AnyElement, App, Context, Entity};

use super::super::frame::header_rect;
use super::super::keys::SnapshotArcs;
use super::RegionBody;
use crate::layout::LayoutRects;
use crate::session::DesktopSession;
use crate::views::shell::ShellUiState;
use crate::views::shell::chrome::render_chrome;

pub(crate) struct Header {
    pub(crate) shell_ui: Option<Entity<ShellUiState>>,
}

impl RegionBody for Header {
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
        let rect = header_rect(layout);
        render_chrome(session, layout, rect, self.shell_ui.as_ref(), cx)
    }
}
