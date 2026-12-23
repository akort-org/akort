//! Sidebar project grouping, thread status, project icons and what the project list draws.

use std::sync::Arc;

use gpui::{
    App, Context, Div, InteractiveElement, ParentElement, RenderImage, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::favicon_cache::{FaviconCache, FaviconSurface, favicon_cache_key};
pub use crate::project_icon::project_monogram;
use crate::project_icon::project_wants_favicon;
use crate::session::DesktopSession;
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::shell::ShellUiState;

mod index;
mod project_row;
mod rows;
mod scroll;
mod section;
mod tiles;
mod truncated_notice;

pub(crate) use index::{ProjectFace, ProjectIndex, ProjectThreads, ThreadOrder, project_index};
pub(crate) use rows::{ContentMemo, RailContent, Shared};
pub(crate) use scroll::RailScroll;
pub(crate) use section::render_projects_section;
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

pub(crate) fn project_label_from_id(project_id: &str) -> String {
    let trimmed = project_id
        .trim()
        .strip_prefix("proj-")
        .or_else(|| project_id.trim().strip_prefix("project-"))
        .unwrap_or(project_id.trim());
    if trimmed.is_empty() {
        return "Workspace".to_owned();
    }
    trimmed
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |c| {
                format!("{}{}", c.to_ascii_uppercase(), chars.as_str())
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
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

/// What a thread's agents are doing, as far as its row shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ThreadStatus {
    running: u64,
    waiting: u64,
    needs_you: u64,
    queued: u64,
    /// Zero while the row shows something else instead.
    done: u64,
}

impl ThreadStatus {
    pub(crate) fn of(mission: &v1::Mission) -> Self {
        let Some(c) = &mission.counts else {
            return Self::default();
        };
        let is_quiet = c.running == 0 && c.waiting == 0 && c.needs_you == 0;
        Self {
            running: c.running,
            waiting: c.waiting,
            needs_you: c.needs_you,
            queued: c.queued,
            done: if is_quiet { c.done } else { 0 },
        }
    }

    fn is_busy(self) -> bool {
        self.running > 0 || self.needs_you > 0
    }

    /// The one state the thread's dot and header pill show; `None` when it is idle.
    fn state(self) -> Option<AgentState> {
        [
            (self.needs_you, AgentState::NeedsYou),
            (self.running, AgentState::Running),
            (self.waiting, AgentState::Waiting),
            (self.queued, AgentState::Queued),
        ]
        .into_iter()
        .find_map(|(n, state)| (n > 0).then_some(state))
    }

    fn open_agents(self) -> u64 {
        self.running + self.waiting + self.needs_you + self.queued
    }

    fn summary(self, route: Option<&str>) -> String {
        let counted = [
            (self.running, "Running"),
            (self.waiting, "Waiting"),
            (self.needs_you, "Needs you"),
            (self.done, "Done"),
        ];
        let parts: Vec<String> = counted
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, label)| format!("{n} {label}"))
            .chain(route.map(str::to_owned))
            .collect();
        if parts.is_empty() {
            "Idle".to_owned()
        } else {
            parts.join(" · ")
        }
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
        Self {
            content: memo.content(session, ui, folded),
            active_thread: mission.map(|_| session.active_mission_id.clone()),
            active_project: mission
                .map(|m| m.project_id.clone())
                .filter(|id| !id.is_empty()),
            icons: cx
                .try_global::<FaviconCache>()
                .map_or(0, FaviconCache::revision),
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
        crate::views::scale_counters::project_list_visited();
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
