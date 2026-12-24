use gpui::{AnyElement, App, Context};

use super::RegionBody;
use crate::views::shell::models::status::{StatusModel, UsageTotals};
use crate::views::shell::status::render_status;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::DesktopSession;

#[derive(Default)]
pub(crate) struct Status {
    usage: UsageTotals,
}

impl RegionBody for Status {
    type Key = StatusModel;
    const KEY_COVERS_UI: bool = true;

    fn key(&self, session: &DesktopSession, _: &App) -> StatusModel {
        StatusModel::of(session, &self.usage)
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        render_status(&self.key(session, cx), layout, cx)
    }
}
