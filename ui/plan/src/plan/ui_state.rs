//! Process-wide plan selection and fetch caches.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use gpui::Context;
use parking_lot::Mutex;

use crate::v1;
use akort_ui_session::session::DesktopSession;

#[derive(Default)]
pub(super) struct PlanUiState {
    pub(super) selected_lane_id: Option<String>,
    /// The selected node whose pipelining panel the user closed.
    pub(super) closed_panel: Option<String>,
    pub(super) selected_finding_id: Option<String>,
    pub(super) assigned_lanes: HashSet<String>,
    fetched_gates: HashMap<String, u64>,
    pub(super) pr_checks_cache: HashMap<String, (u64, Vec<v1::PrCheck>)>,
    pr_checks_fetching: HashSet<(String, u64)>,
    milestones_cache: HashMap<String, (u64, Vec<v1::MilestoneSummary>)>,
    milestones_fetching: HashSet<(String, u64)>,
}

impl PlanUiState {
    /// Selects a node by a click on it, which also reopens its pipelining panel.
    pub(super) fn select_node(&mut self, node_id: &str) {
        self.selected_lane_id = Some(node_id.to_owned());
        self.closed_panel = None;
    }
}

pub(super) fn plan_ui_state() -> &'static Mutex<PlanUiState> {
    static STATE: OnceLock<Mutex<PlanUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(PlanUiState::default()))
}

pub(super) fn cached_milestones_for_session(session: &DesktopSession) -> Vec<v1::MilestoneSummary> {
    let env_id = &session.snapshot.environment_id;
    plan_ui_state()
        .lock()
        .milestones_cache
        .get(env_id)
        .map(|(_, rows)| rows.clone())
        .unwrap_or_default()
}

pub(super) fn ensure_milestones_fetched(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    let env_id = session.snapshot.environment_id.clone();
    let rev = session.snapshot.revision;
    let key = (env_id.clone(), rev);
    {
        let mut st = plan_ui_state().lock();
        if st
            .milestones_cache
            .get(&env_id)
            .is_some_and(|(r, _)| *r == rev)
            || !st.milestones_fetching.insert(key.clone())
        {
            return;
        }
    }
    let client = session.store.client();
    let window = Some(v1::Window {
        target: Some(v1::Target {
            environment_id: env_id.clone(),
            ..Default::default()
        }),
        page: Some(v1::PageRequest {
            page_size: 50,
            page_token: String::new(),
        }),
        ..Default::default()
    });
    let handle = session.rt.spawn(async move {
        client
            .list_milestones(v1::ListMilestonesRequest { window })
            .await
    });
    cx.spawn(async move |this, cx| {
        let result = handle.await;
        let mut updated = false;
        {
            let mut st = plan_ui_state().lock();
            st.milestones_fetching.remove(&key);
            if let Ok(Ok(resp)) = result {
                st.milestones_cache.insert(env_id, (rev, resp.rows));
                updated = true;
            }
        }
        if updated {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

pub(super) fn next_compaction_milestone_id(milestones: &[v1::MilestoneSummary]) -> String {
    format!("milestone-{:02}", milestones.len() + 1)
}

pub(super) fn ensure_plan_lane_gate_fetched(
    session: &DesktopSession,
    lane_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    if lane_id.is_empty() || session.snapshot.lane_gates.contains_key(lane_id) {
        return;
    }
    let rev = session.snapshot.revision;
    {
        let mut st = plan_ui_state().lock();
        if st.fetched_gates.get(lane_id).copied() == Some(rev) {
            return;
        }
        st.fetched_gates.insert(lane_id.to_owned(), rev);
    }
    let rpc = session.store.lane_gate(lane_id);
    let handle = session.rt.spawn(rpc);
    let lane_key = lane_id.to_owned();
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(_)) => {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        _ => {
            let mut st = plan_ui_state().lock();
            if st.fetched_gates.get(&lane_key).copied() == Some(rev) {
                st.fetched_gates.remove(&lane_key);
            }
        }
    })
    .detach();
}

pub(super) fn ensure_pr_checks_fetched(
    session: &DesktopSession,
    pr_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    if pr_id.is_empty() {
        return;
    }
    let rev = session.snapshot.revision;
    let key = (pr_id.to_owned(), rev);
    {
        let mut st = plan_ui_state().lock();
        if st
            .pr_checks_cache
            .get(pr_id)
            .is_some_and(|(r, _)| *r == rev)
            || !st.pr_checks_fetching.insert(key.clone())
        {
            return;
        }
    }
    let client = session.store.client();
    let pr_req_id = pr_id.to_owned();
    let handle = session.rt.spawn(async move {
        client
            .list_pr_checks(v1::ListPrChecksRequest {
                window: None,
                pr_id: pr_req_id,
            })
            .await
    });
    cx.spawn(async move |this, cx| {
        let result = handle.await;
        let mut updated = false;
        {
            let mut st = plan_ui_state().lock();
            st.pr_checks_fetching.remove(&key);
            if let Ok(Ok(resp)) = result {
                st.pr_checks_cache.insert(key.0.clone(), (rev, resp.rows));
                updated = true;
            }
        }
        if updated {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}
