//! The three sections of the drawer, each kept until something it was built from changes.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use super::super::super::rows::{DRAWER_MAX_JOBS, DRAWER_MAX_REQUESTS, DRAWER_MAX_THREADS};
use super::{Need, drawer_query, is_thread};
use crate::v1;
use akort_ui_session::command_center::ongoing::imports::{self, ImportInputs};
use akort_ui_session::command_center::ongoing::MemoryLine;
use akort_ui_session::command_center::recent::RecentInputs;
use akort_ui_session::command_center::{
    NeedsScope, OngoingItem, RecentView, needs_items, ongoing, recent,
};
use akort_ui_session::session::DesktopSession;

type Rows<T> = Arc<BTreeMap<String, T>>;

/// Everything Needs you is built from.
pub(super) struct NeedsInputs {
    requests: Rows<v1::OwnerRequest>,
    missions: Rows<v1::Mission>,
    agents: Rows<v1::Agent>,
    batches: Rows<v1::RecoveryBatch>,
    dismissed: Arc<BTreeSet<String>>,
    answers: u64,
    /// The prompts of the open thread come first.
    open_thread: String,
    without_requests: bool,
}

impl NeedsInputs {
    pub(super) fn of(session: &DesktopSession) -> Self {
        let snapshot = &session.snapshot;
        Self {
            requests: Arc::clone(&snapshot.requests),
            missions: Arc::clone(&snapshot.missions),
            agents: Arc::clone(&snapshot.agents),
            batches: Arc::clone(&snapshot.recovery_batches),
            dismissed: Arc::clone(&snapshot.dismissed_recoveries),
            answers: session.answers_revision(),
            open_thread: session.active_mission_id.clone(),
            without_requests: session.capture_home_zero,
        }
    }

    pub(super) fn are_of(&self, session: &DesktopSession) -> bool {
        let snapshot = &session.snapshot;
        Arc::ptr_eq(&self.requests, &snapshot.requests)
            && Arc::ptr_eq(&self.missions, &snapshot.missions)
            && Arc::ptr_eq(&self.agents, &snapshot.agents)
            && Arc::ptr_eq(&self.batches, &snapshot.recovery_batches)
            && Arc::ptr_eq(&self.dismissed, &snapshot.dismissed_recoveries)
            && self.answers == session.answers_revision()
            && self.open_thread == session.active_mission_id
            && self.without_requests == session.capture_home_zero
    }
}

/// Everything Ongoing is built from.
pub(super) struct OngoingInputs {
    missions: Rows<v1::Mission>,
    waves: Rows<v1::Wave>,
    agents: Rows<v1::Agent>,
    projects: Rows<v1::Project>,
    update: Option<Arc<v1::UpdateStatus>>,
    imports: ImportInputs,
    resource_usage_rev: u64,
}

impl OngoingInputs {
    pub(super) fn of(session: &DesktopSession) -> Self {
        let snapshot = &session.snapshot;
        Self {
            missions: Arc::clone(&snapshot.missions),
            waves: Arc::clone(&snapshot.waves),
            agents: Arc::clone(&snapshot.agents),
            projects: Arc::clone(&snapshot.projects),
            update: snapshot.update_status.clone(),
            imports: imports::inputs(session),
            resource_usage_rev: session.resource_usage_revision(),
        }
    }

    pub(super) fn are_of(&self, session: &DesktopSession) -> bool {
        let snapshot = &session.snapshot;
        let same_update = match (&self.update, &snapshot.update_status) {
            (Some(one), Some(two)) => Arc::ptr_eq(one, two),
            (None, None) => true,
            _ => false,
        };
        same_update
            && Arc::ptr_eq(&self.missions, &snapshot.missions)
            && Arc::ptr_eq(&self.waves, &snapshot.waves)
            && Arc::ptr_eq(&self.agents, &snapshot.agents)
            && Arc::ptr_eq(&self.projects, &snapshot.projects)
            && self.imports == imports::inputs(session)
            && self.resource_usage_rev == session.resource_usage_revision()
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct NeedsSection {
    pub(crate) items: Vec<Need>,
    pub(crate) total: usize,
}

impl NeedsSection {
    pub(super) fn of(session: &DesktopSession) -> Self {
        let needs = needs_items(session, &NeedsScope::All, DRAWER_MAX_REQUESTS);
        let keys = needs.items.into_iter();
        Self {
            total: needs.total,
            items: keys.filter_map(|key| Need::of(session, key)).collect(),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct OngoingSection {
    /// Jobs, then threads, each cut to its own limit.
    pub(crate) items: Vec<OngoingItem>,
    pub(crate) total: usize,
    pub(crate) memory_line: Option<MemoryLine>,
}

impl OngoingSection {
    pub(super) fn of(session: &DesktopSession) -> Self {
        let items = ongoing::items(session, None);
        Self {
            total: items.len(),
            items: cut_ongoing(items),
            memory_line: ongoing::memory_line(session),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct RecentSection {
    pub(crate) view: RecentView,
    /// Events that Clear would dismiss, also those beyond the limit.
    pub(crate) clearable: usize,
}

impl RecentSection {
    pub(super) fn of(session: &DesktopSession) -> Self {
        let (feed, marks) = (&session.snapshot.activity, &session.center.marks);
        let rows = feed.rows.keys().filter(|id| !marks.is_dismissed(id));
        Self {
            clearable: rows.count() + session.center.log.len(),
            view: recent::view(session, &drawer_query()),
        }
    }
}

/// A section between two looks, beside what it was built from.
pub(super) struct Kept<I, S>(RefCell<Option<(I, Rc<S>)>>);

impl<I, S> Default for Kept<I, S> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<I, S> Kept<I, S> {
    pub(super) fn read(
        &self,
        is_current: impl FnOnce(&I) -> bool,
        build: impl FnOnce() -> (I, S),
    ) -> Rc<S> {
        let mut kept = self.0.borrow_mut();
        if let Some((_, section)) = kept.as_ref().filter(|(inputs, _)| is_current(inputs)) {
            return Rc::clone(section);
        }
        let (inputs, section) = build();
        let section = Rc::new(section);
        *kept = Some((inputs, Rc::clone(&section)));
        section
    }
}

/// Keeps all three sections, so that a look at unchanged inputs builds and allocates nothing.
#[derive(Default)]
pub(crate) struct SectionCache {
    pub(super) needs: Kept<NeedsInputs, NeedsSection>,
    pub(super) ongoing: Kept<OngoingInputs, OngoingSection>,
    pub(super) recent: Kept<RecentInputs, RecentSection>,
}

pub(super) fn cut_ongoing(items: Vec<OngoingItem>) -> Vec<OngoingItem> {
    let (threads, jobs): (Vec<_>, Vec<_>) = items.into_iter().partition(is_thread);
    let jobs = jobs.into_iter().take(DRAWER_MAX_JOBS);
    jobs.chain(threads.into_iter().take(DRAWER_MAX_THREADS))
        .collect()
}
