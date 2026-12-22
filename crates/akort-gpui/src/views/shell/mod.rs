//! Main window: unified 40px chrome, collapsible rail, Coordinator, Control Panel, portrait drawer/splitter, and 34px status strip.

mod chrome;
mod dismiss;
mod folded_rail;
mod input;
mod menus;
mod overlay_focus;
mod page_header;
mod rail;
mod root;
mod status;
mod thread_header;

use std::collections::HashSet;

use gpui::{
    AnyElement, ClickEvent, Context, CursorStyle, Entity, FocusHandle, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, ParentElement, StatefulInteractiveElement, Styled,
    Subscription, WeakEntity, WindowId, div, px,
};

use crate::layout::{LayoutMode, LayoutRects, Rect, compute_layout_full};
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, ManagementView, OnboardingStep, PanelTab,
    SettingsTab,
};
use crate::theme;
use crate::views::coordinator::{CoordinatorUiState, render_coordinator_with_state};
use crate::views::shortcuts::DismissTarget;
use crate::views::{
    agent_chat, details, docs, environments, grid, home, local, needs_you, onboarding, overlays,
    placed, plan, prs, routing, schedules, settings, tree,
};

pub use crate::views::sidebar::{GroupedProjects, ProjectGroup};

pub use rail::grouped_projects;
pub use status::{UpdatePillModel, footer_update_pill};

use chrome::render_chrome;
use menus::render_shell_dropdowns;
use rail::{render_expanded_rail_content, render_rail};
use status::render_status;

const PORTRAIT_DRAWER_W: f32 = 260.0;
const DOCS_SEARCH_INPUT_KEY: &str = "docs-search-query";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellRegion {
    Rail,
    Coordinator,
    #[default]
    Panel,
}

impl ShellRegion {
    fn step(self, reverse: bool, include_coordinator: bool) -> Self {
        let order: &[Self] = if include_coordinator {
            &[Self::Rail, Self::Coordinator, Self::Panel]
        } else {
            &[Self::Rail, Self::Panel]
        };
        let idx = order.iter().position(|r| *r == self).unwrap_or(0);
        let next = if reverse {
            if idx == 0 { order.len() - 1 } else { idx - 1 }
        } else {
            (idx + 1) % order.len()
        };
        order[next]
    }
}

pub fn open_update_settings(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    session.open_management(None, cx);
    session.set_settings_tab(SettingsTab::General, cx);
    session.set_settings_open(true, cx);
    session.refresh_update_status(cx);
}

pub fn should_auto_enter_create_project(session: &DesktopSession) -> bool {
    session.projects_loaded
        && session.is_fresh_empty_state()
        && !session.fresh_onboarding_dismissed
        && !session.settings_open
        && matches!(
            session.active_management,
            None | Some(ManagementView::Home | ManagementView::Onboarding(OnboardingStep::Connect))
        )
}

#[derive(Debug, Default)]
pub(crate) struct ShellUiState {
    pub(crate) pause_menu_open: bool,
    pub(crate) stop_all_armed: bool,
    pub(crate) collapsed_projects: HashSet<String>,
    pub(crate) filter_active_missions: bool,
    pub(crate) archived_projects_expanded: bool,
}

impl ShellUiState {
    fn has_open_menu(&self) -> bool {
        self.pause_menu_open
    }

    fn close_menus(&mut self) -> bool {
        let was_open = self.pause_menu_open;
        self.pause_menu_open = false;
        self.stop_all_armed = false;
        was_open
    }

    pub(crate) fn toggle_project(&mut self, project_id: &str) {
        if !self.collapsed_projects.remove(project_id) {
            self.collapsed_projects.insert(project_id.to_owned());
        }
    }

    pub(crate) fn toggle_archived_projects(&mut self) {
        self.archived_projects_expanded = !self.archived_projects_expanded;
    }
}

pub struct RootView {
    session: Entity<DesktopSession>,
    shell_ui: Entity<ShellUiState>,
    coordinator_ui: Entity<CoordinatorUiState>,
    focus: FocusHandle,
    palette_focus: FocusHandle,
    overlay_focus: FocusHandle,
    prior_focus: Option<FocusHandle>,
    focused_overlay: Option<DismissTarget>,
    last_inline_target: Option<AgentTarget>,
    last_active_tab: PanelTab,
    last_settings_open: bool,
    last_full_page_open: bool,
    last_mission_id: String,
    splitter_dragging: bool,
    splitter_grab_offset: f32,
    splitter_hovered: bool,
    focused_region: ShellRegion,
    render_count: u64,
    fresh_onboarding_evaluated: bool,
    _observe_session: Subscription,
    _observe_store: Subscription,
    _observe_shell: Subscription,
    _observe_coordinator: Subscription,
    _observe_activation: Subscription,
    _observe_focus_lost: Subscription,
}

/// The session's current geometry for a window of `width`×`height` logical pixels.
pub fn layout_for(session: &DesktopSession, width: f32, height: f32) -> LayoutRects {
    compute_layout_full(
        width,
        height,
        session.sidebar_collapsed,
        session.full_page_open(),
        session.panel_collapsed,
        session.portrait_fraction,
    )
}

/// Composes every region at its rectangle and delegates bodies to the view modules.
pub fn compose(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    compose_with_state(
        session,
        layout,
        None,
        None,
        None,
        None,
        None,
        None,
        (false, false),
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn compose_with_state(
    session: &DesktopSession,
    layout: &LayoutRects,
    window_id: Option<WindowId>,
    shell_ui: Option<&Entity<ShellUiState>>,
    coordinator_ui: Option<&Entity<CoordinatorUiState>>,
    palette_focus: Option<&FocusHandle>,
    overlay_focus: Option<&FocusHandle>,
    root_view: Option<&WeakEntity<RootView>>,
    splitter_visual: (bool, bool),
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if matches!(
        session.active_management,
        Some(ManagementView::Onboarding(_))
    ) {
        let onboarding_layout = LayoutRects {
            rail: None,
            chrome: Rect::new(0.0, 0.0, layout.window.w, 0.0),
            status: Rect::new(0.0, layout.window.h, layout.window.w, 0.0),
            management_list: None,
            management_detail: Some(layout.window),
            ..*layout
        };
        return div()
            .relative()
            .size_full()
            .bg(theme::BG)
            .font_family(theme::FONT_SANS)
            .child(placed(layout.window).child(onboarding::render_onboarding(
                session,
                &onboarding_layout,
                cx,
            )))
            .child(overlay_host(
                overlays::render_overlays_for_window(
                    session,
                    layout,
                    window_id,
                    true,
                    palette_focus,
                    cx,
                ),
                overlay_focus,
            ))
            .into_any_element();
    }
    let chrome_rect = match layout.rail {
        Some(rail) => Rect::new(
            rail.right(),
            layout.chrome.y,
            (layout.chrome.w - rail.right()).max(0.0),
            layout.chrome.h,
        ),
        None => layout.chrome,
    };
    let mut root = div()
        .relative()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(placed(chrome_rect).child(render_chrome(
            session,
            layout,
            chrome_rect,
            shell_ui,
            cx,
        )));
    if let Some(rail) = layout.rail {
        let full_rail = Rect::new(rail.x, 0.0, rail.w, layout.window.h);
        root = root.child(placed(full_rail).child(render_rail(session, layout, shell_ui, cx)));
    }
    if session.full_page_open() {
        let body = match session.visible_management() {
            Some(ManagementView::Home) => home::render_home(session, layout, cx),
            Some(ManagementView::Routing(_)) => routing::render_routing(session, layout, cx),
            Some(ManagementView::Environments(_)) => {
                environments::render_environments(session, layout, cx)
            }
            Some(ManagementView::Onboarding(_)) => {
                onboarding::render_onboarding(session, layout, cx)
            }
            Some(ManagementView::Docs) => docs::render_docs(session, layout, cx),
            Some(ManagementView::Schedules) => schedules::render_schedules(session, layout, cx),
            None => settings::render_settings(session, layout, cx),
        };
        root = root.child(placed(management_area(layout)).child(body));
    } else {
        root = root.child(
            placed(layout.coordinator).child(render_coordinator_with_state(
                session,
                layout,
                coordinator_ui,
                cx,
            )),
        );
        if layout.panel_visible() {
            root = root.child(placed(layout.panel).child(render_panel(session, layout, cx)));
            if layout.mode != LayoutMode::Portrait {
                root = root.child(
                    placed(Rect::new(
                        layout.panel.x,
                        layout.panel.y,
                        1.0,
                        layout.panel.h,
                    ))
                    .bg(theme::HAIRLINE),
                );
            }
        }
        if let (Some(splitter), Some(grip)) = (layout.splitter, layout.splitter_grip) {
            root = root.child(render_portrait_splitter(
                splitter,
                grip,
                root_view,
                splitter_visual,
            ));
        }
    }
    root = root.child(placed(layout.status).child(render_status(session, layout, cx)));
    if layout.mode == LayoutMode::Portrait && session.drawer_open {
        root = root.child(render_portrait_drawer(session, layout, shell_ui, cx));
    }
    if let Some(ui) = shell_ui {
        root = root.child(render_shell_dropdowns(session, layout, ui, cx));
    }
    root.child(overlay_host(
        overlays::render_overlays_for_window(session, layout, window_id, true, palette_focus, cx),
        overlay_focus,
    ))
    .into_any_element()
}

/// Gives the open overlays one focusable parent; without one, clicks keep falling through.
fn overlay_host(overlays: AnyElement, focus: Option<&FocusHandle>) -> AnyElement {
    match focus {
        Some(focus) => div()
            .absolute()
            .inset_0()
            .track_focus(focus)
            .child(overlays)
            .into_any_element(),
        None => overlays,
    }
}

fn render_portrait_splitter(
    splitter: Rect,
    grip: Rect,
    root_view: Option<&WeakEntity<RootView>>,
    (dragging, hovered): (bool, bool),
) -> AnyElement {
    let grip_color = if dragging {
        theme::ACCENT
    } else if hovered {
        theme::INK
    } else {
        theme::EDGE_IDLE
    };
    let bg_color = if dragging || hovered {
        theme::RAISED
    } else {
        theme::NAV
    };

    let mut strip = placed(splitter)
        .id("portrait-splitter")
        .cursor(CursorStyle::ResizeUpDown)
        .bg(bg_color)
        .border_b_2()
        .border_color(theme::ACCENT)
        .child(
            placed(local(grip, splitter))
                .rounded(px(1.0))
                .bg(grip_color),
        );

    if let Some(weak_root) = root_view {
        let down_root = weak_root.clone();
        let hover_root = weak_root.clone();
        let splitter_y = splitter.y;
        strip = strip
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    if let Some(root) = down_root.upgrade() {
                        root.update(cx, |root, cx| {
                            root.start_splitter_drag(f32::from(event.position.y), splitter_y, cx);
                        });
                    }
                },
            )
            .on_hover(move |is_hovered: &bool, _window, cx| {
                if let Some(root) = hover_root.upgrade() {
                    root.update(cx, |root, cx| {
                        root.set_splitter_hovered(*is_hovered, cx);
                    });
                }
            });
    }

    strip.into_any_element()
}

fn render_portrait_drawer(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let drawer_w = PORTRAIT_DRAWER_W.min((layout.window.w - 32.0).max(200.0));
    let drawer_rect = Rect::new(0.0, 0.0, drawer_w, layout.window.h);

    div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .child(
            placed(layout.window)
                .id("portrait-drawer-backdrop")
                .occlude()
                .bg(theme::BG.alpha(0.55))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_drawer_open(false, cx))),
        )
        .child(
            placed(drawer_rect)
                .id("portrait-drawer")
                .occlude()
                .shadow_lg()
                .child(render_expanded_rail_content(
                    session, layout, shell_ui, true, cx,
                )),
        )
        .into_any_element()
}

fn management_area(layout: &LayoutRects) -> Rect {
    match (layout.management_list, layout.management_detail) {
        (Some(list), Some(detail)) => Rect::new(list.x, list.y, list.w + detail.w, list.h),
        (None, Some(detail)) => detail,
        _ => layout.panel,
    }
}

fn render_panel(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    crate::views::scale_counters::rendered(crate::views::scale_counters::Region::Panel);
    if let Some(target) = &session.inline_agent {
        return agent_chat::render_agent_chat(
            session,
            target,
            AgentPresentation::Inline,
            layout,
            cx,
        );
    }
    match session.active_tab {
        PanelTab::Tree => tree::render_tree(session, layout, cx),
        PanelTab::Grid => grid::render_grid(session, layout, cx),
        PanelTab::Plan => plan::render_plan(session, layout, cx),
        PanelTab::Prs => prs::render_prs(session, layout, cx),
        PanelTab::NeedsYou => needs_you::render_needs_you(session, layout, cx),
        PanelTab::Details => details::render_details(session, layout, cx),
    }
}
