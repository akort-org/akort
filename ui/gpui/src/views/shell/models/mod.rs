//! What the rail, header and status draw, computed ahead of rendering. The models join with their regions' `&Model` render functions.

pub(crate) mod rail;
pub(crate) mod settings_rail;

pub(crate) mod header;
pub(crate) mod status;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_client::{ActivityFeed, ActivityMarks};
use akort_ui_session::command_center::{
    Pulse, PulseCache, ongoing, page_needs_count, pulse_cached, tab_needs_count,
};
use akort_ui_session::session::{DesktopSession, DeviceLogEntry, HistoryImportSummary};

use crate::v1;

/// A value computed from one published list, kept until the list is replaced. Holding the list keeps its address from being reused.
pub(crate) struct ArcMemo<T, V>(RefCell<Option<(Arc<T>, V)>>);

impl<T, V> Default for ArcMemo<T, V> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<T, V: Clone> ArcMemo<T, V> {
    pub(crate) fn get(&self, source: &Arc<T>, compute: impl FnOnce(&T) -> V) -> V {
        let mut kept = self.0.borrow_mut();
        if let Some((of, value)) = &*kept
            && Arc::ptr_eq(of, source)
        {
            return value.clone();
        }
        let value = compute(source);
        *kept = Some((Arc::clone(source), value.clone()));
        value
    }
}

type Requests = BTreeMap<String, v1::OwnerRequest>;

struct TabCountCache {
    requests: Arc<Requests>,
    agents: Arc<BTreeMap<String, v1::Agent>>,
    missions: Arc<BTreeMap<String, v1::Mission>>,
    recovery_batches: Arc<BTreeMap<String, v1::RecoveryBatch>>,
    dismissed_recoveries: Arc<BTreeSet<String>>,
    settled: usize,
    capture_home_zero: bool,
    active_mission_id: String,
    value: usize,
}

struct PageNeedsCache {
    requests: Arc<Requests>,
    agents: Arc<BTreeMap<String, v1::Agent>>,
    missions: Arc<BTreeMap<String, v1::Mission>>,
    recovery_batches: Arc<BTreeMap<String, v1::RecoveryBatch>>,
    dismissed_recoveries: Arc<BTreeSet<String>>,
    settled: usize,
    capture_home_zero: bool,
    project: Option<String>,
    value: usize,
}

struct PageOngoingCache {
    missions: Arc<BTreeMap<String, v1::Mission>>,
    update_status: Option<Arc<v1::UpdateStatus>>,
    project: Option<String>,
    imports: HistoryImportSummary,
    value: usize,
}

struct PageRecentCache {
    activity: Arc<ActivityFeed>,
    marks: Arc<ActivityMarks>,
    log: Arc<Vec<DeviceLogEntry>>,
    project: Option<String>,
    value: usize,
}

/// Cached header and sidebar counts, avoiding scans when snapshot Arcs did not change.
#[derive(Default)]
pub(crate) struct OpenRequests {
    all: ArcMemo<Requests, usize>,
    pulse: RefCell<PulseCache>,
    tab: RefCell<Option<TabCountCache>>,
    page_needs: RefCell<Option<PageNeedsCache>>,
    page_ongoing: RefCell<Option<PageOngoingCache>>,
    page_recent: RefCell<Option<PageRecentCache>>,
}

impl OpenRequests {
    pub(crate) fn count(&self, session: &DesktopSession) -> usize {
        if session.capture_home_zero {
            return 0;
        }
        let open = self.all.get(&session.snapshot.requests, |requests| {
            requests.values().filter(|r| r.resolution.is_none()).count()
        });
        open - session.requests_settled_at_host()
    }

    pub(crate) fn pulse(&self, session: &DesktopSession) -> Pulse {
        let mut cache = self.pulse.borrow_mut();
        pulse_cached(session, &mut cache).clone()
    }

    pub(crate) fn tab_count(&self, session: &DesktopSession) -> usize {
        let settled = session.requests_settled_at_host();
        let mut kept = self.tab.borrow_mut();
        if let Some(cached) = &*kept
            && Arc::ptr_eq(&cached.requests, &session.snapshot.requests)
            && Arc::ptr_eq(&cached.agents, &session.snapshot.agents)
            && Arc::ptr_eq(&cached.missions, &session.snapshot.missions)
            && Arc::ptr_eq(&cached.recovery_batches, &session.snapshot.recovery_batches)
            && Arc::ptr_eq(
                &cached.dismissed_recoveries,
                &session.snapshot.dismissed_recoveries,
            )
            && cached.settled == settled
            && cached.capture_home_zero == session.capture_home_zero
            && cached.active_mission_id == session.active_mission_id
        {
            return cached.value;
        }
        let value = tab_needs_count(session);
        *kept = Some(TabCountCache {
            requests: Arc::clone(&session.snapshot.requests),
            agents: Arc::clone(&session.snapshot.agents),
            missions: Arc::clone(&session.snapshot.missions),
            recovery_batches: Arc::clone(&session.snapshot.recovery_batches),
            dismissed_recoveries: Arc::clone(&session.snapshot.dismissed_recoveries),
            settled,
            capture_home_zero: session.capture_home_zero,
            active_mission_id: session.active_mission_id.clone(),
            value,
        });
        value
    }

    /// `(needs, ongoing, recent_unread)` in the Command Center page's project scope.
    pub(crate) fn page_counts(
        &self,
        session: &DesktopSession,
        pulse: &Pulse,
    ) -> (usize, usize, usize) {
        (
            self.page_needs(session),
            self.page_ongoing(session),
            self.page_recent(session, pulse),
        )
    }

    fn page_needs(&self, session: &DesktopSession) -> usize {
        let settled = session.requests_settled_at_host();
        let mut kept = self.page_needs.borrow_mut();
        if let Some(cached) = &*kept
            && Arc::ptr_eq(&cached.requests, &session.snapshot.requests)
            && Arc::ptr_eq(&cached.agents, &session.snapshot.agents)
            && Arc::ptr_eq(&cached.missions, &session.snapshot.missions)
            && Arc::ptr_eq(&cached.recovery_batches, &session.snapshot.recovery_batches)
            && Arc::ptr_eq(
                &cached.dismissed_recoveries,
                &session.snapshot.dismissed_recoveries,
            )
            && cached.settled == settled
            && cached.capture_home_zero == session.capture_home_zero
            && cached.project == session.center.project
        {
            return cached.value;
        }
        let value = page_needs_count(session);
        *kept = Some(PageNeedsCache {
            requests: Arc::clone(&session.snapshot.requests),
            agents: Arc::clone(&session.snapshot.agents),
            missions: Arc::clone(&session.snapshot.missions),
            recovery_batches: Arc::clone(&session.snapshot.recovery_batches),
            dismissed_recoveries: Arc::clone(&session.snapshot.dismissed_recoveries),
            settled,
            capture_home_zero: session.capture_home_zero,
            project: session.center.project.clone(),
            value,
        });
        value
    }

    fn page_ongoing(&self, session: &DesktopSession) -> usize {
        let imports = session.history_import.summary();
        let mut kept = self.page_ongoing.borrow_mut();
        if let Some(cached) = &*kept
            && Arc::ptr_eq(&cached.missions, &session.snapshot.missions)
            && opt_arc_ptr_eq(&cached.update_status, &session.snapshot.update_status)
            && cached.project == session.center.project
            && cached.imports == imports
        {
            return cached.value;
        }
        let value = ongoing::items(session, session.center.project.as_deref()).len();
        *kept = Some(PageOngoingCache {
            missions: Arc::clone(&session.snapshot.missions),
            update_status: session.snapshot.update_status.as_ref().map(Arc::clone),
            project: session.center.project.clone(),
            imports,
            value,
        });
        value
    }

    fn page_recent(&self, session: &DesktopSession, pulse: &Pulse) -> usize {
        let project = session
            .center
            .project
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let Some(project_id) = project else {
            return pulse.unread_failures;
        };
        let mut kept = self.page_recent.borrow_mut();
        if let Some(cached) = &*kept
            && Arc::ptr_eq(&cached.activity, &session.snapshot.activity)
            && Arc::ptr_eq(&cached.marks, &session.center.marks)
            && Arc::ptr_eq(&cached.log, &session.center.log)
            && cached.project.as_deref() == Some(project_id)
        {
            return cached.value;
        }
        let value = project_recent_unread(session, project_id);
        *kept = Some(PageRecentCache {
            activity: Arc::clone(&session.snapshot.activity),
            marks: Arc::clone(&session.center.marks),
            log: Arc::clone(&session.center.log),
            project: Some(project_id.to_owned()),
            value,
        });
        value
    }
}

fn opt_arc_ptr_eq<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn project_recent_unread(session: &DesktopSession, project_id: &str) -> usize {
    let marks = &session.center.marks;
    session
        .snapshot
        .activity
        .rows
        .iter()
        .filter(|(id, row)| {
            row.project_id.as_deref() == Some(project_id)
                && row.severity == Some(v1::ActivitySeverity::Error as i32)
                && !marks.is_read(id)
                && !marks.is_dismissed(id)
        })
        .count()
}

#[cfg(test)]
mod count_tests;
#[cfg(test)]
mod tests;
