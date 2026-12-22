use gpui::{AnyElement, App, Context, Entity};

use super::super::keys::SnapshotArcs;
use super::RegionBody;
use crate::layout::LayoutRects;
use crate::session::DesktopSession;
use crate::views::shell::ShellUiState;
use crate::views::shell::rail::{render_expanded_rail_content, render_rail};

pub(crate) struct Rail {
    pub(crate) shell_ui: Option<Entity<ShellUiState>>,
    /// Drawn over the page in portrait, always expanded.
    pub(crate) in_drawer: bool,
}

impl RegionBody for Rail {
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
        let shell_ui = self.shell_ui.as_ref();
        if self.in_drawer {
            render_expanded_rail_content(session, layout, shell_ui, true, cx)
        } else {
            render_rail(session, layout, shell_ui, cx)
        }
    }
}
