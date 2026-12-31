//! The one owner of the focus in the main window: the top layer takes it, and the page gets it back when the last one closes.

use gpui::{Context, FocusHandle, Window};

use akort_ui_kit::layout::{LayoutMode, mode_for};
use akort_ui_kit::shortcuts::DismissTarget;

use super::RootView;
use super::dismiss::TopLayer;
use crate::views::overlays;
use akort_ui_settings::settings::search_field::is_search_focused;

const SIDEBAR_DRAWER: TopLayer = TopLayer::Layer(DismissTarget::SidebarDrawer);
const COMMAND_CENTER_DRAWER: TopLayer = TopLayer::Layer(DismissTarget::CommandCenterDrawer);

impl RootView {
    /// The layer covering the page; the sidebar drawer covers it only in portrait.
    pub(super) fn page_overlay(&self, window: &Window, cx: &Context<Self>) -> Option<TopLayer> {
        let viewport = window.viewport_size();
        let portrait =
            mode_for(f32::from(viewport.width), f32::from(viewport.height)) == LayoutMode::Portrait;
        let session = self.session.read(cx);
        self.layers
            .page_cover(session, cx)
            .or_else(|| (portrait && session.drawer_open).then_some(SIDEBAR_DRAWER))
    }

    pub(super) fn focus_overlay(
        &mut self,
        overlay: TopLayer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focused_overlay = Some(overlay);
        match self.handle_for(overlay, window, cx) {
            Some(handle) => handle.focus(window, cx),
            None => tracing::warn!("the open lightbox has no focus handle; the focus stays"),
        }
    }

    /// `None` for a lightbox that is not open, or that lacks a handle.
    fn handle_for(
        &self,
        overlay: TopLayer,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<FocusHandle> {
        let target = match overlay {
            TopLayer::Lightbox => {
                return overlays::lightbox_focus(window.window_handle().window_id(), cx);
            }
            TopLayer::Layer(target) => target,
        };
        Some(match target {
            DismissTarget::CommandPalette => self.palette_focus.clone(),
            DismissTarget::CommandCenterDrawer => self.center_focus.clone(),
            DismissTarget::SidebarDrawer => self.focus.clone(),
            _ => self.overlay_focus.clone(),
        })
    }

    /// Whether `overlay` or a control inside it has the keyboard.
    fn holds_focus(&self, overlay: TopLayer, window: &Window, cx: &Context<Self>) -> bool {
        let handle = self.handle_for(overlay, window, cx);
        handle.is_some_and(|handle| match overlay {
            // Its handle is the root's, which also contains the page beside it.
            SIDEBAR_DRAWER => handle.is_focused(window),
            _ => handle.contains_focused(window, cx),
        })
    }

    /// Whether the focus must return to `top`: whatever moves it below these two, they take it back.
    fn has_lost_focus(&self, top: TopLayer, window: &Window, cx: &Context<Self>) -> bool {
        matches!(top, TopLayer::Lightbox | COMMAND_CENTER_DRAWER)
            && self.handle_for(top, window, cx).is_some()
            && !self.holds_focus(top, window, cx)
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
                if top == SIDEBAR_DRAWER && is_search_focused(window, cx) {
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
                if previous != top || focused.is_none() || self.has_lost_focus(top, window, cx) {
                    self.focus_overlay(top, window, cx);
                }
            }
            (Some(previous), None) => {
                self.focused_overlay = None;
                // A closed lightbox had all keys, and its handle may still be the focused one.
                let inside = focused.is_none()
                    || previous == TopLayer::Lightbox
                    || self.holds_focus(previous, window, cx);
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
