//! PRs: linked pull requests, AI review guide, checks, follow-ups triage and Change Drawer.

mod actions;
mod changes;
mod checks;
mod drawer;
mod evidence;
mod follow_ups;
mod header;
mod overview;
#[cfg(test)]
mod tests;
mod threads;
mod ui;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

use akort_client::Command;
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Global, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use tokio_stream::StreamExt as _;

use crate::components;
use crate::layout::{self, LayoutRects};
use crate::session::{DesktopSession, PrSubTab, ReceiptOutcome, ToastKind, classify_receipt};
use crate::text_input::{self, TextInput, TextInputConfig};
use crate::theme::{self, Token};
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
pub struct PrDiffstat {
    pub file_count: usize,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrChecksSummary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub running: usize,
    pub pending: usize,
    pub skipped: usize,
    pub cancelled: usize,
    pub failed_names: Vec<String>,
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

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[derive(Default)]
struct HunkBodyCache {
    entries: HashMap<HunkBodyKey, HunkBodyState>,
    order: VecDeque<HunkBodyKey>,
    in_flight: HashSet<HunkBodyKey>,
    total_bytes: usize,
}

impl HunkBodyCache {
    fn entry_bytes(state: &HunkBodyState) -> usize {
        match state {
            HunkBodyState::Ready(body) => body.len(),
            HunkBodyState::Unavailable(reason) => reason.len(),
            HunkBodyState::Loading => 0,
        }
    }

    fn insert(&mut self, key: HunkBodyKey, state: HunkBodyState) {
        let added = Self::entry_bytes(&state);
        if let Some(prev) = self.entries.insert(key.clone(), state) {
            self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&prev));
        }
        self.total_bytes = self.total_bytes.saturating_add(added);
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        while self.entries.len() > MAX_CACHED_HUNK_BODIES
            || self.total_bytes > MAX_TOTAL_HUNK_CACHE_BYTES
        {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            if let Some(prev) = self.entries.remove(&evicted) {
                self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&prev));
            }
        }
    }

    fn clear_unavailable_for_env(&mut self, env_id: &str) {
        let mut removed = Vec::new();
        for (k, state) in &self.entries {
            if k.0 == env_id && matches!(state, HunkBodyState::Unavailable(_)) {
                removed.push(k.clone());
            }
        }
        for key in removed {
            if let Some(prev) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&prev));
            }
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
    }

    fn cached_state(&self, env_id: &str, hunk: &v1::Hunk) -> Option<HunkBodyState> {
        let key = hunk_body_key(env_id, hunk)?;
        if let Some(state) = self.entries.get(&key) {
            return Some(state.clone());
        }
        self.in_flight
            .contains(&key)
            .then_some(HunkBodyState::Loading)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.in_flight.clear();
        self.total_bytes = 0;
    }
}

#[derive(Debug, Clone, Default)]
struct PrDrawerSelection {
    file_id: Option<String>,
    hunk_id: Option<String>,
    line_range: Option<(u32, u32)>,
}

#[derive(Default)]
struct PrUiLocalState {
    drawer: HashMap<(String, String), PrDrawerSelection>,
    replying_thread: HashMap<(String, String), String>,
    pending_thread_ops: HashSet<(String, String)>,
    /// Switcher scroll per window, with the PR it last revealed.
    switcher: HashMap<Option<gpui::EntityId>, (gpui::ScrollHandle, String)>,
}

impl PrUiLocalState {
    fn clear(&mut self) {
        self.drawer.clear();
        self.replying_thread.clear();
        self.pending_thread_ops.clear();
    }
}

type PrGuideCache = HashMap<(String, String), (String, bool)>;
type LaneInspectionCache = HashMap<(String, String), (String, u64, u64)>;
type LaneGateCache = HashMap<(String, String), (String, u64)>;
type LaneAttestationCache = HashMap<(String, String), Option<v1::LaneAttestation>>;

#[derive(Default)]
struct PrFetchState {
    collections: CollectionRefreshCache,
    hunk_bodies: HunkBodyCache,
    ui_local: PrUiLocalState,
    fetched_lane_gates: LaneGateCache,
    fetched_pr_guides: PrGuideCache,
    lane_inspections: LaneAttestationCache,
    fetched_lane_inspections: LaneInspectionCache,
}

impl Global for PrFetchState {}

impl PrFetchState {
    fn should_fetch_pr_guide(
        &self,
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
        self.fetched_pr_guides
            .get(&key)
            .is_none_or(|cached| cached != &(head_sha.to_owned(), is_stale))
    }

    fn claim_pr_guide_fetch(
        &mut self,
        env_id: &str,
        pr_id: &str,
        head_sha: &str,
        is_stale: bool,
    ) -> bool {
        if pr_id.is_empty() {
            return false;
        }
        let key = (env_id.to_owned(), pr_id.to_owned());
        let value = (head_sha.to_owned(), is_stale);
        if self.fetched_pr_guides.get(&key) == Some(&value) {
            return false;
        }
        self.fetched_pr_guides.insert(key, value);
        true
    }

    fn release_pr_guide_fetch(
        &mut self,
        env_id: &str,
        pr_id: &str,
        head_sha: &str,
        is_stale: bool,
    ) {
        let key = (env_id.to_owned(), pr_id.to_owned());
        let value = (head_sha.to_owned(), is_stale);
        if self.fetched_pr_guides.get(&key) == Some(&value) {
            self.fetched_pr_guides.remove(&key);
        }
    }

    fn should_fetch_lane_inspection(
        &self,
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
        self.fetched_lane_inspections
            .get(&key)
            .is_none_or(|cached| cached != &value)
    }

    fn claim_lane_inspection_fetch(
        &mut self,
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
        if self.fetched_lane_inspections.get(&key) == Some(&value) {
            return false;
        }
        self.fetched_lane_inspections.insert(key, value);
        true
    }

    fn release_lane_inspection_fetch(
        &mut self,
        env_id: &str,
        lane_id: &str,
        head_sha: &str,
        node_revision: u64,
        evidence_revision: u64,
    ) {
        let key = (env_id.to_owned(), lane_id.to_owned());
        let value = (head_sha.to_owned(), node_revision, evidence_revision);
        if self.fetched_lane_inspections.get(&key) == Some(&value) {
            self.fetched_lane_inspections.remove(&key);
        }
    }

    fn cached_lane_attestation(&self, env_id: &str, lane_id: &str) -> Option<v1::LaneAttestation> {
        self.lane_inspections
            .get(&(env_id.to_owned(), lane_id.to_owned()))
            .cloned()
            .flatten()
    }

    fn record_lane_attestation(
        &mut self,
        env_id: &str,
        lane_id: &str,
        attestation: Option<v1::LaneAttestation>,
    ) {
        self.lane_inspections
            .insert((env_id.to_owned(), lane_id.to_owned()), attestation);
    }

    fn clear(&mut self) {
        self.fetched_pr_guides.clear();
        self.fetched_lane_inspections.clear();
        self.fetched_lane_gates.clear();
        self.lane_inspections.clear();
        self.collections.clear();
        self.hunk_bodies.clear();
        self.ui_local.clear();
    }
}

thread_local! {
    static STANDALONE_PR_FETCH_STATE: RefCell<PrFetchState> = RefCell::new(PrFetchState::default());
}

pub fn claim_pr_collection_refresh(
    env_id: &str,
    kind: PrCollectionKind,
    scope_id: &str,
    fingerprint: &str,
) -> bool {
    STANDALONE_PR_FETCH_STATE
        .with_borrow_mut(|state| state.collections.claim(env_id, kind, scope_id, fingerprint))
}

pub fn mark_pr_collection_dirty(env_id: &str, kind: PrCollectionKind, scope_id: &str) {
    STANDALONE_PR_FETCH_STATE
        .with_borrow_mut(|state| state.collections.mark_dirty(env_id, kind, scope_id));
}

pub fn complete_pr_collection_refresh(
    env_id: &str,
    kind: PrCollectionKind,
    scope_id: &str,
    fingerprint: &str,
    succeeded: bool,
) -> bool {
    STANDALONE_PR_FETCH_STATE.with_borrow_mut(|state| {
        state
            .collections
            .complete(env_id, kind, scope_id, fingerprint, succeeded)
    })
}

pub fn is_pr_collection_loading(env_id: &str, kind: PrCollectionKind, scope_id: &str) -> bool {
    STANDALONE_PR_FETCH_STATE
        .with_borrow(|state| state.collections.is_loading(env_id, kind, scope_id))
}

fn hunk_body_key(env_id: &str, hunk: &v1::Hunk) -> Option<HunkBodyKey> {
    let body_ref = hunk.body_ref.as_ref()?;
    let ref_id = body_ref.id.trim();
    if ref_id.is_empty() {
        return None;
    }
    let hunk_id = hunk
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("{}:{}", hunk.file_id, hunk.ordinal));
    Some((
        env_id.to_owned(),
        hunk_id,
        body_ref.kind.clone(),
        ref_id.to_owned(),
        body_ref.revision,
    ))
}

pub fn cached_hunk_body_state(cx: &App, env_id: &str, hunk: &v1::Hunk) -> Option<HunkBodyState> {
    cx.try_global::<PrFetchState>()
        .and_then(|state| state.hunk_bodies.cached_state(env_id, hunk))
}

pub fn set_drawer_selection_for_tests(
    cx: &mut App,
    env_id: &str,
    pr_id: &str,
    file_id: Option<String>,
    hunk_id: Option<String>,
    line_range: Option<(u32, u32)>,
) {
    cx.default_global::<PrFetchState>().ui_local.drawer.insert(
        (env_id.to_owned(), pr_id.to_owned()),
        PrDrawerSelection {
            file_id,
            hunk_id,
            line_range,
        },
    );
}

pub fn should_fetch_pr_guide(
    env_id: &str,
    pr_id: &str,
    head_sha: &str,
    has_guide: bool,
    is_stale: bool,
) -> bool {
    STANDALONE_PR_FETCH_STATE.with_borrow(|state| {
        state.should_fetch_pr_guide(env_id, pr_id, head_sha, has_guide, is_stale)
    })
}

pub fn claim_pr_guide_fetch(env_id: &str, pr_id: &str, head_sha: &str, is_stale: bool) -> bool {
    STANDALONE_PR_FETCH_STATE
        .with_borrow_mut(|state| state.claim_pr_guide_fetch(env_id, pr_id, head_sha, is_stale))
}

pub fn release_pr_guide_fetch(env_id: &str, pr_id: &str, head_sha: &str, is_stale: bool) {
    STANDALONE_PR_FETCH_STATE
        .with_borrow_mut(|state| state.release_pr_guide_fetch(env_id, pr_id, head_sha, is_stale));
}

pub fn should_fetch_lane_inspection(
    env_id: &str,
    lane_id: &str,
    head_sha: &str,
    node_revision: u64,
    evidence_revision: u64,
) -> bool {
    STANDALONE_PR_FETCH_STATE.with_borrow(|state| {
        state.should_fetch_lane_inspection(
            env_id,
            lane_id,
            head_sha,
            node_revision,
            evidence_revision,
        )
    })
}

pub fn claim_lane_inspection_fetch(
    env_id: &str,
    lane_id: &str,
    head_sha: &str,
    node_revision: u64,
    evidence_revision: u64,
) -> bool {
    STANDALONE_PR_FETCH_STATE.with_borrow_mut(|state| {
        state.claim_lane_inspection_fetch(
            env_id,
            lane_id,
            head_sha,
            node_revision,
            evidence_revision,
        )
    })
}

pub fn release_lane_inspection_fetch(
    env_id: &str,
    lane_id: &str,
    head_sha: &str,
    node_revision: u64,
    evidence_revision: u64,
) {
    STANDALONE_PR_FETCH_STATE.with_borrow_mut(|state| {
        state.release_lane_inspection_fetch(
            env_id,
            lane_id,
            head_sha,
            node_revision,
            evidence_revision,
        );
    });
}

pub fn cached_lane_attestation_for_env(env_id: &str, lane_id: &str) -> Option<v1::LaneAttestation> {
    STANDALONE_PR_FETCH_STATE.with_borrow(|state| state.cached_lane_attestation(env_id, lane_id))
}

pub fn record_lane_inspection_cache_for_tests(
    env_id: &str,
    lane_id: &str,
    attestation: Option<v1::LaneAttestation>,
) {
    STANDALONE_PR_FETCH_STATE
        .with_borrow_mut(|state| state.record_lane_attestation(env_id, lane_id, attestation));
}

pub fn reset_prs_fetch_caches_for_tests() {
    STANDALONE_PR_FETCH_STATE.with_borrow_mut(PrFetchState::clear);
}

fn pr_checks_fingerprint(pr: &v1::PullRequest) -> String {
    let pr_rev = pr.r#ref.as_ref().map_or(0, |r| r.revision);
    let checks_rev = pr.checks_ref.as_ref().map_or(0, |r| r.revision);
    format!("{}:{pr_rev}:{checks_rev}", pr.head_sha)
}

fn pr_threads_fingerprint(pr: &v1::PullRequest) -> String {
    let pr_rev = pr.r#ref.as_ref().map_or(0, |r| r.revision);
    format!("{}:{pr_rev}:{}", pr.head_sha, pr.unresolved_count)
}

fn pr_changes_fingerprint(pr: &v1::PullRequest) -> String {
    let pr_rev = pr.r#ref.as_ref().map_or(0, |r| r.revision);
    format!("{}:{pr_rev}", pr.head_sha)
}

fn file_hunks_fingerprint(file: &v1::ChangedFile) -> String {
    let file_rev = file.r#ref.as_ref().map_or(0, |r| r.revision);
    format!("{file_rev}:{}", file.hunk_count)
}

fn spawn_pr_collection_refresh(
    session: &DesktopSession,
    kind: PrCollectionKind,
    scope_id: &str,
    fingerprint: &str,
    cx: &mut Context<DesktopSession>,
) {
    let env_id = session.snapshot.environment_id.clone();
    if !cx
        .default_global::<PrFetchState>()
        .collections
        .claim(&env_id, kind, scope_id, fingerprint)
    {
        return;
    }
    let scope_key = scope_id.to_owned();
    let fp = fingerprint.to_owned();
    let store = session.store.clone();
    let handle = session.rt.spawn(async move {
        match kind {
            PrCollectionKind::Checks => store.pr_checks(&scope_key).await.map(|_| ()),
            PrCollectionKind::Threads => store.pr_threads(&scope_key).await.map(|_| ()),
            PrCollectionKind::Changes => store.pr_changes(&scope_key).await.map(|_| ()),
            PrCollectionKind::Hunks => store.pr_hunks(&scope_key).await.map(|_| ()),
        }
    });
    let scope_after = scope_id.to_owned();
    cx.spawn(async move |this, cx| {
        let succeeded = matches!(handle.await, Ok(Ok(())));
        let rerun = cx.update(|cx| {
            cx.default_global::<PrFetchState>().collections.complete(
                &env_id,
                kind,
                &scope_after,
                &fp,
                succeeded,
            )
        });
        let _ = this.update(cx, |session, cx| {
            if rerun {
                let next_fp = match kind {
                    PrCollectionKind::Checks => session
                        .snapshot
                        .prs
                        .get(&scope_after)
                        .map(pr_checks_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                    PrCollectionKind::Threads => session
                        .snapshot
                        .prs
                        .get(&scope_after)
                        .map(pr_threads_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                    PrCollectionKind::Changes => session
                        .snapshot
                        .prs
                        .get(&scope_after)
                        .map(pr_changes_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                    PrCollectionKind::Hunks => session
                        .snapshot
                        .pr_changes
                        .get(&scope_after)
                        .map(file_hunks_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                };
                spawn_pr_collection_refresh(session, kind, &scope_after, &next_fp, cx);
            }
            cx.notify();
        });
    })
    .detach();
}

fn request_manual_pr_collection_refresh(
    session: &DesktopSession,
    kind: PrCollectionKind,
    scope_id: &str,
    fingerprint: &str,
    cx: &mut Context<DesktopSession>,
) {
    if scope_id.is_empty() {
        return;
    }
    cx.default_global::<PrFetchState>().collections.mark_dirty(
        &session.snapshot.environment_id,
        kind,
        scope_id,
    );
    spawn_pr_collection_refresh(session, kind, scope_id, fingerprint, cx);
}

fn canonical_sha256_hex(digest: &str) -> Option<&str> {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest).trim();
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(hex)
}

async fn lookup_artifact_sha256(
    client: &std::sync::Arc<dyn akort_client::AkortClient>,
    target: &v1::Target,
    artifact_id: &str,
) -> Option<String> {
    let mut page_token = String::new();
    for _ in 0..MAX_ARTIFACT_LOOKUP_PAGES {
        let req = v1::ListArtifactsRequest {
            window: Some(v1::Window {
                target: Some(target.clone()),
                page: Some(v1::PageRequest {
                    page_size: 200,
                    page_token: page_token.clone(),
                }),
                ..Default::default()
            }),
        };
        let Ok(resp) = client.list_artifacts(req).await else {
            return None;
        };
        if let Some(artifact) = resp
            .rows
            .iter()
            .find(|a| a.r#ref.as_ref().is_some_and(|r| r.id == artifact_id))
        {
            return canonical_sha256_hex(&artifact.digest).map(str::to_owned);
        }
        let next = resp
            .page
            .as_ref()
            .filter(|p| p.has_more && !p.next_page_token.is_empty());
        let Some(next) = next else {
            break;
        };
        if next.next_page_token == page_token {
            break;
        }
        page_token = next.next_page_token.clone();
    }
    None
}

async fn collect_hunk_artifact_stream(
    mut stream: akort_client::ArtifactStream,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|err| err.to_string())?;
        let total = usize::try_from(chunk.total_bytes).unwrap_or(usize::MAX);
        if total > max_bytes {
            return Err(format!("Hunk diff exceeds {max_bytes}-byte display cap"));
        }
        let next_len = buf.len().saturating_add(chunk.data.len());
        if next_len > max_bytes {
            return Err(format!("Hunk diff exceeds {max_bytes}-byte display cap"));
        }
        buf.extend_from_slice(&chunk.data);
        if chunk.final_chunk {
            break;
        }
    }
    Ok(buf)
}

async fn collect_hunk_chunks(
    client: &std::sync::Arc<dyn akort_client::AkortClient>,
    target: &v1::Target,
    body_ref: &v1::Ref,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut chunks = Vec::new();
    let mut page_token = String::new();
    for _ in 0..MAX_CHUNK_PAGES {
        let req = v1::ListChunksRequest {
            window: Some(v1::Window {
                target: Some(target.clone()),
                page: Some(v1::PageRequest {
                    page_size: 64,
                    page_token: page_token.clone(),
                }),
                ..Default::default()
            }),
            source: Some(body_ref.clone()),
        };
        let resp = client.list_chunks(req).await.map_err(|e| e.to_string())?;
        chunks.extend(resp.rows);
        let next = resp
            .page
            .as_ref()
            .filter(|p| p.has_more && !p.next_page_token.is_empty());
        let Some(next) = next else {
            break;
        };
        if next.next_page_token == page_token {
            break;
        }
        page_token = next.next_page_token.clone();
    }
    chunks.sort_by_key(|c| c.ordinal);
    let mut bytes = Vec::new();
    for chunk in chunks {
        let next_len = bytes.len().saturating_add(chunk.data.len());
        if next_len > max_bytes {
            return Err(format!("Hunk diff exceeds {max_bytes}-byte display cap"));
        }
        bytes.extend_from_slice(&chunk.data);
    }
    Ok(bytes)
}

pub fn ensure_hunk_body_fetched(
    session: &DesktopSession,
    hunk: &v1::Hunk,
    cx: &mut Context<DesktopSession>,
) -> HunkBodyState {
    let Some(body_ref) = hunk.body_ref.as_ref() else {
        return HunkBodyState::Unavailable("No patch body attached to this hunk.".to_owned());
    };
    let env_id = session.snapshot.environment_id.clone();
    let Some(key) = hunk_body_key(&env_id, hunk) else {
        return HunkBodyState::Unavailable("No patch body attached to this hunk.".to_owned());
    };
    {
        let cache = &mut cx.default_global::<PrFetchState>().hunk_bodies;
        if let Some(state) = cache.entries.get(&key) {
            return state.clone();
        }
        if cache.in_flight.contains(&key) {
            return HunkBodyState::Loading;
        }
        cache.in_flight.insert(key.clone());
    }
    let body_ref = body_ref.clone();
    let target = v1::Target {
        environment_id: if body_ref.environment_id.is_empty() {
            env_id
        } else {
            body_ref.environment_id.clone()
        },
        entity_id: Some(body_ref.id.clone()),
        ..Default::default()
    };
    let client = session.store.client();
    let lookup_client = client.clone();
    let lookup_target = target.clone();
    let lookup_id = body_ref.id.clone();
    let lookup_handle = session.rt.spawn(async move {
        lookup_artifact_sha256(&lookup_client, &lookup_target, &lookup_id).await
    });
    let rt = session.rt.clone();
    cx.spawn(async move |this, cx| {
        let state = match lookup_handle.await {
            Ok(Some(expected_sha)) => {
                let rpc = this
                    .read_with(cx, |session, _| {
                        session.fetch_artifact(target.clone(), &body_ref.id, &expected_sha)
                    })
                    .ok();
                match rpc {
                    Some(rpc) => match rt
                        .spawn(async move {
                            let stream = rpc.await.map_err(|err| {
                                format!("Could not load hunk diff artifact: {err}")
                            })?;
                            collect_hunk_artifact_stream(stream, MAX_HUNK_BODY_BYTES).await
                        })
                        .await
                    {
                        Ok(Ok(bytes)) if !bytes.is_empty() => {
                            HunkBodyState::Ready(String::from_utf8_lossy(&bytes).into_owned())
                        }
                        Ok(Ok(_)) => {
                            HunkBodyState::Unavailable("Hunk patch body is empty.".to_owned())
                        }
                        Ok(Err(reason)) => HunkBodyState::Unavailable(reason),
                        Err(err) => {
                            HunkBodyState::Unavailable(format!("Hunk fetch task failed: {err}"))
                        }
                    },
                    None => {
                        HunkBodyState::Unavailable("Session closed during hunk fetch.".to_owned())
                    }
                }
            }
            Ok(None) => match rt
                .spawn(async move {
                    collect_hunk_chunks(&client, &target, &body_ref, MAX_HUNK_BODY_BYTES).await
                })
                .await
            {
                Ok(Ok(bytes)) if !bytes.is_empty() => {
                    HunkBodyState::Ready(String::from_utf8_lossy(&bytes).into_owned())
                }
                Ok(Ok(_)) => HunkBodyState::Unavailable("Hunk patch body is empty.".to_owned()),
                _ => HunkBodyState::Unavailable(
                    "Patch body not available from backend for this hunk.".to_owned(),
                ),
            },
            Err(err) => HunkBodyState::Unavailable(format!("Hunk lookup task failed: {err}")),
        };
        cx.update(|cx| {
            let cache = &mut cx.default_global::<PrFetchState>().hunk_bodies;
            cache.in_flight.remove(&key);
            cache.insert(key, state);
        });
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
    HunkBodyState::Loading
}

pub fn build_resolve_thread_command(
    store: &akort_client::AkortStore,
    thread: &v1::ReviewThread,
    resolved: bool,
) -> Result<Command, String> {
    let thread_id = thread
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Missing review thread reference".to_owned())?;
    let expected_revision = thread.r#ref.as_ref().map_or(0, |r| r.revision);
    let target = v1::Target {
        environment_id: store.scope().environment_id.clone(),
        entity_id: Some(thread_id.to_owned()),
        ..Default::default()
    };
    let meta = Some(v1::CommandMeta {
        client_request_id: String::new(),
        target: Some(target),
        expected_revision,
        device_id: store.scope().device_id.clone(),
    });
    Ok(Command::ResolveThread(v1::ResolveThreadRequest {
        meta,
        thread_id: thread_id.to_owned(),
        resolved,
    }))
}

pub fn resolve_pr_thread(
    session: &mut DesktopSession,
    thread: &v1::ReviewThread,
    resolved: bool,
    cx: &mut Context<DesktopSession>,
) {
    let cmd = match build_resolve_thread_command(&session.store, thread, resolved) {
        Ok(cmd) => cmd,
        Err(err) => {
            session.push_error_toast(err, None, cx);
            return;
        }
    };
    let thread_id = thread
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let pr_id = thread.pr_id.clone();
    let env_id = session.snapshot.environment_id.clone();
    let op_key = (env_id.clone(), thread_id);
    if !cx
        .default_global::<PrFetchState>()
        .ui_local
        .pending_thread_ops
        .insert(op_key.clone())
    {
        return;
    }
    let rpc = session.store.submit(cmd);
    let handle = session.rt.spawn(rpc);
    let success_msg = if resolved {
        "Review thread resolved"
    } else {
        "Review thread reopened"
    };
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        cx.update(|cx| {
            cx.default_global::<PrFetchState>()
                .ui_local
                .pending_thread_ops
                .remove(&op_key);
        });
        let _ = this.update(cx, |session, cx| {
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("resolve review thread", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        session.last_error = None;
                        if !pr_id.is_empty() {
                            let fp = session
                                .snapshot
                                .prs
                                .get(&pr_id)
                                .map(pr_threads_fingerprint)
                                .unwrap_or_default();
                            request_manual_pr_collection_refresh(
                                session,
                                PrCollectionKind::Threads,
                                &pr_id,
                                &fp,
                                cx,
                            );
                        }
                        session.push_info_toast(success_msg, None, cx);
                    }
                    ReceiptOutcome::Rejected(msg) | ReceiptOutcome::Failed(msg) => {
                        session.last_error = Some(msg.clone());
                        session.push_error_toast(msg, None, cx);
                    }
                },
                Ok(Err(err)) => {
                    let msg = format!("resolve review thread: {err}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
                Err(join) => {
                    let msg = format!("resolve review thread: {join}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn reply_to_pr_thread(
    session: &mut DesktopSession,
    thread: &v1::ReviewThread,
    head_sha: &str,
    body: String,
    cx: &mut Context<DesktopSession>,
) {
    let trimmed = body.trim().to_owned();
    if trimmed.is_empty() {
        session.push_error_toast("Reply body cannot be empty", None, cx);
        return;
    }
    let head = head_sha.trim().to_owned();
    if head.is_empty() {
        session.push_error_toast("Cannot reply: missing PR head commit SHA", None, cx);
        return;
    }
    let Some(thread_id) = thread
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
    else {
        session.push_error_toast("Missing review thread reference", None, cx);
        return;
    };
    let expected_revision = thread.r#ref.as_ref().map_or(0, |r| r.revision);
    let pr_id = thread.pr_id.clone();
    let env_id = session.snapshot.environment_id.clone();
    let op_key = (env_id.clone(), thread_id.clone());
    if !cx
        .default_global::<PrFetchState>()
        .ui_local
        .pending_thread_ops
        .insert(op_key.clone())
    {
        return;
    }
    let store = session.store.clone();
    let target = v1::Target {
        environment_id: store.scope().environment_id.clone(),
        entity_id: Some(thread_id.clone()),
        ..Default::default()
    };
    let device_id = store.scope().device_id.clone();
    let thread_for_rpc = thread_id.clone();
    let handle = session.rt.spawn(async move {
        let message_ref = store
            .stage_for(
                v1::StagePurpose::MessageBody,
                target.clone(),
                trimmed.into_bytes(),
            )
            .await?;
        let request = v1::ReplyRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: String::new(),
                target: Some(target),
                expected_revision,
                device_id,
            }),
            thread_id: thread_for_rpc,
            head_sha: head,
            message_ref: Some(message_ref),
        };
        store.submit(Command::Reply(request)).await
    });
    let input_key = format!("pr-thread-reply-{thread_id}");
    let pr_for_state = pr_id.clone();
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        cx.update(|cx| {
            cx.default_global::<PrFetchState>()
                .ui_local
                .pending_thread_ops
                .remove(&op_key);
        });
        let _ = this.update(cx, |session, cx| {
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("reply to review thread", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        session.last_error = None;
                        let input = text_input::input_for(
                            &input_key,
                            TextInputConfig::single_line("Write a reply…"),
                            cx,
                        );
                        input.update(cx, |ti, cx| ti.sync_external("", cx));
                        {
                            let ui = &mut cx.default_global::<PrFetchState>().ui_local;
                            let reply_key = (env_id.clone(), pr_for_state.clone());
                            if ui.replying_thread.get(&reply_key).map(String::as_str)
                                == Some(thread_id.as_str())
                            {
                                ui.replying_thread.remove(&reply_key);
                            }
                        }
                        if !pr_id.is_empty() {
                            let fp = session
                                .snapshot
                                .prs
                                .get(&pr_id)
                                .map(pr_threads_fingerprint)
                                .unwrap_or_default();
                            request_manual_pr_collection_refresh(
                                session,
                                PrCollectionKind::Threads,
                                &pr_id,
                                &fp,
                                cx,
                            );
                        }
                        session.push_info_toast("Reply posted", None, cx);
                    }
                    ReceiptOutcome::Rejected(msg) | ReceiptOutcome::Failed(msg) => {
                        session.last_error = Some(msg.clone());
                        session.push_error_toast(msg, None, cx);
                    }
                },
                Ok(Err(err)) => {
                    let msg = format!("reply to review thread: {err}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
                Err(join) => {
                    let msg = format!("reply to review thread: {join}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn compute_pr_diffstat(changes: &[&v1::ChangedFile]) -> PrDiffstat {
    let mut additions = 0u64;
    let mut deletions = 0u64;
    for file in changes {
        additions = additions.saturating_add(file.additions);
        deletions = deletions.saturating_add(file.deletions);
    }
    PrDiffstat {
        file_count: changes.len(),
        additions,
        deletions,
    }
}

pub fn format_pr_diffstat(stat: &PrDiffstat) -> String {
    let unit = if stat.file_count == 1 {
        "file"
    } else {
        "files"
    };
    format!(
        "{} {unit} · +{} −{}",
        stat.file_count, stat.additions, stat.deletions
    )
}

pub fn summarize_pr_checks(checks: &[&v1::PrCheck]) -> PrChecksSummary {
    let mut summary = PrChecksSummary {
        total: checks.len(),
        ..Default::default()
    };
    for check in checks {
        match check.status.and_then(|s| v1::CheckStatus::try_from(s).ok()) {
            Some(v1::CheckStatus::Success) => summary.passed += 1,
            Some(v1::CheckStatus::Failure) => {
                summary.failed += 1;
                if !check.name.is_empty() {
                    summary.failed_names.push(check.name.clone());
                }
            }
            Some(v1::CheckStatus::Running) => summary.running += 1,
            Some(v1::CheckStatus::Pending) | None => summary.pending += 1,
            Some(v1::CheckStatus::Skipped) => summary.skipped += 1,
            Some(v1::CheckStatus::Cancelled) => summary.cancelled += 1,
        }
    }
    summary
}

pub fn summarize_pr_threads(threads: &[&v1::ReviewThread]) -> PrThreadsSummary {
    let resolved = threads.iter().filter(|t| t.resolved).count();
    let total = threads.len();
    PrThreadsSummary {
        total,
        open: total.saturating_sub(resolved),
        resolved,
    }
}

pub fn pr_header_status_badge(
    pr: Option<&v1::PullRequest>,
    checks: &[&v1::PrCheck],
    lane_gate: Option<&v1::LaneGate>,
) -> (String, PrBadgeTone) {
    if pr.is_none() {
        return ("No PR selected".to_owned(), PrBadgeTone::Neutral);
    }
    let summary = summarize_pr_checks(checks);
    if summary.failed > 0 {
        return (
            format!(
                "{} check{} failing",
                summary.failed,
                if summary.failed == 1 { "" } else { "s" }
            ),
            PrBadgeTone::Failed,
        );
    }
    if summary.running > 0 || summary.pending > 0 {
        return (
            format!("{}/{} checks · Running", summary.passed, summary.total),
            PrBadgeTone::Running,
        );
    }
    if summary.total > 0 {
        return (
            format!("{}/{} checks · Pass", summary.passed, summary.total),
            PrBadgeTone::Positive,
        );
    }
    if let Some(gate) = lane_gate {
        if gate.eligible && gate.blocker_count == 0 {
            return ("Lane gate · Ready".to_owned(), PrBadgeTone::Positive);
        }
        if gate.blocker_count > 0 {
            return (
                format!(
                    "Lane gate · {} blocker{}",
                    gate.blocker_count,
                    if gate.blocker_count == 1 { "" } else { "s" }
                ),
                PrBadgeTone::Failed,
            );
        }
    }
    ("No checks yet".to_owned(), PrBadgeTone::Neutral)
}

fn parse_unified_hunk_header_starts(line: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<u32>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<u32>().ok()?;
    Some((old_start, new_start))
}

pub fn parse_hunk_diff_lines(hunk: &v1::Hunk, body: &str) -> Vec<ParsedDiffLine> {
    let mut old_line = hunk.old_start.max(1);
    let mut new_line = hunk.new_start.max(1);
    let mut out = Vec::new();
    for raw in body.lines() {
        if raw.starts_with("@@ ") {
            if let Some((parsed_old, parsed_new)) = parse_unified_hunk_header_starts(raw) {
                old_line = parsed_old.max(1);
                new_line = parsed_new.max(1);
            }
            continue;
        }
        if raw.starts_with("+++") || raw.starts_with("---") {
            continue;
        }
        if let Some(code) = raw.strip_prefix('+') {
            out.push(ParsedDiffLine {
                old_line: None,
                new_line: Some(new_line),
                prefix: '+',
                code: code.to_owned(),
                kind: DiffKind::Added,
            });
            new_line = new_line.saturating_add(1);
        } else if let Some(code) = raw.strip_prefix('-') {
            out.push(ParsedDiffLine {
                old_line: Some(old_line),
                new_line: None,
                prefix: '-',
                code: code.to_owned(),
                kind: DiffKind::Removed,
            });
            old_line = old_line.saturating_add(1);
        } else if let Some(code) = raw.strip_prefix(' ') {
            out.push(ParsedDiffLine {
                old_line: Some(old_line),
                new_line: Some(new_line),
                prefix: ' ',
                code: code.to_owned(),
                kind: DiffKind::Context,
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
        } else if raw.starts_with('\\') {
            out.push(ParsedDiffLine {
                old_line: None,
                new_line: None,
                prefix: ' ',
                code: raw.to_owned(),
                kind: DiffKind::Context,
            });
        } else {
            out.push(ParsedDiffLine {
                old_line: Some(old_line),
                new_line: Some(new_line),
                prefix: ' ',
                code: raw.to_owned(),
                kind: DiffKind::Context,
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
        }
    }
    out
}

pub fn default_hunk_quote_range(hunk: &v1::Hunk, lines: &[ParsedDiffLine]) -> (u32, u32) {
    let mut added_span: Option<(u32, u32)> = None;
    for line in lines {
        if line.kind == DiffKind::Added
            && let Some(ln) = line.new_line
        {
            match added_span {
                None => added_span = Some((ln, ln)),
                Some((start, end)) if ln == end.saturating_add(1) => {
                    added_span = Some((start, ln));
                }
                Some(_) => break,
            }
        } else if added_span.is_some() {
            break;
        }
    }
    if let Some(span) = added_span {
        return span;
    }
    if let Some(line) = lines.iter().find_map(|l| l.new_line.or(l.old_line)) {
        return (line, line);
    }
    if hunk.new_start > 0 {
        let end = hunk
            .new_start
            .saturating_add(hunk.new_lines.saturating_sub(1));
        return (hunk.new_start, end);
    }
    if hunk.old_start > 0 {
        let end = hunk
            .old_start
            .saturating_add(hunk.old_lines.saturating_sub(1));
        return (hunk.old_start, end);
    }
    (0, 0)
}

pub fn format_pr_code_quote(
    path: &str,
    start_line: u32,
    end_line: u32,
    head_sha: &str,
) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let loc = if start_line == 0 {
        path.to_owned()
    } else if end_line > start_line {
        format!("{path}:{start_line}-{end_line}")
    } else {
        format!("{path}:{start_line}")
    };
    let head = head_sha.trim();
    if head.is_empty() {
        Some(format!("[quote {loc}]"))
    } else {
        Some(format!("[quote {loc} @ {head}]"))
    }
}

pub fn format_thread_quote(thread: &v1::ReviewThread, pr_head: &str) -> Option<String> {
    let quote = thread.quote.as_ref()?;
    let sha = if quote.sha.trim().is_empty() {
        pr_head
    } else {
        quote.sha.as_str()
    };
    format_pr_code_quote(&quote.path, quote.start_line, quote.end_line, sha)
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
    {
        let state = cx.default_global::<PrFetchState>();
        if !state.should_fetch_pr_guide(&env_id, pr_id, &pr_head, has_guide, is_stale)
            || !state.claim_pr_guide_fetch(&env_id, pr_id, &pr_head, is_stale)
        {
            return;
        }
    }
    let rpc = session.store.review_guide(pr_id);
    let handle = session.rt.spawn(rpc);
    let pr_key = pr_id.to_owned();
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(_)) => {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        _ => {
            cx.update(|cx| {
                cx.default_global::<PrFetchState>()
                    .release_pr_guide_fetch(&env_id, &pr_key, &pr_head, is_stale);
            });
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
