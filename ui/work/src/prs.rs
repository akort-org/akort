//! PRs: linked pull requests, AI review guide, checks, follow-ups triage and Change Drawer.

mod actions;
mod changes;
mod checks;
mod collections;
mod diff;
mod drawer;
mod evidence;
mod follow_ups;
mod header;
mod overview;
mod replies;
#[cfg(test)]
mod tests;
mod threads;
mod ui;

pub use collections::{
    cached_hunk_body_state, ensure_hunk_body_fetched, set_drawer_selection_for_tests,
};
use collections::{
    PrDrawerSelection, PrFetchState, file_hunks_fingerprint, pr_changes_fingerprint,
    pr_checks_fingerprint, pr_threads_fingerprint, request_manual_pr_collection_refresh,
    spawn_pr_collection_refresh,
};
use diff::ensure_pr_guide_fetched;
pub use diff::{
    default_hunk_quote_range, format_pr_code_quote, format_pr_diffstat, format_thread_quote,
    parse_hunk_diff_lines, pr_header_status_badge, summarize_pr_threads,
};
pub use replies::{build_resolve_thread_command, reply_to_pr_thread, resolve_pr_thread};

pub use akort_ui_session::pr_summary::{
    NarrativeSectionView, PrChecksSummary, PrDiffstat, PrReviewNarrativeView,
    RedBeforeGreenEvidenceView, compute_pr_diffstat, project_pr_review_narrative,
    summarize_pr_checks,
};

use std::collections::{HashMap, HashSet, VecDeque};

use akort_client::Command;
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Global, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use tokio_stream::StreamExt as _;

use crate::popout_state::PopoutLocalState;
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::{self, LayoutRects};
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig};
use akort_ui_kit::theme::{self, Token};
use akort_ui_session::pr_summary::quote_location;
use akort_ui_session::session::{
    DesktopSession, PrSubTab, ReceiptOutcome, ToastKind, classify_receipt,
};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiffLine {
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub prefix: char,
    pub code: String,
    pub kind: DiffKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrCollectionKind {
    Checks,
    Threads,
    Changes,
    Hunks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkBodyState {
    Loading,
    Ready(String),
    Unavailable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrThreadsSummary {
    pub total: usize,
    pub open: usize,
    pub resolved: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrBadgeTone {
    Positive,
    Failed,
    Running,
    Neutral,
}

#[derive(Debug, Clone, Default)]
struct CollectionRefreshEntry {
    in_flight: bool,
    dirty: bool,
    in_flight_fingerprint: Option<String>,
    completed_fingerprint: Option<String>,
    failed_fingerprint: Option<String>,
    has_loaded: bool,
}

const MAX_COLLECTION_REFRESH_ENTRIES: usize = 256;
const MAX_CACHED_HUNK_BODIES: usize = 64;
const MAX_HUNK_BODY_BYTES: usize = 256 * 1024;
const MAX_TOTAL_HUNK_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ARTIFACT_LOOKUP_PAGES: usize = 16;
const MAX_CHUNK_PAGES: usize = 16;

type CollectionKey = (String, PrCollectionKind, String);
type HunkBodyKey = (String, String, String, String, u64);

#[derive(Default)]
struct CollectionRefreshCache {
    entries: HashMap<CollectionKey, CollectionRefreshEntry>,
    order: VecDeque<CollectionKey>,
}

impl CollectionRefreshCache {
    fn touch(&mut self, key: &CollectionKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        while self.entries.len() > MAX_COLLECTION_REFRESH_ENTRIES {
            let Some(pos) = self
                .order
                .iter()
                .position(|k| self.entries.get(k).is_none_or(|e| !e.in_flight))
            else {
                break;
            };
            if let Some(evicted) = self.order.remove(pos) {
                self.entries.remove(&evicted);
            }
        }
    }

    fn claim(
        &mut self,
        env_id: &str,
        kind: PrCollectionKind,
        scope_id: &str,
        fingerprint: &str,
    ) -> bool {
        if scope_id.is_empty() {
            return false;
        }
        let key = (env_id.to_owned(), kind, scope_id.to_owned());
        let entry = self.entries.entry(key.clone()).or_default();
        if entry.in_flight {
            if entry.in_flight_fingerprint.as_deref() != Some(fingerprint) {
                entry.dirty = true;
            }
            return false;
        }
        if !entry.dirty
            && (entry.completed_fingerprint.as_deref() == Some(fingerprint)
                || entry.failed_fingerprint.as_deref() == Some(fingerprint))
        {
            return false;
        }
        entry.in_flight = true;
        entry.dirty = false;
        entry.in_flight_fingerprint = Some(fingerprint.to_owned());
        self.touch(&key);
        true
    }

    fn mark_dirty(&mut self, env_id: &str, kind: PrCollectionKind, scope_id: &str) {
        if scope_id.is_empty() {
            return;
        }
        let key = (env_id.to_owned(), kind, scope_id.to_owned());
        let entry = self.entries.entry(key.clone()).or_default();
        entry.dirty = true;
        entry.failed_fingerprint = None;
        self.touch(&key);
    }

    fn complete(
        &mut self,
        env_id: &str,
        kind: PrCollectionKind,
        scope_id: &str,
        fingerprint: &str,
        succeeded: bool,
    ) -> bool {
        let key = (env_id.to_owned(), kind, scope_id.to_owned());
        let Some(entry) = self.entries.get_mut(&key) else {
            return false;
        };
        entry.in_flight = false;
        entry.in_flight_fingerprint = None;
        if succeeded {
            entry.has_loaded = true;
            entry.completed_fingerprint = Some(fingerprint.to_owned());
            entry.failed_fingerprint = None;
        } else {
            entry.failed_fingerprint = Some(fingerprint.to_owned());
        }
        entry.dirty
    }

    fn is_loading(&self, env_id: &str, kind: PrCollectionKind, scope_id: &str) -> bool {
        if scope_id.is_empty() {
            return false;
        }
        let key = (env_id.to_owned(), kind, scope_id.to_owned());
        self.entries
            .get(&key)
            .is_some_and(|e| e.in_flight && !e.has_loaded)
    }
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
    {
        let state = cx.default_global::<PrFetchState>();
        if !state.should_fetch_lane_inspection(
            &env_id,
            lane_id,
            head_sha,
            node_revision,
            evidence_revision,
        ) || !state.claim_lane_inspection_fetch(
            &env_id,
            lane_id,
            head_sha,
            node_revision,
            evidence_revision,
        ) {
            return;
        }
    }
    let rpc = session.store.lane_inspection(lane_id);
    let handle = session.rt.spawn(rpc);
    let lane_key = lane_id.to_owned();
    let head_key = head_sha.to_owned();
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(inspection)) => {
            cx.update(|cx| {
                cx.default_global::<PrFetchState>().record_lane_attestation(
                    &env_id,
                    &lane_key,
                    inspection.attestation,
                );
            });
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        _ => {
            cx.update(|cx| {
                cx.default_global::<PrFetchState>()
                    .release_lane_inspection_fetch(
                        &env_id,
                        &lane_key,
                        &head_key,
                        node_revision,
                        evidence_revision,
                    );
            });
        }
    })
    .detach();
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
        let cache = &mut cx.default_global::<PrFetchState>().fetched_lane_gates;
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
            cx.update(|cx| {
                let cache = &mut cx.default_global::<PrFetchState>().fetched_lane_gates;
                let key = (env_id, lane_key);
                if cache.get(&key) == Some(&value) {
                    cache.remove(&key);
                }
            });
        }
    })
    .detach();
}

pub fn fallback_narrative_copy(_is_shadow: bool) -> &'static str {
    "No review guide generated yet for this PR. Generate one to get a summary of the changes and their test evidence."
}

pub fn pr_selector_items(
    snapshot: &akort_client::StoreSnapshot,
    _is_shadow: bool,
) -> Vec<(String, String)> {
    snapshot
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
        .collect()
}

pub fn can_generate_guide(
    pr: Option<&v1::PullRequest>,
    _is_shadow: bool,
) -> Option<(String, String)> {
    let pr_id = pr
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty());
    let head_sha = pr.map(|p| p.head_sha.clone()).filter(|sha| !sha.is_empty());
    match (pr_id, head_sha) {
        (Some(id), Some(head)) => Some((id, head)),
        _ => None,
    }
}

/// Fills `layout.panel`: PR switcher, header, tab body with the diff below it, and the action strip.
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
    let selected_entry = selected_pr(session, &view.selected_pr_id);
    let selected = selected_entry.map(|(_, pr)| pr);
    let selected_pr_id = selected_entry
        .map(|(key, pr)| {
            pr.r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
                .unwrap_or(key)
                .to_owned()
        })
        .unwrap_or_default();
    if let Some(pr) = selected
        && !selected_pr_id.is_empty()
    {
        ensure_pr_guide_fetched(session, &selected_pr_id, cx);
        spawn_pr_collection_refresh(
            session,
            PrCollectionKind::Checks,
            &selected_pr_id,
            &pr_checks_fingerprint(pr),
            cx,
        );
        spawn_pr_collection_refresh(
            session,
            PrCollectionKind::Threads,
            &selected_pr_id,
            &pr_threads_fingerprint(pr),
            cx,
        );
        spawn_pr_collection_refresh(
            session,
            PrCollectionKind::Changes,
            &selected_pr_id,
            &pr_changes_fingerprint(pr),
            cx,
        );
    }
    let lane_id = selected.and_then(|pr| resolve_pr_lane_id(&session.snapshot, pr));
    let selected_head = selected.map(|pr| pr.head_sha.clone()).unwrap_or_default();
    if let Some(ref bound_lane) = lane_id {
        ensure_lane_gate_fetched(session, bound_lane, &selected_head, cx);
        ensure_lane_inspection_fetched(session, bound_lane, &selected_head, cx);
    }
    let checks = if selected_pr_id.is_empty() {
        Vec::new()
    } else {
        session.pr_checks(&selected_pr_id)
    };
    let threads = if selected_pr_id.is_empty() {
        Vec::new()
    } else {
        session.pr_threads(&selected_pr_id)
    };
    let changes = if selected_pr_id.is_empty() {
        Vec::new()
    } else {
        session.pr_changes(&selected_pr_id)
    };
    let on_changes = view.pr_sub_tab == PrSubTab::Changes;
    let drawer_open = view.pr_diff_open || on_changes;
    let ctx = ui::PrContext {
        session,
        pr: selected,
        pr_id: &selected_pr_id,
        lane_id: lane_id.as_deref(),
        target,
        bump,
        narrow: layout.panel.w < ui::NARROW_W,
    };

    let body = match view.pr_sub_tab {
        PrSubTab::Overview => Some(overview::render_review_guide(
            &ctx, &checks, &threads, &changes, cx,
        )),
        PrSubTab::Checks => Some(checks::render_checks(&ctx, &checks, cx)),
        PrSubTab::Threads => Some(threads::render_threads(&ctx, &threads, cx)),
        PrSubTab::Changes if selected.is_none() => Some(changes::render_no_changes(&ctx, cx)),
        PrSubTab::Changes => changes::render_changes_list(&ctx, &changes, cx),
        PrSubTab::Guide => Some(follow_ups::render_pr_follow_ups(&ctx, cx)),
    };
    let diff_file = drawer_open
        .then(|| resolve_active_changed_file(cx, ctx.env_id(), ctx.pr_id, &changes))
        .flatten();
    let diff = match diff_file {
        Some(file) => Some(drawer::render_change_drawer(
            &ctx,
            file,
            &changes,
            !on_changes,
            cx,
        )),
        None => (drawer_open && selected.is_some()).then(|| drawer::render_empty_drawer(&ctx, cx)),
    };

    let mut content = ui::col().flex_1().min_h_0().overflow_hidden();
    content = match diff {
        Some(diff) if on_changes => content.child(
            ui::col()
                .flex_1()
                .min_h_0()
                .p(px(ui::GUTTER))
                .gap(px(12.0))
                .children(body)
                .child(diff),
        ),
        Some(diff) => content
            .child(div().flex_1().min_h_0().overflow_hidden().children(body))
            .child(
                ui::col()
                    .flex_1()
                    .min_h_0()
                    .px(px(ui::GUTTER))
                    .pb(px(ui::GUTTER))
                    .child(diff),
            ),
        None => content.child(div().flex_1().min_h_0().overflow_hidden().children(body)),
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header::render_switcher(&ctx, cx))
        .child(header::render_pr_header(
            &ctx,
            &checks,
            &threads,
            &changes,
            view.pr_sub_tab,
            cx,
        ))
        .child(content)
        .child(actions::render_action_strip(&ctx, diff_file.is_some(), cx))
        .into_any_element()
}

fn changed_file_id(file: &v1::ChangedFile) -> String {
    file.r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| file.path.clone())
}

fn hunk_id_of(hunk: &v1::Hunk) -> String {
    hunk.r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("{}:h:{}", hunk.file_id, hunk.ordinal))
}

fn resolve_active_changed_file<'a>(
    cx: &App,
    env_id: &str,
    pr_id: &str,
    changes: &[&'a v1::ChangedFile],
) -> Option<&'a v1::ChangedFile> {
    let selected_id = cx.try_global::<PrFetchState>().and_then(|state| {
        state
            .ui_local
            .drawer
            .get(&(env_id.to_owned(), pr_id.to_owned()))
            .and_then(|s| s.file_id.clone())
    });
    selected_id
        .as_deref()
        .and_then(|fid| changes.iter().copied().find(|f| changed_file_id(f) == fid))
        .or_else(|| changes.first().copied())
}

fn resolve_active_hunk<'a>(
    cx: &App,
    env_id: &str,
    pr_id: &str,
    hunks: &[&'a v1::Hunk],
) -> Option<&'a v1::Hunk> {
    let selected_id = cx.try_global::<PrFetchState>().and_then(|state| {
        state
            .ui_local
            .drawer
            .get(&(env_id.to_owned(), pr_id.to_owned()))
            .and_then(|s| s.hunk_id.clone())
    });
    selected_id
        .as_deref()
        .and_then(|hid| hunks.iter().copied().find(|h| hunk_id_of(h) == hid))
        .or_else(|| hunks.first().copied())
}

fn format_hunk_range_header(hunk: &v1::Hunk) -> String {
    format!(
        "@@ -{},{} +{},{} @@",
        hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
    )
}

pub fn resolve_drawer_quote_chip(
    cx: &App,
    env_id: &str,
    pr_id: &str,
    file: &v1::ChangedFile,
    hunk: Option<&v1::Hunk>,
    parsed_lines: &[ParsedDiffLine],
    head_sha: &str,
) -> Option<(u32, u32, String)> {
    let custom_range = cx.try_global::<PrFetchState>().and_then(|state| {
        state
            .ui_local
            .drawer
            .get(&(env_id.to_owned(), pr_id.to_owned()))
            .and_then(|s| s.line_range)
    });
    let (start, end) = custom_range.unwrap_or_else(|| {
        hunk.map(|h| default_hunk_quote_range(h, parsed_lines))
            .unwrap_or((0, 0))
    });
    let chip = format_pr_code_quote(&file.path, start, end, head_sha)?;
    Some((start, end, chip))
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
) -> Option<(&'a str, &'a v1::PullRequest)> {
    if !selected_pr_id.is_empty()
        && let Some((key, pr)) = session.snapshot.prs.get_key_value(selected_pr_id)
    {
        return Some((key.as_str(), pr));
    }
    session
        .snapshot
        .prs
        .iter()
        .next()
        .map(|(k, pr)| (k.as_str(), pr))
}

fn pr_title(pr_id: &str, pr: Option<&v1::PullRequest>) -> String {
    match pr {
        Some(p) if p.number > 0 => format!("#{} {}", p.number, p.branch),
        Some(p) if !p.branch.is_empty() => p.branch.clone(),
        Some(_) if !pr_id.is_empty() => pr_id.to_owned(),
        _ => "No PR selected".to_owned(),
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
            "Blocked: {untriaged} follow-up{} to triage",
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
