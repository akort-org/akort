//! Which threads belong to which project, grouped once per change of the project or thread list.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::session::DesktopSession;
use crate::thread_recency::{Recency, cached_thread_recency};
use crate::v1;
use akort_ui_kit::theme::AgentState;

type Missions = BTreeMap<String, v1::Mission>;

/// The project whose docs open: the active thread's, or else the first one known.
pub fn active_docs_project_id(session: &DesktopSession) -> Option<String> {
    if let Some(id) = session
        .active_mission()
        .map(|m| m.project_id.trim())
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    session
        .snapshot
        .missions
        .values()
        .map(|m| m.project_id.trim())
        .find(|id| !id.is_empty())
        .map(str::to_owned)
}

#[doc(hidden)]
pub fn project_display_name(project_id: &str) -> String {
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
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a thread's agents are doing, as far as its row shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[doc(hidden)]
pub struct ThreadStatus {
    running: u64,
    waiting: u64,
    needs_you: u64,
    queued: u64,
    done: u64,
    failed: u64,
    stopped: u64,
}

impl ThreadStatus {
    #[doc(hidden)]
    pub fn of(mission: &v1::Mission) -> Self {
        let Some(c) = &mission.counts else {
            return Self::default();
        };
        Self {
            running: c.running,
            waiting: c.waiting,
            needs_you: c.needs_you,
            queued: c.queued,
            done: c.done,
            failed: c.failed,
            stopped: c.stopped,
        }
    }

    pub(crate) fn is_busy(self) -> bool {
        matches!(
            self.state(),
            Some(AgentState::Running | AgentState::NeedsYou | AgentState::Failed)
        )
    }

    /// True while any agent of the thread is still open.
    #[doc(hidden)]
    pub fn has_open_agents(self) -> bool {
        self.running > 0 || self.waiting > 0 || self.needs_you > 0 || self.queued > 0
    }

    /// The one state the thread's dot and header pill show; `None` when it is idle.
    #[doc(hidden)]
    pub fn state(self) -> Option<AgentState> {
        [
            (self.needs_you, AgentState::NeedsYou),
            (self.running, AgentState::Running),
            (self.waiting, AgentState::Waiting),
            (self.queued, AgentState::Queued),
            (self.failed, AgentState::Failed),
        ]
        .into_iter()
        .find_map(|(n, state)| (n > 0).then_some(state))
    }

    #[doc(hidden)]
    pub fn agent_count(self) -> u64 {
        self.running
            + self.waiting
            + self.needs_you
            + self.queued
            + self.done
            + self.failed
            + self.stopped
    }

    #[doc(hidden)]
    pub fn summary(self, route: Option<&str>) -> String {
        let counted = [
            (self.running, "Running"),
            (self.waiting, "Waiting"),
            (self.needs_you, "Needs you"),
            (self.queued, "Queued"),
            (self.failed, "Failed"),
            (self.done, "Done"),
            (self.stopped, "Stopped"),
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

/// How a project looks, whatever its threads do.
#[derive(Debug, Clone, PartialEq)]
#[doc(hidden)]
pub struct ProjectFace {
    #[doc(hidden)]
    pub id: String,
    #[doc(hidden)]
    pub name: String,
    #[doc(hidden)]
    pub settings: Option<v1::ProjectSettings>,
    #[doc(hidden)]
    pub archived: bool,
    #[doc(hidden)]
    pub revision: u64,
}

#[doc(hidden)]
pub struct ProjectThreads {
    #[doc(hidden)]
    pub project: Arc<ProjectFace>,
    /// False for a group that only its threads name.
    #[doc(hidden)]
    pub recorded: bool,
    /// The host the project record names; empty when there is no record.
    env_id: String,
    /// Threads that are not archived, in id order.
    thread_ids: Vec<String>,
    /// Threads that are archived, in id order.
    archived_thread_ids: Vec<String>,
    /// The first unarchived thread by latest activity, then title and id.
    first: Option<usize>,
}

/// Every project with its threads, both lists of projects in name order.
#[derive(Default)]
#[doc(hidden)]
pub struct ProjectIndex {
    #[doc(hidden)]
    pub active: Vec<ProjectThreads>,
    #[doc(hidden)]
    pub archived: Vec<ProjectThreads>,
    missions: Arc<Missions>,
    recency: HashMap<String, Recency>,
}

/// The threads a list shows, and the one it puts first.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct ThreadOrder<'a> {
    #[doc(hidden)]
    pub active_id: &'a str,
    /// Leaves out threads where nothing runs or waits for the owner, except the active one.
    #[doc(hidden)]
    pub busy_only: bool,
}

fn project_id_of(mission: &v1::Mission) -> &str {
    if mission.project_id.trim().is_empty() {
        "workspace"
    } else {
        &mission.project_id
    }
}

/// Latest activity first, then title and id.
fn rank<'a>(
    recency: &HashMap<String, Recency>,
    id: &'a str,
    mission: &'a v1::Mission,
) -> (Reverse<Recency>, &'a str, &'a str) {
    (
        Reverse(recency.get(id).copied().unwrap_or_default()),
        &mission.title,
        id,
    )
}

impl ThreadOrder<'_> {
    fn lists(&self, id: &str, mission: &v1::Mission) -> bool {
        !self.busy_only || id == self.active_id || ThreadStatus::of(mission).is_busy()
    }
}

impl ProjectIndex {
    fn build(session: &DesktopSession) -> Self {
        let mut groups: BTreeMap<String, ProjectThreads> = BTreeMap::new();
        for project in session.all_projects() {
            #[cfg(any(test, feature = "test-support"))]
            akort_ui_kit::scale_counters::project_list_visited();
            let Some(r) = project.r#ref.filter(|r| !r.id.trim().is_empty()) else {
                continue;
            };
            let id = r.id.trim().to_owned();
            let name = match project.name.trim() {
                "" => project_display_name(&id),
                name => name.to_owned(),
            };
            let face = ProjectFace {
                id: id.clone(),
                name,
                archived: project.settings.as_ref().is_some_and(|s| s.archived),
                settings: project.settings,
                revision: r.revision,
            };
            groups.insert(id, ProjectThreads::new(face, r.environment_id, true));
        }
        let missions = Arc::clone(&session.snapshot.missions);
        let recency = (*cached_thread_recency(&session.snapshot)).clone();
        for (id, mission) in missions.iter() {
            #[cfg(any(test, feature = "test-support"))]
            akort_ui_kit::scale_counters::project_list_visited();
            let project_id = project_id_of(mission);
            if !groups.contains_key(project_id) {
                let face = ProjectFace {
                    id: project_id.to_owned(),
                    name: project_display_name(project_id),
                    settings: None,
                    archived: false,
                    revision: 0,
                };
                groups.insert(
                    project_id.to_owned(),
                    ProjectThreads::new(face, String::new(), false),
                );
            }
            if let Some(group) = groups.get_mut(project_id) {
                if mission.archived {
                    group.archived_thread_ids.push(id.clone());
                    continue;
                }
                let is_first = group
                    .first
                    .and_then(|ix| {
                        let first_id = &group.thread_ids[ix];
                        missions.get(first_id).map(|first| {
                            rank(&recency, id, mission) < rank(&recency, first_id, first)
                        })
                    })
                    .unwrap_or(true);
                if is_first {
                    group.first = Some(group.thread_ids.len());
                }
                group.thread_ids.push(id.clone());
            }
        }
        let (mut archived, mut active): (Vec<_>, Vec<_>) = groups
            .into_values()
            .partition(|group| group.project.archived);
        for list in [&mut active, &mut archived] {
            // Stable, so projects of one name stay in id order.
            list.sort_by(|a, b| a.project.name.cmp(&b.project.name));
        }
        Self {
            active,
            archived,
            missions,
            recency,
        }
    }

    #[doc(hidden)]
    pub fn mission(&self, id: &str) -> Option<&v1::Mission> {
        self.missions.get(id)
    }
}

impl ProjectThreads {
    fn new(project: ProjectFace, env_id: String, recorded: bool) -> Self {
        Self {
            recorded,
            project: Arc::new(project),
            env_id,
            thread_ids: Vec::new(),
            archived_thread_ids: Vec::new(),
            first: None,
        }
    }

    #[doc(hidden)]
    pub fn thread_count(&self) -> usize {
        self.thread_ids.len()
    }

    #[doc(hidden)]
    pub fn archived_thread_count(&self) -> usize {
        self.archived_thread_ids.len()
    }

    fn holds(&self, index: &ProjectIndex, id: &str) -> bool {
        index
            .mission(id)
            .is_some_and(|m| !m.archived && project_id_of(m) == self.project.id)
    }

    /// The threads that `order` lists, in id order.
    fn listed<'a>(
        &'a self,
        index: &'a ProjectIndex,
        order: ThreadOrder<'a>,
    ) -> impl Iterator<Item = (&'a str, &'a v1::Mission)> {
        self.thread_ids
            .iter()
            .filter_map(|id| Some((id.as_str(), index.mission(id)?)))
            .inspect(|_| {
                #[cfg(any(test, feature = "test-support"))]
                akort_ui_kit::scale_counters::project_list_visited();
            })
            .filter(move |(id, mission)| order.lists(id, mission))
    }

    /// The thread that `ordered` puts first, without ordering the rest.
    #[doc(hidden)]
    pub fn first_thread<'a>(
        &'a self,
        index: &'a ProjectIndex,
        order: ThreadOrder<'a>,
    ) -> Option<&'a str> {
        if self.holds(index, order.active_id) {
            return Some(order.active_id);
        }
        if order.busy_only {
            let first = self
                .listed(index, order)
                .min_by_key(|(id, m)| rank(&index.recency, id, m));
            return first.map(|(id, _)| id);
        }
        self.first.map(|ix| self.thread_ids[ix].as_str())
    }

    /// When the project's threads last saw activity; `None` without an unarchived thread.
    #[doc(hidden)]
    pub fn latest_activity(&self, index: &ProjectIndex) -> Option<(i64, i32)> {
        let first = &self.thread_ids[self.first?];
        let (seconds, nanos, _) = index.recency.get(first).copied().unwrap_or_default();
        Some((seconds, nanos))
    }

    /// The threads to list: the active one, then latest activity, then title and id.
    #[doc(hidden)]
    pub fn ordered<'a>(
        &'a self,
        index: &'a ProjectIndex,
        order: ThreadOrder<'a>,
    ) -> Vec<(&'a str, &'a v1::Mission)> {
        let mut threads: Vec<_> = self.listed(index, order).collect();
        threads.sort_by_key(|(id, mission)| {
            (*id != order.active_id, rank(&index.recency, id, mission))
        });
        threads
    }

    /// The archived threads of this project, in the same activity order.
    #[doc(hidden)]
    pub fn archived_ordered<'a>(
        &'a self,
        index: &'a ProjectIndex,
        active_id: &'a str,
    ) -> Vec<(&'a str, &'a v1::Mission)> {
        let mut threads: Vec<_> = self
            .archived_thread_ids
            .iter()
            .filter_map(|id| Some((id.as_str(), index.mission(id)?)))
            .collect();
        threads.sort_by_key(|(id, mission)| (*id != active_id, rank(&index.recency, id, mission)));
        threads
    }

    /// The host of the project's first thread, or else of the project.
    #[doc(hidden)]
    pub fn env_id<'a>(
        &'a self,
        index: &'a ProjectIndex,
        first_thread: Option<&str>,
        session: &'a DesktopSession,
    ) -> &'a str {
        first_thread
            .and_then(|id| index.mission(id)?.r#ref.as_ref())
            .map(|r| r.environment_id.as_str())
            .into_iter()
            .chain([self.env_id.as_str()])
            .find(|id| !id.is_empty())
            .unwrap_or(&session.snapshot.environment_id)
    }
}

/// Holding the project list keeps its address from being reused.
struct Memo {
    projects: Arc<BTreeMap<String, v1::Project>>,
    index: Arc<ProjectIndex>,
}

impl Memo {
    fn is_current(&self, session: &DesktopSession) -> bool {
        Arc::ptr_eq(&self.projects, &session.snapshot.projects)
            && Arc::ptr_eq(&self.index.missions, &session.snapshot.missions)
    }
}

thread_local! {
    static LATEST: RefCell<Option<Memo>> = const { RefCell::new(None) };
}

/// The grouping of the current snapshot, shared by every view until the project or thread list changes.
#[doc(hidden)]
pub fn project_index(session: &DesktopSession) -> Arc<ProjectIndex> {
    LATEST.with_borrow_mut(|latest| {
        if let Some(memo) = latest.as_ref().filter(|memo| memo.is_current(session)) {
            return Arc::clone(&memo.index);
        }
        let index = Arc::new(ProjectIndex::build(session));
        *latest = Some(Memo {
            projects: Arc::clone(&session.snapshot.projects),
            index: Arc::clone(&index),
        });
        index
    })
}

#[cfg(test)]
mod sidebar_thread_tests;
#[cfg(test)]
mod tests;
