//! Escape: unwinds the top layer of the main window.

use gpui::{Context, Window};

use crate::views::overlays;
use akort_ui_kit::shortcuts::{DismissTarget, DismissTopLayer};
use akort_ui_onboarding::onboarding;
use akort_ui_settings::settings::search_field;

use super::RootView;

impl RootView {
    pub(super) fn handle_dismiss_top_layer(
        &mut self,
        _: &DismissTopLayer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_id = window.window_handle().window_id();
        if overlays::is_lightbox_open_for_window(Some(window_id), true, cx) {
            overlays::close_lightbox_in_window(Some(window_id), true, window, cx);
            self.session.update(cx, |_, cx| cx.notify());
            return;
        }
        let dropdown_open = self.shell_ui.read(cx).has_open_menu();
        match self.session.read(cx).top_dismiss_target(dropdown_open) {
            Some(DismissTarget::CommandPalette) => self.close_command_palette(window, cx),
            Some(DismissTarget::ShellDropdown) => self.shell_ui.update(cx, |ui, cx| {
                if ui.close_menus() {
                    cx.notify();
                }
            }),
            // With Stop or Clear armed, the first Escape only takes that back.
            Some(DismissTarget::CommandCenterDrawer)
                if self.center_ui.update(cx, |ui, cx| ui.disarm(cx)) => {}
            Some(target) => self.session.update(cx, |session, cx| {
                if target == DismissTarget::ManagementView
                    && onboarding::dismiss_inside_step(session, cx)
                {
                    return cx.notify();
                }
                session.dismiss_layer(target, cx);
                if target == DismissTarget::SettingsSearch {
                    search_field::fold_back(session, cx);
                }
            }),
            None => {}
        }
    }
}
