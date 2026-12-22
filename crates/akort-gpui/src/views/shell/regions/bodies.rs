//! The parts of the main window: what each draws and the key it compares on a store change.

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, InteractiveElement, IntoElement, ParentElement,
    Styled, WindowId, div,
};

use crate::layout::{LayoutRects, Rect};
use crate::session::{AgentPresentation, DesktopSession, ManagementView, PanelTab};
use crate::views::coordinator::{CoordinatorUiState, render_coordinator_with_state};
use crate::views::shell::ShellUiState;
use crate::views::shell::chrome::render_chrome;
use crate::views::shell::menus::render_shell_dropdowns;
use crate::views::shell::rail::{render_expanded_rail_content, render_rail};
use crate::views::shell::status::render_status;
use crate::views::{
    agent_chat, details, docs, environments, grid, home, needs_you, onboarding, overlays, plan,
    prs, routing, schedules, settings, tree,
};

use super::frame::header_rect;
use super::keys::{ChatKey, OverlayKey, Page, PanelKey, SnapshotArcs};

/// One part of the main window. A key must cover every store input of `render`; UI inputs notify.
pub(crate) trait RegionBody: 'static {
    type Key: PartialEq + 'static;

    fn key(&self, session: &DesktopSession, cx: &App) -> Self::Key;

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement;
}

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

pub(crate) struct Status;

impl RegionBody for Status {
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
        render_status(session, layout, cx)
    }
}

pub(crate) struct Chat {
    pub(crate) coordinator_ui: Option<Entity<CoordinatorUiState>>,
}

impl RegionBody for Chat {
    type Key = ChatKey;

    fn key(&self, session: &DesktopSession, _: &App) -> ChatKey {
        ChatKey::of(session)
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        render_coordinator_with_state(session, layout, self.coordinator_ui.as_ref(), cx)
    }
}

/// The Control Panel, or the page in its place.
pub(crate) struct Panel;

impl RegionBody for Panel {
    type Key = PanelKey;

    fn key(&self, session: &DesktopSession, _: &App) -> PanelKey {
        PanelKey::of(session)
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        match Page::of(session) {
            Page::Onboarding => {
                let window = layout.window;
                let full = LayoutRects {
                    rail: None,
                    chrome: Rect::new(0.0, 0.0, window.w, 0.0),
                    status: Rect::new(0.0, window.h, window.w, 0.0),
                    management_list: None,
                    management_detail: Some(window),
                    ..*layout
                };
                onboarding::render_onboarding(session, &full, cx)
            }
            Page::Management(view) => render_management(view, session, layout, cx),
            Page::Settings => settings::render_settings(session, layout, cx),
            Page::Inline(target) => {
                #[cfg(test)]
                crate::views::scale_counters::rendered(crate::views::scale_counters::Region::Panel);
                agent_chat::render_agent_chat(
                    session,
                    &target,
                    AgentPresentation::Inline,
                    layout,
                    cx,
                )
            }
            Page::Tab(tab) => {
                #[cfg(test)]
                crate::views::scale_counters::rendered(crate::views::scale_counters::Region::Panel);
                render_tab(tab, session, layout, cx)
            }
        }
    }
}

fn render_management(
    view: ManagementView,
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    match view {
        ManagementView::Home => home::render_home(session, layout, cx),
        ManagementView::Routing(_) => routing::render_routing(session, layout, cx),
        ManagementView::Environments(_) => environments::render_environments(session, layout, cx),
        ManagementView::Onboarding(_) => onboarding::render_onboarding(session, layout, cx),
        ManagementView::Docs => docs::render_docs(session, layout, cx),
        ManagementView::Schedules => schedules::render_schedules(session, layout, cx),
    }
}

fn render_tab(
    tab: PanelTab,
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    match tab {
        PanelTab::Tree => tree::render_tree(session, layout, cx),
        PanelTab::Grid => grid::render_grid(session, layout, cx),
        PanelTab::Plan => plan::render_plan(session, layout, cx),
        PanelTab::Prs => prs::render_prs(session, layout, cx),
        PanelTab::NeedsYou => needs_you::render_needs_you(session, layout, cx),
        PanelTab::Details => details::render_details(session, layout, cx),
    }
}

/// Header menus and every overlay layer, above all other parts.
#[derive(Default)]
pub(crate) struct Overlays {
    pub(crate) shell_ui: Option<Entity<ShellUiState>>,
    pub(crate) window_id: Option<WindowId>,
    pub(crate) palette_focus: Option<FocusHandle>,
    /// Focused while an overlay owns the keyboard.
    pub(crate) overlay_focus: Option<FocusHandle>,
}

impl Overlays {
    /// True when `render` draws anything; it must name every layer that `render_overlays_for_window` has.
    fn is_showing(&self, session: &DesktopSession, cx: &App) -> bool {
        let menu_in_window = session.context_menu.as_ref().is_some_and(|menu| {
            self.window_id
                .is_none_or(|window_id| menu.matches_window(window_id, true))
        });
        let recovery_banner = !session.recovery_banner_dismissed
            && session
                .snapshot
                .recovery_banner()
                .is_some_and(|banner| banner.unresolved_count > 0);
        menu_in_window
            || recovery_banner
            || session.import_modal_open
            || session.command_palette_open
            || session.route_picker_open
            || session.new_thread_popover_open
            || session.account_popover_open
            || session.project_settings_project_id.is_some()
            || !session.toasts.is_empty()
            || self
                .shell_ui
                .as_ref()
                .is_some_and(|ui| ui.read(cx).has_open_menu())
            || overlays::is_lightbox_open_for_window(self.window_id, true, cx)
    }
}

impl RegionBody for Overlays {
    type Key = OverlayKey;

    fn key(&self, session: &DesktopSession, cx: &App) -> OverlayKey {
        OverlayKey::of(session, self.is_showing(session, cx))
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let menus = self
            .shell_ui
            .as_ref()
            .filter(|_| Page::of(session) != Page::Onboarding)
            .map(|ui| render_shell_dropdowns(session, layout, ui, cx));
        let layers = overlays::render_overlays_for_window(
            session,
            layout,
            self.window_id,
            true,
            self.palette_focus.as_ref(),
            cx,
        );
        // Without an open overlay the host is not focusable, so clicks fall through.
        let host = match &self.overlay_focus {
            Some(focus) if session.main_window_overlay_open() => div()
                .absolute()
                .inset_0()
                .track_focus(focus)
                .child(layers)
                .into_any_element(),
            _ => layers,
        };
        div()
            .size_full()
            .children(menus)
            .child(host)
            .into_any_element()
    }
}
