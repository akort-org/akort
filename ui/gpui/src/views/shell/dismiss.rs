//! Escape: unwinds the top layer of the main window.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{App, Context, Entity, Window, WindowId};

use crate::views::overlays;
use akort_ui_kit::shortcuts::{DismissTarget, DismissTopLayer};
use akort_ui_onboarding::onboarding;
use akort_ui_session::session::DesktopSession;
use akort_ui_settings::settings::search_field;

use super::{RootView, ShellUiState};

/// The layer that Escape closes and that has the keys, for one main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TopLayer {
    /// An enlarged picture, above everything.
    Lightbox,
    Layer(DismissTarget),
}

/// What lies over the page and is not in the session.
#[derive(Clone, Default)]
pub(crate) struct WindowLayers {
    pub(crate) shell: Option<Entity<ShellUiState>>,
    pub(crate) window_id: Option<WindowId>,
    /// Written by the overlays, read by the lists under them.
    pub(crate) covers: overlays::Covers,
    /// Set with each frame: the sidebar drawer lies over the page only in portrait.
    pub(crate) portrait: Rc<Cell<bool>>,
}

impl WindowLayers {
    pub(crate) fn top(&self, session: &DesktopSession, cx: &App) -> Option<TopLayer> {
        if overlays::is_lightbox_open_for_window(self.window_id, true, cx) {
            return Some(TopLayer::Lightbox);
        }
        let shell = self.shell.as_ref();
        let menu_open = shell.is_some_and(|ui| ui.read(cx).has_open_menu());
        session.top_dismiss_target(menu_open).map(TopLayer::Layer)
    }

    /// Whether anything of the order of `top` is painted over the page, also a menu that takes no focus.
    pub(crate) fn lie_over_page(&self, session: &DesktopSession, cx: &App) -> bool {
        let over = match self.top(session, cx) {
            Some(TopLayer::Lightbox) => true,
            Some(TopLayer::Layer(target)) => target.lies_over_page(),
            None => false,
        };
        over || self.portrait.get() && session.drawer_open
    }

    /// The topmost layer that covers the page, by the order of `top`; a menu or banner above it takes no focus.
    pub(crate) fn page_cover(&self, session: &DesktopSession, cx: &App) -> Option<TopLayer> {
        if overlays::is_lightbox_open_for_window(self.window_id, true, cx) {
            return Some(TopLayer::Lightbox);
        }
        session.top_overlay().map(TopLayer::Layer)
    }

    /// Whether the Command Center drawer is open with nothing above it that takes keys.
    pub(crate) fn drawer_is_top(&self, session: &DesktopSession, cx: &App) -> bool {
        self.top(session, cx) == Some(TopLayer::Layer(DismissTarget::CommandCenterDrawer))
    }
}

impl RootView {
    pub(super) fn handle_dismiss_top_layer(
        &mut self,
        _: &DismissTopLayer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_id = window.window_handle().window_id();
        let target = match self.layers.top(self.session.read(cx), cx) {
            Some(TopLayer::Lightbox) => {
                overlays::close_lightbox_in_window(Some(window_id), true, window, cx);
                self.session.update(cx, |_, cx| cx.notify());
                return;
            }
            Some(TopLayer::Layer(target)) => target,
            None => {
                self.session.update(cx, |_, cx| {
                    crate::views::sidebar::cancel_rename_if_active(window, cx);
                });
                return;
            }
        };
        match target {
            DismissTarget::CommandPalette => self.close_command_palette(window, cx),
            DismissTarget::ShellDropdown => self.shell_ui.update(cx, |ui, cx| {
                if ui.close_menus() {
                    cx.notify();
                }
            }),
            // With Stop or Clear armed, the first Escape only takes that back.
            DismissTarget::CommandCenterDrawer
                if self.center_ui.update(cx, |ui, cx| ui.disarm(cx)) => {}
            target => self.session.update(cx, |session, cx| {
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
        }
    }
}
