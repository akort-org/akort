//! Keyboard ownership of overlays: the top one takes focus and gives it back when it closes.

use gpui::{Context, FocusHandle, Window};

use akort_ui_kit::layout::{LayoutMode, mode_for};
use akort_ui_kit::shortcuts::DismissTarget;

use super::RootView;
use akort_ui_settings::settings::search_field::is_search_focused;

impl RootView {
    /// The overlay covering the page; the sidebar drawer covers it only in portrait.
    pub(super) fn page_overlay(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<DismissTarget> {
        let viewport = window.viewport_size();
        let portrait =
            mode_for(f32::from(viewport.width), f32::from(viewport.height)) == LayoutMode::Portrait;
        let session = self.session.read(cx);
        session
            .top_overlay()
            .or_else(|| (portrait && session.drawer_open).then_some(DismissTarget::SidebarDrawer))
    }

    pub(super) fn focus_overlay(
        &mut self,
        overlay: DismissTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focused_overlay = Some(overlay);
        self.handle_for(overlay).focus(window, cx);
    }

    fn handle_for(&self, overlay: DismissTarget) -> FocusHandle {
        match overlay {
            DismissTarget::CommandPalette => self.palette_focus.clone(),
            DismissTarget::SidebarDrawer => self.focus.clone(),
            _ => self.overlay_focus.clone(),
        }
    }

    /// Moves focus between the page and its overlays; false when no overlay is or was involved.
    pub(super) fn sync_overlay_focus(
        &mut self,
        surface_transitioned: bool,
        keeps_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let focused = window.focused(cx);
        let overlay = self.page_overlay(window, cx);
        let previous = self.focused_overlay;
        if surface_transitioned {
            self.prior_focus = None;
        }
        match (previous, overlay) {
            (None, None) => return false,
            (None, Some(top)) => {
                if top == DismissTarget::SidebarDrawer && is_search_focused(window, cx) {
                    // Opened to search: the field in the drawer already has the keyboard.
                    self.focused_overlay = Some(top);
                    return true;
                }
                if !surface_transitioned {
                    self.prior_focus = focused;
                }
                self.focus_overlay(top, window, cx);
            }
            (Some(previous), Some(top)) => {
                if previous != top || focused.is_none() {
                    self.focus_overlay(top, window, cx);
                }
            }
            (Some(previous), None) => {
                self.focused_overlay = None;
                let inside = focused.is_none()
                    || focused.as_ref() == Some(&self.handle_for(previous))
                    || self.overlay_focus.contains_focused(window, cx);
                if surface_transitioned {
                    if !keeps_focus && focused.as_ref() != Some(&self.focus) {
                        self.focus.focus(window, cx);
                    }
                } else if inside {
                    self.restore_prior_focus(window, cx);
                } else {
                    self.prior_focus = None;
                }
            }
        }
        true
    }
}
