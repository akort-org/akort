//! The project list as flat rows, and the folded sidebar as tiles. A collapsed project is one row.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Arc;

use akort_client::InterestPhase;
use gpui::SharedString;

use super::{ThreadStatus, host_label, is_local_env, route_kind_label};
use crate::v1;
use crate::views::shell::ShellUiState;
use akort_ui_session::project_index::{
    ProjectFace, ProjectIndex, ProjectThreads, ThreadOrder, project_index,
};
use akort_ui_session::session::DesktopSession;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MissionRow {
    pub(crate) id: SharedString,
    pub(crate) title: SharedString,
    pub(crate) status: ThreadStatus,
    /// How the thread's host is reached, when that is not this machine.
    pub(crate) route: Option<&'static str>,
    pub(crate) archived: bool,
    pub(crate) revision: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RailRow {
    Header {
        filter_active: bool,
    },
    NewProject,
    Project {
        project: Arc<ProjectFace>,
        collapsed: bool,
        remote_host: Option<String>,
    },
    /// Stands for the threads of a project that has none.
    Empty {
        project_id: String,
        archived: bool,
    },
    Mission(MissionRow),
    ArchivedThreadsToggle {
        project_id: String,
        count: usize,
        expanded: bool,
    },
    ArchivedToggle {
        count: usize,
        expanded: bool,
    },
    /// The host cannot serve the projects and threads, for this reason.
    LoadFailed {
        reason: SharedString,
    },
    Truncated,
}

/// A project in the folded sidebar.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProjectTile {
    pub(crate) project: Arc<ProjectFace>,
    pub(crate) first_thread: Option<String>,
}

/// Names a row across changes; rows of one key are equally high.
pub(crate) type RowKey<'a> = (u8, &'a str);

impl RailRow {
    pub(crate) fn key(&self) -> RowKey<'_> {
        match self {
            Self::Header { .. } => (0, ""),
            Self::NewProject => (1, ""),
            Self::Project { project, .. } => (2 + u8::from(project.archived), &project.id),
            Self::Empty { project_id, .. } => (4, project_id),
            Self::Mission(row) => (5, &row.id),
            Self::ArchivedToggle { .. } => (6, ""),
            Self::Truncated => (7, ""),
            Self::LoadFailed { reason } => (8, reason),
            Self::ArchivedThreadsToggle { project_id, .. } => (9, project_id),
        }
    }

    /// Space above the row.
    pub(super) fn gap(&self) -> f32 {
        match self {
            Self::Header { .. } => 10.0,
            Self::Project { project, .. } if project.archived => 4.0,
            Self::Empty { .. } | Self::Mission(_) | Self::ArchivedThreadsToggle { .. } => 1.0,
            Self::NewProject
            | Self::Project { .. }
            | Self::ArchivedToggle { .. }
            | Self::LoadFailed { .. }
            | Self::Truncated => 8.0,
        }
    }
}

/// An immutable value that is compared by address first.
#[derive(Debug)]
pub(crate) struct Shared<T>(pub(crate) Arc<T>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

/// What the sidebar lists: rows when it is expanded, tiles when it is folded.
#[derive(Debug, PartialEq)]
pub(crate) enum RailContent {
    Rows(Vec<RailRow>),
    Tiles(Vec<ProjectTile>),
}

/// Everything `build` reads. Holding the snapshot's lists keeps their addresses from being reused.
struct Inputs {
    index: Arc<ProjectIndex>,
    environment_id: String,
    environments: Arc<std::collections::BTreeMap<String, v1::Environment>>,
    routes: Arc<std::collections::BTreeMap<String, v1::ConnectionRoute>>,
    active_id: String,
    is_truncated: bool,
    load_failure: Option<Arc<str>>,
    folded: bool,
    filter_active: bool,
    archived_expanded: bool,
    archived_threads: HashSet<String>,
    collapsed: HashSet<String>,
}

impl Inputs {
    fn of(session: &DesktopSession, ui: Option<&ShellUiState>, folded: bool) -> Self {
        let snapshot = &session.snapshot;
        Self {
            index: project_index(session),
            environment_id: snapshot.environment_id.clone(),
            environments: Arc::clone(&snapshot.environments),
            routes: Arc::clone(&snapshot.connection_routes),
            active_id: session.active_mission_id.clone(),
            is_truncated: !snapshot.truncated_lists.is_empty(),
            load_failure: snapshot.interest("environment").and_then(|interest| {
                match &interest.phase {
                    InterestPhase::Failed(reason) => Some(Arc::clone(reason)),
                    _ => None,
                }
            }),
            folded,
            filter_active: ui.is_some_and(|ui| ui.filter_active_missions),
            archived_expanded: ui.is_some_and(|ui| ui.archived_projects_expanded),
            archived_threads: ui.map_or_else(HashSet::new, |ui| ui.archived_threads.clone()),
            collapsed: ui.map_or_else(HashSet::new, |ui| ui.collapsed_projects.clone()),
        }
    }

    fn order(&self) -> ThreadOrder<'_> {
        ThreadOrder {
            active_id: &self.active_id,
            busy_only: self.filter_active && !self.folded,
        }
    }

    /// Latest activity first, then by name; projects without a thread come last.
    fn active_projects(&self) -> Vec<&ProjectThreads> {
        let mut projects: Vec<_> = self.index.active.iter().collect();
        // Stable, and the index has them in name order.
        projects.sort_by_key(|group| Reverse(group.latest_activity(&self.index)));
        projects
    }

    fn build(&self, session: &DesktopSession) -> RailContent {
        if self.folded {
            let tiles = self.active_projects().into_iter().map(|group| ProjectTile {
                project: Arc::clone(&group.project),
                first_thread: group
                    .first_thread(&self.index, self.order())
                    .map(str::to_owned),
            });
            return RailContent::Tiles(tiles.collect());
        }
        let mut rows = vec![RailRow::Header {
            filter_active: self.filter_active,
        }];
        let index = &self.index;
        if index.active.is_empty() && index.archived.is_empty() && !self.filter_active {
            rows.push(RailRow::NewProject);
        }
        for group in self.active_projects() {
            self.push_group(&mut rows, group, session);
        }
        let archived: Vec<&ProjectThreads> = index
            .archived
            .iter()
            .filter(|group| {
                !self.filter_active
                    || group.first_thread(index, self.order()).is_some()
                    || (group.archived_thread_count() > 0
                        && self.archived_threads.contains(&group.project.id))
            })
            .collect();
        if !archived.is_empty() {
            rows.push(RailRow::ArchivedToggle {
                count: archived.len(),
                expanded: self.archived_expanded,
            });
            if self.archived_expanded {
                for group in archived {
                    self.push_group(&mut rows, group, session);
                }
            }
        }
        if let Some(reason) = &self.load_failure {
            rows.push(RailRow::LoadFailed {
                reason: reason.to_string().into(),
            });
        }
        if self.is_truncated {
            rows.push(RailRow::Truncated);
        }
        RailContent::Rows(rows)
    }

    fn push_group(
        &self,
        rows: &mut Vec<RailRow>,
        group: &ProjectThreads,
        session: &DesktopSession,
    ) {
        let index = &self.index;
        let first = group.first_thread(index, self.order());
        let project = &group.project;
        let archived_count = group.archived_thread_count();
        let archived_expanded = self.archived_threads.contains(&project.id);
        let show_archived = archived_count > 0 && (!self.filter_active || archived_expanded);
        if self.filter_active && first.is_none() && !show_archived {
            return;
        }
        let env_id = group.env_id(index, first, session);
        let is_remote = !is_local_env(session, env_id);
        let collapsed = self.collapsed.contains(&project.id);
        rows.push(RailRow::Project {
            project: Arc::clone(project),
            collapsed,
            remote_host: is_remote.then(|| host_label(session, env_id)),
        });
        if collapsed {
            return;
        }
        let route = is_remote
            .then(|| route_kind_label(session, env_id))
            .filter(|label| *label != "Local");
        if first.is_none() {
            if !self.filter_active {
                rows.push(RailRow::Empty {
                    project_id: project.id.clone(),
                    archived: project.archived,
                });
            }
        } else {
            let threads = group.ordered(index, self.order());
            rows.extend(threads.into_iter().map(|(id, mission)| {
                RailRow::Mission(MissionRow {
                    id: id.to_owned().into(),
                    title: mission.title.clone().into(),
                    status: ThreadStatus::of(mission),
                    route,
                    archived: false,
                    revision: mission.r#ref.as_ref().map_or(0, |r| r.revision),
                })
            }));
        }
        if show_archived {
            rows.push(RailRow::ArchivedThreadsToggle {
                project_id: project.id.clone(),
                count: archived_count,
                expanded: archived_expanded,
            });
            if archived_expanded {
                let archived_threads = group.archived_ordered(index, &self.active_id);
                rows.extend(archived_threads.into_iter().map(|(id, mission)| {
                    RailRow::Mission(MissionRow {
                        id: id.to_owned().into(),
                        title: mission.title.clone().into(),
                        status: ThreadStatus::of(mission),
                        route,
                        archived: true,
                        revision: mission.r#ref.as_ref().map_or(0, |r| r.revision),
                    })
                }));
            }
        }
    }
}

impl PartialEq for Inputs {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            index,
            environment_id,
            environments,
            routes,
            active_id,
            is_truncated,
            load_failure,
            folded,
            filter_active,
            archived_expanded,
            archived_threads,
            collapsed,
        } = self;
        Arc::ptr_eq(index, &other.index)
            && Arc::ptr_eq(environments, &other.environments)
            && Arc::ptr_eq(routes, &other.routes)
            && *environment_id == other.environment_id
            && *active_id == other.active_id
            && *is_truncated == other.is_truncated
            && *load_failure == other.load_failure
            && *folded == other.folded
            && *filter_active == other.filter_active
            && *archived_expanded == other.archived_expanded
            && *archived_threads == other.archived_threads
            && *collapsed == other.collapsed
    }
}

/// Builds the content again only when something it lists changed.
#[derive(Default)]
pub(crate) struct ContentMemo(Option<(Inputs, Shared<RailContent>)>);

impl ContentMemo {
    pub(crate) fn content(
        &mut self,
        session: &DesktopSession,
        ui: Option<&ShellUiState>,
        folded: bool,
    ) -> Shared<RailContent> {
        let inputs = Inputs::of(session, ui, folded);
        if let Some((seen, content)) = &self.0
            && *seen == inputs
        {
            return content.clone();
        }
        let built = Shared(Arc::new(inputs.build(session)));
        let content = match self.0.take() {
            Some((_, old)) if old == built => old,
            _ => built,
        };
        self.0 = Some((inputs, content.clone()));
        content
    }
}

#[cfg(test)]
#[path = "rows_tests.rs"]
mod tests;
