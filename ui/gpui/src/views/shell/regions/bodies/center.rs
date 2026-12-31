use gpui::{AnyElement, App, Context, Entity};

use super::RegionBody;
use crate::views::command_center::drawer::model::{CenterModel, SectionCache};
use crate::views::command_center::drawer::render_drawer;
use crate::views::command_center::keys::CenterUi;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::DesktopSession;

/// The Command Center drawer over the page.
pub(crate) struct Center {
    ui: Entity<CenterUi>,
    sections: SectionCache,
}

impl Center {
    pub(crate) fn new(ui: Entity<CenterUi>) -> Self {
        Self {
            ui,
            sections: SectionCache::default(),
        }
    }
}

impl RegionBody for Center {
    /// `None` while the drawer is closed, so nothing reads or orders its rows.
    type Key = Option<CenterModel>;

    const KEY_COVERS_UI: bool = true;

    fn key(&self, session: &DesktopSession, cx: &App) -> Option<CenterModel> {
        let is_open = session.center.drawer_open;
        is_open.then(|| CenterModel::of(session, &self.sections, cx.reduce_motion()))
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        #[cfg(test)]
        akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Center);
        let model = CenterModel::of(session, &self.sections, cx.reduce_motion());
        render_drawer(session, &model, layout, &self.ui, cx)
    }
}
