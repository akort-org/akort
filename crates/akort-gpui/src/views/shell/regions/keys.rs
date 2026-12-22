//! What each region compares to decide whether a store change concerns it.

use std::sync::Arc;

use akort_client::{InterestStatus, RequestRows, StoreSnapshot, ThreadSummaries, Transcripts};

use crate::session::{AgentTarget, DesktopSession, ManagementView, PanelTab};
use crate::views::shortcuts::DismissTarget;

/// Everything in a snapshot but the transcript. Holding the snapshot keeps its addresses from being reused.
#[derive(Clone)]
pub(crate) struct SnapshotArcs(Arc<StoreSnapshot>);

impl SnapshotArcs {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        Self(Arc::clone(&session.snapshot))
    }
}

macro_rules! all_ptr_eq {
    ($other:expr; $($field:ident),+ $(,)?) => {
        $(Arc::ptr_eq($field, &$other.$field))&&+
    };
}

macro_rules! all_eq {
    ($other:expr; $($field:ident),+ $(,)?) => {
        $($field == &$other.$field)&&+
    };
}

impl PartialEq for SnapshotArcs {
    /// Names every field, so a new one does not compile until it is compared or skipped here.
    fn eq(&self, other: &Self) -> bool {
        let StoreSnapshot {
            // Counts every publish, also one that changes nothing on screen.
            revision: _,
            // Compared by the keys below, for the regions that show it.
            transcript: _,
            // Changes with a message of any thread; compared by `AllRowsKey`.
            thread_summaries: _,
            // Changes with every message the owner sends; compared by `ChatKey`.
            request_rows: _,
            // Private lookup tables, derived from `requests` and `import_items`.
            indexes: _,
            environment_id,
            connection,
            interests,
            projects,
            projects_hydrated,
            missions,
            agents,
            waves,
            queue,
            threads_with_older,
            truncated_lists,
            requests,
            plan_nodes,
            plan_edges,
            findings,
            lane_gates,
            roi_summaries,
            file_locks,
            prs,
            pins,
            accounts,
            quotas,
            harnesses,
            models,
            pools,
            route_events,
            policies,
            usage_samples,
            usage_pages_complete,
            environments,
            connection_routes,
            recovery_batches,
            recovery_leads,
            recovery_outcomes,
            dismissed_recoveries,
            receipts,
            pending,
            drafts,
            stale,
            account_sources,
            model_approval_policies,
            tab_bindings,
            thread_read_grants,
            plan_adoptions,
            design_gates,
            design_artifacts,
            update_status,
            import_manifests,
            import_items,
            pr_guides,
            pr_checks,
            pr_threads,
            pr_changes,
            pr_hunks,
            markers,
            scheduled_tasks,
            stale_pr_guides,
            rejected_malformed_events,
        } = &*self.0;
        let other = &*other.0;
        let same_update = match (update_status, &other.update_status) {
            (Some(one), Some(two)) => Arc::ptr_eq(one, two),
            (None, None) => true,
            _ => false,
        };
        same_update
            && all_eq!(other;
                environment_id,
                connection,
                projects_hydrated,
                usage_pages_complete,
                rejected_malformed_events,
            )
            && all_ptr_eq!(other;
                projects, missions, agents, waves, queue, threads_with_older, truncated_lists,
                requests, plan_nodes, plan_edges, findings, lane_gates, roi_summaries, file_locks,
                prs, pins, accounts, quotas, harnesses, models, pools, route_events, policies,
                usage_samples, environments, connection_routes, recovery_batches, recovery_leads,
                recovery_outcomes, dismissed_recoveries, receipts, pending, drafts, stale,
                account_sources, model_approval_policies, tab_bindings, thread_read_grants,
                plan_adoptions, design_gates, design_artifacts, import_manifests, import_items,
                pr_guides, pr_checks, pr_threads, pr_changes, pr_hunks, markers, scheduled_tasks,
                stale_pr_guides,
            )
            && same_interests(interests, &other.interests)
    }
}

/// The store publishes a new list with every event, because the applied cursors in it move.
fn same_interests(one: &[InterestStatus], two: &[InterestStatus]) -> bool {
    one.len() == two.len()
        && one.iter().zip(two).all(|(one, two)| {
            let InterestStatus {
                interest_id,
                generation,
                phase,
                applied_cursor,
                caught_up,
            } = one;
            // Views ask only whether a cursor was applied, never which.
            applied_cursor.is_some() == two.applied_cursor.is_some()
                && all_eq!(two; interest_id, generation, phase, caught_up)
        })
}

/// One published value, compared by address. Holding it keeps the address from being reused.
#[derive(Clone)]
struct SameArc<T>(Arc<T>);

impl<T> PartialEq for SameArc<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// The rows of every thread, and the latest line of each.
#[derive(Clone, PartialEq)]
pub(crate) struct AllRowsKey {
    transcript: SameArc<Transcripts>,
    summaries: SameArc<ThreadSummaries>,
}

impl AllRowsKey {
    pub(crate) fn of(snapshot: &StoreSnapshot) -> Self {
        Self {
            transcript: SameArc(Arc::clone(&snapshot.transcript)),
            summaries: SameArc(Arc::clone(&snapshot.thread_summaries)),
        }
    }
}

/// The rows of one thread. A row of any thread changes it until views read one thread's window.
#[derive(Clone, PartialEq)]
pub(crate) struct ThreadRowsKey {
    thread_id: String,
    transcript: SameArc<Transcripts>,
}

impl ThreadRowsKey {
    pub(crate) fn of(snapshot: &StoreSnapshot, thread_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_owned(),
            transcript: SameArc(Arc::clone(&snapshot.transcript)),
        }
    }
}

/// What the main window shows beside the rail, header and status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Page {
    /// Covers the window, header included.
    Onboarding,
    /// Replaces the chat and the Control Panel.
    Management(ManagementView),
    Settings,
    /// The chat beside a Control Panel that shows one agent.
    Inline(AgentTarget),
    /// The chat beside a Control Panel tab.
    Tab(PanelTab),
}

#[derive(Clone, PartialEq)]
enum PageRows {
    Unread,
    Thread(ThreadRowsKey),
    All(AllRowsKey),
}

impl Page {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        if matches!(
            session.active_management,
            Some(ManagementView::Onboarding(_))
        ) {
            return Self::Onboarding;
        }
        if let Some(view) = session.visible_management() {
            return Self::Management(view);
        }
        if session.settings_open {
            return Self::Settings;
        }
        match &session.inline_agent {
            Some(target) => Self::Inline(target.clone()),
            None => Self::Tab(session.active_tab),
        }
    }

    /// True for the pages that replace the chat and the Control Panel.
    pub(crate) fn is_full(&self) -> bool {
        match self {
            Self::Onboarding | Self::Management(_) | Self::Settings => true,
            Self::Inline(_) | Self::Tab(_) => false,
        }
    }

    fn rows(&self, snapshot: &Arc<StoreSnapshot>) -> PageRows {
        match self {
            Self::Inline(target) => {
                PageRows::Thread(ThreadRowsKey::of(snapshot, &target.thread_id))
            }
            // The Tree folds each card's latest line from all rows; phase 2 narrows it to thread facts.
            Self::Tab(PanelTab::Tree | PanelTab::Grid | PanelTab::Details) => {
                PageRows::All(AllRowsKey::of(snapshot))
            }
            Self::Tab(PanelTab::Plan | PanelTab::Prs | PanelTab::NeedsYou)
            | Self::Onboarding
            | Self::Management(_)
            | Self::Settings => PageRows::Unread,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct ChatKey {
    snapshot: SnapshotArcs,
    rows: ThreadRowsKey,
    request_rows: SameArc<RequestRows>,
}

impl ChatKey {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        let thread_id = session.coordinator_thread_id().unwrap_or_default();
        Self {
            snapshot: SnapshotArcs::of(session),
            rows: ThreadRowsKey::of(&session.snapshot, &thread_id),
            request_rows: SameArc(Arc::clone(&session.snapshot.request_rows)),
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct PanelKey {
    snapshot: SnapshotArcs,
    rows: PageRows,
    page: Page,
}

impl PanelKey {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        let page = Page::of(session);
        Self {
            snapshot: SnapshotArcs::of(session),
            rows: page.rows(&session.snapshot),
            page,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum OverlayKey {
    Closed,
    /// The palette orders threads by their newest row.
    Open(SnapshotArcs, AllRowsKey),
}

impl OverlayKey {
    pub(crate) fn of(session: &DesktopSession, showing: bool) -> Self {
        if !showing {
            return Self::Closed;
        }
        Self::Open(SnapshotArcs::of(session), AllRowsKey::of(&session.snapshot))
    }
}

/// What the root reads to arrange the window and to decide who holds the keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RootModel {
    pub(crate) page: Page,
    pub(crate) inline_target: Option<AgentTarget>,
    pub(crate) active_tab: PanelTab,
    pub(crate) settings_open: bool,
    pub(crate) mission_id: String,
    pub(crate) drawer_open: bool,
    pub(crate) top_overlay: Option<DismissTarget>,
}

impl RootModel {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        Self {
            page: Page::of(session),
            inline_target: session.inline_agent.clone(),
            active_tab: session.active_tab,
            settings_open: session.settings_open,
            mission_id: session.active_mission_id.clone(),
            drawer_open: session.drawer_open,
            top_overlay: session.top_overlay(),
        }
    }

    pub(crate) fn full_page_open(&self) -> bool {
        self.page.is_full()
    }
}
