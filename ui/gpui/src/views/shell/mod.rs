//! Main window: unified 40px chrome, collapsible rail, Coordinator, Control Panel, portrait drawer/splitter, and 34px status strip.

mod chrome;
mod dismiss;
mod folded_rail;
mod input;
mod menus;
mod models;
mod overlay_focus;
mod page_header;
mod rail;
mod regions;
mod root;
mod settings_header;
mod settings_rail;
mod status;
mod stop;
mod thread_header;

use std::collections::HashSet;

use gpui::{AnyElement, Context, Entity, FocusHandle, Subscription, Task};

use akort_ui_kit::layout::{LayoutRects, compute_layout_full};
use akort_ui_session::session::{
    DesktopSession, ManagementView, MenuAnchor, SettingsAnchor, SettingsPage, StopTarget,
};

use crate::views::command_center::keys::CenterUi;
pub use crate::views::sidebar::{GroupedProjects, ProjectGroup};

pub(crate) use dismiss::WindowLayers;
pub use rail::grouped_projects;
pub use status::{UpdatePillModel, footer_update_pill};

use regions::{
    Center, Chat, Header, Overlays, Panel, Part, Rail, RegionBody as _, Regions, Reporters,
    RootModel, SharedUi, Splitter, Status, arrange,
};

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
    session.open_settings_at(SettingsPage::App, SettingsAnchor::Section("updates"), cx);
    session.refresh_update_status(cx);
}

/// Whether setup opens by itself: only on a fresh install that never skipped it, and never over an open step.
pub fn should_start_setup(session: &DesktopSession) -> bool {
    session.projects_loaded
        && session.is_fresh_empty_state()
        && !session.fresh_onboarding_dismissed
        && session.store.setup_skipped() == Some(false)
        && !session.settings_open
        && matches!(session.active_management, None | Some(ManagementView::Home))
}

/// The open menu of a thread in the rail.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadMenu {
    pub thread_id: String,
    pub anchor: MenuAnchor,
}

#[derive(Debug, Default)]
pub(crate) struct ShellUiState {
    pub(crate) pause_menu_open: bool,
    /// The thread whose Stop waits for its second click in the menu.
    pub(crate) stop: Option<StopTarget>,
    pub(crate) collapsed_projects: HashSet<String>,
    pub(crate) filter_active_missions: bool,
    pub(crate) archived_projects_expanded: bool,
    /// Projects whose archived threads are unfolded.
    pub(crate) archived_threads: HashSet<String>,
    pub(crate) thread_menu: Option<ThreadMenu>,
}

impl ShellUiState {
    fn has_open_menu(&self) -> bool {
        self.pause_menu_open || self.thread_menu.is_some()
    }

    pub(crate) fn close_menus(&mut self) -> bool {
        let was_open = self.has_open_menu();
        self.pause_menu_open = false;
        self.thread_menu = None;
        self.stop = None;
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
    center_ui: Entity<CenterUi>,
    layers: WindowLayers,
    focus: FocusHandle,
    palette_focus: FocusHandle,
    overlay_focus: FocusHandle,
    /// Focused while the Command Center drawer is the top layer.
    center_focus: FocusHandle,
    prior_focus: Option<FocusHandle>,
    focused_overlay: Option<dismiss::TopLayer>,
    /// The thread switch last seen, after which an open menu belongs to another thread.
    mission_switch_seq: u64,
    /// A layer lay over the page in the last frame.
    page_was_covered: bool,
    /// The newest model seen, against which a store change is compared.
    model: RootModel,
    /// The model of the last frame, against which focus arbitration looks for a transition.
    drawn_model: RootModel,
    regions: Regions,
    splitter_dragging: bool,
    splitter_grab_offset: f32,
    splitter_hovered: bool,
    focused_region: ShellRegion,
    render_count: u64,
    /// Set once the automatic start was decided, so setup opens by itself at most once.
    setup_decided: bool,
    _observe_session: Subscription,
    _observe_store: Subscription,
    _observe_activation: Subscription,
    _observe_focus_lost: Subscription,
    _watch_keys: Subscription,
    _age_ticks: Task<()>,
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

/// Composes every part at its rectangle, uncached.
pub fn compose(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let model = RootModel::of(session);
    let entity = cx.entity();
    arrange(
        &model,
        layout,
        &Splitter::default(),
        &entity,
        Reporters::default(),
        |part| match part {
            Part::Rail | Part::Drawer => {
                Rail::new(None, part == Part::Drawer).render(session, layout, cx)
            }
            Part::Header => {
                let header = Header::new(None);
                header.prepare(session, cx);
                header.render(session, layout, cx)
            }
            Part::Chat => Chat {
                coordinator_ui: None,
            }
            .render(session, layout, cx),
            Part::Panel => Panel.render(session, layout, cx),
            Part::Status => Status::default().render(session, layout, cx),
            Part::Center => {
                let ui = CenterUi::open(&entity, WindowLayers::default(), cx);
                Center::new(ui).render(session, layout, cx)
            }
            Part::Overlays => Overlays::default().render(session, layout, cx),
        },
    )
}
