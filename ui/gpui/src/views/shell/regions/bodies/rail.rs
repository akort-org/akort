use gpui::{AnyElement, App, Context, Entity};

use super::RegionBody;
use crate::views::shell::ShellUiState;
use crate::views::shell::models::rail::{RailModel, RailState};
use crate::views::shell::rail::render_rail;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::DesktopSession;

pub(crate) struct Rail(RailState);

impl Rail {
    /// `in_drawer`: drawn over the page in portrait, always expanded.
    pub(crate) fn new(shell_ui: Option<Entity<ShellUiState>>, in_drawer: bool) -> Self {
        Self(RailState::new(shell_ui, in_drawer))
    }
}

impl RegionBody for Rail {
    /// `None` while the drawer is closed, so nothing repaints or orders its rows.
    type Key = Option<RailModel>;

    const KEY_COVERS_UI: bool = true;

    fn key(&self, session: &DesktopSession, cx: &App) -> Option<RailModel> {
        self.0.is_open(session).then(|| self.0.model(session, cx))
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let model = self.0.model(session, cx);
        let list = self.0.list(&model, layout.type_bump);
        render_rail(&model, list, layout, self.0.shell_ui.as_ref(), cx)
    }
}
