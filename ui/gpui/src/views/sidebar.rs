//! Sidebar project grouping, thread status, project icons and what the project list draws.

use std::sync::Arc;

use gpui::{
    App, Context, Div, InteractiveElement, ParentElement, RenderImage, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use crate::views::shell::{ShellUiState, ThreadMenu};
use akort_ui_kit::components;
use akort_ui_kit::project_icon::project_wants_favicon;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::favicon_cache::{FaviconCache, FaviconSurface, favicon_cache_key};
use akort_ui_session::session::DesktopSession;

mod project_row;
mod rows;
mod scroll;
mod section;
mod thread_menu;
mod tiles;
mod truncated_notice;

pub(crate) use akort_ui_session::project_index::{
    ProjectFace, ProjectThreads, ThreadOrder, ThreadStatus, project_index,
};
pub(crate) use rows::{ContentMemo, RailContent, Shared};
pub(crate) use scroll::RailScroll;
pub(crate) use section::render_projects_section;
pub(crate) use thread_menu::{cancel_rename_if_active, is_row_focused};
pub(crate) use tiles::render_folded_project_tiles;

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectGroup {
    pub id: String,
    pub name: String,
    pub host: String,
    pub env_id: String,
    pub settings: Option<v1::ProjectSettings>,
    pub archived: bool,
    pub revision: u64,
    pub missions: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GroupedProjects {
    pub active: Vec<ProjectGroup>,
    pub archived: Vec<ProjectGroup>,
}

fn hrow() -> Div {
    div().flex().flex_row().items_center()
}

fn col() -> Div {
    div().flex().flex_col()
}

fn icon_btn(
    id: impl Into<SharedString>,
    size: f32,
    radius: f32,
    icon_name: &'static str,
    icon_px: f32,
    color: theme::Token,
    tooltip: &'static str,
) -> Stateful<Div> {
    let id = id.into();
    div()
        .id(id.clone())
        .debug_selector(move || id.to_string())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px(radius))
        .cursor_pointer()
        .child(components::icon(icon_name, icon_px, color))
        .tooltip(components::text_tooltip(tooltip))
}

fn is_local_env(session: &DesktopSession, env_id: &str) -> bool {
    env_id.is_empty() || env_id == session.snapshot.environment_id
}

fn route_kind_label(session: &DesktopSession, env_id: &str) -> &'static str {
    use v1::ConnectionRouteKind as Kind;
    match session
        .snapshot
        .preferred_route(env_id)
        .and_then(|r| r.kind)
        .and_then(|k| Kind::try_from(k).ok())
    {
        Some(Kind::Local) => "Local",
        Some(Kind::Lan) => "LAN",
        Some(Kind::Tailscale) => "Tailscale",
        Some(Kind::Ssh) => "SSH",
        Some(Kind::SelfHostedRelay) => "Sync",
        Some(Kind::DirectPublic) => "Direct",
        None if is_local_env(session, env_id) => "Local",
        None => "Sync",
    }
}

/// The one state a thread's header pill shows; `None` when it is idle.
pub(crate) fn thread_state(session: &DesktopSession, id: &str) -> Option<AgentState> {
    ThreadStatus::of(session.snapshot.missions.get(id)?).state()
}

pub(crate) fn host_label(session: &DesktopSession, env_id: &str) -> String {
    let named = session.snapshot.environments.get(env_id);
    named
        .filter(|e| !is_local_env(session, env_id) && !e.name.trim().is_empty())
        .map_or_else(
            || route_kind_label(session, env_id).to_owned(),
            |e| e.name.clone(),
        )
}

/// What the project list draws.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProjectsModel {
    pub(crate) content: Shared<RailContent>,
    /// The highlighted thread and its project; `None` while a page covers them.
    pub(crate) active_thread: Option<String>,
    pub(crate) active_project: Option<String>,
    /// Icons load after the rows are drawn; a loaded one changes this.
    pub(crate) icons: u64,
    pub(crate) thread_menu: Option<ThreadMenu>,
    pub(crate) thread_menu_selected: usize,
    pub(crate) renaming_thread: Option<String>,
}

impl ProjectsModel {
    pub(crate) fn of(
        session: &DesktopSession,
        ui: Option<&ShellUiState>,
        folded: bool,
        memo: &mut ContentMemo,
        cx: &App,
    ) -> Self {
        let mission = session
            .active_mission()
            .filter(|_| !session.full_page_open());
        let thread_menu = ui.and_then(|ui| ui.thread_menu.clone());
        let thread_menu_selected = if thread_menu.is_some() {
            thread_menu::selected_menu_index(cx)
        } else {
            0
        };
        Self {
            content: memo.content(session, ui, folded),
            active_thread: mission.map(|_| session.active_mission_id.clone()),
            active_project: mission
                .map(|m| m.project_id.clone())
                .filter(|id| !id.is_empty()),
            icons: cx
                .try_global::<FaviconCache>()
                .map_or(0, FaviconCache::revision),
            thread_menu,
            thread_menu_selected,
            renaming_thread: thread_menu::renaming_thread_id(cx),
        }
    }
}

/// Every project with its threads in order. Views that list only some should read [`project_index`].
pub fn grouped_projects(session: &DesktopSession, active_only: bool) -> GroupedProjects {
    let index = project_index(session);
    let order = ThreadOrder {
        active_id: &session.active_mission_id,
        busy_only: active_only,
    };
    let group = |group: &ProjectThreads| {
        #[cfg(test)]
        akort_ui_kit::scale_counters::project_list_visited();
        let threads = group.ordered(&index, order);
        if active_only && threads.is_empty() {
            return None;
        }
        let env_id = group.env_id(&index, threads.first().map(|(id, _)| *id), session);
        let project = &group.project;
        Some(ProjectGroup {
            id: project.id.clone(),
            name: project.name.clone(),
            host: host_label(session, env_id),
            env_id: env_id.to_owned(),
            settings: project.settings.clone(),
            archived: project.archived,
            revision: project.revision,
            missions: threads
                .into_iter()
                .map(|(id, mission)| (id.to_owned(), mission.title.clone()))
                .collect(),
        })
    };
    GroupedProjects {
        active: index.active.iter().filter_map(group).collect(),
        archived: index.archived.iter().filter_map(group).collect(),
    }
}

/// The icon in the window header, the only one there.
pub(crate) fn load_favicon(
    project_id: &str,
    settings: Option<&v1::ProjectSettings>,
    revision: u64,
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Option<Arc<RenderImage>> {
    cx.default_global::<FaviconCache>()
        .begin_render_pass(FaviconSurface::Header);
    load_favicon_for(
        FaviconSurface::Header,
        project_id,
        settings,
        revision,
        session,
        cx,
    )
}

fn load_favicon_for(
    surface: FaviconSurface,
    project_id: &str,
    settings: Option<&v1::ProjectSettings>,
    revision: u64,
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Option<Arc<RenderImage>> {
    if !project_wants_favicon(settings) {
        return None;
    }
    let path = settings.map_or("", |s| s.favicon_path.as_str());
    let key = favicon_cache_key(revision, path);
    FaviconCache::ensure_loaded(surface, project_id, &key, session, cx)
}

/// The icon of a project on Home.
pub(crate) fn resolve_project_favicon(
    project: &ProjectFace,
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Option<Arc<RenderImage>> {
    load_favicon_for(
        FaviconSurface::Page,
        &project.id,
        project.settings.as_ref(),
        project.revision,
        session,
        cx,
    )
}

pub(crate) fn rail_favicon(
    group: &ProjectFace,
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Option<Arc<RenderImage>> {
    load_favicon_for(
        FaviconSurface::Rail,
        &group.id,
        group.settings.as_ref(),
        group.revision,
        session,
        cx,
    )
}
