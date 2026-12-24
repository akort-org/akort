use gpui::{AnyElement, App, Context, Entity};

use super::super::frame::header_rect;
use super::RegionBody;
use crate::views::shell::ShellUiState;
use crate::views::shell::chrome::render_chrome;
use crate::views::shell::models::OpenRequests;
use crate::views::shell::models::header::{HeaderModel, ThreadProject};
use crate::views::sidebar::load_favicon;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::DesktopSession;

pub(crate) struct Header {
    /// Only clicks use it; the menu it opens is drawn by the overlays.
    shell_ui: Option<Entity<ShellUiState>>,
    requests: OpenRequests,
}

impl Header {
    pub(crate) fn new(shell_ui: Option<Entity<ShellUiState>>) -> Self {
        Self {
            shell_ui,
            requests: OpenRequests::default(),
        }
    }
}

impl RegionBody for Header {
    type Key = HeaderModel;
    const KEY_COVERS_UI: bool = true;

    fn key(&self, session: &DesktopSession, cx: &App) -> HeaderModel {
        HeaderModel::of(session, &self.requests, cx)
    }

    fn prepare(&self, session: &DesktopSession, cx: &mut Context<DesktopSession>) {
        if session.full_page_open() {
            return;
        }
        if let Some(project) = ThreadProject::of(session) {
            let settings = project.settings.as_ref();
            load_favicon(&project.id, settings, project.revision, session, cx);
        }
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let model = self.key(session, cx);
        let rect = header_rect(layout);
        render_chrome(&model, layout, rect, self.shell_ui.as_ref(), cx)
    }
}
