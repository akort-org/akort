//! What the header and its menu draw.

use std::sync::Arc;

use gpui::{App, RenderImage, SharedString};

use super::OpenRequests;
use crate::v1;
use crate::views::shell::ShellUiState;
use crate::views::shell::page_header::PageHeader;
use crate::views::shell::settings_header::SettingsHeader;
use crate::views::sidebar::thread_state;
use akort_ui_kit::project_icon::project_wants_favicon;
use akort_ui_kit::theme::AgentState;
use akort_ui_session::command_center::{Pulse, pulse};
use akort_ui_session::favicon_cache::{FaviconCache, FaviconState, favicon_cache_key};
use akort_ui_session::project_index::project_display_name;
use akort_ui_session::session::{CommandCenterView, DesktopSession, ManagementView, PanelTab};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PageSegments {
    pub(crate) view: CommandCenterView,
    pub(crate) needs: usize,
    pub(crate) ongoing: usize,
    pub(crate) recent_unread: usize,
}

#[derive(Clone, PartialEq)]
pub(crate) struct HeaderModel {
    pub(crate) drawer_open: bool,
    /// Decides, with the window size, whether the header offers to expand the rail.
    sidebar_collapsed: bool,
    pub(crate) content: HeaderContent,
    pub(crate) pulse: Pulse,
    pub(crate) center_drawer_open: bool,
    pub(crate) show_trigger: bool,
    pub(crate) reduce_motion: bool,
    pub(crate) page_segments: Option<PageSegments>,
}

#[derive(Clone, PartialEq)]
pub(crate) enum HeaderContent {
    /// A page that replaces the chat and the Control Panel.
    Page(PageHeader),
    Settings(SettingsHeader),
    Thread(Box<ThreadHeader>),
}

#[derive(Clone, PartialEq)]
pub(crate) struct ThreadHeader {
    /// `None` when no thread is open.
    pub(crate) mission_id: Option<String>,
    pub(crate) title: String,
    pub(crate) project: Option<ProjectModel>,
    pub(crate) pill: Option<ThreadPill>,
    /// Agents done, out of all.
    pub(crate) stages: Option<(u64, u64)>,
    pub(crate) paused: bool,
    pub(crate) requests: usize,
    pub(crate) active_tab: PanelTab,
    /// Decides, with the window size, whether a tab looks active.
    panel_collapsed: bool,
    pub(crate) popout_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadPill {
    Paused,
    Running(u64),
    Other(AgentState),
}

#[derive(Clone, PartialEq)]
pub(crate) struct ProjectModel {
    pub(crate) name: String,
    pub(crate) settings: Option<v1::ProjectSettings>,
    pub(crate) favicon: Favicon,
}

/// The project's favicon in the icon cache, which is a gpui global.
#[derive(Clone)]
pub(crate) enum Favicon {
    Loaded(Arc<RenderImage>),
    /// Not wanted, loading, absent or failed: the tile shows the project's own icon or initial.
    NoImage,
    /// To be asked for when the header draws next. The cache's revision moves when a load ends and frees a place.
    Due {
        cache_revision: u64,
    },
}

impl PartialEq for Favicon {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Loaded(one), Self::Loaded(two)) => Arc::ptr_eq(one, two),
            (Self::NoImage, Self::NoImage) => true,
            (
                Self::Due {
                    cache_revision: one,
                },
                Self::Due {
                    cache_revision: two,
                },
            ) => one == two,
            _ => false,
        }
    }
}

impl Favicon {
    pub(crate) fn image(&self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Loaded(image) => Some(Arc::clone(image)),
            Self::NoImage | Self::Due { .. } => None,
        }
    }
}

/// The open thread's project, as far as it is known.
pub(crate) struct ThreadProject {
    pub(crate) id: String,
    name: String,
    pub(crate) settings: Option<v1::ProjectSettings>,
    pub(crate) revision: u64,
}

impl ThreadProject {
    pub(crate) fn of(session: &DesktopSession) -> Option<Self> {
        let id = session.active_mission()?.project_id.trim();
        if id.is_empty() {
            return None;
        }
        let is_it = |p: &v1::Project| p.r#ref.as_ref().is_some_and(|r| r.id.trim() == id);
        let rows = &session.snapshot.projects;
        let project = rows
            .get(id)
            .filter(|p| is_it(p))
            .or_else(|| rows.values().find(|p| is_it(p)))
            .cloned();
        let name = project
            .as_ref()
            .map(|p| p.name.trim())
            .filter(|name| !name.is_empty())
            .map_or_else(|| project_display_name(id), str::to_owned);
        Some(Self {
            id: id.to_owned(),
            name,
            revision: project
                .as_ref()
                .and_then(|p| p.r#ref.as_ref())
                .map_or(0, |r| r.revision),
            settings: project.and_then(|p| p.settings),
        })
    }

    fn favicon(&self, cx: &App) -> Favicon {
        let settings = self.settings.as_ref();
        if !project_wants_favicon(settings) {
            return Favicon::NoImage;
        }
        let Some(cache) = cx.try_global::<FaviconCache>() else {
            return Favicon::Due { cache_revision: 0 };
        };
        let path = settings.map_or("", |s| s.favicon_path.as_str());
        match cache.state(&self.id, &favicon_cache_key(self.revision, path)) {
            Some(FaviconState::Ready(image)) => Favicon::Loaded(Arc::clone(image)),
            Some(FaviconState::Loading | FaviconState::Empty | FaviconState::Failed) => {
                Favicon::NoImage
            }
            None => Favicon::Due {
                cache_revision: cache.revision(),
            },
        }
    }

    fn model(self, cx: &App) -> ProjectModel {
        ProjectModel {
            favicon: self.favicon(cx),
            name: self.name,
            settings: self.settings,
        }
    }
}

/// Inline agent chat owns its own Pop out button, and non-detachable surfaces omit it.
fn popout_available(session: &DesktopSession) -> bool {
    session.inline_agent.is_none() && session.active_popout_key().is_some()
}

impl HeaderModel {
    pub(crate) fn of(session: &DesktopSession, requests: &OpenRequests, cx: &App) -> Self {
        let pulse = requests.pulse(session);
        let management = session.visible_management();
        let show_trigger = !matches!(management, Some(ManagementView::Onboarding(_)));
        let page_segments = (management == Some(ManagementView::Home)).then(|| {
            let (needs, ongoing, recent_unread) = requests.page_counts(session, &pulse);
            PageSegments {
                view: session.center.view,
                needs,
                ongoing,
                recent_unread,
            }
        });
        let content = match PageHeader::for_session(session) {
            Some(page) => HeaderContent::Page(page),
            None if session.settings_open => HeaderContent::Settings(SettingsHeader::of(session)),
            None => HeaderContent::Thread(Box::new(ThreadHeader::of(session, requests, cx))),
        };
        Self {
            drawer_open: session.drawer_open,
            sidebar_collapsed: session.sidebar_collapsed,
            content,
            pulse,
            center_drawer_open: session.center.drawer_open,
            show_trigger,
            reduce_motion: cx.reduce_motion(),
            page_segments,
        }
    }
}

impl ThreadHeader {
    fn of(session: &DesktopSession, requests: &OpenRequests, cx: &App) -> Self {
        let mission = session.active_mission();
        let counts = mission.and_then(|m| m.counts.as_ref());
        let paused = session.is_paused();
        let state = thread_state(session, &session.active_mission_id);
        Self {
            mission_id: mission.map(|_| session.active_mission_id.clone()),
            title: mission.map_or_else(|| "No active thread".to_owned(), |m| m.title.clone()),
            project: ThreadProject::of(session).map(|project| project.model(cx)),
            pill: match state {
                _ if paused => Some(ThreadPill::Paused),
                Some(AgentState::Running) => {
                    Some(ThreadPill::Running(counts.map_or(0, |c| c.running)))
                }
                state => state.map(ThreadPill::Other),
            },
            stages: counts
                .map(|c| (c.done, c.running + c.waiting + c.needs_you + c.done))
                .filter(|(_, total)| *total > 0),
            paused,
            requests: requests.tab_count(session),
            active_tab: session.active_tab,
            panel_collapsed: session.panel_collapsed,
            popout_available: popout_available(session),
        }
    }
}

/// What the open thread menu draws; the overlay region holds it above the other parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MenuModel {
    /// The thread that the second click on Stop would stop.
    pub(crate) stop_title: Option<SharedString>,
    pub(crate) paused: bool,
    pub(crate) mission_id: Option<String>,
    /// The thread whose context the menu clears.
    pub(crate) thread_id: Option<String>,
    /// The header's buttons right of Pause, under which the menu opens.
    pub(crate) popout_available: bool,
    pub(crate) full_page_open: bool,
    pub(crate) pulse: Pulse,
    pub(crate) show_trigger: bool,
}

impl MenuModel {
    /// `None` while the menu is closed.
    pub(crate) fn of(session: &DesktopSession, ui: &ShellUiState) -> Option<Self> {
        ui.pause_menu_open.then(|| Self {
            stop_title: ui.stop.as_ref().map(|target| target.title().clone()),
            paused: session.is_paused(),
            mission_id: Some(session.active_mission_id.clone()).filter(|id| !id.is_empty()),
            thread_id: session
                .inline_agent
                .as_ref()
                .map(|t| t.thread_id.clone())
                .filter(|id| !id.is_empty())
                .or_else(|| session.coordinator_thread_id()),
            popout_available: popout_available(session),
            full_page_open: session.full_page_open(),
            pulse: pulse(session),
            show_trigger: !matches!(
                session.visible_management(),
                Some(ManagementView::Onboarding(_))
            ),
        })
    }
}
