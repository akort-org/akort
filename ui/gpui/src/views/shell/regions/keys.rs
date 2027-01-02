//! What each region compares to decide whether a store change concerns it.

use std::cell::RefCell;
use std::sync::Arc;

use akort_client::{
    InterestStatus, ProviderListing, RequestRows, StoreSnapshot, ThreadSummaries, ThreadWindow,
    Transcripts,
};

use akort_ui_kit::shortcuts::DismissTarget;
use akort_ui_session::command_center::recent::{self, RecentInputs};
use akort_ui_session::command_center::{Pulse, pulse};
use akort_ui_session::session::{
    AgentTarget, CommandCenterView, DesktopSession, ManagementView, PanelTab,
};
use akort_ui_work::tree::{ThreadFacts, thread_facts_below};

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
            // Changes with every journal event; no region behind this key draws the journal.
            activity: _,
            // Tells the session to read the update status again; nothing draws it.
            update_status_invalidations: _,
            // Tells the session of a reconnect; what the user sees of it is `connection`.
            live_connections: _,
            // No region draws it yet; what they show of a command is `pending`.
            sent: _,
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
            accounts_root,
            provider_listing,
            model_approval_policies,
            tab_bindings,
            thread_read_grants,
            plan_adoptions,
            design_gates,
            design_gate_needs,
            // Compared, because a surface that shows gates lists them again only when it is drawn.
            design_gate_epoch,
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
        // A refresh publishes an equal list anew; the address alone settles every other publish.
        let same_listing = match (provider_listing, &other.provider_listing) {
            (
                ProviderListing::Ready {
                    providers: a,
                    dropped: m,
                },
                ProviderListing::Ready {
                    providers: b,
                    dropped: n,
                },
            ) if Arc::ptr_eq(a, b) => m == n,
            (one, two) => one == two,
        };
        same_update
            && same_listing
            && all_eq!(other;
                environment_id,
                accounts_root,
                connection,
                projects_hydrated,
                usage_pages_complete,
                rejected_malformed_events,
                design_gate_epoch,
            )
            && all_ptr_eq!(other;
                projects, missions, agents, waves, queue, threads_with_older, truncated_lists,
                requests, plan_nodes, plan_edges, findings, lane_gates, roi_summaries, file_locks,
                prs, pins, accounts, quotas, harnesses, models, pools, route_events, policies,
                usage_samples, environments, connection_routes, recovery_batches, recovery_leads,
                recovery_outcomes, dismissed_recoveries, receipts, pending, drafts, stale,
                account_sources, model_approval_policies, tab_bindings, thread_read_grants,
                plan_adoptions, design_gates, design_gate_needs, design_artifacts, import_manifests,
                import_items,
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

/// The loaded rows of one thread; no other thread's rows change it.
#[derive(Clone, PartialEq)]
pub(crate) struct ThreadRowsKey {
    thread_id: String,
    window: Option<SameArc<ThreadWindow>>,
}

impl ThreadRowsKey {
    pub(crate) fn of(snapshot: &StoreSnapshot, thread_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_owned(),
            window: snapshot.transcript.thread(thread_id).cloned().map(SameArc),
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
    /// The thread of each pinned pane.
    Threads(Vec<ThreadRowsKey>),
    /// The latest line and time of each agent the Tree can show.
    Facts(Vec<ThreadFacts>),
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

    fn rows(&self, session: &DesktopSession) -> PageRows {
        let snapshot = &session.snapshot;
        match self {
            Self::Inline(target) => {
                PageRows::Thread(ThreadRowsKey::of(snapshot, &target.thread_id))
            }
            Self::Tab(PanelTab::Tree) => {
                let mission = snapshot.missions.get(&session.active_mission_id);
                let roots: Vec<&str> = mission
                    .map(|mission| mission.root_id.as_str())
                    .into_iter()
                    .chain(session.tree_focused_subtree.as_deref())
                    .collect();
                PageRows::Facts(thread_facts_below(snapshot, &roots))
            }
            Self::Tab(PanelTab::Grid) => {
                let pinned = session.pinned_grid_ids.iter();
                let agents = pinned.filter_map(|id| snapshot.agents.get(id));
                PageRows::Threads(
                    agents
                        .map(|agent| ThreadRowsKey::of(snapshot, &agent.thread_id))
                        .collect(),
                )
            }
            Self::Tab(PanelTab::Details) => details_rows(session),
            Self::Tab(PanelTab::Plan | PanelTab::Prs | PanelTab::NeedsYou)
            | Self::Onboarding
            | Self::Management(_)
            | Self::Settings => PageRows::Unread,
        }
    }
}

/// Of the Details sub-views only the Log reads rows, those of the agent the composer targets.
fn details_rows(session: &DesktopSession) -> PageRows {
    let snapshot = &session.snapshot;
    let target = session
        .composer_target_agent_id()
        .and_then(|id| session.resolve_agent_target(&id));
    let Some(target) = target else {
        return PageRows::Unread;
    };
    let window = snapshot.transcript.thread(&target.thread_id);
    if window.is_none_or(|window| window.is_empty()) {
        // The Log then reads the store's own snapshot, which can be ahead of the session's.
        return PageRows::All(AllRowsKey::of(snapshot));
    }
    PageRows::Thread(ThreadRowsKey::of(snapshot, &target.thread_id))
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

/// Reuses the last `Arc<str>` while the selected project id stays the same, so key hits allocate nothing.
fn shared_project(project: Option<&str>) -> Option<Arc<str>> {
    let id = project?;
    thread_local! {
        static LAST: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
    }
    LAST.with(|cell| {
        let mut last = cell.borrow_mut();
        if let Some(cached) = last.as_ref().filter(|cached| cached.as_ref() == id) {
            return Some(Arc::clone(cached));
        }
        let shared: Arc<str> = Arc::from(id);
        *last = Some(Arc::clone(&shared));
        Some(shared)
    })
}

/// What the Command Center page reads beside the snapshot.
#[derive(Clone, PartialEq)]
struct CenterPageKey {
    /// Also has the imports, which Ongoing lists.
    recent: RecentInputs,
    view: CommandCenterView,
    project: Option<Arc<str>>,
}

impl CenterPageKey {
    fn of(session: &DesktopSession) -> Self {
        let center = &session.center;
        Self {
            recent: recent::inputs(session),
            view: center.view,
            project: shared_project(center.project.as_deref()),
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct PanelKey {
    snapshot: SnapshotArcs,
    rows: PageRows,
    /// `None` on every other page, so a journal event repaints none of them.
    center: Option<CenterPageKey>,
    page: Page,
}

impl PanelKey {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        let page = Page::of(session);
        Self {
            snapshot: SnapshotArcs::of(session),
            rows: page.rows(session),
            center: (page == Page::Management(ManagementView::Home))
                .then(|| CenterPageKey::of(session)),
            page,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum OverlayKey {
    Closed,
    Open {
        snapshot: SnapshotArcs,
        /// Only while the palette is open, which orders threads by their newest row.
        rows: Option<AllRowsKey>,
        /// Only while the Pause menu is open: the trigger's width, which moves the menu, follows from it.
        pulse: Option<Pulse>,
    },
}

impl OverlayKey {
    pub(crate) fn of(session: &DesktopSession, showing: bool, menu_open: bool) -> Self {
        if !showing {
            return Self::Closed;
        }
        Self::Open {
            snapshot: SnapshotArcs::of(session),
            rows: session
                .command_palette_open
                .then(|| AllRowsKey::of(&session.snapshot)),
            pulse: menu_open.then(|| pulse(session)),
        }
    }
}

/// What the root reads to arrange the window and to decide who holds the keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RootModel {
    pub(crate) page: Page,
    pub(crate) inline_target: Option<AgentTarget>,
    pub(crate) active_tab: PanelTab,
    /// Changes with every page of Settings that opens; `None` while it is closed.
    pub(crate) settings_visit: Option<u64>,
    pub(crate) mission_id: String,
    pub(crate) drawer_open: bool,
    /// The Command Center drawer, not the sidebar one.
    pub(crate) center_open: bool,
    pub(crate) top_overlay: Option<DismissTarget>,
}

impl RootModel {
    pub(crate) fn of(session: &DesktopSession) -> Self {
        Self {
            page: Page::of(session),
            inline_target: session.inline_agent.clone(),
            active_tab: session.active_tab,
            settings_visit: session.settings_open.then(|| session.settings_visit_seq()),
            mission_id: session.active_mission_id.clone(),
            drawer_open: session.drawer_open,
            center_open: session.center.drawer_open,
            top_overlay: session.top_overlay(),
        }
    }

    pub(crate) fn full_page_open(&self) -> bool {
        self.page.is_full()
    }
}

#[cfg(test)]
#[path = "tests/rows.rs"]
mod tests;
