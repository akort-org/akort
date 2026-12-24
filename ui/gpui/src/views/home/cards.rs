//! Which projects Home lists and in what order, worked out once per change of what it shows.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use akort_ui_session::project_index::{ProjectIndex, ProjectThreads, ThreadOrder};
use akort_ui_session::session::DesktopSession;

use super::threads::{ThreadState, thread_state};

/// One thread of a card.
pub(super) struct ThreadLine {
    pub(super) state: ThreadState,
    pub(super) id: String,
}

pub(super) struct Cards {
    pub(super) index: Arc<ProjectIndex>,
    filter: Option<String>,
    active_id: String,
    asking: HashSet<String>,
    /// Positions in `index.active`: the project with the most threads, then the others by name.
    projects: Vec<usize>,
    pub(super) thread_count: usize,
    /// Threads of the cards built so far, by the same positions.
    lines: RefCell<HashMap<usize, Rc<[ThreadLine]>>>,
}

impl Cards {
    /// Keeps `latest` while nothing that decides the cards changed.
    pub(super) fn refresh(
        latest: Option<Rc<Self>>,
        index: Arc<ProjectIndex>,
        filter: Option<&str>,
        asking: &HashSet<&str>,
        session: &DesktopSession,
    ) -> Rc<Self> {
        let current = latest.filter(|cards| {
            Arc::ptr_eq(&cards.index, &index)
                && cards.filter.as_deref() == filter
                && cards.active_id == session.active_mission_id
                && cards.asking.len() == asking.len()
                && asking.iter().all(|id| cards.asking.contains(*id))
        });
        current.unwrap_or_else(|| {
            let projects = listed_projects(&index, filter);
            Rc::new(Self {
                filter: filter.map(str::to_owned),
                active_id: session.active_mission_id.clone(),
                asking: asking.iter().map(|id| (*id).to_owned()).collect(),
                thread_count: projects
                    .iter()
                    .map(|ix| index.active[*ix].thread_count())
                    .sum(),
                projects,
                lines: RefCell::default(),
                index,
            })
        })
    }

    pub(super) fn projects(&self) -> &[usize] {
        &self.projects
    }

    pub(super) fn project(&self, position: usize) -> &ProjectThreads {
        &self.index.active[position]
    }

    fn order(&self) -> ThreadOrder<'_> {
        ThreadOrder {
            active_id: &self.active_id,
            busy_only: false,
        }
    }

    /// The host of the project's first thread, or else of the project.
    pub(super) fn env_id<'a>(&'a self, position: usize, session: &'a DesktopSession) -> &'a str {
        let project = self.project(position);
        let first = project.first_thread(&self.index, self.order());
        project.env_id(&self.index, first, session)
    }

    /// The project's threads, those that need attention first.
    pub(super) fn lines(&self, position: usize) -> Rc<[ThreadLine]> {
        if let Some(lines) = self.lines.borrow().get(&position) {
            return Rc::clone(lines);
        }
        #[cfg(test)]
        let _reader = akort_ui_kit::scale_counters::project_list_read_by(
            akort_ui_kit::scale_counters::Surface::Home,
        );
        let threads = self.project(position).ordered(&self.index, self.order());
        let mut lines: Vec<ThreadLine> = threads
            .into_iter()
            .map(|(id, mission)| ThreadLine {
                state: thread_state(mission, self.asking.contains(id)),
                id: id.to_owned(),
            })
            .collect();
        lines.sort_by_key(|line| line.state);
        let lines: Rc<[ThreadLine]> = lines.into();
        self.lines.borrow_mut().insert(position, Rc::clone(&lines));
        lines
    }
}

/// Projects with threads, narrowed to `filter`; the index already has them in name order.
pub(super) fn listed_projects(index: &ProjectIndex, filter: Option<&str>) -> Vec<usize> {
    let mut projects: Vec<usize> = (0..index.active.len())
        .filter(|ix| index.active[*ix].thread_count() > 0)
        .filter(|ix| filter.is_none_or(|id| index.active[*ix].project.id == id))
        .collect();
    let busiest =
        (0..projects.len()).min_by_key(|at| Reverse(index.active[projects[*at]].thread_count()));
    if let Some(at) = busiest {
        projects[..=at].rotate_right(1);
    }
    projects
}
