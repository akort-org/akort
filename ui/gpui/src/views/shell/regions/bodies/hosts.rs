//! The parts whose views read the session itself: the chat, the Control Panel and the overlays.

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, InteractiveElement, IntoElement, ParentElement,
    Styled, WindowId, div, prelude::FluentBuilder as _,
};

use super::super::keys::{ChatKey, OverlayKey, Page, PanelKey};
use super::RegionBody;
use crate::views::home;
use crate::views::overlays;
use crate::views::shell::ShellUiState;
use crate::views::shell::menus::render_shell_dropdowns;
use crate::views::shell::models::header::MenuModel;
use akort_ui_chat::agent_chat;
use akort_ui_chat::coordinator::{CoordinatorUiState, render_coordinator_with_state};
use akort_ui_docs::docs;
use akort_ui_kit::layout::{LayoutRects, Rect};
use akort_ui_kit::shortcuts::DismissTarget;
use akort_ui_onboarding::onboarding;
use akort_ui_plan::details;
use akort_ui_plan::plan;
use akort_ui_session::session::{AgentPresentation, DesktopSession, ManagementView, PanelTab};
use akort_ui_settings::settings;
use akort_ui_work::grid;
use akort_ui_work::needs_you;
use akort_ui_work::prs;
use akort_ui_work::schedules;
use akort_ui_work::tree;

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
            Page::Settings => settings::page::render_settings_page(session, layout, cx),
            Page::Inline(target) => {
                #[cfg(test)]
                akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Panel);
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
                akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Panel);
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
        ManagementView::Usage => settings::page::render_usage_page(session, layout, cx),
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
    /// Learns where banners and toasts lie.
    pub(crate) covers: overlays::Covers,
}

impl Overlays {
    /// True when `render` draws anything; it must name every layer that `render_main_overlays` has, and no other.
    fn is_showing(&self, session: &DesktopSession, cx: &App) -> bool {
        let menu_in_window = session.context_menu.as_ref().is_some_and(|menu| {
            self.window_id
                .is_none_or(|window_id| menu.matches_window(window_id, true))
        });
        let recovery_banner = session.shown_recovery_banner().is_some();
        let prompt_banner = session.shown_prompt_banner().is_some();
        menu_in_window
            || recovery_banner
            || prompt_banner
            || session.active_action_prompt_modal().is_some()
            || session.import_modal_open
            || session.command_palette_open
            || session.route_picker_open
            || session.new_thread_popover_open
            || session.account_popover_open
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
        let menu_open = self
            .shell_ui
            .as_ref()
            .is_some_and(|ui| ui.read(cx).has_open_menu());
        OverlayKey::of(session, self.is_showing(session, cx), menu_open)
    }

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let menu = self
            .shell_ui
            .as_ref()
            .filter(|_| Page::of(session) != Page::Onboarding)
            .and_then(|ui| Some((ui, MenuModel::of(session, ui.read(cx))?)))
            .map(|(ui, menu)| render_shell_dropdowns(&menu, layout, ui, cx))
            .map(|menu| {
                let host = div().absolute().inset_0().child(menu);
                // Its rows and backdrop let clicks through, which must not reach the drawer's rows.
                let host = host.when(session.center.drawer_open, |host| host.occlude());
                host.into_any_element()
            });
        let layers = overlays::render_main_overlays(
            session,
            layout,
            self.window_id,
            self.palette_focus.as_ref(),
            menu,
            &self.covers,
            cx,
        );
        let draws_top = session
            .top_overlay()
            .is_some_and(|top| top != DismissTarget::CommandCenterDrawer);
        // Without an overlay of its own the host is not focusable, so clicks fall through, also to the drawer.
        let host = match &self.overlay_focus {
            Some(focus) if draws_top => div()
                .absolute()
                .inset_0()
                .track_focus(focus)
                .child(layers)
                .into_any_element(),
            _ => layers,
        };
        div().size_full().child(host).into_any_element()
    }
}
