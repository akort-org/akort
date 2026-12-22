//! Plan: layered DAG canvas with shared perf camera, list, findings, land lane triage gate and file ownership.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;
use std::time::Instant;

use akort_client::StoreSnapshot;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, Div, FocusHandle, Global,
    InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, PathBuilder, PinchEvent, Pixels, ScrollEvent,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, WindowId, canvas, div,
    fill, point, prelude::FluentBuilder as _, px, size,
};
use parking_lot::Mutex;

mod card;
mod controls;
mod findings;
mod land;
mod list;
mod ownership;
mod toolbar;

pub use card::dag_card_border_color;
use card::{node_notes, node_status, render_dag_card};
use controls::render_plan_camera_controls;
use findings::{render_findings_view, render_follow_ups_section};
use land::{render_land_lane_bar, render_land_lane_view};
use list::render_list;
use ownership::render_ownership_view;
use toolbar::{render_plan_summary_strip, render_toolbar};

use crate::components;
use crate::layout::{self, LayoutRects, Rect};
use crate::perf::{
    CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN, Camera, CameraTween, Lod, apply_damped_zoom, apply_pan_delta,
    apply_pinch_zoom, edge_curve, fit_camera_rect, lod_for_zoom,
};
use crate::session::{
    DesktopSession, PanelTab, PlanSubView, PopoutSurface, PrSubTab, ReceiptOutcome, WindowSlot,
    classify_receipt,
};
use crate::theme::{self, AgentState, Token};
use crate::v1;
use crate::views::shortcuts::{self, ZoomIn, ZoomOut, ZoomReset};

const PLAN_CARD_W: f32 = 220.0;
const PLAN_CARD_H: f32 = 112.0;
const PLAN_COL_GAP: f32 = 72.0;
const PLAN_ROW_GAP: f32 = 36.0;
const PLAN_FOOTER_H: f32 = 44.0;
const PLAN_FIT_PADDING: f32 = 24.0;
/// Height kept clear below the fitted graph for the legend and zoom controls.
const PLAN_FIT_BOTTOM: f32 = 44.0;
const PLAN_MAX_ROW_SPREAD: f32 = 1.6;
const PLAN_DOT_PITCH: f32 = 20.0;
const PLAN_ZOOM_STEP: f32 = 1.25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeStatus {
    Satisfied,
    Live,
    Waiting,
}

impl EdgeStatus {
    const fn color(self) -> Token {
        match self {
            Self::Satisfied => theme::PATH,
            Self::Live => AgentState::Running.color(),
            Self::Waiting => theme::EDGE,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Satisfied => "Satisfied",
            Self::Live => "Live",
            Self::Waiting => "Waiting",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPhaseGroup {
    pub layer: usize,
    pub label: String,
    pub node_count: usize,
    pub done_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSummaryStrip {
    pub total_nodes: usize,
    pub completed_nodes: usize,
    pub progress_percent: u8,
    pub phase_count: usize,
    pub max_parallel_width: usize,
    pub open_findings: usize,
    pub untriaged_followups: usize,
    pub live_adoptions: usize,
    pub active_cross_read_grants: usize,
    pub design_gates_pending: usize,
    pub phase_groups: Vec<PlanPhaseGroup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanBadgeKind {
    AdoptAgent,
    CrossReadGrant,
    DesignGate,
    RequiresPr,
    Evidence,
    ExclusiveResource,
    ReviewRound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanNodeBadge {
    pub kind: PlanBadgeKind,
    pub label: String,
    pub bg: Token,
    pub fg: Token,
}

fn plan_node_done(snapshot: &StoreSnapshot, node: &v1::PlanNode) -> bool {
    node.verdict == Some(v1::Verdict::Approve as i32)
        || snapshot
            .agents
            .get(&node.owner)
            .and_then(|agent| AgentState::from_wire(agent.state))
            == Some(AgentState::Done)
}

pub const PLAN_SUMMARY_STRIP_H: f32 = 28.0;

pub fn compute_plan_summary(snapshot: &StoreSnapshot) -> PlanSummaryStrip {
    let dag = layout_plan_dag_from_snapshot(&snapshot.plan_nodes, &snapshot.plan_edges);
    compute_plan_summary_with_dag(snapshot, &dag)
}

fn compute_plan_summary_with_dag(
    snapshot: &StoreSnapshot,
    dag: &PlanDagLayout,
) -> PlanSummaryStrip {
    let phase_count = dag
        .nodes
        .iter()
        .map(|placed| placed.layer + 1)
        .max()
        .unwrap_or(0);
    let total_nodes = snapshot.plan_nodes.len();
    let completed_nodes = snapshot
        .plan_nodes
        .values()
        .filter(|node| plan_node_done(snapshot, node))
        .count();
    let progress_percent = if total_nodes == 0 {
        0
    } else {
        ((completed_nodes as f64 * 100.0) / total_nodes as f64).round() as u8
    };

    let mut buckets: Vec<Vec<&v1::PlanNode>> = vec![Vec::new(); phase_count];
    for placed in &dag.nodes {
        if let (Some(slot), Some(node)) = (
            buckets.get_mut(placed.layer),
            snapshot.plan_nodes.get(&placed.id),
        ) {
            slot.push(node);
        }
    }

    let mut phase_groups = Vec::with_capacity(phase_count);
    for (layer, layer_nodes) in buckets.into_iter().enumerate() {
        let node_count = layer_nodes.len();
        let done_count = layer_nodes
            .iter()
            .filter(|node| plan_node_done(snapshot, node))
            .count();
        let kinds: Vec<Option<v1::PlanNodeKind>> = layer_nodes
            .iter()
            .map(|node| node.kind.and_then(|k| v1::PlanNodeKind::try_from(k).ok()))
            .collect();
        let all_seam = !kinds.is_empty()
            && kinds
                .iter()
                .all(|kind| *kind == Some(v1::PlanNodeKind::Seam));
        let any_review = kinds.contains(&Some(v1::PlanNodeKind::Review));
        let any_lane = kinds.contains(&Some(v1::PlanNodeKind::Lane));
        let label = if all_seam {
            format!("Phase {} · Seams", layer + 1)
        } else if any_review && !any_lane {
            format!("Phase {} · Review", layer + 1)
        } else {
            format!("Phase {} · Lanes", layer + 1)
        };
        phase_groups.push(PlanPhaseGroup {
            layer,
            label,
            node_count,
            done_count,
        });
    }

    let max_parallel_width = phase_groups
        .iter()
        .map(|group| group.node_count)
        .max()
        .unwrap_or(0);
    let open_findings = snapshot
        .findings
        .values()
        .filter(|finding| finding.state != Some(v1::FindingState::Resolved as i32))
        .count();
    let untriaged_followups = snapshot
        .findings
        .values()
        .filter(|finding| {
            finding.disposition.is_none()
                && finding.state != Some(v1::FindingState::Resolved as i32)
        })
        .count();
    let live_adoptions = snapshot.live_plan_adoptions().len();
    let active_cross_read_grants = snapshot
        .thread_read_grants
        .values()
        .filter(|grant| grant.revoked_at.is_none())
        .count();
    let design_gates_pending = snapshot
        .design_gates
        .values()
        .filter(|gate| {
            gate.state == Some(v1::DesignGateState::Pending as i32)
                || gate.state == Some(v1::DesignGateState::Revise as i32)
        })
        .count();

    PlanSummaryStrip {
        total_nodes,
        completed_nodes,
        progress_percent,
        phase_count,
        max_parallel_width,
        open_findings,
        untriaged_followups,
        live_adoptions,
        active_cross_read_grants,
        design_gates_pending,
        phase_groups,
    }
}

pub fn node_wave4_badges(snapshot: &StoreSnapshot, node: &v1::PlanNode) -> Vec<PlanNodeBadge> {
    let mut badges = Vec::new();

    if let Some(adoption) = snapshot.plan_adoption(&node.id) {
        let short_sha: String = adoption.adopted_at_sha.trim().chars().take(7).collect();
        let short_sha = if short_sha.is_empty() {
            "unknown".to_owned()
        } else {
            short_sha
        };
        let dirty = adoption.dirty_snapshot_ref.is_some();
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::AdoptAgent,
            label: if dirty {
                format!("Adopted · {short_sha} · dirty")
            } else {
                format!("Adopted · {short_sha}")
            },
            bg: theme::STATUS_BLUE,
            fg: theme::ACCENT,
        });
    }

    let owner_thread_id = (!node.owner.is_empty())
        .then(|| snapshot.agents.get(&node.owner))
        .flatten()
        .map(|agent| agent.thread_id.as_str())
        .filter(|thread_id| !thread_id.is_empty());
    let mut grant_refs: HashSet<&str> = HashSet::new();
    for (key, grant) in snapshot.thread_read_grants.iter() {
        if grant.revoked_at.is_some() {
            continue;
        }
        let grants_owner = !node.owner.is_empty() && grant.grantee_id == node.owner;
        let grants_owner_thread = owner_thread_id.is_some_and(|tid| tid == grant.thread_id);
        if !grants_owner && !grants_owner_thread {
            continue;
        }
        let ref_id = grant
            .r#ref
            .as_ref()
            .map(|r| r.id.as_str())
            .unwrap_or(key.as_str());
        grant_refs.insert(ref_id);
    }
    if !grant_refs.is_empty() {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::CrossReadGrant,
            label: format!("Cross-read · {}", grant_refs.len()),
            bg: theme::STATUS_PURPLE,
            fg: theme::ACCENT,
        });
    }

    if let Some(gate) = snapshot.design_gate(&node.id) {
        let (label, bg, fg) = match gate
            .state
            .and_then(|raw| v1::DesignGateState::try_from(raw).ok())
        {
            Some(v1::DesignGateState::Approved) => (
                "Design · Approved",
                theme::STATUS_POSITIVE,
                AgentState::Running.color(),
            ),
            Some(v1::DesignGateState::Revise) => (
                "Design · Revise",
                theme::STATUS_RED,
                AgentState::Failed.color(),
            ),
            Some(v1::DesignGateState::Waived) => (
                "Design · Waived",
                theme::STATUS_BLUE,
                AgentState::Waiting.color(),
            ),
            Some(v1::DesignGateState::Pending) | None => (
                "Design · Pending",
                theme::STATUS_WARN,
                AgentState::NeedsYou.color(),
            ),
        };
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::DesignGate,
            label: label.to_owned(),
            bg,
            fg,
        });
    }

    if node.requires_pr == Some(true) {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::RequiresPr,
            label: "PR required".to_owned(),
            bg: theme::RAISED,
            fg: theme::BODY,
        });
    }

    if node.evidence_revision > 0 {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::Evidence,
            label: format!("Evidence v{}", node.evidence_revision),
            bg: theme::STATUS_POSITIVE,
            fg: AgentState::Running.color(),
        });
    }

    if let Some(res) = node
        .exclusive_resource
        .as_deref()
        .filter(|res| !res.is_empty())
    {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::ExclusiveResource,
            label: format!("Exclusive · {res}"),
            bg: theme::STATUS_PURPLE,
            fg: AgentState::Queued.color(),
        });
    }

    badges
}

#[derive(Default)]
struct PlanUiState {
    selected_lane_id: Option<String>,
    selected_finding_id: Option<String>,
    assigned_lanes: HashSet<String>,
    fetched_gates: HashMap<String, u64>,
    pr_checks_cache: HashMap<String, (u64, Vec<v1::PrCheck>)>,
    pr_checks_fetching: HashSet<(String, u64)>,
    milestones_cache: HashMap<String, (u64, Vec<v1::MilestoneSummary>)>,
    milestones_fetching: HashSet<(String, u64)>,
}

fn plan_ui_state() -> &'static Mutex<PlanUiState> {
    static STATE: OnceLock<Mutex<PlanUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(PlanUiState::default()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileLockConflict {
    repo_id: String,
    path: String,
    holders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnershipLockRow {
    file: String,
    owner: String,
    repo: String,
    lock_label: String,
    conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeRow {
    repo: String,
    branch: String,
    owner: String,
    status: String,
}

fn plan_revision(snapshot: &StoreSnapshot) -> u64 {
    snapshot
        .plan_nodes
        .values()
        .map(|node| node.structural_revision.max(node.revision))
        .max()
        .unwrap_or(0)
}

fn cached_milestones_for_session(session: &DesktopSession) -> Vec<v1::MilestoneSummary> {
    let env_id = &session.snapshot.environment_id;
    plan_ui_state()
        .lock()
        .milestones_cache
        .get(env_id)
        .map(|(_, rows)| rows.clone())
        .unwrap_or_default()
}

fn ensure_milestones_fetched(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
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

fn file_lock_conflicts<'a>(
    locks: impl IntoIterator<Item = &'a v1::FileLock>,
) -> Vec<FileLockConflict> {
    let mut holders_by_path: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for lock in locks {
        if lock.canonical_path.trim().is_empty() || lock.holder_lane_id.trim().is_empty() {
            continue;
        }
        holders_by_path
            .entry((lock.repo_id.as_str(), lock.canonical_path.as_str()))
            .or_default()
            .insert(lock.holder_lane_id.as_str());
    }
    holders_by_path
        .into_iter()
        .filter(|(_, holders)| holders.len() > 1)
        .map(|((repo_id, path), holders)| FileLockConflict {
            repo_id: repo_id.to_owned(),
            path: path.to_owned(),
            holders: holders.into_iter().map(str::to_owned).collect(),
        })
        .collect()
}

fn node_has_file_conflict(snapshot: &StoreSnapshot, node_id: &str) -> bool {
    if node_id.is_empty() || snapshot.file_locks.is_empty() {
        return false;
    }
    file_lock_conflicts(snapshot.file_locks.values())
        .iter()
        .any(|conflict| conflict.holders.iter().any(|holder| holder == node_id))
}

fn collect_ownership_locks(snapshot: &StoreSnapshot) -> Vec<OwnershipLockRow> {
    let conflicts: HashSet<(String, String)> = file_lock_conflicts(snapshot.file_locks.values())
        .into_iter()
        .map(|c| (c.repo_id, c.path))
        .collect();
    let mut grouped: BTreeMap<(String, String), (BTreeSet<String>, u64)> = BTreeMap::new();
    for lock in snapshot.file_locks.values() {
        if lock.canonical_path.trim().is_empty() {
            continue;
        }
        let entry = grouped
            .entry((lock.repo_id.clone(), lock.canonical_path.clone()))
            .or_insert_with(|| (BTreeSet::new(), 0));
        if !lock.holder_lane_id.trim().is_empty() {
            let label = snapshot
                .plan_nodes
                .get(&lock.holder_lane_id)
                .map(plan_node_title)
                .unwrap_or_else(|| humanize_node_id(&lock.holder_lane_id));
            entry.0.insert(label);
        }
        entry.1 = entry.1.max(lock.ownership_version);
    }
    grouped
        .into_iter()
        .map(|((repo_id, file), (owners, version))| {
            let conflict = conflicts.contains(&(repo_id.clone(), file.clone()));
            let owner = if owners.is_empty() {
                "Unassigned".to_owned()
            } else {
                owners.into_iter().collect::<Vec<_>>().join(" / ")
            };
            let repo = if repo_id.trim().is_empty() {
                "—".to_owned()
            } else {
                repo_id
            };
            let lock_label = if conflict {
                format!("Exclusive · v{version} · Conflict")
            } else {
                format!("Exclusive · v{version}")
            };
            OwnershipLockRow {
                file,
                owner,
                repo,
                lock_label,
                conflict,
            }
        })
        .collect()
}

fn collect_worktree_rows(snapshot: &StoreSnapshot) -> Vec<WorktreeRow> {
    let conflicts = file_lock_conflicts(snapshot.file_locks.values());
    let mut rows = Vec::new();
    for node in snapshot.plan_nodes.values() {
        let linked_pr = associated_pr_for_lane(snapshot, &node.id);
        let worktree = node.worktree_ref.as_ref();
        if worktree.is_none() && linked_pr.is_none() {
            continue;
        }
        let repo = linked_pr
            .map(|pr| pr.repo_id.as_str())
            .filter(|r| !r.trim().is_empty())
            .or_else(|| {
                worktree
                    .map(|r| r.environment_id.as_str())
                    .filter(|e| !e.trim().is_empty())
            })
            .unwrap_or("workspace")
            .to_owned();
        let branch = linked_pr
            .map(|pr| pr.branch.as_str())
            .filter(|b| !b.trim().is_empty())
            .or_else(|| {
                worktree
                    .map(|r| r.id.as_str())
                    .filter(|id| !id.trim().is_empty())
            })
            .unwrap_or("—")
            .to_owned();
        let owner = plan_node_title(node);
        let conflict_path = conflicts
            .iter()
            .find(|c| c.holders.iter().any(|h| h == &node.id))
            .map(|c| c.path.as_str());
        let sha = linked_pr
            .map(|pr| pr.head_sha.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                node.reviewed_sha
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            });
        let status = if let Some(path) = conflict_path {
            format!("Conflict on {path}")
        } else if node.verdict == Some(v1::Verdict::Approve as i32) {
            match sha {
                Some(sha) => format!("Verified · {sha}"),
                None => "Verified".to_owned(),
            }
        } else if let Some(sha) = sha {
            format!("Active · {sha}")
        } else {
            "Active".to_owned()
        };
        rows.push(WorktreeRow {
            repo,
            branch,
            owner,
            status,
        });
    }
    rows
}

fn next_compaction_milestone_id(milestones: &[v1::MilestoneSummary]) -> String {
    format!("milestone-{:02}", milestones.len() + 1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LandLaneTarget {
    lane_id: String,
    lane_title: String,
    head_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FollowupAssignment {
    lane_id: String,
    owner_agent_id: String,
    owner_title: String,
    thread_id: String,
    subject_label: String,
    detail_line: String,
    message: String,
}

fn ensure_plan_lane_gate_fetched(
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

fn ensure_pr_checks_fetched(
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

#[derive(Debug, Clone, Copy, Default)]
enum PlanDragState {
    #[default]
    None,
    Canvas {
        button: MouseButton,
        start_mouse: (f32, f32),
        start_camera: Camera,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PlanSurfaceId {
    MainWindow,
    Popout,
}

#[derive(Default)]
struct PlanWindowSlot {
    camera: Camera,
    camera_custom: bool,
    camera_tween: Option<CameraTween>,
    pending_camera_commit: Option<(Camera, bool)>,
    drag: PlanDragState,
    focus_handle: Option<FocusHandle>,
    space_held: bool,
    window_observers: Vec<Subscription>,
    last_mission_id: String,
    last_mission_switch_seq: u64,
}

impl PlanWindowSlot {
    fn reset_for_mission_change(&mut self) {
        self.camera = Camera::default();
        self.camera_custom = false;
        self.camera_tween = None;
        self.pending_camera_commit = None;
        self.drag = PlanDragState::None;
        self.space_held = false;
    }

    fn clear_for_blur(&mut self) -> bool {
        let changed = self.space_held || !matches!(self.drag, PlanDragState::None);
        self.space_held = false;
        self.drag = PlanDragState::None;
        changed
    }
}

#[derive(Default)]
struct PlanCanvasRegistry {
    windows: HashMap<WindowId, PlanWindowSlot>,
    surface_to_window: HashMap<PlanSurfaceId, WindowId>,
    window_closed_registered: bool,
}

impl Global for PlanCanvasRegistry {}

impl PlanCanvasRegistry {
    fn slot_mut(&mut self, window_id: WindowId) -> &mut PlanWindowSlot {
        self.windows.entry(window_id).or_default()
    }

    fn bind_surface(&mut self, surface: PlanSurfaceId, actual_id: WindowId) {
        if let Some(prev_id) = self.surface_to_window.insert(surface, actual_id)
            && prev_id != actual_id
            && let Some(prev_slot) = self.windows.remove(&prev_id)
        {
            let keep_existing = self.windows.get(&actual_id).is_some_and(|existing| {
                existing.camera_custom
                    || existing.focus_handle.is_some()
                    || existing.camera_tween.is_some()
            });
            if !keep_existing {
                self.windows.insert(actual_id, prev_slot);
            }
        }
    }

    fn remove_window(&mut self, window_id: WindowId) {
        self.windows.remove(&window_id);
        self.surface_to_window.retain(|_, id| *id != window_id);
    }

    fn resolve_window_id(
        &mut self,
        surface: PlanSurfaceId,
        session: &DesktopSession,
        open_windows: &[WindowId],
    ) -> WindowId {
        if let Some(&bound) = self.surface_to_window.get(&surface)
            && (open_windows.is_empty() || open_windows.contains(&bound))
        {
            return bound;
        }
        match surface {
            PlanSurfaceId::MainWindow => {
                if let Some(main_id) = session.main_window_id {
                    self.bind_surface(surface, main_id);
                    return main_id;
                }
                let fallback = WindowId::from(0);
                self.surface_to_window.insert(surface, fallback);
                fallback
            }
            PlanSurfaceId::Popout => {
                for (key, slot) in &session.window_registry {
                    if key.surface == PopoutSurface::Plan
                        && let WindowSlot::Open(handle) = slot
                    {
                        let id = handle.window_id();
                        self.bind_surface(surface, id);
                        return id;
                    }
                }
                let fallback = WindowId::from(1u64 << 62);
                self.surface_to_window.insert(surface, fallback);
                fallback
            }
        }
    }
}

fn ensure_plan_window_closed_observer(cx: &mut App) {
    let need = {
        let reg = cx.default_global::<PlanCanvasRegistry>();
        if reg.window_closed_registered {
            false
        } else {
            reg.window_closed_registered = true;
            true
        }
    };
    if need {
        cx.on_window_closed(|cx, window_id| {
            if cx.has_global::<PlanCanvasRegistry>() {
                cx.global_mut::<PlanCanvasRegistry>()
                    .remove_window(window_id);
            }
        })
        .detach();
    }
}

fn plan_surface_for_layout(layout: &LayoutRects) -> PlanSurfaceId {
    if layout.coordinator.w <= 0.0 && layout.status.h <= 0.0 {
        PlanSurfaceId::Popout
    } else {
        PlanSurfaceId::MainWindow
    }
}

fn plan_fit_camera(world: Rect, viewport_w: f32, viewport_h: f32) -> Camera {
    if world.w <= 0.0 || world.h <= 0.0 || viewport_w <= 0.0 || viewport_h <= 0.0 {
        return Camera::default();
    }
    fit_camera_rect(
        world.x,
        world.y,
        world.right(),
        world.bottom(),
        viewport_w,
        (viewport_h - PLAN_FIT_BOTTOM).max(1.0),
        PLAN_FIT_PADDING,
    )
}

fn plan_effective_camera(slot: &PlanWindowSlot, world: Rect, vp_w: f32, vp_h: f32) -> Camera {
    if let Some(tween) = slot.camera_tween {
        return tween.sample(Instant::now()).0;
    }
    if slot.camera_custom {
        Camera {
            pan: slot.camera.pan,
            zoom: slot.camera.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX),
        }
    } else {
        plan_fit_camera(world, vp_w, vp_h)
    }
}

fn move_plan_camera(
    window: &mut Window,
    world: Rect,
    vp_w: f32,
    vp_h: f32,
    cx: &mut App,
    f: impl FnOnce(&mut Camera),
) {
    let win_id = window.window_handle().window_id();
    let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
    let mut cam = plan_effective_camera(slot, world, vp_w, vp_h);
    slot.camera_tween = None;
    slot.pending_camera_commit = None;
    f(&mut cam);
    cam.zoom = cam.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX);
    slot.camera = cam;
    slot.camera_custom = true;
    window.refresh();
}

fn start_plan_camera_tween(
    window: &mut Window,
    world: Rect,
    vp_w: f32,
    vp_h: f32,
    to: Camera,
    custom_after: bool,
    cx: &mut App,
) {
    let win_id = window.window_handle().window_id();
    let reduce = cx.reduce_motion();
    let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
    let from = plan_effective_camera(slot, world, vp_w, vp_h);
    let already_close = (from.pan.0 - to.pan.0).abs() < 0.5
        && (from.pan.1 - to.pan.1).abs() < 0.5
        && (from.zoom - to.zoom).abs() < 1e-4;
    if reduce || already_close {
        slot.camera_tween = None;
        slot.pending_camera_commit = None;
        slot.camera = to;
        slot.camera_custom = custom_after;
        window.refresh();
        return;
    }
    slot.camera_tween = Some(CameraTween::new(from, to, Instant::now()));
    slot.pending_camera_commit = Some((to, custom_after));
    window.refresh();
}

fn plan_zoom_at(cam: &mut Camera, anchor: (f32, f32), target_zoom: f32) {
    cam.zoom_at(anchor, target_zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX));
}

pub fn plan_canvas_viewport(layout: &LayoutRects) -> (f32, f32, (f32, f32)) {
    let vp_w = layout.panel_body.w.max(1.0);
    let vp_h = (layout.panel_body.h - PLAN_SUMMARY_STRIP_H - PLAN_FOOTER_H).max(1.0);
    let canvas_origin = (
        layout.panel_body.x,
        layout.panel_body.y + PLAN_SUMMARY_STRIP_H,
    );
    (vp_w, vp_h, canvas_origin)
}

pub fn render_plan(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let mut dag =
        layout_plan_dag_from_snapshot(&session.snapshot.plan_nodes, &session.snapshot.plan_edges);
    let (vp_w, vp_h, _) = plan_canvas_viewport(layout);
    dag.spread_rows(vp_w, vp_h - PLAN_FIT_BOTTOM);
    let summary = compute_plan_summary_with_dag(&session.snapshot, &dag);
    let body = match session.plan_sub_view {
        PlanSubView::Canvas => render_canvas(session, layout, &dag, &summary, bump, cx),
        PlanSubView::List => render_list(session, &dag, &summary, bump, cx),
        PlanSubView::Findings => render_findings_view(session, bump, cx),
        PlanSubView::LandLane => render_land_lane_view(session, bump, cx),
        PlanSubView::Ownership => render_ownership_view(session, bump, cx),
    };
    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(render_toolbar(session, &summary, bump, cx))
        .child(render_plan_summary_strip(&summary, bump, cx))
        .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(body))
        .into_any_element()
}

fn render_canvas(
    session: &DesktopSession,
    layout: &LayoutRects,
    dag: &PlanDagLayout,
    summary: &PlanSummaryStrip,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    ensure_plan_window_closed_observer(cx);
    let (vp_w, vp_h, canvas_origin) = plan_canvas_viewport(layout);
    let surface = plan_surface_for_layout(layout);
    let open_windows: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();

    let (window_id, has_focus_handle) = {
        let reg = cx.default_global::<PlanCanvasRegistry>();
        let win_id = reg.resolve_window_id(surface, session, &open_windows);
        let has_handle = reg.slot_mut(win_id).focus_handle.is_some();
        (win_id, has_handle)
    };
    let created_focus = (!has_focus_handle).then(|| cx.focus_handle());
    let reduce_motion = cx.reduce_motion();

    let (canvas_focus, camera, space_held, canvas_dragging) = {
        let reg = cx.default_global::<PlanCanvasRegistry>();
        let slot = reg.slot_mut(window_id);
        if let Some(handle) = created_focus {
            slot.focus_handle.get_or_insert(handle);
        }
        let focus = slot
            .focus_handle
            .clone()
            .expect("plan canvas focus handle initialized");
        let mission_changed = slot.last_mission_id != session.active_mission_id
            || slot.last_mission_switch_seq != session.mission_switch_seq;
        if mission_changed {
            slot.reset_for_mission_change();
            slot.last_mission_id = session.active_mission_id.clone();
            slot.last_mission_switch_seq = session.mission_switch_seq;
        }
        let camera = if let Some(tween) = slot.camera_tween {
            if reduce_motion {
                slot.camera_tween = None;
                tween.to
            } else {
                let (sampled, done) = tween.sample(Instant::now());
                if done {
                    slot.camera_tween = None;
                }
                sampled
            }
        } else if slot.camera_custom {
            Camera {
                pan: slot.camera.pan,
                zoom: slot.camera.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX),
            }
        } else {
            plan_fit_camera(dag.world, vp_w, vp_h)
        };
        (
            focus,
            camera,
            slot.space_held,
            matches!(slot.drag, PlanDragState::Canvas { .. }),
        )
    };

    type EdgeCurve = ([(f32, f32); 4], Token);
    let mut edge_curves: Vec<EdgeCurve> = Vec::new();
    for edge in &dag.edges {
        let status = derive_edge_status(session, &edge.prerequisite_id, &edge.dependent_id);
        let color = status.color();
        for seg in &edge.segments {
            let p0 = camera.world_to_screen(seg[0]);
            let p1 = camera.world_to_screen(seg[1]);
            let p2 = camera.world_to_screen(seg[2]);
            let p3 = camera.world_to_screen(seg[3]);
            edge_curves.push(([p0, p1, p2, p3], color));
        }
    }

    let dot_camera = camera;
    let prepaint_session = cx.entity();
    let prepaint_focus = canvas_focus.clone();
    let edge_layer = canvas(
        move |_, window, cx| {
            let actual_win_id = window.window_handle().window_id();
            let need_observers = {
                let reg = cx.default_global::<PlanCanvasRegistry>();
                reg.bind_surface(surface, actual_win_id);
                let slot = reg.slot_mut(actual_win_id);
                slot.focus_handle
                    .get_or_insert_with(|| prepaint_focus.clone());
                if slot.space_held && !prepaint_focus.is_focused(window) {
                    slot.clear_for_blur();
                }
                if slot.camera_tween.is_none()
                    && let Some((final_cam, custom_after)) = slot.pending_camera_commit.take()
                {
                    slot.camera = final_cam;
                    slot.camera_custom = custom_after;
                }
                slot.window_observers.is_empty()
            };
            if need_observers {
                let blur_handle = prepaint_focus.clone();
                let observers = prepaint_session.update(cx, |_, cx| {
                    let act = cx.observe_window_activation(window, move |_, window, cx| {
                        if !window.is_window_active() {
                            let win_id = window.window_handle().window_id();
                            if cx
                                .default_global::<PlanCanvasRegistry>()
                                .slot_mut(win_id)
                                .clear_for_blur()
                            {
                                window.refresh();
                            }
                        }
                    });
                    let blur = cx.on_blur(&blur_handle, window, move |_, window, cx| {
                        let win_id = window.window_handle().window_id();
                        if cx
                            .default_global::<PlanCanvasRegistry>()
                            .slot_mut(win_id)
                            .clear_for_blur()
                        {
                            window.refresh();
                        }
                    });
                    vec![act, blur]
                });
                cx.default_global::<PlanCanvasRegistry>()
                    .slot_mut(actual_win_id)
                    .window_observers = observers;
            }
            let tween_active = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(actual_win_id)
                .camera_tween
                .is_some();
            if tween_active && !cx.reduce_motion() {
                window.request_animation_frame();
            }
        },
        move |bounds, (), window, _| {
            paint_plan_dot_grid(bounds, dot_camera, window);
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            for ([p0, p1, p2, p3], color) in &edge_curves {
                let mut builder = PathBuilder::stroke(px(1.5));
                builder.move_to(point(px(ox + p0.0), px(oy + p0.1)));
                builder.cubic_bezier_to(
                    point(px(ox + p3.0), px(oy + p3.1)),
                    point(px(ox + p1.0), px(oy + p1.1)),
                    point(px(ox + p2.0), px(oy + p2.1)),
                );
                if let Ok(path) = builder.build() {
                    window.paint_path(path, *color);
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full();

    let world = dag.world;
    let center = (vp_w * 0.5, vp_h * 0.5);
    let lod = lod_for_zoom(camera.zoom);
    let capture_focus = canvas_focus.clone();
    let down_focus = canvas_focus.clone();

    let mut graph_layer = div()
        .id("plan-canvas-stage")
        .track_focus(&canvas_focus)
        .relative()
        .flex_1()
        .w_full()
        .bg(theme::BG)
        .overflow_hidden()
        .when(canvas_dragging, |el| el.cursor(CursorStyle::ClosedHand))
        .when(!canvas_dragging && space_held, |el| {
            el.cursor(CursorStyle::OpenHand)
        })
        .on_action(cx.listener(move |_, _: &ZoomReset, window, cx| {
            let to = plan_fit_camera(world, vp_w, vp_h);
            start_plan_camera_tween(window, world, vp_w, vp_h, to, false, cx);
        }))
        .on_action(cx.listener(move |_, _: &ZoomIn, window, cx| {
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                plan_zoom_at(cam, center, cam.zoom * PLAN_ZOOM_STEP);
            });
        }))
        .on_action(cx.listener(move |_, _: &ZoomOut, window, cx| {
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                plan_zoom_at(cam, center, cam.zoom / PLAN_ZOOM_STEP);
            });
        }))
        .on_key_down(cx.listener(|_, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key.as_str() == "space"
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.platform
                && !event.keystroke.modifiers.alt
            {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if !slot.space_held {
                    slot.space_held = true;
                    window.refresh();
                }
            }
        }))
        .on_key_up(cx.listener(|_, event: &KeyUpEvent, window, cx| {
            if event.keystroke.key.as_str() == "space" {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if slot.space_held {
                    slot.space_held = false;
                    window.refresh();
                }
            }
        }))
        .on_scroll(cx.listener(move |_, event: &ScrollEvent, window, cx| {
            let delta = event.delta.pixel_delta(px(24.0));
            let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
            let local_cursor = (
                f32::from(event.position.x) - canvas_origin.0,
                f32::from(event.position.y) - canvas_origin.1,
            );
            let zoom_mod = event.modifiers.control || event.modifiers.platform;
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                if zoom_mod {
                    if dy.abs() > f32::EPSILON {
                        apply_damped_zoom(cam, local_cursor, -dy);
                    }
                } else {
                    apply_pan_delta(cam, dx, dy);
                }
            });
        }))
        .on_pinch(cx.listener(move |_, event: &PinchEvent, window, cx| {
            if event.delta.abs() <= f32::EPSILON {
                return;
            }
            let local_cursor = (
                f32::from(event.position.x) - canvas_origin.0,
                f32::from(event.position.y) - canvas_origin.1,
            );
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                apply_pinch_zoom(cam, local_cursor, event.delta);
            });
        }))
        .capture_any_mouse_down(cx.listener(move |_, event: &MouseDownEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            let space_down = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(win_id)
                .space_held;
            let pan_override = event.button == MouseButton::Middle
                || (event.button == MouseButton::Left && space_down);
            if !pan_override {
                return;
            }
            cx.stop_propagation();
            capture_focus.focus(window, cx);
            let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
            let start_camera = plan_effective_camera(slot, world, vp_w, vp_h);
            slot.camera_tween = None;
            slot.pending_camera_commit = None;
            slot.drag = PlanDragState::Canvas {
                button: event.button,
                start_mouse: (f32::from(event.position.x), f32::from(event.position.y)),
                start_camera,
            };
            window.refresh();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                down_focus.focus(window, cx);
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                let start_camera = plan_effective_camera(slot, world, vp_w, vp_h);
                slot.camera_tween = None;
                slot.pending_camera_commit = None;
                slot.drag = PlanDragState::Canvas {
                    button: MouseButton::Left,
                    start_mouse: (f32::from(event.position.x), f32::from(event.position.y)),
                    start_camera,
                };
                window.refresh();
            }),
        )
        .on_mouse_move(cx.listener(|_, event: &MouseMoveEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            let state = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(win_id)
                .drag;
            if let PlanDragState::Canvas {
                button,
                start_mouse,
                start_camera,
            } = state
            {
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if event.pressed_button != Some(button) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                    return;
                }
                let zoom = start_camera.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX);
                let dx = f32::from(event.position.x) - start_mouse.0;
                let dy = f32::from(event.position.y) - start_mouse.1;
                slot.camera = Camera {
                    pan: (
                        start_camera.pan.0 - dx / zoom,
                        start_camera.pan.1 - dy / zoom,
                    ),
                    zoom,
                };
                slot.camera_custom = true;
                window.refresh();
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .child(edge_layer);

    let bucket_count = summary.phase_groups.len();
    let mut by_phase: Vec<Vec<&PlacedPlanNode>> = vec![Vec::new(); bucket_count];
    for placed in &dag.nodes {
        if let Some(slot) = by_phase.get_mut(placed.layer) {
            slot.push(placed);
        }
    }
    for group in &summary.phase_groups {
        let Some(Some(top)) = by_phase.get(group.layer).map(|nodes| {
            nodes
                .iter()
                .copied()
                .min_by(|a, b| a.rect.y.total_cmp(&b.rect.y))
        }) else {
            continue;
        };
        let (sx, sy) = camera.world_to_screen((top.rect.x, top.rect.y));
        if sx + top.rect.w * camera.zoom < -120.0
            || sx > vp_w + 120.0
            || sy < 0.0
            || sy > vp_h + 120.0
        {
            continue;
        }
        graph_layer = graph_layer.child(
            div()
                .absolute()
                .left(px(sx))
                .top(px((sy - 22.0).max(4.0)))
                .child(
                    components::section_label(group.label.clone())
                        .text_size(theme::type_px(theme::size::SECTION, bump)),
                ),
        );
    }

    for placed_node in &dag.nodes {
        if let Some(node) = session.snapshot.plan_nodes.get(&placed_node.id) {
            let (sx, sy) = camera.world_to_screen((placed_node.rect.x, placed_node.rect.y));
            let sw = placed_node.rect.w * camera.zoom;
            let sh = placed_node.rect.h * camera.zoom;
            if sx + sw < -120.0 || sx > vp_w + 120.0 || sy + sh < -120.0 || sy > vp_h + 120.0 {
                continue;
            }
            graph_layer = graph_layer.child(
                div()
                    .absolute()
                    .left(px(sx))
                    .top(px(sy))
                    .child(render_dag_card(session, node, sw, sh, lod, bump, cx)),
            );
        }
    }

    let legend = div()
        .absolute()
        .left(px(16.0))
        .bottom(px(14.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .h(px(28.0))
        .children(
            [EdgeStatus::Satisfied, EdgeStatus::Live, EdgeStatus::Waiting]
                .into_iter()
                .map(|status| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(div().w(px(12.0)).h(px(2.0)).bg(status.color()))
                        .child(components::text(
                            theme::size::TRAY_LABEL + bump,
                            theme::TERTIARY,
                            status.label(),
                        ))
                }),
        );

    let zoom_controls = render_plan_camera_controls(world, vp_w, vp_h, camera, bump, cx);
    graph_layer = graph_layer.child(legend).child(zoom_controls);

    let conflicts = file_lock_conflicts(session.snapshot.file_locks.values());
    let primary_conflict = conflicts.first();

    let footer_left = if let Some(conflict) = primary_conflict {
        let holder_names = conflict
            .holders
            .iter()
            .map(|id| plan_node_title_by_id(session, id))
            .collect::<Vec<_>>()
            .join(", ");
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(components::state_pill(
                "Conflict",
                AgentState::Failed.color(),
                AgentState::Failed.fill(),
            ))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::BODY,
                format!("{} is shared by {holder_names}.", conflict.path),
            ))
    } else if summary.total_nodes == 0 {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::MUTED,
                "No plan nodes loaded yet.",
            ))
    } else {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::MUTED,
                format!(
                    "{} nodes · {} verified · {} file locks",
                    summary.total_nodes,
                    summary.completed_nodes,
                    session.snapshot.file_locks.len()
                ),
            ))
    };

    let mut footer_actions = div().flex().flex_row().items_center().gap(px(8.0));
    if primary_conflict.is_some() {
        footer_actions = footer_actions.child(
            components::secondary_button("plan-resolve-conflict", "Resolve conflict").on_click(
                cx.listener(|session, _, _, cx| {
                    session.plan_sub_view = PlanSubView::Ownership;
                    cx.notify();
                }),
            ),
        );
    } else {
        footer_actions = footer_actions.child(
            components::secondary_button("plan-open-ownership", "File locks").on_click(
                cx.listener(|session, _, _, cx| {
                    session.plan_sub_view = PlanSubView::Ownership;
                    cx.notify();
                }),
            ),
        );
    }
    let run_ready_btn: AnyElement = if summary.total_nodes == 0 {
        components::disabled_cta(
            "plan-run-ready-disabled",
            "Run ready",
            "No plan nodes available to run",
        )
        .into_any_element()
    } else {
        components::primary_button("plan-run-ready", "Run ready")
            .on_click(cx.listener(|session, _, _, cx| {
                session.run_ready_lanes(Vec::new(), cx);
            }))
            .into_any_element()
    };
    footer_actions = footer_actions.child(run_ready_btn);

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(PLAN_FOOTER_H))
        .px(px(14.0))
        .bg(theme::NAV)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(footer_left)
        .child(footer_actions);

    div()
        .flex()
        .flex_col()
        .size_full()
        .child(graph_layer)
        .child(footer)
        .into_any_element()
}

fn paint_plan_dot_grid(bounds: Bounds<Pixels>, camera: Camera, window: &mut Window) {
    let step = (PLAN_DOT_PITCH * camera.zoom).max(PLAN_DOT_PITCH);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let ox = (-camera.pan.0 * camera.zoom).rem_euclid(step);
    let oy = (-camera.pan.1 * camera.zoom).rem_euclid(step);
    let dot_size = size(px(1.5), px(1.5));
    let mut y = oy;
    while y < h {
        let mut x = ox;
        while x < w {
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                    dot_size,
                ),
                theme::DOTS,
            ));
            x += step;
        }
        y += step;
    }
}

#[derive(Debug, Clone, PartialEq)]
struct PlacedPlanNode {
    id: String,
    layer: usize,
    rect: Rect,
}

#[derive(Debug, Clone, PartialEq)]
struct RoutedPlanEdge {
    prerequisite_id: String,
    dependent_id: String,
    segments: Vec<[(f32, f32); 4]>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct PlanDagLayout {
    nodes: Vec<PlacedPlanNode>,
    edges: Vec<RoutedPlanEdge>,
    world: Rect,
}

impl PlanDagLayout {
    /// Widens row spacing, up to a cap, so a wide shallow plan uses the height a fit would leave empty.
    fn spread_rows(&mut self, vp_w: f32, vp_h: f32) {
        let rows_h = self.world.h - PLAN_CARD_H;
        let avail_w = vp_w - 2.0 * PLAN_FIT_PADDING;
        let avail_h = vp_h - 2.0 * PLAN_FIT_PADDING;
        if rows_h <= 0.0 || avail_w <= 0.0 || avail_h <= 0.0 {
            return;
        }
        let zoom = (avail_w / self.world.w).min(1.0);
        let spread = ((avail_h / zoom - PLAN_CARD_H) / rows_h).clamp(1.0, PLAN_MAX_ROW_SPREAD);
        let mid = self.world.y + self.world.h * 0.5;
        let place = |y: f32| mid + (y - mid) * spread;
        for node in &mut self.nodes {
            node.rect.y = place(node.rect.y + node.rect.h * 0.5) - node.rect.h * 0.5;
        }
        for point in self
            .edges
            .iter_mut()
            .flat_map(|edge| edge.segments.iter_mut().flatten())
        {
            point.1 = place(point.1);
        }
        let height = rows_h * spread + PLAN_CARD_H;
        self.world = Rect::new(self.world.x, mid - height * 0.5, self.world.w, height);
    }
}

fn page_scroll(id: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .size_full()
        .overflow_y_scroll()
        .p(px(20.0))
}

fn page_body() -> Div {
    components::page_column(1040.0).gap(px(20.0))
}

fn section(label: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(components::section_label(label))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DagSlot {
    Real(String),
    Dummy { from: String, to: String },
}

impl DagSlot {
    fn sort_key(&self) -> (&str, &str, u8) {
        match self {
            Self::Real(id) => (id.as_str(), "", 0),
            Self::Dummy { from, to } => (from.as_str(), to.as_str(), 1),
        }
    }
}

fn layout_plan_dag_from_snapshot(
    plan_nodes: &BTreeMap<String, v1::PlanNode>,
    plan_edges: &BTreeMap<String, v1::Edge>,
) -> PlanDagLayout {
    if plan_nodes.is_empty() {
        return PlanDagLayout::default();
    }

    let mut outgoing: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut incoming: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut in_degree: HashMap<&str, usize> = plan_nodes.keys().map(|k| (k.as_str(), 0)).collect();
    let mut unique_edges: Vec<(&str, &str)> = Vec::new();
    let mut seen_edges: HashSet<(&str, &str)> = HashSet::new();

    for edge in plan_edges.values() {
        let from = edge.prerequisite_id.as_str();
        let to = edge.dependent_id.as_str();
        if from == to
            || !plan_nodes.contains_key(from)
            || !plan_nodes.contains_key(to)
            || !seen_edges.insert((from, to))
        {
            continue;
        }
        outgoing.entry(from).or_default().push(to);
        incoming.entry(to).or_default().push(from);
        *in_degree.entry(to).or_insert(0) += 1;
        unique_edges.push((from, to));
    }
    unique_edges.sort_unstable();
    for list in outgoing.values_mut() {
        list.sort_unstable();
    }
    for list in incoming.values_mut() {
        list.sort_unstable();
    }

    // Longest-path topological layering (cycle-safe via Kahn's algorithm with deterministic fallback).
    let mut layer_of: HashMap<&str, usize> = HashMap::with_capacity(plan_nodes.len());
    let mut ready: Vec<&str> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(&id, _)| id)
        .collect();
    ready.sort_unstable();
    let mut queue: VecDeque<&str> = ready.into_iter().collect();
    for &id in &queue {
        layer_of.insert(id, 0);
    }

    let mut visited_order: Vec<&str> = Vec::with_capacity(plan_nodes.len());
    while let Some(u) = queue.pop_front() {
        visited_order.push(u);
        let u_layer = layer_of[u];
        if let Some(nexts) = outgoing.get(u) {
            for &v in nexts {
                let entry = layer_of.entry(v).or_insert(0);
                *entry = (*entry).max(u_layer + 1);
                if let Some(deg) = in_degree.get_mut(v) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push_back(v);
                    }
                }
            }
        }
    }
    if visited_order.len() < plan_nodes.len() {
        let fallback_layer = layer_of.values().copied().max().map_or(0, |m| m + 1);
        for id in plan_nodes.keys() {
            layer_of.entry(id.as_str()).or_insert(fallback_layer);
        }
    }

    let num_layers = layer_of.values().copied().max().map_or(0, |m| m + 1);
    let mut columns: Vec<Vec<DagSlot>> = vec![Vec::new(); num_layers];
    for id in plan_nodes.keys() {
        let col = layer_of[id.as_str()];
        columns[col].push(DagSlot::Real(id.clone()));
    }
    for &(from, to) in &unique_edges {
        let c0 = layer_of[from];
        let c1 = layer_of[to];
        if c1 > c0 + 1 {
            for column in columns.iter_mut().take(c1).skip(c0 + 1) {
                column.push(DagSlot::Dummy {
                    from: from.to_owned(),
                    to: to.to_owned(),
                });
            }
        }
    }

    // Order layer 0 with higher fan-out first so primary seams anchor the top-left cleanly.
    if let Some(first) = columns.first_mut() {
        first.sort_by(|a, b| {
            let fan = |s: &DagSlot| match s {
                DagSlot::Real(id) => outgoing.get(id.as_str()).map_or(0, Vec::len),
                DagSlot::Dummy { .. } => 0,
            };
            fan(b)
                .cmp(&fan(a))
                .then_with(|| a.sort_key().cmp(&b.sort_key()))
        });
    }

    let slot_pos_map = |col: &[DagSlot]| -> HashMap<(String, Option<String>), usize> {
        col.iter()
            .enumerate()
            .map(|(i, s)| match s {
                DagSlot::Real(id) => ((id.clone(), None), i),
                DagSlot::Dummy { from, to } => ((from.clone(), Some(to.clone())), i),
            })
            .collect()
    };

    let barycenter_forward = |columns: &mut [Vec<DagSlot>]| {
        for c in 1..columns.len() {
            let prev_pos = slot_pos_map(&columns[c - 1]);
            columns[c].sort_by(|a, b| {
                let score = |slot: &DagSlot| -> f32 {
                    match slot {
                        DagSlot::Real(id) => {
                            let mut sum = 0.0f32;
                            let mut cnt = 0usize;
                            if let Some(preds) = incoming.get(id.as_str()) {
                                for &p in preds {
                                    let idx = prev_pos.get(&(p.to_owned(), None)).or_else(|| {
                                        prev_pos.get(&(p.to_owned(), Some(id.clone())))
                                    });
                                    if let Some(&r) = idx {
                                        sum += r as f32;
                                        cnt += 1;
                                    }
                                }
                            }
                            if cnt == 0 {
                                f32::INFINITY
                            } else {
                                sum / cnt as f32
                            }
                        }
                        DagSlot::Dummy { from, to } => prev_pos
                            .get(&(from.clone(), None))
                            .or_else(|| prev_pos.get(&(from.clone(), Some(to.clone()))))
                            .map_or(f32::INFINITY, |&r| r as f32),
                    }
                };
                score(a)
                    .total_cmp(&score(b))
                    .then_with(|| a.sort_key().cmp(&b.sort_key()))
            });
        }
    };

    let barycenter_backward = |columns: &mut [Vec<DagSlot>]| {
        for c in (0..columns.len().saturating_sub(1)).rev() {
            let next_pos = slot_pos_map(&columns[c + 1]);
            columns[c].sort_by(|a, b| {
                let score = |slot: &DagSlot| -> f32 {
                    match slot {
                        DagSlot::Real(id) => {
                            let mut sum = 0.0f32;
                            let mut cnt = 0usize;
                            if let Some(succs) = outgoing.get(id.as_str()) {
                                for &s in succs {
                                    let idx = next_pos.get(&(s.to_owned(), None)).or_else(|| {
                                        next_pos.get(&(id.clone(), Some(s.to_owned())))
                                    });
                                    if let Some(&r) = idx {
                                        sum += r as f32;
                                        cnt += 1;
                                    }
                                }
                            }
                            if cnt == 0 {
                                f32::INFINITY
                            } else {
                                sum / cnt as f32
                            }
                        }
                        DagSlot::Dummy { from, to } => next_pos
                            .get(&(to.clone(), None))
                            .or_else(|| next_pos.get(&(from.clone(), Some(to.clone()))))
                            .map_or(f32::INFINITY, |&r| r as f32),
                    }
                };
                score(a)
                    .total_cmp(&score(b))
                    .then_with(|| a.sort_key().cmp(&b.sort_key()))
            });
        }
    };

    barycenter_forward(&mut columns);
    barycenter_backward(&mut columns);
    barycenter_forward(&mut columns);

    let max_rows = columns.iter().map(Vec::len).max().unwrap_or(0);
    let total_h = if max_rows == 0 {
        0.0
    } else {
        max_rows as f32 * PLAN_CARD_H + (max_rows - 1) as f32 * PLAN_ROW_GAP
    };
    let col_pitch = PLAN_CARD_W + PLAN_COL_GAP;
    let row_pitch = PLAN_CARD_H + PLAN_ROW_GAP;

    let mut nodes: Vec<PlacedPlanNode> = Vec::with_capacity(plan_nodes.len());
    let mut node_rects: HashMap<&str, Rect> = HashMap::with_capacity(plan_nodes.len());
    let mut dummy_rects: HashMap<(&str, &str, usize), Rect> = HashMap::new();

    for (col, slots) in columns.iter().enumerate() {
        let count = slots.len();
        let col_h = if count == 0 {
            0.0
        } else {
            count as f32 * PLAN_CARD_H + (count - 1) as f32 * PLAN_ROW_GAP
        };
        let col_top = ((total_h - col_h) * 0.5).max(0.0).round();
        let x = col as f32 * col_pitch;
        for (row, slot) in slots.iter().enumerate() {
            let y = (col_top + row as f32 * row_pitch).round();
            let rect = Rect::new(x, y, PLAN_CARD_W, PLAN_CARD_H);
            match slot {
                DagSlot::Real(id) => {
                    if let Some((key, _)) = plan_nodes.get_key_value(id) {
                        node_rects.insert(key.as_str(), rect);
                    }
                    nodes.push(PlacedPlanNode {
                        id: id.clone(),
                        layer: col,
                        rect,
                    });
                }
                DagSlot::Dummy { from, to } => {
                    if let (Some((fk, _)), Some((tk, _))) =
                        (plan_nodes.get_key_value(from), plan_nodes.get_key_value(to))
                    {
                        dummy_rects.insert((fk.as_str(), tk.as_str(), col), rect);
                    }
                }
            }
        }
    }

    let mut edges: Vec<RoutedPlanEdge> = Vec::with_capacity(unique_edges.len());
    for &(from, to) in &unique_edges {
        let Some(&from_rect) = node_rects.get(from) else {
            continue;
        };
        let Some(&to_rect) = node_rects.get(to) else {
            continue;
        };
        let c0 = layer_of[from];
        let c1 = layer_of[to];
        let start = (from_rect.right(), from_rect.y + from_rect.h * 0.5);
        let end = (to_rect.x, to_rect.y + to_rect.h * 0.5);

        let segments = if c1 > c0 + 1 {
            // Route skip-layer edges through their reserved dummy channel so curves never cross behind cards.
            let mut segs = Vec::with_capacity(c1 - c0 + 1);
            let mut prev = start;
            for col in (c0 + 1)..c1 {
                if let Some(&slot_rect) = dummy_rects.get(&(from, to, col)) {
                    let mid_y = slot_rect.y + slot_rect.h * 0.5;
                    let left_pt = (slot_rect.x, mid_y);
                    let right_pt = (slot_rect.right(), mid_y);
                    segs.push(edge_curve(prev, left_pt));
                    segs.push([left_pt, left_pt, right_pt, right_pt]);
                    prev = right_pt;
                }
            }
            segs.push(edge_curve(prev, end));
            segs
        } else {
            vec![edge_curve(start, end)]
        };

        edges.push(RoutedPlanEdge {
            prerequisite_id: from.to_owned(),
            dependent_id: to.to_owned(),
            segments,
        });
    }

    let world = nodes.iter().fold(None::<Rect>, |acc, n| {
        Some(match acc {
            None => n.rect,
            Some(r) => {
                let x = r.x.min(n.rect.x);
                let y = r.y.min(n.rect.y);
                Rect::new(
                    x,
                    y,
                    r.right().max(n.rect.right()) - x,
                    r.bottom().max(n.rect.bottom()) - y,
                )
            }
        })
    });

    PlanDagLayout {
        nodes,
        edges,
        world: world.unwrap_or_default(),
    }
}

fn derive_edge_status(
    session: &DesktopSession,
    prerequisite_id: &str,
    dependent_id: &str,
) -> EdgeStatus {
    let Some(prereq) = session.snapshot.plan_nodes.get(prerequisite_id) else {
        return EdgeStatus::Waiting;
    };
    let prereq_approved = prereq.verdict == Some(v1::Verdict::Approve as i32);
    let prereq_owner = session
        .agent(&prereq.owner)
        .and_then(DesktopSession::agent_state);
    let dep_owner = session
        .snapshot
        .plan_nodes
        .get(dependent_id)
        .and_then(|d| session.agent(&d.owner))
        .and_then(DesktopSession::agent_state);

    if prereq_approved
        && (prereq.kind == Some(v1::PlanNodeKind::Seam as i32)
            || prereq_owner == Some(AgentState::Done))
    {
        EdgeStatus::Satisfied
    } else if prereq_approved
        || prereq_owner == Some(AgentState::Running)
        || dep_owner == Some(AgentState::Running)
    {
        EdgeStatus::Live
    } else {
        EdgeStatus::Waiting
    }
}

fn plan_node_title(node: &v1::PlanNode) -> String {
    node.title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| humanize_node_id(&node.id))
}

fn plan_node_title_by_id(session: &DesktopSession, id: &str) -> String {
    session
        .snapshot
        .plan_nodes
        .get(id)
        .map(plan_node_title)
        .unwrap_or_else(|| humanize_node_id(id))
}

fn humanize_node_id(id: &str) -> String {
    let trimmed = id.strip_prefix("node-").unwrap_or(id);
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!(
            "{}{}",
            first.to_uppercase(),
            chars.as_str().replace('-', " ")
        ),
        None => id.to_owned(),
    }
}

fn plan_kind_label(kind: Option<i32>) -> &'static str {
    match kind.and_then(|k| v1::PlanNodeKind::try_from(k).ok()) {
        Some(v1::PlanNodeKind::Seam) => "Seam",
        Some(v1::PlanNodeKind::Lane) => "Lane",
        Some(v1::PlanNodeKind::Build) => "Build",
        Some(v1::PlanNodeKind::Review) => "Review",
        Some(v1::PlanNodeKind::Decision) => "Decision",
        Some(v1::PlanNodeKind::Hotfix) => "Hotfix",
        None => "Node",
    }
}

fn plan_findings_list(session: &DesktopSession) -> Vec<&v1::Finding> {
    let mut out: Vec<&v1::Finding> = session
        .snapshot
        .findings
        .values()
        .filter(|f| f.severity.is_some())
        .collect();
    out.sort_by_key(|f| f.severity.unwrap_or(99));
    out
}

fn follow_up_findings(session: &DesktopSession) -> Vec<&v1::Finding> {
    session
        .snapshot
        .findings
        .values()
        .filter(|f| f.kind.is_some())
        .collect()
}

fn lane_untriaged_count(session: &DesktopSession, lane_id: &str) -> usize {
    session.snapshot.untriaged(lane_id).len()
}

fn associated_pr_for_lane<'a>(
    snapshot: &'a StoreSnapshot,
    lane_id: &str,
) -> Option<&'a v1::PullRequest> {
    let node_gate_id = snapshot
        .plan_nodes
        .get(lane_id)
        .and_then(|n| n.gate_ref.as_ref())
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty());
    snapshot.prs.values().find(|pr| {
        pr.lane_id == lane_id
            || pr.gate_ref.as_ref().is_some_and(|r| {
                !r.id.is_empty() && (r.id == lane_id || node_gate_id == Some(r.id.as_str()))
            })
    })
}

fn is_landable_kind(kind: Option<i32>) -> bool {
    matches!(
        kind.and_then(|k| v1::PlanNodeKind::try_from(k).ok()),
        Some(v1::PlanNodeKind::Lane | v1::PlanNodeKind::Build | v1::PlanNodeKind::Review)
    )
}

fn resolve_active_plan_lane_id(
    snapshot: &StoreSnapshot,
    selected_lane_id: Option<&str>,
    selected_agent_id: Option<&str>,
    selected_pr_id: &str,
) -> Option<String> {
    if let Some(id) = selected_lane_id
        && snapshot.plan_nodes.contains_key(id)
    {
        return Some(id.to_owned());
    }
    if let Some(agent_id) = selected_agent_id
        && let Some((node_id, _)) = snapshot
            .plan_nodes
            .iter()
            .find(|(_, node)| !node.owner.is_empty() && node.owner == agent_id)
    {
        return Some(node_id.clone());
    }
    if !selected_pr_id.is_empty()
        && let Some(pr) = snapshot.prs.get(selected_pr_id)
        && !pr.lane_id.is_empty()
        && snapshot.plan_nodes.contains_key(&pr.lane_id)
    {
        return Some(pr.lane_id.clone());
    }
    if let Some(pr) = snapshot
        .prs
        .values()
        .find(|p| !p.lane_id.is_empty() && snapshot.plan_nodes.contains_key(&p.lane_id))
    {
        return Some(pr.lane_id.clone());
    }
    if let Some(gate_lane) = snapshot
        .lane_gates
        .keys()
        .find(|id| snapshot.plan_nodes.contains_key(*id))
    {
        return Some(gate_lane.clone());
    }
    if let Some(finding) = snapshot
        .findings
        .values()
        .find(|f| !f.lane_id.is_empty() && snapshot.plan_nodes.contains_key(&f.lane_id))
    {
        return Some(finding.lane_id.clone());
    }
    snapshot
        .plan_nodes
        .iter()
        .find(|(_, n)| is_landable_kind(n.kind))
        .or_else(|| snapshot.plan_nodes.iter().next())
        .map(|(id, _)| id.clone())
}

fn resolve_lane_head_sha(snapshot: &StoreSnapshot, lane_id: &str) -> Option<String> {
    associated_pr_for_lane(snapshot, lane_id)
        .map(|p| p.head_sha.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            snapshot
                .lane_gates
                .get(lane_id)
                .map(|g| g.head_sha.as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            snapshot
                .plan_nodes
                .get(lane_id)
                .and_then(|n| n.reviewed_sha.as_deref())
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
}

fn plan_land_readiness(
    snapshot: &StoreSnapshot,
    lane_id: Option<&str>,
) -> Result<LandLaneTarget, String> {
    let Some(lane_id) = lane_id.filter(|id| !id.is_empty()) else {
        return Err("Blocked: no plan lane selected".to_owned());
    };
    let Some(node) = snapshot.plan_nodes.get(lane_id) else {
        return Err("Blocked: selected lane not found in plan".to_owned());
    };
    let lane_title = plan_node_title(node);
    let untriaged = snapshot.untriaged(lane_id).len();
    if untriaged > 0 {
        return Err(format!(
            "Blocked: triage {untriaged} review follow-up{} before landing",
            if untriaged == 1 { "" } else { "s" }
        ));
    }
    let Some(gate) = snapshot.lane_gates.get(lane_id) else {
        return Err(format!(
            "Blocked: lane gate for {lane_title} is not verified yet"
        ));
    };
    if !gate.eligible || gate.blocker_count > 0 {
        if gate.blocker_count > 0 {
            return Err(format!(
                "Blocked: {} gate blocker{} on {lane_title}",
                gate.blocker_count,
                if gate.blocker_count == 1 { "" } else { "s" }
            ));
        }
        return Err(format!("Blocked: lane gate for {lane_title} is not ready"));
    }
    let pr_head = associated_pr_for_lane(snapshot, lane_id)
        .map(|p| p.head_sha.as_str())
        .filter(|s| !s.is_empty());
    let gate_head = (!gate.head_sha.is_empty()).then_some(gate.head_sha.as_str());
    if let (Some(ph), Some(gh)) = (pr_head, gate_head)
        && ph != gh
    {
        return Err(format!(
            "Blocked: lane gate for {lane_title} is stale for head {ph}"
        ));
    }
    let Some(head_sha) = pr_head.or(gate_head) else {
        return Err(format!(
            "Blocked: no head commit SHA associated with {lane_title}"
        ));
    };
    Ok(LandLaneTarget {
        lane_id: lane_id.to_owned(),
        lane_title,
        head_sha: head_sha.to_owned(),
    })
}

fn build_followup_assignment(
    snapshot: &StoreSnapshot,
    lane_id: Option<&str>,
    selected_finding_id: Option<&str>,
    pr_checks: &[v1::PrCheck],
) -> Result<FollowupAssignment, String> {
    let Some(lane_id) = lane_id.filter(|id| !id.is_empty()) else {
        return Err("No plan lane selected".to_owned());
    };
    let Some(node) = snapshot.plan_nodes.get(lane_id) else {
        return Err("Selected plan lane is not available".to_owned());
    };
    let lane_title = plan_node_title(node);
    if node.owner.is_empty() {
        return Err(format!("No owner agent assigned to {lane_title}"));
    }
    let Some(owner) = snapshot.agents.get(&node.owner) else {
        return Err(format!(
            "Owner agent {} is not active in this thread",
            node.owner
        ));
    };
    if owner.thread_id.is_empty() {
        return Err(format!("Owner agent {} has no active thread", owner.title));
    }

    let selected_finding = selected_finding_id
        .and_then(|id| snapshot.findings.get(id))
        .filter(|f| f.lane_id.is_empty() || f.lane_id == lane_id);
    if let Some(finding) = selected_finding {
        let kind = follow_up_kind_label(finding.kind);
        let summary = finding.summary.trim();
        let sha_part = if finding.reviewed_sha.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", finding.reviewed_sha.trim())
        };
        return Ok(FollowupAssignment {
            lane_id: lane_id.to_owned(),
            owner_agent_id: node.owner.clone(),
            owner_title: owner.title.clone(),
            thread_id: owner.thread_id.clone(),
            subject_label: format!("{kind} · {lane_title}"),
            detail_line: summary.to_owned(),
            message: format!("Follow-up ({kind}) on {lane_title}{sha_part}: {summary}"),
        });
    }

    if let Some(failed) = pr_checks
        .iter()
        .find(|c| c.status == Some(v1::CheckStatus::Failure as i32))
    {
        let sha_part = if failed.head_sha.trim().is_empty() {
            String::new()
        } else {
            format!(" (head {})", failed.head_sha.trim())
        };
        let detail = format!("Check {} failed on {lane_title}{sha_part}.", failed.name);
        return Ok(FollowupAssignment {
            lane_id: lane_id.to_owned(),
            owner_agent_id: node.owner.clone(),
            owner_title: owner.title.clone(),
            thread_id: owner.thread_id.clone(),
            subject_label: failed.name.clone(),
            detail_line: detail.clone(),
            message: format!(
                "Investigate failing check {} on {lane_title}{sha_part}.",
                failed.name
            ),
        });
    }

    let fallback_finding = snapshot.untriaged(lane_id).into_iter().next().or_else(|| {
        snapshot
            .findings
            .values()
            .find(|f| f.lane_id == lane_id && !f.summary.trim().is_empty())
    });
    if let Some(finding) = fallback_finding {
        let kind = follow_up_kind_label(finding.kind);
        let summary = finding.summary.trim();
        let sha_part = if finding.reviewed_sha.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", finding.reviewed_sha.trim())
        };
        return Ok(FollowupAssignment {
            lane_id: lane_id.to_owned(),
            owner_agent_id: node.owner.clone(),
            owner_title: owner.title.clone(),
            thread_id: owner.thread_id.clone(),
            subject_label: format!("{kind} · {lane_title}"),
            detail_line: summary.to_owned(),
            message: format!("Follow-up ({kind}) on {lane_title}{sha_part}: {summary}"),
        });
    }

    Err(format!(
        "No failing check or open follow-up on {lane_title}"
    ))
}

fn follow_up_kind_label(kind: Option<i32>) -> &'static str {
    match kind.and_then(|k| v1::FollowUpKind::try_from(k).ok()) {
        Some(v1::FollowUpKind::CorrectnessEdge) => "Edge case",
        Some(v1::FollowUpKind::TestGap) => "Missing test",
        Some(v1::FollowUpKind::Invariant) => "Invariant",
        Some(v1::FollowUpKind::Cleanup) => "Cleanup",
        None => "Follow-up",
    }
}

fn disposition_label(disposition: v1::TriageDisposition) -> &'static str {
    match disposition {
        v1::TriageDisposition::FixNow => "Fix now",
        v1::TriageDisposition::BoundLane => "Bound lane",
        v1::TriageDisposition::Deferred => "Deferred",
        v1::TriageDisposition::HotfixSpawned => "Hotfix spawned",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use akort_client::shadow::atlas::{
        ENV_LOCAL, NODE_FALLBACK_MARKER, NODE_LOCATION_STREAM, NODE_MAP_VIEW, NODE_MOBILE_BUNDLE,
        NODE_POSITION_EVENT, NODE_REFRESH_INTERVAL, NODE_ROUTE_REPLAY,
    };
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};

    use super::*;
    use crate::session::bootstrap_store;

    fn eval_cubic(curve: [(f32, f32); 4], t: f32) -> (f32, f32) {
        let u = 1.0 - t;
        let x = u * u * u * curve[0].0
            + 3.0 * u * u * t * curve[1].0
            + 3.0 * u * t * t * curve[2].0
            + t * t * t * curve[3].0;
        let y = u * u * u * curve[0].1
            + 3.0 * u * u * t * curve[1].1
            + 3.0 * u * t * t * curve[2].1
            + t * t * t * curve[3].1;
        (x, y)
    }

    fn assert_dag_edges_clear_intervening_cards(dag: &PlanDagLayout) {
        for edge in &dag.edges {
            assert!(!edge.segments.is_empty(), "edge has no segments");
            for &seg in &edge.segments {
                assert!(
                    seg[3].0 >= seg[0].0,
                    "edge {} -> {} must flow left-to-right without U-loops: {seg:?}",
                    edge.prerequisite_id,
                    edge.dependent_id
                );
                for step in 1..40 {
                    let t = step as f32 / 40.0;
                    let (px_x, px_y) = eval_cubic(seg, t);
                    for card in &dag.nodes {
                        if card.id == edge.prerequisite_id || card.id == edge.dependent_id {
                            continue;
                        }
                        let hits = px_x >= card.rect.x - 2.0
                            && px_x <= card.rect.right() + 2.0
                            && px_y >= card.rect.y - 2.0
                            && px_y <= card.rect.bottom() + 2.0;
                        assert!(
                            !hits,
                            "edge {} -> {} at t={t:.2} ({px_x:.1},{px_y:.1}) intersects {} ({:?})",
                            edge.prerequisite_id, edge.dependent_id, card.id, card.rect
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn dag_edges_never_pass_behind_intervening_cards() {
        // Verify both the real 6-edge Atlas graph and a skip-layer graph spanning col 0 -> col 2.
        let mut nodes = BTreeMap::new();
        for (id, title) in [
            (NODE_POSITION_EVENT, "Position event"),
            (NODE_REFRESH_INTERVAL, "Refresh interval"),
            (NODE_MAP_VIEW, "Map view"),
            (NODE_LOCATION_STREAM, "Location stream"),
            (NODE_FALLBACK_MARKER, "Fallback marker"),
            (NODE_MOBILE_BUNDLE, "Mobile bundle"),
            (NODE_ROUTE_REPLAY, "Route replay"),
        ] {
            nodes.insert(
                id.to_owned(),
                v1::PlanNode {
                    id: id.to_owned(),
                    title: Some(title.to_owned()),
                    ..Default::default()
                },
            );
        }
        let mut edges = BTreeMap::new();
        for (idx, (from, to)) in [
            (NODE_POSITION_EVENT, NODE_MAP_VIEW),
            (NODE_POSITION_EVENT, NODE_LOCATION_STREAM),
            (NODE_REFRESH_INTERVAL, NODE_LOCATION_STREAM),
            (NODE_LOCATION_STREAM, NODE_FALLBACK_MARKER),
            (NODE_MAP_VIEW, NODE_ROUTE_REPLAY),
            (NODE_MAP_VIEW, NODE_MOBILE_BUNDLE),
            (NODE_REFRESH_INTERVAL, NODE_FALLBACK_MARKER),
        ]
        .into_iter()
        .enumerate()
        {
            let eid = format!("edge-{idx:02}");
            edges.insert(
                eid.clone(),
                v1::Edge {
                    r#ref: Some(v1::Ref {
                        kind: "edge".to_owned(),
                        id: eid,
                        revision: 1,
                        environment_id: ENV_LOCAL.to_owned(),
                    }),
                    prerequisite_id: from.to_owned(),
                    dependent_id: to.to_owned(),
                    required_output: String::new(),
                },
            );
        }

        let dag = layout_plan_dag_from_snapshot(&nodes, &edges);
        assert_eq!(dag.nodes.len(), 7);
        assert_eq!(dag.edges.len(), 7);
        assert_dag_edges_clear_intervening_cards(&dag);

        // Spreading rows into a tall viewport keeps every routed edge clear and the world tight.
        let mut tall = dag.clone();
        tall.spread_rows(784.0, 760.0);
        assert!(tall.world.h > dag.world.h && tall.world.w == dag.world.w);
        assert_dag_edges_clear_intervening_cards(&tall);
        for node in &tall.nodes {
            assert!(node.rect.y >= tall.world.y - 0.5);
            assert!(node.rect.bottom() <= tall.world.bottom() + 0.5);
        }

        // Fitting the world rect cleanly handles narrow viewports without 820px horizontal clipping.
        let narrow_cam = plan_fit_camera(dag.world, 520.0, 420.0);
        assert!(narrow_cam.zoom >= CAMERA_ZOOM_MIN && narrow_cam.zoom <= CAMERA_ZOOM_MAX);
        for card in &dag.nodes {
            let (sx, sy) = narrow_cam.world_to_screen((card.rect.x, card.rect.y));
            assert!(sx >= 0.0 && sx + card.rect.w * narrow_cam.zoom <= 520.5);
            assert!(sy >= 0.0 && sy + card.rect.h * narrow_cam.zoom <= 420.5);
        }
    }

    #[test]
    fn compute_plan_summary_reports_progress_layers_and_wave4_counts() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let mut nodes = BTreeMap::new();
        nodes.insert(
            "seam-1".to_owned(),
            v1::PlanNode {
                id: "seam-1".to_owned(),
                kind: Some(v1::PlanNodeKind::Seam as i32),
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            },
        );
        nodes.insert(
            "lane-1".to_owned(),
            v1::PlanNode {
                id: "lane-1".to_owned(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: "agent-done".to_owned(),
                ..Default::default()
            },
        );
        nodes.insert(
            "review-1".to_owned(),
            v1::PlanNode {
                id: "review-1".to_owned(),
                kind: Some(v1::PlanNodeKind::Review as i32),
                ..Default::default()
            },
        );
        let edge = v1::Edge {
            prerequisite_id: "seam-1".to_owned(),
            dependent_id: "lane-1".to_owned(),
            ..Default::default()
        };
        let edge2 = v1::Edge {
            prerequisite_id: "lane-1".to_owned(),
            dependent_id: "review-1".to_owned(),
            ..Default::default()
        };
        let snapshot = StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            plan_edges: Arc::new(BTreeMap::from([
                ("e1".to_owned(), edge),
                ("e2".to_owned(), edge2),
            ])),
            agents: Arc::new(BTreeMap::from([(
                "agent-done".to_owned(),
                v1::Agent {
                    state: Some(v1::AgentState::Done as i32),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        let summary = compute_plan_summary(&snapshot);
        assert_eq!(summary.total_nodes, 3);
        assert_eq!(summary.completed_nodes, 2);
        assert_eq!(summary.progress_percent, 67);
        assert_eq!(summary.phase_count, 3);
        assert_eq!(summary.max_parallel_width, 1);
        assert_eq!(summary.phase_groups[0].label, "Phase 1 · Seams");
        assert_eq!(summary.phase_groups[2].label, "Phase 3 · Review");
    }

    #[test]
    fn node_wave4_badges_and_border_colors_are_semantic() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let node = v1::PlanNode {
            id: "node-1".to_owned(),
            owner: "agent-1".to_owned(),
            requires_pr: Some(true),
            evidence_revision: 2,
            exclusive_resource: Some("ios".to_owned()),
            ..Default::default()
        };
        let snapshot = StoreSnapshot {
            agents: Arc::new(BTreeMap::from([(
                "agent-1".to_owned(),
                v1::Agent {
                    thread_id: "thread-1".to_owned(),
                    ..Default::default()
                },
            )])),
            plan_adoptions: Arc::new(BTreeMap::from([(
                "node-1".to_owned(),
                v1::PlanAdoption {
                    node_id: "node-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    adopted_at_sha: "abcdef123456".to_owned(),
                    dirty_snapshot_ref: None,
                    ..Default::default()
                },
            )])),
            thread_read_grants: Arc::new(BTreeMap::from([(
                "g1".to_owned(),
                v1::ThreadReadGrant {
                    grantee_id: "agent-1".to_owned(),
                    thread_id: "thread-1".to_owned(),
                    ..Default::default()
                },
            )])),
            design_gates: Arc::new(BTreeMap::from([(
                "node-1".to_owned(),
                v1::DesignGate {
                    state: Some(v1::DesignGateState::Revise as i32),
                    ..Default::default()
                },
            )])),
            plan_nodes: Arc::new(BTreeMap::from([("node-1".to_owned(), node.clone())])),
            ..Default::default()
        };
        let badges = node_wave4_badges(&snapshot, &node);
        assert_eq!(badges[0].kind, PlanBadgeKind::AdoptAgent);
        assert_eq!(badges[0].label, "Adopted · abcdef1");
        assert_eq!(badges[1].kind, PlanBadgeKind::CrossReadGrant);
        assert_eq!(badges[1].label, "Cross-read · 1");
        assert_eq!(badges[2].label, "Design · Revise");
        for state in AgentState::ALL {
            let expected = if state == AgentState::NeedsYou {
                theme::BORDER_AMBER
            } else {
                theme::CARD_EDGE
            };
            assert_eq!(dag_card_border_color(state, false, false), expected);
            assert_eq!(
                dag_card_border_color(state, true, false),
                theme::BORDER_AMBER
            );
            assert_eq!(
                dag_card_border_color(state, false, true),
                theme::BORDER_AMBER
            );
        }
    }

    #[test]
    fn compute_plan_summary_counts_open_findings_and_grants() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let snapshot = StoreSnapshot {
            findings: Arc::new(BTreeMap::from([
                (
                    "f1".to_owned(),
                    v1::Finding {
                        state: Some(v1::FindingState::Open as i32),
                        disposition: None,
                        ..Default::default()
                    },
                ),
                (
                    "f2".to_owned(),
                    v1::Finding {
                        state: Some(v1::FindingState::Resolved as i32),
                        disposition: None,
                        ..Default::default()
                    },
                ),
            ])),
            design_gates: Arc::new(BTreeMap::from([
                (
                    "n1".to_owned(),
                    v1::DesignGate {
                        state: Some(v1::DesignGateState::Pending as i32),
                        ..Default::default()
                    },
                ),
                (
                    "n2".to_owned(),
                    v1::DesignGate {
                        state: Some(v1::DesignGateState::Approved as i32),
                        ..Default::default()
                    },
                ),
            ])),
            ..Default::default()
        };
        let summary = compute_plan_summary(&snapshot);
        assert_eq!(summary.open_findings, 1);
        assert_eq!(summary.untriaged_followups, 1);
        assert_eq!(summary.design_gates_pending, 1);
    }

    #[test]
    fn plan_node_title_and_follow_up_labels_strip_internal_jargon() {
        let titled = v1::PlanNode {
            id: "node-custom-lane".to_owned(),
            title: Some("Custom Sync Lane".to_owned()),
            ..Default::default()
        };
        assert_eq!(plan_node_title(&titled), "Custom Sync Lane");

        let untitled = v1::PlanNode {
            id: "node-fallback-marker".to_owned(),
            title: None,
            ..Default::default()
        };
        assert_eq!(plan_node_title(&untitled), "Fallback marker");

        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::CorrectnessEdge as i32)),
            "Edge case"
        );
        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::TestGap as i32)),
            "Missing test"
        );
        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::Invariant as i32)),
            "Invariant"
        );
        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::Cleanup as i32)),
            "Cleanup"
        );
        assert_eq!(follow_up_kind_label(None), "Follow-up");
    }

    #[test]
    fn plan_land_readiness_requires_bound_lane_head_sha_and_affirmative_gate() {
        let empty = StoreSnapshot::default();
        assert_eq!(resolve_active_plan_lane_id(&empty, None, None, ""), None);
        assert!(plan_land_readiness(&empty, None).is_err());

        let mut nodes = BTreeMap::new();
        nodes.insert(
            "node-sync".to_owned(),
            v1::PlanNode {
                id: "node-sync".to_owned(),
                title: Some("Sync worker".to_owned()),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: "agent-sync".to_owned(),
                ..Default::default()
            },
        );
        let mut prs = BTreeMap::new();
        prs.insert(
            "pr-77".to_owned(),
            v1::PullRequest {
                lane_id: "node-sync".to_owned(),
                number: 77,
                head_sha: "deadbeef".to_owned(),
                ..Default::default()
            },
        );
        let no_gate = StoreSnapshot {
            plan_nodes: Arc::new(nodes.clone()),
            prs: Arc::new(prs.clone()),
            ..StoreSnapshot::default()
        };
        assert_eq!(
            resolve_active_plan_lane_id(&no_gate, None, None, "pr-77").as_deref(),
            Some("node-sync")
        );
        let err = plan_land_readiness(&no_gate, Some("node-sync"))
            .expect_err("absent LaneGate must block landing");
        assert!(err.contains("not verified"));

        let mut ready_gates = BTreeMap::new();
        ready_gates.insert(
            "node-sync".to_owned(),
            v1::LaneGate {
                eligible: true,
                blocker_count: 0,
                head_sha: "deadbeef".to_owned(),
                ..Default::default()
            },
        );
        let ready = StoreSnapshot {
            plan_nodes: Arc::new(nodes.clone()),
            prs: Arc::new(prs),
            lane_gates: Arc::new(ready_gates.clone()),
            ..StoreSnapshot::default()
        };
        assert_eq!(
            plan_land_readiness(&ready, Some("node-sync")),
            Ok(LandLaneTarget {
                lane_id: "node-sync".to_owned(),
                lane_title: "Sync worker".to_owned(),
                head_sha: "deadbeef".to_owned(),
            })
        );

        let no_sha_gate = BTreeMap::from([(
            "node-sync".to_owned(),
            v1::LaneGate {
                eligible: true,
                blocker_count: 0,
                head_sha: String::new(),
                ..Default::default()
            },
        )]);
        let missing_sha = StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            lane_gates: Arc::new(no_sha_gate),
            ..StoreSnapshot::default()
        };
        let err = plan_land_readiness(&missing_sha, Some("node-sync"))
            .expect_err("missing head SHA must never fall back to HEAD_248");
        assert!(err.contains("head commit SHA"));
    }

    #[test]
    fn followup_assignment_requires_real_owner_and_uses_real_finding_or_check() {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "node-sync".to_owned(),
            v1::PlanNode {
                id: "node-sync".to_owned(),
                title: Some("Sync worker".to_owned()),
                owner: "agent-sync".to_owned(),
                ..Default::default()
            },
        );
        let mut findings = BTreeMap::new();
        findings.insert(
            "finding-1".to_owned(),
            v1::Finding {
                r#ref: Some(v1::Ref {
                    kind: "finding".to_owned(),
                    id: "finding-1".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                lane_id: "node-sync".to_owned(),
                reviewed_sha: "cafebabe".to_owned(),
                kind: Some(v1::FollowUpKind::Invariant as i32),
                summary: "Guard empty snapshot cursor before replay".to_owned(),
                ..Default::default()
            },
        );

        let without_owner = StoreSnapshot {
            plan_nodes: Arc::new(nodes.clone()),
            findings: Arc::new(findings.clone()),
            ..StoreSnapshot::default()
        };
        assert!(
            build_followup_assignment(&without_owner, Some("node-sync"), Some("finding-1"), &[])
                .is_err(),
            "missing owner agent in snapshot.agents must disable assignment"
        );

        let mut agents = BTreeMap::new();
        agents.insert(
            "agent-sync".to_owned(),
            v1::Agent {
                title: "Sync worker".to_owned(),
                thread_id: "thread-sync".to_owned(),
                ..Default::default()
            },
        );
        let with_owner = StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            findings: Arc::new(findings),
            agents: Arc::new(agents),
            ..StoreSnapshot::default()
        };

        let assigned_finding =
            build_followup_assignment(&with_owner, Some("node-sync"), Some("finding-1"), &[])
                .expect("selected finding assigns cleanly");
        assert_eq!(assigned_finding.owner_agent_id, "agent-sync");
        assert_eq!(assigned_finding.thread_id, "thread-sync");
        assert!(
            assigned_finding
                .message
                .contains("Guard empty snapshot cursor before replay")
        );
        assert!(assigned_finding.message.contains("cafebabe"));
        assert!(!assigned_finding.message.contains("tests/replay.rs:184"));

        let failed_check = v1::PrCheck {
            name: "sync_cursor_monotonic".to_owned(),
            status: Some(v1::CheckStatus::Failure as i32),
            head_sha: "cafebabe".to_owned(),
            ..Default::default()
        };
        let assigned_check =
            build_followup_assignment(&with_owner, Some("node-sync"), None, &[failed_check])
                .expect("failing check assigns cleanly");
        assert!(assigned_check.message.contains("sync_cursor_monotonic"));
        assert!(!assigned_check.message.contains("tests/replay.rs:184"));
    }

    #[gpui::test]
    fn plan_canvas_uses_real_snapshot_edges_shared_camera_and_run_ready_toast(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            AppContext as _, Keystroke, Modifiers, PinchEvent, ScrollDelta, ScrollEvent,
            VisualContext as _, size,
        };

        use crate::RootView;
        use crate::views::shortcuts::register_keybindings;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "shadow", mission_id, false, cx)
        });
        session.update(cx, |s, cx| {
            s.set_tab(PanelTab::Plan, cx);
        });

        let (_root, main_vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut main_vcx = main_vcx.clone();
        main_vcx.simulate_resize(size(px(1440.0), px(900.0)));
        main_vcx.run_until_parked();
        let main_win_id = main_vcx.window_handle().window_id();

        // Real snapshot plan_edges and node.title are projected cleanly with zero intervening intersections.
        session.read_with(&main_vcx, |s, _| {
            assert!(
                !s.snapshot.plan_edges.is_empty(),
                "Seam A must project real snapshot.plan_edges"
            );
            let dag = layout_plan_dag_from_snapshot(&s.snapshot.plan_nodes, &s.snapshot.plan_edges);
            assert_eq!(dag.nodes.len(), s.snapshot.plan_nodes.len());
            assert_eq!(dag.edges.len(), s.snapshot.plan_edges.len());
            assert_dag_edges_clear_intervening_cards(&dag);
            for node in s.snapshot.plan_nodes.values() {
                assert!(
                    node.title.as_deref().is_some_and(|t| !t.is_empty()),
                    "plan node {} must carry real title",
                    node.id
                );
            }
        });

        let stage_pt = point(px(950.0), px(300.0));
        // Two-finger scroll pans the plan canvas without changing zoom.
        main_vcx.simulate_event(ScrollEvent {
            position: stage_pt,
            delta: ScrollDelta::Pixels(point(px(30.0), px(-20.0))),
            modifiers: Modifiers::none(),
            ..Default::default()
        });
        main_vcx.run_until_parked();
        let cam_after_pan = main_vcx.update(|_, cx| {
            let slot = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(main_win_id);
            assert!(slot.camera_custom);
            slot.camera
        });

        // Ctrl+scroll zooms around cursor within 0.15..=1.5.
        main_vcx.simulate_event(ScrollEvent {
            position: stage_pt,
            delta: ScrollDelta::Pixels(point(px(0.0), px(120.0))),
            modifiers: Modifiers::control(),
            ..Default::default()
        });
        main_vcx.run_until_parked();
        let cam_after_ctrl = main_vcx.update(|_, cx| {
            cx.default_global::<PlanCanvasRegistry>()
                .slot_mut(main_win_id)
                .camera
        });
        assert!(cam_after_ctrl.zoom > cam_after_pan.zoom && cam_after_ctrl.zoom <= CAMERA_ZOOM_MAX);

        // Trackpad pinch zooms around cursor within 0.15..=1.5.
        main_vcx.simulate_event(PinchEvent {
            position: stage_pt,
            delta: -0.2,
            ..Default::default()
        });
        main_vcx.run_until_parked();
        let cam_after_pinch = main_vcx.update(|_, cx| {
            cx.default_global::<PlanCanvasRegistry>()
                .slot_mut(main_win_id)
                .camera
        });
        assert!(
            cam_after_pinch.zoom < cam_after_ctrl.zoom && cam_after_pinch.zoom >= CAMERA_ZOOM_MIN
        );

        // Space+drag over canvas pans without opening an inline agent, and blur clears space_held.
        main_vcx.update(|window, cx| {
            let handle = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(main_win_id)
                .focus_handle
                .clone()
                .expect("plan focus handle");
            handle.focus(window, cx);
        });
        main_vcx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("space").expect("space"),
            is_held: false,
            prefer_character_input: false,
        });
        main_vcx.simulate_mouse_down(stage_pt, MouseButton::Left, Modifiers::none());
        main_vcx.simulate_mouse_move(
            point(stage_pt.x + px(40.0), stage_pt.y + px(25.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        main_vcx.simulate_mouse_up(
            point(stage_pt.x + px(40.0), stage_pt.y + px(25.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        main_vcx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("space").expect("space"),
        });
        main_vcx.run_until_parked();
        let cam_after_drag = main_vcx.update(|_, cx| {
            let slot = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(main_win_id);
            assert!(!slot.space_held);
            slot.camera
        });
        assert_ne!(cam_after_drag.pan, cam_after_pinch.pan);

        // Middle-mouse drag pans the plan canvas cleanly.
        main_vcx.simulate_mouse_down(stage_pt, MouseButton::Middle, Modifiers::none());
        main_vcx.simulate_mouse_move(
            point(stage_pt.x - px(50.0), stage_pt.y - px(20.0)),
            MouseButton::Middle,
            Modifiers::none(),
        );
        main_vcx.simulate_mouse_up(
            point(stage_pt.x - px(50.0), stage_pt.y - px(20.0)),
            MouseButton::Middle,
            Modifiers::none(),
        );
        main_vcx.run_until_parked();
        let cam_after_mid = main_vcx.update(|_, cx| {
            cx.default_global::<PlanCanvasRegistry>()
                .slot_mut(main_win_id)
                .camera
        });
        assert_ne!(cam_after_mid.pan, cam_after_drag.pan);

        // Run ready wired to session.run_ready_lanes produces toast feedback on receipts/errors.
        session.update(&mut main_vcx, |s, cx| {
            s.run_ready_lanes(Vec::new(), cx);
        });
        for _ in 0..8 {
            rt.block_on(async {
                tokio::task::yield_now().await;
            });
            main_vcx.run_until_parked();
            if !session.read_with(&main_vcx, |s, _| s.toasts.is_empty()) {
                break;
            }
        }
        session.read_with(&main_vcx, |s, _| {
            assert!(
                !s.toasts.is_empty(),
                "run_ready_lanes must surface receipt or error toast feedback"
            );
        });
    }

    #[gpui::test]
    fn plan_never_hardcodes_node_location_stream_conflict_without_real_file_locks(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
        use gpui::AppContext as _;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: "env-live-test".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let store = AkortStore::with_storage(
                connected.client.clone(),
                scope,
                Arc::new(MemoryDeviceStorage::new()),
            );
            (store, connected.shadow)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx)
        });

        let node = v1::PlanNode {
            id: "node-location-stream".to_owned(),
            title: Some("Custom stream".to_owned()),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            ..Default::default()
        };
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.plan_nodes = Arc::new(BTreeMap::from([(node.id.clone(), node.clone())]));
            s.snapshot = Arc::new(snap);
        });
        session.read_with(cx, |s, _| {
            assert_ne!(
                node_status(s, &node).label,
                "File conflict",
                "must not hardcode conflict on node-location-stream when file_locks is empty"
            );
        });

        // Real multi-holder file locks trigger conflicts dynamically on any lane ID.
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.plan_nodes = Arc::new(BTreeMap::from([
                (
                    "lane-alpha".to_owned(),
                    v1::PlanNode {
                        id: "lane-alpha".to_owned(),
                        title: Some("Alpha worker".to_owned()),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        revision: 4,
                        worktree_ref: Some(v1::Ref {
                            kind: "worktree".to_owned(),
                            id: "feat/alpha".to_owned(),
                            revision: 1,
                            environment_id: "repo-core".to_owned(),
                        }),
                        ..Default::default()
                    },
                ),
                (
                    "lane-beta".to_owned(),
                    v1::PlanNode {
                        id: "lane-beta".to_owned(),
                        title: Some("Beta worker".to_owned()),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        revision: 2,
                        ..Default::default()
                    },
                ),
            ]));
            snap.file_locks = Arc::new(BTreeMap::from([
                (
                    "lock-1".to_owned(),
                    v1::FileLock {
                        repo_id: "repo-core".to_owned(),
                        canonical_path: "src/engine.rs".to_owned(),
                        holder_lane_id: "lane-alpha".to_owned(),
                        ownership_version: 2,
                        ..Default::default()
                    },
                ),
                (
                    "lock-2".to_owned(),
                    v1::FileLock {
                        repo_id: "repo-core".to_owned(),
                        canonical_path: "src/engine.rs".to_owned(),
                        holder_lane_id: "lane-beta".to_owned(),
                        ownership_version: 2,
                        ..Default::default()
                    },
                ),
            ]));
            s.snapshot = Arc::new(snap);
        });

        session.read_with(cx, |s, _| {
            assert_eq!(plan_revision(&s.snapshot), 4);
            let alpha = s.snapshot.plan_nodes.get("lane-alpha").expect("alpha");
            assert_eq!(node_status(s, alpha).label, "File conflict");
            let rows = collect_ownership_locks(&s.snapshot);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].file, "src/engine.rs");
            assert_eq!(rows[0].repo, "repo-core");
            assert!(rows[0].conflict);
            assert!(rows[0].owner.contains("Alpha worker"));
            assert!(rows[0].owner.contains("Beta worker"));

            let worktrees = collect_worktree_rows(&s.snapshot);
            assert_eq!(worktrees.len(), 1);
            assert_eq!(worktrees[0].branch, "feat/alpha");
            assert_eq!(worktrees[0].status, "Conflict on src/engine.rs");

            // Clearing snapshot.file_locks immediately clears conflicts (F929: no stale view cache).
            let mut cleared = (*s.snapshot).clone();
            cleared.file_locks = Arc::new(BTreeMap::new());
            assert!(file_lock_conflicts(cleared.file_locks.values()).is_empty());
            assert!(!node_has_file_conflict(&cleared, "lane-alpha"));
            assert!(collect_ownership_locks(&cleared).is_empty());

            // Empty snapshot has zero locks, zero worktrees, revision 0, and zero Atlas strings.
            let empty = StoreSnapshot::default();
            assert_eq!(plan_revision(&empty), 0);
            assert!(collect_ownership_locks(&empty).is_empty());
            assert!(collect_worktree_rows(&empty).is_empty());
            assert!(!node_has_file_conflict(&empty, "node-location-stream"));
        });
    }

    #[test]
    fn plan_production_source_contains_no_atlas_or_hardcoded_lock_fixtures() {
        let src = include_str!("plan.rs");
        let prod = [
            src.split("#[cfg(test)]").next().unwrap_or(src),
            include_str!("plan/card.rs"),
            include_str!("plan/controls.rs"),
            include_str!("plan/findings.rs"),
            include_str!("plan/land.rs"),
            include_str!("plan/list.rs"),
            include_str!("plan/ownership.rs"),
            include_str!("plan/toolbar.rs"),
        ]
        .concat();
        for forbidden in [
            "shadow::atlas",
            "NODE_LOCATION_STREAM",
            "MILESTONE_01",
            "STREAM_RS",
            "Milestone 01",
            "M01 · 18 verified",
            "stream.rs",
            "Fallback marker",
            "atlas-app",
            "atlas-api",
            "CourierMap",
            "b21a4dc",
            "9f1c2e0",
            "7d3e5a2",
        ] {
            assert!(
                !prod.contains(forbidden),
                "production plan.rs must not contain {forbidden}"
            );
        }
    }
}
