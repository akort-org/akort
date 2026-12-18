//! PRs: linked pull requests, AI review guide, checks, follow-ups triage and Change Drawer.

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use akort_client::shadow::atlas::{CHECK_REPLAY_KEEPS_MARKER, HEAD_248, PR_193, PR_248, PR_251};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use parking_lot::Mutex;

use crate::components;
use crate::layout::{self, LayoutRects};
use crate::session::{DesktopSession, PrSubTab, ToastKind};
use crate::theme::{self, AgentState, Token};
use crate::v1;
use crate::views::popout::PopoutLocalState;

/// Window-local PR view state for detached PR pop-outs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrViewState {
    pub selected_pr_id: String,
    pub pr_sub_tab: PrSubTab,
    pub pr_diff_open: bool,
}

/// Which window's state PR handlers read and mutate; a pop-out never touches the main window's fields.
#[derive(Clone)]
pub enum PrInteractionTarget {
    MainWindow,
    Popout(Entity<PopoutLocalState>),
}

impl PrInteractionTarget {
    pub fn view(&self, session: &DesktopSession, cx: &App) -> PrViewState {
        match self {
            Self::MainWindow => PrViewState {
                selected_pr_id: session.selected_pr_id.clone(),
                pr_sub_tab: session.pr_sub_tab,
                pr_diff_open: session.pr_diff_open,
            },
            Self::Popout(local) => {
                let st = local.read(cx);
                PrViewState {
                    selected_pr_id: st.selected_pr_id.clone(),
                    pr_sub_tab: st.pr_sub_tab,
                    pr_diff_open: st.pr_diff_open,
                }
            }
        }
    }

    pub fn mission_id(&self, session: &DesktopSession, cx: &App) -> String {
        match self {
            Self::MainWindow => session.active_mission_id.clone(),
            Self::Popout(local) => local.read(cx).mission_id.clone(),
        }
    }

    pub fn update(
        &self,
        session: &mut DesktopSession,
        cx: &mut Context<DesktopSession>,
        mutate: impl FnOnce(&mut PrViewState),
    ) {
        match self {
            Self::MainWindow => {
                let mut view = PrViewState {
                    selected_pr_id: session.selected_pr_id.clone(),
                    pr_sub_tab: session.pr_sub_tab,
                    pr_diff_open: session.pr_diff_open,
                };
                mutate(&mut view);
                session.selected_pr_id = view.selected_pr_id;
                session.pr_sub_tab = view.pr_sub_tab;
                session.pr_diff_open = view.pr_diff_open;
                cx.notify();
            }
            Self::Popout(local) => {
                local.update(cx, |state, cx| {
                    let mut view = PrViewState {
                        selected_pr_id: state.selected_pr_id.clone(),
                        pr_sub_tab: state.pr_sub_tab,
                        pr_diff_open: state.pr_diff_open,
                    };
                    mutate(&mut view);
                    state.selected_pr_id = view.selected_pr_id;
                    state.pr_sub_tab = view.pr_sub_tab;
                    state.pr_diff_open = view.pr_diff_open;
                    cx.notify();
                });
            }
        }
    }
}

struct DiffLine {
    line_no: &'static str,
    prefix: &'static str,
    code: &'static str,
    selected: bool,
    kind: DiffKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    Context,
    Added,
    Removed,
}

const MAP_DIFF_LINES: [DiffLine; 10] = [
    DiffLine {
        line_no: "84",
        prefix: " ",
        code: "impl CourierMap {",
        selected: false,
        kind: DiffKind::Context,
    },
    DiffLine {
        line_no: "85",
        prefix: " ",
        code: "    pub fn apply_batch(&mut self, batch: PositionBatch) {",
        selected: false,
        kind: DiffKind::Context,
    },
    DiffLine {
        line_no: "86",
        prefix: "-",
        code: "        self.marker = batch.latest().map(Marker::from);",
        selected: false,
        kind: DiffKind::Removed,
    },
    DiffLine {
        line_no: "87",
        prefix: "+",
        code: "        if let Some(pos) = batch.ordered_latest(self.last_seq) {",
        selected: true,
        kind: DiffKind::Added,
    },
    DiffLine {
        line_no: "88",
        prefix: "+",
        code: "            self.last_seq = pos.seq;",
        selected: true,
        kind: DiffKind::Added,
    },
    DiffLine {
        line_no: "89",
        prefix: "+",
        code: "            self.marker = Some(Marker::from(pos));",
        selected: true,
        kind: DiffKind::Added,
    },
    DiffLine {
        line_no: "90",
        prefix: "+",
        code: "        } else if self.marker.is_none() {",
        selected: false,
        kind: DiffKind::Added,
    },
    DiffLine {
        line_no: "91",
        prefix: "+",
        code: "            self.marker = self.fallback_marker.clone();",
        selected: false,
        kind: DiffKind::Added,
    },
    DiffLine {
        line_no: "92",
        prefix: "+",
        code: "        }",
        selected: false,
        kind: DiffKind::Added,
    },
    DiffLine {
        line_no: "93",
        prefix: " ",
        code: "    }",
        selected: false,
        kind: DiffKind::Context,
    },
];

type PrGuideCache = HashMap<(String, String), (String, bool)>;
type LaneInspectionCache = HashMap<(String, String), (String, u64, u64)>;
type LaneGateCache = HashMap<(String, String), (String, u64)>;
type LaneAttestationCache = HashMap<(String, String), Option<v1::LaneAttestation>>;

fn fetched_lane_gates() -> &'static Mutex<LaneGateCache> {
    static STATE: OnceLock<Mutex<LaneGateCache>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fetched_pr_guides() -> &'static Mutex<PrGuideCache> {
    static STATE: OnceLock<Mutex<PrGuideCache>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lane_inspections() -> &'static Mutex<LaneAttestationCache> {
    static STATE: OnceLock<Mutex<LaneAttestationCache>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fetched_lane_inspections() -> &'static Mutex<LaneInspectionCache> {
    static STATE: OnceLock<Mutex<LaneInspectionCache>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn should_fetch_pr_guide(
    env_id: &str,
    pr_id: &str,
    head_sha: &str,
    has_guide: bool,
    is_stale: bool,
) -> bool {
    if pr_id.is_empty() || (has_guide && !is_stale) {
        return false;
    }
    let key = (env_id.to_owned(), pr_id.to_owned());
    fetched_pr_guides()
        .lock()
        .get(&key)
        .is_none_or(|cached| cached != &(head_sha.to_owned(), is_stale))
}

pub fn claim_pr_guide_fetch(env_id: &str, pr_id: &str, head_sha: &str, is_stale: bool) -> bool {
    if pr_id.is_empty() {
        return false;
    }
    let key = (env_id.to_owned(), pr_id.to_owned());
    let value = (head_sha.to_owned(), is_stale);
    let mut cache = fetched_pr_guides().lock();
    if cache.get(&key) == Some(&value) {
        return false;
    }
    cache.insert(key, value);
    true
}

pub fn release_pr_guide_fetch(env_id: &str, pr_id: &str, head_sha: &str, is_stale: bool) {
    let key = (env_id.to_owned(), pr_id.to_owned());
    let value = (head_sha.to_owned(), is_stale);
    let mut cache = fetched_pr_guides().lock();
    if cache.get(&key) == Some(&value) {
        cache.remove(&key);
    }
}

pub fn should_fetch_lane_inspection(
    env_id: &str,
    lane_id: &str,
    head_sha: &str,
    node_revision: u64,
    evidence_revision: u64,
) -> bool {
    if lane_id.is_empty() {
        return false;
    }
    let key = (env_id.to_owned(), lane_id.to_owned());
    let value = (head_sha.to_owned(), node_revision, evidence_revision);
    fetched_lane_inspections()
        .lock()
        .get(&key)
        .is_none_or(|cached| cached != &value)
}

pub fn claim_lane_inspection_fetch(
    env_id: &str,
    lane_id: &str,
    head_sha: &str,
    node_revision: u64,
    evidence_revision: u64,
) -> bool {
    if lane_id.is_empty() {
        return false;
    }
    let key = (env_id.to_owned(), lane_id.to_owned());
    let value = (head_sha.to_owned(), node_revision, evidence_revision);
    let mut fetched = fetched_lane_inspections().lock();
    if fetched.get(&key) == Some(&value) {
        return false;
    }
    fetched.insert(key, value);
    true
}

pub fn release_lane_inspection_fetch(
    env_id: &str,
    lane_id: &str,
    head_sha: &str,
    node_revision: u64,
    evidence_revision: u64,
) {
    let key = (env_id.to_owned(), lane_id.to_owned());
    let value = (head_sha.to_owned(), node_revision, evidence_revision);
    let mut fetched = fetched_lane_inspections().lock();
    if fetched.get(&key) == Some(&value) {
        fetched.remove(&key);
    }
}

pub fn cached_lane_attestation_for_env(env_id: &str, lane_id: &str) -> Option<v1::LaneAttestation> {
    lane_inspections()
        .lock()
        .get(&(env_id.to_owned(), lane_id.to_owned()))
        .cloned()
        .flatten()
}

pub fn record_lane_inspection_cache_for_tests(
    env_id: &str,
    lane_id: &str,
    attestation: Option<v1::LaneAttestation>,
) {
    lane_inspections()
        .lock()
        .insert((env_id.to_owned(), lane_id.to_owned()), attestation);
}

pub fn reset_prs_fetch_caches_for_tests() {
    fetched_pr_guides().lock().clear();
    fetched_lane_inspections().lock().clear();
    fetched_lane_gates().lock().clear();
    lane_inspections().lock().clear();
}

fn ensure_pr_guide_fetched(
    session: &DesktopSession,
    pr_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let env_id = session.snapshot.environment_id.clone();
    let pr_head = session
        .snapshot
        .prs
        .get(pr_id)
        .map(|pr| pr.head_sha.clone())
        .unwrap_or_default();
    let has_guide = !session.snapshot.pr_guide(pr_id).is_empty();
    let is_stale = session.is_pr_guide_stale(pr_id);
    if !should_fetch_pr_guide(&env_id, pr_id, &pr_head, has_guide, is_stale)
        || !claim_pr_guide_fetch(&env_id, pr_id, &pr_head, is_stale)
    {
        return;
    }
    let rpc = session.store.review_guide(pr_id);
    let handle = session.rt.spawn(rpc);
    let pr_key = pr_id.to_owned();
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(_)) => {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        _ => {
            release_pr_guide_fetch(&env_id, &pr_key, &pr_head, is_stale);
        }
    })
    .detach();
}

fn ensure_lane_inspection_fetched(
    session: &DesktopSession,
    lane_id: &str,
    head_sha: &str,
    cx: &mut Context<DesktopSession>,
) {
    if lane_id.is_empty() {
        return;
    }
    let env_id = session.snapshot.environment_id.clone();
    let (node_revision, evidence_revision) = session
        .snapshot
        .plan_nodes
        .get(lane_id)
        .map(|node| (node.revision, node.evidence_revision))
        .unwrap_or((0, 0));
    if !should_fetch_lane_inspection(&env_id, lane_id, head_sha, node_revision, evidence_revision)
        || !claim_lane_inspection_fetch(
            &env_id,
            lane_id,
            head_sha,
            node_revision,
            evidence_revision,
        )
    {
        return;
    }
    let rpc = session.store.lane_inspection(lane_id);
    let handle = session.rt.spawn(rpc);
    let lane_key = lane_id.to_owned();
    let head_key = head_sha.to_owned();
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(inspection)) => {
            lane_inspections()
                .lock()
                .insert((env_id.clone(), lane_key.clone()), inspection.attestation);
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        _ => {
            release_lane_inspection_fetch(
                &env_id,
                &lane_key,
                &head_key,
                node_revision,
                evidence_revision,
            );
        }
    })
    .detach();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedBeforeGreenEvidenceView {
    pub source_title: String,
    pub test_command: String,
    pub test_ids: Vec<String>,
    pub red_at_sha: String,
    pub red_exit_code: i32,
    pub red_output_digest: String,
    pub red_excerpt: String,
    pub green_at_sha: String,
    pub green_exit_code: i32,
    pub green_output_digest: String,
    pub green_excerpt: String,
    pub verified: bool,
    pub matches_pr_head: bool,
    pub tests_passed: Option<u64>,
    pub tests_failed: Option<u64>,
    pub diffstat: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrativeSectionView {
    pub title: String,
    pub summary: String,
    pub quote_location: Option<String>,
    pub has_witness: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReviewNarrativeView {
    pub pr_id: String,
    pub head_sha: String,
    pub stale: bool,
    pub sections: Vec<NarrativeSectionView>,
    pub witnesses: Vec<RedBeforeGreenEvidenceView>,
}

fn witness_matches_pr_head(green_at_sha: &str, pr_head_sha: &str) -> bool {
    let green = green_at_sha.trim();
    let head = pr_head_sha.trim();
    if green.is_empty() || head.is_empty() {
        return false;
    }
    green == head
        || (green.len() >= 7 && head.starts_with(green))
        || (head.len() >= 7 && green.starts_with(head))
}

fn project_witness(
    source_title: String,
    witness: &v1::RedBeforeGreen,
    pr_head_sha: &str,
) -> RedBeforeGreenEvidenceView {
    RedBeforeGreenEvidenceView {
        source_title,
        test_command: witness.test_command.clone(),
        test_ids: witness.test_ids.clone(),
        red_at_sha: witness.red_at_sha.clone(),
        red_exit_code: witness.red_exit_code,
        red_output_digest: witness.red_output_digest.clone(),
        red_excerpt: witness.red_excerpt.clone(),
        green_at_sha: witness.green_at_sha.clone(),
        green_exit_code: witness.green_exit_code,
        green_output_digest: witness.green_output_digest.clone(),
        green_excerpt: witness.green_excerpt.clone(),
        verified: witness.red_exit_code != 0
            && witness.green_exit_code == 0
            && !witness.test_command.trim().is_empty()
            && !witness.red_at_sha.trim().is_empty()
            && !witness.green_at_sha.trim().is_empty(),
        matches_pr_head: witness_matches_pr_head(&witness.green_at_sha, pr_head_sha),
        tests_passed: None,
        tests_failed: None,
        diffstat: None,
    }
}

fn quote_location(quote: &v1::CodeQuote) -> Option<String> {
    let path = quote.path.trim();
    if path.is_empty() {
        return None;
    }
    if quote.start_line == 0 {
        return Some(path.to_owned());
    }
    if quote.end_line > quote.start_line {
        Some(format!("{path}:{}-{}", quote.start_line, quote.end_line))
    } else {
        Some(format!("{path}:{}", quote.start_line))
    }
}

pub fn project_pr_review_narrative(
    snapshot: &akort_client::StoreSnapshot,
    pr: Option<&v1::PullRequest>,
    pr_id: &str,
    attestation: Option<&v1::LaneAttestation>,
) -> PrReviewNarrativeView {
    let pr_head_sha = pr.map(|p| p.head_sha.as_str()).unwrap_or("");
    let mut sections = Vec::new();
    let mut witnesses = Vec::new();

    for entry in snapshot.pr_guide(pr_id) {
        sections.push(NarrativeSectionView {
            title: entry.title.clone(),
            summary: entry.summary.clone(),
            quote_location: entry.quote.as_ref().and_then(quote_location),
            has_witness: entry.red_before_green.is_some(),
        });
        if let Some(witness) = entry.red_before_green.as_ref() {
            witnesses.push(project_witness(entry.title.clone(), witness, pr_head_sha));
        }
    }

    if let Some(attestation) = attestation {
        let stats = Some((attestation.tests_passed, attestation.tests_failed));
        let diffstat =
            (!attestation.diffstat.trim().is_empty()).then(|| attestation.diffstat.clone());
        if let Some(witness) = attestation.red_before_green.as_ref() {
            let matching_idx = witnesses.iter().position(|w| {
                w.test_command == witness.test_command
                    && w.red_at_sha == witness.red_at_sha
                    && w.green_at_sha == witness.green_at_sha
            });
            if let Some(idx) = matching_idx {
                witnesses[idx].tests_passed = stats.map(|(passed, _)| passed);
                witnesses[idx].tests_failed = stats.map(|(_, failed)| failed);
                witnesses[idx].diffstat = diffstat.clone();
            } else {
                let mut projected =
                    project_witness("Lane attestation".to_owned(), witness, pr_head_sha);
                projected.tests_passed = stats.map(|(passed, _)| passed);
                projected.tests_failed = stats.map(|(_, failed)| failed);
                projected.diffstat = diffstat.clone();
                witnesses.push(projected);
            }
        }
    }

    PrReviewNarrativeView {
        pr_id: pr_id.to_owned(),
        head_sha: pr_head_sha.to_owned(),
        stale: snapshot.is_pr_guide_stale(pr_id),
        sections,
        witnesses,
    }
}

fn ensure_lane_gate_fetched(
    session: &DesktopSession,
    lane_id: &str,
    head_sha: &str,
    cx: &mut Context<DesktopSession>,
) {
    if lane_id.is_empty() || session.snapshot.lane_gates.contains_key(lane_id) {
        return;
    }
    let env_id = session.snapshot.environment_id.clone();
    let node_revision = session
        .snapshot
        .plan_nodes
        .get(lane_id)
        .map(|node| node.revision)
        .unwrap_or(0);
    let key = (env_id.clone(), lane_id.to_owned());
    let value = (head_sha.to_owned(), node_revision);
    {
        let mut cache = fetched_lane_gates().lock();
        if cache.get(&key) == Some(&value) {
            return;
        }
        cache.insert(key, value.clone());
    }
    let rpc = session.store.lane_gate(lane_id);
    let handle = session.rt.spawn(rpc);
    let lane_key = lane_id.to_owned();
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(_)) => {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        _ => {
            let mut cache = fetched_lane_gates().lock();
            let key = (env_id, lane_key);
            if cache.get(&key) == Some(&value) {
                cache.remove(&key);
            }
        }
    })
    .detach();
}

pub fn fallback_narrative_copy(is_shadow: bool) -> &'static str {
    if is_shadow {
        "Guards out-of-order GPS batches with last_seq in CourierMap::apply_batch, preserves the fallback marker across reconnects, adds stream backoff in stream.rs, and wires PositionEvent into ios/CourierMap.swift with 8 route replay fixtures."
    } else {
        "No review guide generated yet for this PR. Click Generate guide to summarize changes and project witness evidence."
    }
}

pub fn pr_selector_items(
    snapshot: &akort_client::StoreSnapshot,
    is_shadow: bool,
) -> Vec<(String, String)> {
    let live_prs: Vec<(String, String)> = snapshot
        .prs
        .iter()
        .map(|(id, pr)| {
            let label = if pr.number > 0 {
                format!("#{} {}", pr.number, pr.branch)
            } else {
                id.clone()
            };
            (id.clone(), label)
        })
        .collect();
    if live_prs.is_empty() && is_shadow {
        vec![
            (PR_248.to_owned(), "atlas-app #248".to_owned()),
            (PR_193.to_owned(), "#193 Map tiles".to_owned()),
            (PR_251.to_owned(), "#251 Offline banner".to_owned()),
        ]
    } else {
        live_prs
    }
}

pub fn can_generate_guide(
    pr: Option<&v1::PullRequest>,
    is_shadow: bool,
) -> Option<(String, String)> {
    let pr_id = pr
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty());
    let head_sha = pr.map(|p| p.head_sha.clone()).filter(|sha| !sha.is_empty());
    match (pr_id, head_sha) {
        (Some(id), Some(head)) => Some((id, head)),
        (_, _) if is_shadow => Some((PR_248.to_owned(), HEAD_248.to_owned())),
        _ => None,
    }
}

/// Fills `layout.panel` (36px toolbar + PR header, sub-tab body, Change Drawer and action strip).
pub fn render_prs(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_prs_for_target(session, layout, &PrInteractionTarget::MainWindow, cx)
}

/// Renders PRs against `target` so a detached pop-out keeps its own PR selection and sub-tab state.
pub fn render_prs_for_target(
    session: &DesktopSession,
    layout: &LayoutRects,
    target: &PrInteractionTarget,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let view = target.view(session, cx);
    let selected = selected_pr(session, &view.selected_pr_id);
    let selected_pr_id = selected
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.id.clone())
        .unwrap_or_else(|| view.selected_pr_id.clone());
    if !selected_pr_id.is_empty() {
        ensure_pr_guide_fetched(session, &selected_pr_id, cx);
    }
    let lane_id = selected.and_then(|pr| resolve_pr_lane_id(&session.snapshot, pr));
    let selected_head = selected.map(|pr| pr.head_sha.clone()).unwrap_or_default();
    if let Some(ref bound_lane) = lane_id {
        ensure_lane_gate_fetched(session, bound_lane, &selected_head, cx);
        ensure_lane_inspection_fetched(session, bound_lane, &selected_head, cx);
    }
    let drawer_open = view.pr_diff_open || view.pr_sub_tab == PrSubTab::Changes;

    let body = match view.pr_sub_tab {
        PrSubTab::Overview => render_ai_review_guide(
            session,
            selected,
            &selected_pr_id,
            lane_id.as_deref(),
            target,
            bump,
            cx,
        ),
        PrSubTab::Checks => render_checks(session, selected, lane_id.as_deref(), bump, cx),
        PrSubTab::Threads => render_threads(selected, bump),
        PrSubTab::Changes => render_changes_list(session, target, bump, cx),
        PrSubTab::Guide => render_pr_follow_ups(session, lane_id.as_deref(), bump, cx),
    };

    let mut content = div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .overflow_hidden()
        .child(render_pr_header(
            session,
            selected,
            lane_id.as_deref(),
            &view,
            target,
            bump,
            cx,
        ))
        .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(body));

    if drawer_open {
        content = content.child(render_change_drawer(session, selected, target, bump, cx));
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(render_toolbar(session, selected, &view, target, bump, cx))
        .child(content)
        .child(render_action_strip(
            session,
            selected,
            lane_id.as_deref(),
            &view.selected_pr_id,
            drawer_open,
            bump,
            cx,
        ))
        .into_any_element()
}

fn render_toolbar(
    session: &DesktopSession,
    selected: Option<&v1::PullRequest>,
    view: &PrViewState,
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let is_shadow = session.is_shadow();
    let raw_linked_count = session
        .snapshot
        .prs
        .values()
        .filter(|pr| !pr.lane_id.is_empty())
        .count();
    let linked_count = if is_shadow {
        raw_linked_count.max(3)
    } else {
        raw_linked_count
    };
    let raw_repo_count = session
        .snapshot
        .prs
        .values()
        .map(|pr| pr.repo_id.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let repo_count = if is_shadow {
        raw_repo_count.max(2)
    } else {
        raw_repo_count
    };

    let selector_items = pr_selector_items(&session.snapshot, is_shadow);
    let mut selectors = div().flex().flex_row().items_center().gap(px(4.0));
    if selector_items.is_empty() {
        selectors = selectors.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "No linked PRs",
        ));
    }
    for (idx, (id, label)) in selector_items.into_iter().enumerate() {
        let active = view.selected_pr_id == id;
        let pr_id = id;
        let select_target = target.clone();
        selectors = selectors.child(
            components::pill_chip(label, active)
                .id(("pr-selector", idx))
                .cursor_pointer()
                .on_click(cx.listener(move |session, _, _, cx| {
                    let next_id = pr_id.clone();
                    select_target.update(session, cx, |v| {
                        v.selected_pr_id = next_id;
                    });
                })),
        );
    }

    let watch_pr_id = selected
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.id.clone())
        .unwrap_or_else(|| view.selected_pr_id.clone());
    let watched = selected.is_some_and(|p| p.watched);

    let watch_pill = div()
        .id("pr-watch-toggle")
        .flex()
        .items_center()
        .h(px(24.0))
        .px(px(9.0))
        .rounded_full()
        .bg(if watched {
            theme::STATUS_POSITIVE
        } else {
            theme::PANEL
        })
        .border_1()
        .border_color(if watched {
            AgentState::Running.color()
        } else {
            theme::CARD_EDGE
        })
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .text_color(if watched {
            AgentState::Running.color()
        } else {
            theme::MUTED
        })
        .cursor_pointer()
        .tooltip(components::text_tooltip(if watched {
            "Stop watching this PR"
        } else {
            "Watch this PR for CI and review updates"
        }))
        .child(if watched { "Unwatch PR" } else { "Watch PR" })
        .on_click(cx.listener(move |session, _, _, cx| {
            if watch_pr_id.is_empty() {
                session.push_toast(
                    ToastKind::Error,
                    "No pull request selected",
                    None,
                    None,
                    None,
                    None,
                    cx,
                );
            } else {
                session.toggle_watch_pr(&watch_pr_id, cx);
            }
        }));

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(layout::PANEL_TOOLBAR_H))
        .px(px(12.0))
        .gap(px(8.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::INK,
                        format!("{linked_count} linked PRs / {repo_count} repositories"),
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .child(selectors),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(watch_pill),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_pr_header(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    lane_id: Option<&str>,
    view: &PrViewState,
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let is_shadow = session.is_shadow();
    let pr_id = pr
        .and_then(|p| p.r#ref.as_ref())
        .map_or(view.selected_pr_id.as_str(), |r| r.id.as_str());
    let title = pr_title(pr_id, pr, is_shadow);
    let branch_line = match (pr, is_shadow) {
        (Some(p), _) => format!("{} → {}", p.branch, p.base),
        (None, true) => "feat/live-map → main".to_owned(),
        (None, false) => "head pending".to_owned(),
    };
    let head_sha = match (pr, is_shadow) {
        (Some(p), _) => p.head_sha.as_str(),
        (None, true) => HEAD_248,
        (None, false) => "pending",
    };
    let untriaged = pr_untriaged_count(session, lane_id);

    let sub_tabs = [
        (PrSubTab::Overview, "AI review guide".to_owned()),
        (PrSubTab::Checks, "Checks 8".to_owned()),
        (PrSubTab::Threads, "Threads 2".to_owned()),
        (PrSubTab::Changes, "Changes 4".to_owned()),
        (PrSubTab::Guide, format!("Follow-ups {untriaged}")),
    ];

    let mut tab_row = div().flex().flex_row().items_center().gap(px(6.0));
    for (tab, label) in sub_tabs {
        let active = view.pr_sub_tab == tab;
        let tab_target = target.clone();
        tab_row = tab_row.child(
            components::pill_chip(label, active)
                .id(("pr-subtab", tab as usize))
                .cursor_pointer()
                .on_click(cx.listener(move |session, _, _, cx| {
                    tab_target.update(session, cx, |v| {
                        v.pr_sub_tab = tab;
                        v.pr_diff_open = tab == PrSubTab::Changes;
                    });
                })),
        );
    }

    let lane_label = lane_id
        .and_then(|id| session.snapshot.plan_nodes.get(id))
        .and_then(|n| n.title.as_deref())
        .filter(|t| !t.is_empty())
        .or(lane_id);

    let mut meta_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::ACCENT,
            branch_line,
        ))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            if head_sha.is_empty() {
                "head pending".to_owned()
            } else {
                format!("head {head_sha}")
            },
        ))
        .when(pr.is_some() || is_shadow, |row| {
            row.child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                "4 files · +84 −12",
            ))
        });
    if let Some(lane) = lane_label {
        meta_row = meta_row.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            format!("lane {lane}"),
        ));
    }

    div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(10.0))
        .px(px(16.0))
        .py(px(12.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    components::text(theme::size::HEADING + bump, theme::INK, title)
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .bg(theme::STATUS_POSITIVE)
                        .font_family(theme::FONT_MONO)
                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                        .text_color(AgentState::Running.color())
                        .child(if is_shadow {
                            "Route replay · 2/3 · Pass"
                        } else {
                            "Witness gate"
                        }),
                ),
        )
        .child(meta_row)
        .child(tab_row)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_ai_review_guide(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    pr_id: &str,
    lane_id: Option<&str>,
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let is_shadow = session.is_shadow();
    let head = match (pr, is_shadow) {
        (Some(p), _) => p.head_sha.as_str(),
        (None, true) => HEAD_248,
        (None, false) => "",
    };
    let branch = match (pr, is_shadow) {
        (Some(p), _) => p.branch.as_str(),
        (None, true) => "feat/live-map",
        (None, false) => "no branch",
    };
    let untriaged = pr_untriaged_count(session, lane_id);
    let attestation = lane_id
        .and_then(|id| cached_lane_attestation_for_env(&session.snapshot.environment_id, id));
    let narrative = project_pr_review_narrative(&session.snapshot, pr, pr_id, attestation.as_ref());

    let mut section_rows = div().flex().flex_col().gap(px(8.0));
    for section in &narrative.sections {
        section_rows = section_rows.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::INK,
                            section.title.clone(),
                        ))
                        .when(section.has_witness, |row| {
                            row.child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(theme::STATUS_POSITIVE)
                                    .font_family(theme::FONT_MONO)
                                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                    .text_color(AgentState::Running.color())
                                    .child("Witness"),
                            )
                        }),
                )
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    section.summary.clone(),
                ))
                .when_some(section.quote_location.clone(), |col, loc| {
                    col.child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::ACCENT,
                        loc,
                    ))
                }),
        );
    }

    let mut witness_section = div().flex().flex_col().gap(px(8.0));
    if narrative.witnesses.is_empty() {
        witness_section = witness_section.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "No red_before_green witness attached yet for this head.",
        ));
    } else {
        for (idx, witness) in narrative.witnesses.iter().enumerate() {
            let witness_badge = |label: &'static str, bg: Token, fg: Token| {
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(bg)
                    .font_family(theme::FONT_MONO)
                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                    .text_color(fg)
                    .child(label)
            };
            let mut test_id_pills = div().flex().flex_row().items_center().gap(px(4.0));
            for test_id in &witness.test_ids {
                test_id_pills = test_id_pills.child(
                    div()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(theme::RAISED)
                        .font_family(theme::FONT_MONO)
                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                        .text_color(theme::MUTED)
                        .child(test_id.clone()),
                );
            }

            let red_box =
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme::STATUS_RED)
                    .border_1()
                    .border_color(AgentState::Failed.color())
                    .child(div().flex().flex_row().items_center().gap(px(6.0)).child(
                        components::mono(
                            theme::size::MONO_COUNTER + bump,
                            AgentState::Failed.color(),
                            format!(
                                "Red · {} · exit {}",
                                witness.red_at_sha, witness.red_exit_code
                            ),
                        ),
                    ))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::TERTIARY,
                        format!("digest {}", witness.red_output_digest),
                    ))
                    .child(
                        div()
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(theme::BG)
                            .font_family(theme::FONT_MONO)
                            .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                            .text_color(AgentState::Failed.color())
                            .child(witness.red_excerpt.clone()),
                    );

            let green_box =
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme::STATUS_POSITIVE)
                    .border_1()
                    .border_color(AgentState::Running.color())
                    .child(div().flex().flex_row().items_center().gap(px(6.0)).child(
                        components::mono(
                            theme::size::MONO_COUNTER + bump,
                            AgentState::Running.color(),
                            format!(
                                "Green · {} · exit {}",
                                witness.green_at_sha, witness.green_exit_code
                            ),
                        ),
                    ))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::TERTIARY,
                        format!("digest {}", witness.green_output_digest),
                    ))
                    .child(
                        div()
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(theme::BG)
                            .font_family(theme::FONT_MONO)
                            .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                            .text_color(AgentState::Running.color())
                            .child(witness.green_excerpt.clone()),
                    );

            let mut stats_row = div().flex().flex_row().items_center().gap(px(8.0));
            if let (Some(passed), Some(failed)) = (witness.tests_passed, witness.tests_failed) {
                stats_row = stats_row
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        AgentState::Running.color(),
                        format!("tests {passed} passed · {failed} failed"),
                    ))
                    .when_some(witness.diffstat.clone(), |row, diffstat| {
                        row.child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            diffstat,
                        ))
                    });
            }

            let witness_card = div()
                .id(("pr-witness", idx))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(theme::BG)
                .border_1()
                .border_color(theme::LINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(components::text(
                                    theme::size::CHROME_SMALL + bump,
                                    theme::INK,
                                    witness.source_title.clone(),
                                ))
                                .child(witness_badge(
                                    if witness.verified {
                                        "Verified"
                                    } else {
                                        "Unverified"
                                    },
                                    if witness.verified {
                                        theme::STATUS_POSITIVE
                                    } else {
                                        theme::STATUS_WARN
                                    },
                                    if witness.verified {
                                        AgentState::Running.color()
                                    } else {
                                        AgentState::NeedsYou.color()
                                    },
                                ))
                                .child(witness_badge(
                                    if witness.matches_pr_head {
                                        "Matches PR head"
                                    } else {
                                        "Different head"
                                    },
                                    if witness.matches_pr_head {
                                        theme::STATUS_BLUE
                                    } else {
                                        theme::STATUS_WARN
                                    },
                                    if witness.matches_pr_head {
                                        AgentState::Waiting.color()
                                    } else {
                                        AgentState::NeedsYou.color()
                                    },
                                )),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::ACCENT,
                            witness.test_command.clone(),
                        )),
                )
                .when(!witness.test_ids.is_empty(), |card| {
                    card.child(test_id_pills)
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.0))
                        .child(red_box)
                        .child(green_box),
                )
                .when(
                    witness.tests_passed.is_some() || witness.diffstat.is_some(),
                    |card| card.child(stats_row),
                );
            witness_section = witness_section.child(witness_card);
        }
    }

    let stale_badge = div()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .bg(theme::STATUS_WARN)
        .font_family(theme::FONT_MONO)
        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
        .text_color(AgentState::NeedsYou.color())
        .child("Stale");

    let refresh_pr_id = pr_id.to_owned();
    let refresh_control: AnyElement = if pr_id.is_empty() {
        components::disabled_cta(
            "pr-guide-refresh-disabled",
            "Refresh guide",
            "Missing PR reference",
        )
        .h(px(24.0))
        .px(px(8.0))
        .into_any_element()
    } else {
        components::secondary_button("pr-guide-refresh", "Refresh guide")
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |session, _, _, cx| {
                session.refresh_pr_guide(&refresh_pr_id, cx);
            }))
            .into_any_element()
    };
    let generate_target = can_generate_guide(pr, is_shadow);
    let generate_control: AnyElement = match generate_target {
        Some((generate_pr_id, generate_head)) => {
            components::secondary_button("pr-guide-generate", "Generate guide")
                .h(px(24.0))
                .px(px(8.0))
                .on_click(cx.listener(move |session, _, _, cx| {
                    session.generate_pr_guide(&generate_pr_id, &generate_head, cx);
                }))
                .into_any_element()
        }
        None => components::disabled_cta(
            "pr-guide-generate-disabled",
            "Generate guide",
            "Missing PR head commit SHA",
        )
        .h(px(24.0))
        .px(px(8.0))
        .into_any_element(),
    };
    let guide_actions = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(refresh_control)
        .child(generate_control);

    let mut narrative_body = div().flex().flex_col().gap(px(8.0));
    if !narrative.sections.is_empty() {
        narrative_body = narrative_body.child(section_rows);
    } else {
        narrative_body = narrative_body.child(components::text(
            theme::size::CHROME + bump,
            theme::BODY,
            fallback_narrative_copy(is_shadow),
        ));
    }

    let narrative_card = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::section_label("AI REVIEW NARRATIVE"))
                        .when(narrative.stale, |row| row.child(stale_badge)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            format!("{branch} · head {head}"),
                        ))
                        .child(guide_actions),
                ),
        )
        .child(narrative_body)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .pt(px(6.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .child(components::section_label("Witness & Red-Before-Green Evidence"))
                .child(witness_section),
        )
        .when(!narrative.witnesses.is_empty(), |card| {
            card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .pt(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(theme::RAISED)
                                    .font_family(theme::FONT_MONO)
                                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                    .text_color(theme::ACCENT)
                                    .child("Gate"),
                            )
                            .child(components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::MUTED,
                                if is_shadow {
                                    format!(
                                        "{} red-before-green witness{} attached; route replay passed 2/3 reviews; {untriaged} review follow-ups require triage before landing.",
                                        narrative.witnesses.len(),
                                        if narrative.witnesses.len() == 1 { "" } else { "es" }
                                    )
                                } else {
                                    format!(
                                        "{} red-before-green witness{} attached; {untriaged} review follow-up{} require triage before landing.",
                                        narrative.witnesses.len(),
                                        if narrative.witnesses.len() == 1 { "" } else { "es" },
                                        if untriaged == 1 { "" } else { "s" }
                                    )
                                },
                            )),
                    ),
            )
        })
        .when(narrative.witnesses.is_empty(), |card| {
            card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .pt(px(2.0))
                    .child(
                        div()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(theme::RAISED)
                            .font_family(theme::FONT_MONO)
                            .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                            .text_color(theme::ACCENT)
                            .child("Gate"),
                    )
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        if is_shadow {
                            format!(
                                "Route replay passed 2/3 reviews; {untriaged} review follow-ups require triage before landing."
                            )
                        } else {
                            format!(
                                "No red-before-green witness attached; {untriaged} review follow-up{} require triage before landing.",
                                if untriaged == 1 { "" } else { "s" }
                            )
                        },
                    )),
            )
        });

    let failed_ci_card = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(theme::STATUS_RED)
        .border_1()
        .border_color(AgentState::Failed.color())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(theme::BG)
                                .font_family(theme::FONT_MONO)
                                .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AgentState::Failed.color())
                                .child(components::icon(
                                    AgentState::Failed.icon_name(),
                                    12.0,
                                    AgentState::Failed.color(),
                                ))
                                .child("Failed CI"),
                        )
                        .child(
                            components::mono(
                                theme::size::MONO_LOG + bump,
                                theme::INK,
                                CHECK_REPLAY_KEEPS_MARKER,
                            )
                            .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    AgentState::Failed.color(),
                    "7/8 passed · tests/replay.rs:184",
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(10.0))
                .rounded(px(6.0))
                .bg(theme::BG)
                .border_1()
                .border_color(theme::LINE)
                .child(components::mono(
                    theme::size::MONO_LOG + bump,
                    AgentState::Running.color(),
                    "Expected: Some(Marker { lat: 37.7749, lng: -122.4194, fallback: true })",
                ))
                .child(components::mono(
                    theme::size::MONO_LOG + bump,
                    AgentState::Failed.color(),
                    "Received: None (marker cleared when out-of-order seq 41 < last_seq 42)",
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    "Blocks Merge queue and Land Lane until replay_keeps_marker passes.",
                ))
                .child(
                    components::secondary_button("pr-overview-view-checks", "View checks (8)")
                        .h(px(24.0))
                        .px(px(8.0))
                        .on_click(cx.listener({
                            let checks_target = target.clone();
                            move |session, _, _, cx| {
                                checks_target.update(session, cx, |v| {
                                    v.pr_sub_tab = PrSubTab::Checks;
                                });
                            }
                        })),
                ),
        );

    let threads_preview = [
        (
            "src/delivery/map.rs:87-89",
            "Open · 2 comments",
            "Confirm ordered_latest preserves the previous marker when an older GPS batch arrives after reconnect.",
        ),
        (
            "tests/replay.rs:184",
            "Open · 1 comment",
            "replay_keeps_marker asserts non-empty marker after out-of-order replay batch.",
        ),
    ];

    let mut thread_cards = div().flex().flex_col().gap(px(6.0));
    for (idx, (loc, meta, summary)) in threads_preview.into_iter().enumerate() {
        thread_cards = thread_cards.child(
            div()
                .id(("pr-overview-thread", idx))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .on_click(cx.listener({
                    let threads_target = target.clone();
                    move |session, _, _, cx| {
                        threads_target.update(session, cx, |v| {
                            v.pr_sub_tab = PrSubTab::Threads;
                        });
                    }
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::mono(
                            theme::size::MONO_LOG + bump,
                            theme::ACCENT,
                            loc,
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            meta,
                        )),
                )
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    summary,
                )),
        );
    }

    let mut scroll = div()
        .id("pr-overview-scroll")
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(12.0))
        .overflow_y_scroll()
        .child(narrative_card);
    if is_shadow {
        scroll = scroll.child(failed_ci_card).child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(components::section_label("UNRESOLVED THREADS (2)"))
                .child(thread_cards),
        );
    } else if let Some(p) = pr {
        scroll = scroll.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::section_label("REVIEW THREADS"))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    format!(
                        "{} unresolved review thread{} on this PR.",
                        p.unresolved_count,
                        if p.unresolved_count == 1 { "" } else { "s" }
                    ),
                ))
                .child(
                    components::secondary_button("pr-overview-view-threads", "View threads")
                        .h(px(24.0))
                        .px(px(8.0))
                        .on_click(cx.listener({
                            let threads_target = target.clone();
                            move |session, _, _, cx| {
                                threads_target.update(session, cx, |v| {
                                    v.pr_sub_tab = PrSubTab::Threads;
                                });
                            }
                        })),
                ),
        );
    }
    scroll.into_any_element()
}

fn render_checks(
    session: &DesktopSession,
    _pr: Option<&v1::PullRequest>,
    lane_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let owner_agent = resolve_pr_owner_agent(&session.snapshot, lane_id);
    let owner_label = owner_agent
        .as_deref()
        .and_then(|id| session.agent(id))
        .map(|a| a.title.clone());
    let checks = [
        ("build", true, "14s"),
        ("clippy", true, "19s"),
        ("fmt", true, "3s"),
        ("unit", true, "22s"),
        ("integration", true, "41s"),
        (CHECK_REPLAY_KEEPS_MARKER, false, "tests/replay.rs:184"),
        ("android", true, "1m 12s"),
        ("ios", true, "1m 28s"),
    ];

    let mut rows = div().flex().flex_col().gap(px(6.0));
    for (name, passed, detail) in checks {
        let target_agent = owner_agent.clone();
        let target_label = owner_label.clone();
        rows = rows.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(if passed {
                    theme::PANEL
                } else {
                    theme::STATUS_RED
                })
                .border_1()
                .border_color(if passed {
                    theme::CARD_EDGE
                } else {
                    AgentState::Failed.color()
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::icon(
                            if passed { "check" } else { "x" },
                            13.0,
                            if passed {
                                AgentState::Running.color()
                            } else {
                                AgentState::Failed.color()
                            },
                        ))
                        .child(components::mono(
                            theme::size::MONO_LOG + bump,
                            theme::INK,
                            name,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            if passed {
                                theme::TERTIARY
                            } else {
                                AgentState::Failed.color()
                            },
                            detail,
                        ))
                        .when(!passed, |row| {
                            if let (Some(agent_id), Some(label)) = (target_agent, target_label) {
                                row.child(
                                    components::secondary_button(
                                        "pr-check-send-map",
                                        format!("Send to {label}"),
                                    )
                                    .h(px(24.0))
                                    .px(px(8.0))
                                    .on_click(cx.listener(
                                        move |session, _, _, cx| {
                                            open_pr_owner_or_toast(
                                                session,
                                                Some(agent_id.as_str()),
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            } else {
                                row.child(
                                    components::disabled_cta(
                                        "pr-check-send-disabled",
                                        "Send to owner",
                                        "No live owner assigned to this lane",
                                    )
                                    .h(px(24.0))
                                    .px(px(8.0)),
                                )
                            }
                        }),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("CHECKS · 7 of 8 passed"))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    AgentState::Failed.color(),
                    "1 failed · replay_keeps_marker",
                )),
        )
        .child(rows)
        .into_any_element()
}

fn render_threads(_pr: Option<&v1::PullRequest>, bump: f32) -> AnyElement {
    let threads = [
        (
            "src/delivery/map.rs:87-89",
            "Open · 2 comments",
            "Confirm ordered_latest preserves the previous marker when an older GPS batch arrives after reconnect.",
        ),
        (
            "tests/replay.rs:184",
            "Open · 1 comment",
            "replay_keeps_marker asserts non-empty marker after out-of-order replay batch.",
        ),
    ];

    let mut list = div().flex().flex_col().gap(px(8.0));
    for (loc, meta, summary) in threads {
        list = list.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::mono(
                            theme::size::MONO_LOG + bump,
                            theme::ACCENT,
                            loc,
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            meta,
                        )),
                )
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    summary,
                )),
        );
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(10.0))
        .child(components::section_label("REVIEW THREADS (2)"))
        .child(list)
        .into_any_element()
}

fn render_changes_list(
    _session: &DesktopSession,
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let files = [
        ("src/delivery/map.rs", "+14 −3"),
        ("tests/replay.rs", "+41 −0"),
        ("src/location/stream.rs", "+21 −7"),
        ("ios/CourierMap.swift", "+8 −2"),
    ];

    let mut list = div().flex().flex_col().gap(px(6.0));
    for (idx, (path, stat)) in files.into_iter().enumerate() {
        list = list.child(
            div()
                .id(("pr-change-file", idx))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .on_click(cx.listener({
                    let diff_target = target.clone();
                    move |session, _, _, cx| {
                        diff_target.update(session, cx, |v| {
                            v.pr_diff_open = true;
                        });
                    }
                }))
                .child(components::mono(
                    theme::size::MONO_LOG + bump,
                    theme::INK,
                    path,
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    stat,
                )),
        );
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(10.0))
        .child(components::section_label("CHANGED FILES (4)"))
        .child(list)
        .into_any_element()
}

fn render_pr_follow_ups(
    session: &DesktopSession,
    lane_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let follow_ups: Vec<&v1::Finding> = session
        .snapshot
        .findings
        .values()
        .filter(|f| {
            f.kind.is_some() && lane_id.is_none_or(|id| f.lane_id.is_empty() || f.lane_id == id)
        })
        .collect();
    let untriaged = pr_untriaged_count(session, lane_id);

    let mut list = div().flex().flex_col().gap(px(8.0));
    for finding in follow_ups {
        let id = finding
            .r#ref
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        let confirmed = finding
            .disposition
            .and_then(|d| v1::TriageDisposition::try_from(d).ok());
        let pending = session.snapshot.pending_triage(&id);
        let status_label = match (confirmed, pending) {
            (Some(d), _) => disposition_label(d).to_owned(),
            (None, Some(d)) => format!("{}…", disposition_label(d)),
            (None, None) => "untriaged".to_owned(),
        };
        let status_bg = if confirmed.is_some() {
            theme::STATUS_POSITIVE
        } else if pending.is_some() {
            theme::STATUS_BLUE
        } else {
            theme::STATUS_WARN
        };
        let status_fg = if confirmed.is_some() {
            AgentState::Running.color()
        } else if pending.is_some() {
            AgentState::Waiting.color()
        } else {
            AgentState::NeedsYou.color()
        };

        let actions = [
            ("Fix now", v1::TriageDisposition::FixNow, None),
            ("Bind lane", v1::TriageDisposition::BoundLane, None),
            (
                "Defer",
                v1::TriageDisposition::Deferred,
                Some("deferred in PR review"),
            ),
            ("Spawn hotfix", v1::TriageDisposition::HotfixSpawned, None),
        ];
        let mut buttons = div().flex().flex_row().items_center().gap(px(6.0));
        for (idx, (label, disp, reason)) in actions.into_iter().enumerate() {
            let finding_id = id.clone();
            let reason_owned = reason.map(str::to_owned);
            buttons = buttons.child(
                components::secondary_button(
                    SharedString::from(format!("pr-triage-{id}-{idx}")),
                    label,
                )
                .on_click(cx.listener(move |session, _, _, cx| {
                    session.triage_follow_up(&finding_id, disp, reason_owned.clone(), cx);
                })),
            );
        }

        list = list.child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(if confirmed.is_none() {
                    AgentState::NeedsYou.color()
                } else {
                    theme::CARD_EDGE
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(theme::RAISED)
                                .font_family(theme::FONT_SANS)
                                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::ACCENT)
                                .child(follow_up_kind_label(finding.kind)),
                        )
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(status_bg)
                                .font_family(theme::FONT_MONO)
                                .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                .text_color(status_fg)
                                .child(status_label),
                        ),
                )
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::INK,
                    finding.summary.clone(),
                ))
                .child(buttons),
        );
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(10.0))
        .child(components::section_label(format!(
            "FOLLOW-UPS TO TRIAGE ({untriaged})"
        )))
        .child(list)
        .into_any_element()
}

fn render_change_drawer(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let is_shadow = session.is_shadow();
    let head = match (pr, is_shadow) {
        (Some(p), _) => p.head_sha.clone(),
        (None, true) => HEAD_248.to_owned(),
        (None, false) => "head pending".to_owned(),
    };

    let mut diff_rows = div().flex().flex_col().w_full();
    for line in &MAP_DIFF_LINES {
        let row_bg: Token = if line.selected {
            theme::STATUS_BLUE
        } else {
            match line.kind {
                DiffKind::Added => theme::STATUS_POSITIVE,
                DiffKind::Removed => theme::STATUS_RED,
                DiffKind::Context => theme::TRAY,
            }
        };
        let code_color = match line.kind {
            DiffKind::Added => theme::INK,
            DiffKind::Removed => AgentState::Failed.color(),
            DiffKind::Context => theme::BODY,
        };

        diff_rows =
            diff_rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .min_h(px(theme::size::MONO_LOG_LINE))
                    .bg(row_bg)
                    .child(div().w(px(3.0)).h(px(theme::size::MONO_LOG_LINE)).bg(
                        if line.selected {
                            AgentState::Waiting.color()
                        } else {
                            row_bg
                        },
                    ))
                    .child(
                        div()
                            .w(px(34.0))
                            .px(px(6.0))
                            .font_family(theme::FONT_MONO)
                            .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                            .text_color(theme::TERTIARY)
                            .child(line.line_no),
                    )
                    .child(
                        div()
                            .w(px(14.0))
                            .font_family(theme::FONT_MONO)
                            .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                            .text_color(code_color)
                            .child(line.prefix),
                    )
                    .child(
                        div()
                            .flex_1()
                            .font_family(theme::FONT_MONO)
                            .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                            .text_color(code_color)
                            .child(line.code),
                    ),
            );
    }

    let quote_head = head.clone();
    div()
        .absolute()
        .left(px(16.0))
        .right(px(16.0))
        .bottom(px(12.0))
        .flex()
        .flex_col()
        .rounded(px(12.0))
        .bg(theme::TRAY)
        .border_1()
        .border_color(theme::LIP)
        .overflow_hidden()
        .child(div().w_full().h(px(1.0)).bg(theme::HIGHLIGHT))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(8.0))
                .border_b_1()
                .border_color(theme::LINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            components::mono(
                                theme::size::MONO_LOG + bump,
                                theme::INK,
                                "src/delivery/map.rs",
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::ACCENT,
                            "@@ -84,10 +84,16 @@ impl CourierMap",
                        )),
                )
                .child(
                    components::secondary_button("pr-drawer-close", "Close")
                        .h(px(24.0))
                        .px(px(8.0))
                        .on_click(cx.listener({
                            let close_target = target.clone();
                            move |session, _, _, cx| {
                                close_target.update(session, cx, |v| {
                                    v.pr_diff_open = false;
                                    if v.pr_sub_tab == PrSubTab::Changes {
                                        v.pr_sub_tab = PrSubTab::Overview;
                                    }
                                });
                            }
                        })),
                ),
        )
        .child(div().py(px(6.0)).child(diff_rows))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(8.0))
                .border_t_1()
                .border_color(theme::LINE)
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    AgentState::Waiting.color(),
                    "src/delivery/map.rs:87-89 · 3 lines selected",
                ))
                .child(
                    components::primary_button("pr-quote-selection", "Quote selection").on_click(
                        cx.listener({
                            let quote_target = target.clone();
                            move |session, _, _, cx| {
                                let target_thread_id = quote_target.mission_id(session, cx);
                                let chip =
                                    format!("[quote src/delivery/map.rs:87-89 @ {quote_head}]");
                                session.append_quote_for_mission(&target_thread_id, &chip, cx);
                            }
                        }),
                    ),
                ),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_action_strip(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    lane_id: Option<&str>,
    selected_pr_id: &str,
    drawer_open: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let head = pr.map(|p| p.head_sha.clone()).unwrap_or_default();
    let pr_id = pr
        .and_then(|p| p.r#ref.as_ref())
        .map_or_else(|| selected_pr_id.to_owned(), |r| r.id.clone());
    let approved = pr.is_some_and(is_pr_approved_at_head);
    let readiness = land_lane_readiness(&session.snapshot, pr, lane_id);
    let blocker = readiness.as_ref().err().cloned();
    let eligible = readiness.is_ok() && lane_id.is_some();

    let approve_el = if approved {
        div()
            .id("pr-approved-badge")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(theme::STATUS_POSITIVE)
            .border_1()
            .border_color(AgentState::Running.color())
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(AgentState::Running.color())
            .tooltip(components::text_tooltip(pr_approved_tooltip(&head)))
            .child(components::icon("check", 12.0, AgentState::Running.color()))
            .child(PR_APPROVED_BADGE_LABEL)
            .into_any_element()
    } else {
        let approve_pr_id = pr_id.clone();
        let approve_head = head.clone();
        components::secondary_button("pr-approve", "Approve PR")
            .on_click(cx.listener(move |session, _, _, cx| {
                if approve_pr_id.is_empty() || approve_head.is_empty() {
                    session.push_toast(
                        ToastKind::Error,
                        "Cannot approve PR",
                        Some(SharedString::from("Missing PR reference or head SHA")),
                        None,
                        None,
                        None,
                        cx,
                    );
                } else {
                    session.approve_pr(&approve_pr_id, &approve_head, cx);
                }
            }))
            .into_any_element()
    };

    let merge_blocker = blocker
        .clone()
        .unwrap_or_else(|| "Merge queue is managed by the repository forge".to_owned());
    let merge_queue_btn =
        components::disabled_cta("pr-merge-queue-disabled", "Merge queue", merge_blocker)
            .into_any_element();

    let land_primary = !drawer_open && eligible;
    let land_lane_btn = if let (Ok(verified_head), Some(bound_lane)) = (&readiness, lane_id) {
        let lane_for_click = bound_lane.to_owned();
        let head_for_click = verified_head.clone();
        let btn = if land_primary {
            components::primary_button("pr-land-lane", "Land Lane")
        } else {
            components::secondary_button("pr-land-lane", "Land Lane")
        };
        btn.on_click(cx.listener(move |session, _, _, cx| {
            session.land_lane(&lane_for_click, &head_for_click, cx);
        }))
        .into_any_element()
    } else {
        let reason = blocker
            .clone()
            .unwrap_or_else(|| "No lane bound to this PR".to_owned());
        components::disabled_cta("pr-land-lane-disabled", "Land Lane", reason).into_any_element()
    };

    let owner_agent = resolve_pr_owner_agent(&session.snapshot, lane_id);
    let owner_label = owner_agent
        .as_deref()
        .and_then(|id| session.agent(id))
        .map(|a| a.title.clone());

    let send_primary = !drawer_open && !land_primary;
    let send_btn = if let (Some(owner_id), Some(label)) = (owner_agent, owner_label) {
        let send_label = format!("Send to {label}");
        if send_primary {
            components::primary_button("pr-send-map-view", send_label)
                .on_click(cx.listener(move |session, _, _, cx| {
                    open_pr_owner_or_toast(session, Some(owner_id.as_str()), cx);
                }))
                .into_any_element()
        } else {
            components::secondary_button("pr-send-map-view", send_label)
                .on_click(cx.listener(move |session, _, _, cx| {
                    open_pr_owner_or_toast(session, Some(owner_id.as_str()), cx);
                }))
                .into_any_element()
        }
    } else {
        components::disabled_cta(
            "pr-send-owner-disabled",
            "Send to owner",
            "No live owner assigned to this lane",
        )
        .into_any_element()
    };

    let footer_hint = match &blocker {
        Some(reason) => reason.clone(),
        None => "All checks and follow-ups satisfied — ready to land lane.".to_owned(),
    };

    div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(6.0))
        .px(px(14.0))
        .py(px(10.0))
        .bg(theme::NAV)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(approve_el)
                        .child(merge_queue_btn)
                        .child(land_lane_btn),
                )
                .child(send_btn),
        )
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::TERTIARY,
            footer_hint,
        ))
        .into_any_element()
}

fn open_pr_owner_or_toast(
    session: &mut DesktopSession,
    owner_agent_id: Option<&str>,
    cx: &mut Context<DesktopSession>,
) {
    let opened = owner_agent_id.is_some_and(|id| session.open_agent_inline_by_id(id, cx));
    if !opened {
        session.push_toast(
            ToastKind::Error,
            "No owning agent available",
            Some(SharedString::from(
                "This PR is not currently bound to a live agent in the thread.",
            )),
            None,
            None,
            None,
            cx,
        );
    }
}

fn resolve_pr_lane_id(
    snapshot: &akort_client::StoreSnapshot,
    pr: &v1::PullRequest,
) -> Option<String> {
    if !pr.lane_id.is_empty() {
        return Some(pr.lane_id.clone());
    }
    if let Some(gate_ref) = pr.gate_ref.as_ref().filter(|r| !r.id.is_empty()) {
        if snapshot.plan_nodes.contains_key(&gate_ref.id)
            || snapshot.lane_gates.contains_key(&gate_ref.id)
        {
            return Some(gate_ref.id.clone());
        }
        if let Some((node_id, _)) = snapshot
            .plan_nodes
            .iter()
            .find(|(_, node)| node.gate_ref.as_ref().is_some_and(|r| r.id == gate_ref.id))
        {
            return Some(node_id.clone());
        }
    }
    None
}

fn resolve_pr_owner_agent(
    snapshot: &akort_client::StoreSnapshot,
    lane_id: Option<&str>,
) -> Option<String> {
    let id = lane_id.filter(|id| !id.is_empty())?;
    let node = snapshot.plan_nodes.get(id)?;
    if node.owner.is_empty() || !snapshot.agents.contains_key(&node.owner) {
        return None;
    }
    Some(node.owner.clone())
}

const PR_APPROVED_BADGE_LABEL: &str = "Approved locally";

fn pr_approved_tooltip(head: &str) -> String {
    format!("Approved locally at head {head}")
}

fn is_pr_approved_at_head(pr: &v1::PullRequest) -> bool {
    !pr.head_sha.is_empty() && pr.approved_head_sha.as_deref() == Some(pr.head_sha.as_str())
}

fn selected_pr<'a>(
    session: &'a DesktopSession,
    selected_pr_id: &str,
) -> Option<&'a v1::PullRequest> {
    session
        .snapshot
        .prs
        .get(selected_pr_id)
        .or_else(|| {
            session
                .is_shadow()
                .then(|| session.snapshot.prs.get(PR_248))
                .flatten()
        })
        .or_else(|| session.snapshot.prs.values().next())
}

fn pr_title(pr_id: &str, pr: Option<&v1::PullRequest>, is_shadow: bool) -> String {
    match (pr_id, is_shadow) {
        (PR_248, true) => "#248 Live courier tracking".to_owned(),
        (PR_193, true) => "#193 Map tiles".to_owned(),
        (PR_251, true) => "#251 Offline banner".to_owned(),
        _ => match pr {
            Some(p) => format!("#{} {}", p.number, p.branch),
            None => "No PR selected".to_owned(),
        },
    }
}

fn pr_untriaged_count(session: &DesktopSession, lane_id: Option<&str>) -> usize {
    lane_id.map_or(0, |id| session.snapshot.untriaged(id).len())
}

fn land_lane_readiness(
    snapshot: &akort_client::StoreSnapshot,
    pr: Option<&v1::PullRequest>,
    lane_id: Option<&str>,
) -> Result<String, String> {
    let Some(bound_lane) = lane_id.filter(|id| !id.is_empty()) else {
        return Err("Blocked: no lane bound to this PR".to_owned());
    };
    let untriaged = snapshot.untriaged(bound_lane).len();
    if untriaged > 0 {
        return Err(format!(
            "Blocked: {untriaged} untriaged follow-up{} must be resolved",
            if untriaged == 1 { "" } else { "s" }
        ));
    }
    let Some(gate) = snapshot.lane_gates.get(bound_lane) else {
        return Err("Blocked: lane gate status not verified yet".to_owned());
    };
    if !gate.eligible || gate.blocker_count > 0 {
        if gate.blocker_count > 0 {
            return Err(format!(
                "Blocked: {} failing gate check{}",
                gate.blocker_count,
                if gate.blocker_count == 1 { "" } else { "s" }
            ));
        }
        return Err("Blocked: lane gate checks have not passed yet".to_owned());
    }
    if let Some(p) = pr
        && p.unresolved_count > 0
    {
        return Err(format!(
            "Blocked: {} unresolved review thread{}",
            p.unresolved_count,
            if p.unresolved_count == 1 { "" } else { "s" }
        ));
    }
    let pr_head = pr.map(|p| p.head_sha.as_str()).filter(|s| !s.is_empty());
    let gate_head = (!gate.head_sha.is_empty()).then_some(gate.head_sha.as_str());
    if let (Some(ph), Some(gh)) = (pr_head, gate_head)
        && ph != gh
    {
        return Err("Blocked: lane gate is stale for current PR head".to_owned());
    }
    let Some(head) = pr_head.or(gate_head) else {
        return Err("Blocked: missing PR head commit SHA".to_owned());
    };
    Ok(head.to_owned())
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
    use super::*;
    use gpui::AssetSource;

    #[test]
    fn prs_icons_exist_in_assets() {
        let assets = crate::AkortAssets;
        for name in ["check", "x", "ban", AgentState::Failed.icon_name()] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing prs icon: {path}"
            );
        }
    }

    #[test]
    fn follow_up_kind_labels_are_human_readable() {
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
    fn resolve_pr_lane_id_binds_to_actual_pr_lane() {
        let snap = akort_client::StoreSnapshot::default();
        let pr_bound = v1::PullRequest {
            lane_id: "node-custom-lane".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            resolve_pr_lane_id(&snap, &pr_bound).as_deref(),
            Some("node-custom-lane")
        );

        let pr_unbound = v1::PullRequest::default();
        assert_eq!(resolve_pr_lane_id(&snap, &pr_unbound), None);
    }

    #[test]
    fn approval_badge_requires_matching_head_sha() {
        let approved = v1::PullRequest {
            head_sha: "abc1234".to_owned(),
            approved_head_sha: Some("abc1234".to_owned()),
            ..Default::default()
        };
        assert!(is_pr_approved_at_head(&approved));

        let stale = v1::PullRequest {
            head_sha: "def5678".to_owned(),
            approved_head_sha: Some("abc1234".to_owned()),
            ..Default::default()
        };
        assert!(!is_pr_approved_at_head(&stale));
        assert_eq!(PR_APPROVED_BADGE_LABEL, "Approved locally");
        assert_eq!(
            pr_approved_tooltip("abc1234"),
            "Approved locally at head abc1234"
        );
    }

    #[test]
    fn land_lane_readiness_requires_affirmative_ready_lane_gate() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let pr = v1::PullRequest {
            lane_id: "node-custom".to_owned(),
            head_sha: "abc1234".to_owned(),
            unresolved_count: 0,
            ..Default::default()
        };

        let absent_gate = akort_client::StoreSnapshot::default();
        let err = land_lane_readiness(&absent_gate, Some(&pr), Some("node-custom"))
            .expect_err("absent lane gate must never be treated as ready");
        assert!(err.contains("not verified"));

        let mut blocked_gates = BTreeMap::new();
        blocked_gates.insert(
            "node-custom".to_owned(),
            v1::LaneGate {
                eligible: false,
                blocker_count: 2,
                head_sha: "abc1234".to_owned(),
                ..Default::default()
            },
        );
        let blocked_snap = akort_client::StoreSnapshot {
            lane_gates: Arc::new(blocked_gates),
            ..Default::default()
        };
        let err = land_lane_readiness(&blocked_snap, Some(&pr), Some("node-custom"))
            .expect_err("ineligible gate must block");
        assert!(err.contains("2 failing gate checks"));

        let mut stale_gates = BTreeMap::new();
        stale_gates.insert(
            "node-custom".to_owned(),
            v1::LaneGate {
                eligible: true,
                blocker_count: 0,
                head_sha: "old9999".to_owned(),
                ..Default::default()
            },
        );
        let stale_snap = akort_client::StoreSnapshot {
            lane_gates: Arc::new(stale_gates),
            ..Default::default()
        };
        let err = land_lane_readiness(&stale_snap, Some(&pr), Some("node-custom"))
            .expect_err("stale gate head must block");
        assert!(err.contains("stale"));

        let mut ready_gates = BTreeMap::new();
        ready_gates.insert(
            "node-custom".to_owned(),
            v1::LaneGate {
                eligible: true,
                blocker_count: 0,
                head_sha: "abc1234".to_owned(),
                ..Default::default()
            },
        );
        let ready_snap = akort_client::StoreSnapshot {
            lane_gates: Arc::new(ready_gates),
            ..Default::default()
        };
        assert_eq!(
            land_lane_readiness(&ready_snap, Some(&pr), Some("node-custom")),
            Ok("abc1234".to_owned())
        );
    }

    #[test]
    fn project_pr_review_narrative_projects_guide_sections_and_red_before_green() {
        use std::collections::BTreeMap;
        use std::collections::BTreeSet;
        use std::sync::Arc;

        let snapshot = akort_client::StoreSnapshot {
            pr_guides: Arc::new(BTreeMap::from([(
                "g1".to_owned(),
                v1::GuideEntry {
                    pr_id: "pr-1".to_owned(),
                    ordinal: 0,
                    title: "Marker".to_owned(),
                    summary: "Keeps marker".to_owned(),
                    quote: Some(v1::CodeQuote {
                        path: "src/map.rs".to_owned(),
                        start_line: 10,
                        end_line: 12,
                        ..Default::default()
                    }),
                    red_before_green: Some(v1::RedBeforeGreen {
                        test_command: "cargo test".to_owned(),
                        test_ids: vec!["t1".to_owned()],
                        red_at_sha: "aaa".to_owned(),
                        red_exit_code: 1,
                        green_at_sha: "bbb".to_owned(),
                        green_exit_code: 0,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )])),
            stale_pr_guides: Arc::new(BTreeSet::from(["pr-1".to_owned()])),
            ..Default::default()
        };
        let pr = v1::PullRequest {
            head_sha: "bbb1234".to_owned(),
            ..Default::default()
        };
        let view = project_pr_review_narrative(&snapshot, Some(&pr), "pr-1", None);
        assert!(view.stale);
        assert_eq!(view.sections.len(), 1);
        assert_eq!(
            view.sections[0].quote_location.as_deref(),
            Some("src/map.rs:10-12")
        );
        assert!(view.sections[0].has_witness);
        assert_eq!(view.witnesses.len(), 1);
        assert!(view.witnesses[0].verified);
        assert!(!view.witnesses[0].matches_pr_head);
        assert_eq!(view.witnesses[0].tests_passed, None);

        let short_pr = v1::PullRequest {
            head_sha: "bb".to_owned(),
            ..Default::default()
        };
        let short_view = project_pr_review_narrative(&snapshot, Some(&short_pr), "pr-1", None);
        assert!(!short_view.witnesses[0].matches_pr_head);
    }

    #[test]
    fn project_pr_review_narrative_enriches_matching_attestation() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let witness = v1::RedBeforeGreen {
            test_command: "cargo test".to_owned(),
            test_ids: vec!["t1".to_owned()],
            red_at_sha: "aaa".to_owned(),
            red_exit_code: 1,
            green_at_sha: "bbb".to_owned(),
            green_exit_code: 0,
            ..Default::default()
        };
        let snapshot = akort_client::StoreSnapshot {
            pr_guides: Arc::new(BTreeMap::from([(
                "g1".to_owned(),
                v1::GuideEntry {
                    pr_id: "pr-1".to_owned(),
                    title: "Marker".to_owned(),
                    red_before_green: Some(witness.clone()),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        let attestation = v1::LaneAttestation {
            head_sha: "bbb".to_owned(),
            diffstat: "1 file +2 -1".to_owned(),
            tests_passed: 7,
            tests_failed: 1,
            red_before_green: Some(witness.clone()),
            ..Default::default()
        };
        let view = project_pr_review_narrative(&snapshot, None, "pr-1", Some(&attestation));
        assert_eq!(view.witnesses.len(), 1);
        assert_eq!(view.witnesses[0].tests_passed, Some(7));
        assert_eq!(view.witnesses[0].tests_failed, Some(1));

        let snapshot_empty = akort_client::StoreSnapshot::default();
        let view = project_pr_review_narrative(&snapshot_empty, None, "pr-1", Some(&attestation));
        assert_eq!(view.witnesses.len(), 1);
        assert_eq!(view.witnesses[0].tests_passed, Some(7));
    }

    #[test]
    fn resolve_pr_owner_agent_never_falls_back_to_fixture_map_view() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use akort_client::shadow::atlas::AGENT_MAP_VIEW;

        let mut agents = BTreeMap::new();
        agents.insert(
            AGENT_MAP_VIEW.to_owned(),
            v1::Agent {
                title: "Map view".to_owned(),
                ..Default::default()
            },
        );
        agents.insert(
            "agent-live".to_owned(),
            v1::Agent {
                title: "Courier worker".to_owned(),
                ..Default::default()
            },
        );

        let mut plan_nodes = BTreeMap::new();
        plan_nodes.insert(
            "node-unowned".to_owned(),
            v1::PlanNode {
                owner: String::new(),
                ..Default::default()
            },
        );
        plan_nodes.insert(
            "node-stale-owner".to_owned(),
            v1::PlanNode {
                owner: "agent-missing".to_owned(),
                ..Default::default()
            },
        );
        plan_nodes.insert(
            "node-live-owner".to_owned(),
            v1::PlanNode {
                owner: "agent-live".to_owned(),
                ..Default::default()
            },
        );

        let snap = akort_client::StoreSnapshot {
            agents: Arc::new(agents),
            plan_nodes: Arc::new(plan_nodes),
            ..Default::default()
        };

        assert_eq!(resolve_pr_owner_agent(&snap, None), None);
        assert_eq!(resolve_pr_owner_agent(&snap, Some("node-unknown")), None);
        assert_eq!(resolve_pr_owner_agent(&snap, Some("node-unowned")), None);
        assert_eq!(
            resolve_pr_owner_agent(&snap, Some("node-stale-owner")),
            None
        );
        assert_eq!(
            resolve_pr_owner_agent(&snap, Some("node-live-owner")).as_deref(),
            Some("agent-live")
        );
    }
}
