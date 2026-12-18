//! PRs: linked pull requests, AI review guide, checks, follow-ups triage and Change Drawer.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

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
    "No review guide generated yet for this PR. Click Generate guide to summarize changes and project witness evidence."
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
    let drawer_open = view.pr_diff_open || view.pr_sub_tab == PrSubTab::Changes;

    let body = match view.pr_sub_tab {
        PrSubTab::Overview => render_ai_review_guide(
            session,
            selected,
            &selected_pr_id,
            lane_id.as_deref(),
            &checks,
            &threads,
            target,
            bump,
            cx,
        ),
        PrSubTab::Checks => render_checks(
            session,
            selected,
            &selected_pr_id,
            lane_id.as_deref(),
            &checks,
            bump,
            cx,
        ),
        PrSubTab::Threads => render_threads(
            session,
            selected,
            &selected_pr_id,
            &threads,
            target,
            bump,
            cx,
        ),
        PrSubTab::Changes => render_changes_list(
            session,
            selected,
            &selected_pr_id,
            &changes,
            target,
            bump,
            cx,
        ),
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
            &selected_pr_id,
            lane_id.as_deref(),
            &checks,
            &threads,
            &changes,
            &view,
            target,
            bump,
            cx,
        ))
        .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(body));

    if drawer_open {
        content = content.child(render_change_drawer(
            session,
            selected,
            &selected_pr_id,
            &changes,
            target,
            bump,
            cx,
        ));
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(render_toolbar(
            session,
            selected,
            &selected_pr_id,
            &view,
            target,
            bump,
            cx,
        ))
        .child(content)
        .child(render_action_strip(
            session,
            selected,
            lane_id.as_deref(),
            &selected_pr_id,
            drawer_open,
            bump,
            cx,
        ))
        .into_any_element()
}

fn render_toolbar(
    session: &DesktopSession,
    selected: Option<&v1::PullRequest>,
    selected_pr_id: &str,
    _view: &PrViewState,
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let linked_count = session
        .snapshot
        .prs
        .values()
        .filter(|pr| !pr.lane_id.is_empty())
        .count();
    let repo_count = session
        .snapshot
        .prs
        .values()
        .map(|pr| pr.repo_id.as_str())
        .filter(|repo| !repo.is_empty())
        .collect::<BTreeSet<_>>()
        .len();

    let selector_items = pr_selector_items(&session.snapshot, false);
    let mut selectors = div().flex().flex_row().items_center().gap(px(4.0));
    if selector_items.is_empty() {
        selectors = selectors.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "No linked PRs",
        ));
    }
    for (idx, (id, label)) in selector_items.into_iter().enumerate() {
        let active = selected_pr_id == id;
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

    let watch_pr_id = selected_pr_id.to_owned();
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
    pr_id: &str,
    lane_id: Option<&str>,
    checks: &[&v1::PrCheck],
    threads: &[&v1::ReviewThread],
    changes: &[&v1::ChangedFile],
    view: &PrViewState,
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let title = pr_title(pr_id, pr);
    let branch_line = match pr {
        Some(p) if !p.branch.is_empty() && !p.base.is_empty() => {
            format!("{} → {}", p.branch, p.base)
        }
        Some(p) if !p.branch.is_empty() => p.branch.clone(),
        _ => "No branch".to_owned(),
    };
    let head_sha = pr.map(|p| p.head_sha.as_str()).unwrap_or("");
    let untriaged = pr_untriaged_count(session, lane_id);
    let diffstat = compute_pr_diffstat(changes);
    let lane_gate = lane_id.and_then(|id| session.snapshot.lane_gates.get(id));
    let (badge_text, badge_tone) = pr_header_status_badge(pr, checks, lane_gate);
    let (badge_bg, badge_fg) = match badge_tone {
        PrBadgeTone::Positive => (theme::STATUS_POSITIVE, AgentState::Running.color()),
        PrBadgeTone::Failed => (theme::STATUS_RED, AgentState::Failed.color()),
        PrBadgeTone::Running => (theme::STATUS_BLUE, AgentState::Waiting.color()),
        PrBadgeTone::Neutral => (theme::RAISED, theme::MUTED),
    };

    let sub_tabs = [
        (PrSubTab::Overview, "AI review guide".to_owned()),
        (PrSubTab::Checks, format!("Checks {}", checks.len())),
        (PrSubTab::Threads, format!("Threads {}", threads.len())),
        (PrSubTab::Changes, format!("Changes {}", changes.len())),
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
        .when(pr.is_some(), |row| {
            row.child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                format_pr_diffstat(&diffstat),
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
                        .bg(badge_bg)
                        .font_family(theme::FONT_MONO)
                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                        .text_color(badge_fg)
                        .child(badge_text),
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
    checks: &[&v1::PrCheck],
    threads: &[&v1::ReviewThread],
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let head = pr.map(|p| p.head_sha.as_str()).unwrap_or("");
    let branch = pr
        .map(|p| p.branch.as_str())
        .filter(|b| !b.is_empty())
        .unwrap_or("no branch");
    let untriaged = pr_untriaged_count(session, lane_id);
    let attestation = lane_id.and_then(|id| {
        cx.try_global::<PrFetchState>()
            .and_then(|state| state.cached_lane_attestation(&session.snapshot.environment_id, id))
    });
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
    let generate_target = can_generate_guide(pr, false);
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
            fallback_narrative_copy(false),
        ));
    }

    let head_display = if head.is_empty() { "pending" } else { head };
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
                            format!("{branch} · head {head_display}"),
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
                                format!(
                                    "{} red-before-green witness{} attached; {untriaged} review follow-up{} require triage before landing.",
                                    narrative.witnesses.len(),
                                    if narrative.witnesses.len() == 1 { "" } else { "es" },
                                    if untriaged == 1 { "" } else { "s" }
                                ),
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
                        format!(
                            "No red-before-green witness attached; {untriaged} review follow-up{} require triage before landing.",
                            if untriaged == 1 { "" } else { "s" }
                        ),
                    )),
            )
        });

    let checks_summary = summarize_pr_checks(checks);
    let mut scroll = div()
        .id("pr-overview-scroll")
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(12.0))
        .overflow_y_scroll()
        .child(narrative_card);

    if checks_summary.failed > 0 {
        let failed_summary = checks_summary.failed_names.join(", ");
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
                                    if failed_summary.is_empty() {
                                        format!("{} failing check(s)", checks_summary.failed)
                                    } else {
                                        failed_summary
                                    },
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        AgentState::Failed.color(),
                        format!("{}/{} passed", checks_summary.passed, checks_summary.total),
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
                        format!(
                            "{} failing check{} block landing until resolved.",
                            checks_summary.failed,
                            if checks_summary.failed == 1 { "" } else { "s" }
                        ),
                    ))
                    .child(
                        components::secondary_button(
                            "pr-overview-view-checks",
                            format!("View checks ({})", checks_summary.total),
                        )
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
        scroll = scroll.child(failed_ci_card);
    }

    let open_threads: Vec<&v1::ReviewThread> =
        threads.iter().copied().filter(|t| !t.resolved).collect();
    if !open_threads.is_empty() {
        let mut thread_cards = div().flex().flex_col().gap(px(6.0));
        for (idx, thread) in open_threads.iter().enumerate() {
            let loc = thread
                .quote
                .as_ref()
                .and_then(quote_location)
                .or_else(|| thread.r#ref.as_ref().map(|r| r.id.clone()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Review thread".to_owned());
            let meta = format!(
                "Open · {} comment{}",
                thread.comment_count,
                if thread.comment_count == 1 { "" } else { "s" }
            );
            thread_cards = thread_cards.child(
                div()
                    .id(("pr-overview-thread", idx))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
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
            );
        }
        scroll = scroll.child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(components::section_label(format!(
                    "UNRESOLVED THREADS ({})",
                    open_threads.len()
                )))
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

fn check_status_presentation(status: Option<i32>) -> (&'static str, &'static str, Token, Token) {
    match status.and_then(|raw| v1::CheckStatus::try_from(raw).ok()) {
        Some(v1::CheckStatus::Success) => {
            ("check", "Passed", theme::PANEL, AgentState::Running.color())
        }
        Some(v1::CheckStatus::Failure) => {
            ("x", "Failed", theme::STATUS_RED, AgentState::Failed.color())
        }
        Some(v1::CheckStatus::Running) => (
            "loader",
            "Running",
            theme::STATUS_BLUE,
            AgentState::Waiting.color(),
        ),
        Some(v1::CheckStatus::Pending) | None => ("loader", "Pending", theme::PANEL, theme::MUTED),
        Some(v1::CheckStatus::Skipped) => ("ban", "Skipped", theme::PANEL, theme::TERTIARY),
        Some(v1::CheckStatus::Cancelled) => ("ban", "Cancelled", theme::PANEL, theme::TERTIARY),
    }
}

fn render_checks(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    pr_id: &str,
    lane_id: Option<&str>,
    checks: &[&v1::PrCheck],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = &session.snapshot.environment_id;
    let loading = cx.try_global::<PrFetchState>().is_some_and(|state| {
        state
            .collections
            .is_loading(env_id, PrCollectionKind::Checks, pr_id)
    });
    let summary = summarize_pr_checks(checks);
    let owner_agent = resolve_pr_owner_agent(&session.snapshot, lane_id);
    let owner_label = owner_agent
        .as_deref()
        .and_then(|id| session.agent(id))
        .map(|a| a.title.clone());

    let refresh_btn: AnyElement = if pr_id.is_empty() {
        components::disabled_cta(
            "pr-checks-refresh-disabled",
            "Refresh checks",
            "No PR selected",
        )
        .h(px(24.0))
        .px(px(8.0))
        .into_any_element()
    } else {
        let refresh_pr = pr_id.to_owned();
        let fp = pr.map(pr_checks_fingerprint).unwrap_or_default();
        components::secondary_button("pr-checks-refresh", "Refresh checks")
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |session, _, _, cx| {
                request_manual_pr_collection_refresh(
                    session,
                    PrCollectionKind::Checks,
                    &refresh_pr,
                    &fp,
                    cx,
                );
            }))
            .into_any_element()
    };

    let heading_label = if summary.total == 0 {
        "CHECKS".to_owned()
    } else {
        format!("CHECKS · {} of {} passed", summary.passed, summary.total)
    };
    let summary_detail = if summary.failed > 0 {
        (
            format!(
                "{} failed · {}",
                summary.failed,
                summary.failed_names.join(", ")
            ),
            AgentState::Failed.color(),
        )
    } else if summary.running > 0 || summary.pending > 0 {
        (
            format!("{} running · {} pending", summary.running, summary.pending),
            AgentState::Waiting.color(),
        )
    } else if summary.total > 0 {
        ("All checks passed".to_owned(), AgentState::Running.color())
    } else if loading {
        ("Loading checks…".to_owned(), theme::MUTED)
    } else {
        ("0 checks reported".to_owned(), theme::MUTED)
    };

    let mut rows = div().flex().flex_col().gap(px(6.0));
    if checks.is_empty() {
        let empty_msg = if pr.is_none() {
            "Select a PR to view CI checks."
        } else if loading {
            "Loading PR checks…"
        } else {
            "No checks reported yet for this PR."
        };
        rows = rows.child(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::MUTED,
                    empty_msg,
                )),
        );
    } else {
        for (idx, check) in checks.iter().enumerate() {
            let (icon_name, status_text, bg, accent) = check_status_presentation(check.status);
            let is_failed = check.status == Some(v1::CheckStatus::Failure as i32);
            let target_agent = owner_agent.clone();
            let target_label = owner_label.clone();
            let name = if check.name.is_empty() {
                check
                    .r#ref
                    .as_ref()
                    .map(|r| r.id.clone())
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| "unnamed check".to_owned())
            } else {
                check.name.clone()
            };
            let detail = if check.head_sha.is_empty() {
                status_text.to_owned()
            } else {
                let short_sha: String = check.head_sha.chars().take(7).collect();
                format!("{status_text} · {short_sha}")
            };

            rows = rows.child(
                div()
                    .id(("pr-check-row", idx))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(bg)
                    .border_1()
                    .border_color(if is_failed {
                        AgentState::Failed.color()
                    } else {
                        theme::CARD_EDGE
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(components::icon(icon_name, 13.0, accent))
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
                                if is_failed {
                                    AgentState::Failed.color()
                                } else {
                                    theme::TERTIARY
                                },
                                detail,
                            ))
                            .when(is_failed, |row| {
                                if let (Some(agent_id), Some(label)) = (target_agent, target_label)
                                {
                                    row.child(
                                        components::secondary_button(
                                            ("pr-check-send", idx),
                                            format!("Send to {label}"),
                                        )
                                        .h(px(24.0))
                                        .px(px(8.0))
                                        .on_click(
                                            cx.listener(move |session, _, _, cx| {
                                                open_pr_owner_or_toast(
                                                    session,
                                                    Some(agent_id.as_str()),
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                } else {
                                    row.child(
                                        components::disabled_cta(
                                            ("pr-check-send-disabled", idx),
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
    }

    div()
        .id("pr-checks-scroll")
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(10.0))
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::section_label(heading_label))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            summary_detail.1,
                            summary_detail.0,
                        ))
                        .child(refresh_btn),
                ),
        )
        .child(rows)
        .into_any_element()
}

fn ensure_thread_reply_input(
    thread_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let key = format!("pr-thread-reply-{thread_id}");
    text_input::input_for(&key, TextInputConfig::single_line("Write a reply…"), cx)
}

#[allow(clippy::too_many_arguments)]
fn render_threads(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    pr_id: &str,
    threads: &[&v1::ReviewThread],
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = session.snapshot.environment_id.clone();
    let loading = cx.try_global::<PrFetchState>().is_some_and(|state| {
        state
            .collections
            .is_loading(&env_id, PrCollectionKind::Threads, pr_id)
    });
    let summary = summarize_pr_threads(threads);
    let pr_head = pr.map(|p| p.head_sha.clone()).unwrap_or_default();
    let active_reply_thread = cx.try_global::<PrFetchState>().and_then(|state| {
        state
            .ui_local
            .replying_thread
            .get(&(env_id.clone(), pr_id.to_owned()))
            .cloned()
    });

    let refresh_btn: AnyElement = if pr_id.is_empty() {
        components::disabled_cta(
            "pr-threads-refresh-disabled",
            "Refresh threads",
            "No PR selected",
        )
        .h(px(24.0))
        .px(px(8.0))
        .into_any_element()
    } else {
        let refresh_pr = pr_id.to_owned();
        let fp = pr.map(pr_threads_fingerprint).unwrap_or_default();
        components::secondary_button("pr-threads-refresh", "Refresh threads")
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |session, _, _, cx| {
                request_manual_pr_collection_refresh(
                    session,
                    PrCollectionKind::Threads,
                    &refresh_pr,
                    &fp,
                    cx,
                );
            }))
            .into_any_element()
    };

    let mut list = div().flex().flex_col().gap(px(8.0));
    if threads.is_empty() {
        let empty_msg = if pr.is_none() {
            "Select a PR to view review threads."
        } else if loading {
            "Loading review threads…"
        } else {
            "No review threads on this PR."
        };
        list = list.child(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::MUTED,
                    empty_msg,
                )),
        );
    } else {
        for (idx, thread) in threads.iter().enumerate() {
            let thread_id = thread
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_default();
            let loc = thread
                .quote
                .as_ref()
                .and_then(quote_location)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if thread_id.is_empty() {
                        "Review thread".to_owned()
                    } else {
                        thread_id.clone()
                    }
                });
            let status_label = if thread.resolved { "Resolved" } else { "Open" };
            let status_bg = if thread.resolved {
                theme::STATUS_POSITIVE
            } else {
                theme::STATUS_WARN
            };
            let status_fg = if thread.resolved {
                AgentState::Running.color()
            } else {
                AgentState::NeedsYou.color()
            };
            let meta = format!(
                "{} comment{}",
                thread.comment_count,
                if thread.comment_count == 1 { "" } else { "s" }
            );
            let quote_chip = format_thread_quote(thread, &pr_head);
            let is_replying =
                !thread_id.is_empty() && active_reply_thread.as_deref() == Some(thread_id.as_str());
            let is_pending = cx.try_global::<PrFetchState>().is_some_and(|state| {
                state
                    .ui_local
                    .pending_thread_ops
                    .contains(&(env_id.clone(), thread_id.clone()))
            });

            let thread_for_resolve = (*thread).clone();
            let next_resolved = !thread.resolved;
            let resolve_label = if thread.resolved { "Reopen" } else { "Resolve" };
            let resolve_btn: AnyElement = if thread_id.is_empty() || is_pending {
                components::disabled_cta(
                    ("pr-thread-resolve-disabled", idx),
                    resolve_label,
                    if is_pending {
                        "Thread update in progress"
                    } else {
                        "Missing review thread reference"
                    },
                )
                .h(px(24.0))
                .px(px(8.0))
                .into_any_element()
            } else {
                components::secondary_button(("pr-thread-resolve", idx), resolve_label)
                    .h(px(24.0))
                    .px(px(8.0))
                    .on_click(cx.listener(move |session, _, _, cx| {
                        resolve_pr_thread(session, &thread_for_resolve, next_resolved, cx);
                    }))
                    .into_any_element()
            };

            let reply_toggle_btn: AnyElement = if thread_id.is_empty() || pr_head.is_empty() {
                components::disabled_cta(
                    ("pr-thread-reply-disabled", idx),
                    "Reply",
                    if pr_head.is_empty() {
                        "Missing PR head commit SHA"
                    } else {
                        "Missing review thread reference"
                    },
                )
                .h(px(24.0))
                .px(px(8.0))
                .into_any_element()
            } else {
                let env_toggle = env_id.clone();
                let pr_toggle = pr_id.to_owned();
                let tid_toggle = thread_id.clone();
                components::secondary_button(
                    ("pr-thread-reply-toggle", idx),
                    if is_replying { "Close reply" } else { "Reply" },
                )
                .h(px(24.0))
                .px(px(8.0))
                .on_click(cx.listener(move |_, _, _, cx| {
                    let ui = &mut cx.default_global::<PrFetchState>().ui_local;
                    let key = (env_toggle.clone(), pr_toggle.clone());
                    if ui.replying_thread.get(&key).map(String::as_str) == Some(tid_toggle.as_str())
                    {
                        ui.replying_thread.remove(&key);
                    } else {
                        ui.replying_thread.insert(key, tid_toggle.clone());
                    }
                    cx.notify();
                }))
                .into_any_element()
            };

            let mut actions_row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(reply_toggle_btn)
                .child(resolve_btn);
            if let Some(chip) = quote_chip {
                let quote_target = target.clone();
                actions_row = actions_row.child(
                    components::secondary_button(("pr-thread-quote", idx), "Quote anchor")
                        .h(px(24.0))
                        .px(px(8.0))
                        .on_click(cx.listener(move |session, _, _, cx| {
                            let mission_id = quote_target.mission_id(session, cx);
                            session.append_quote_for_mission(&mission_id, &chip, cx);
                        })),
                );
            }

            let mut card = div()
                .id(("pr-thread-card", idx))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(if thread.resolved {
                    theme::CARD_EDGE
                } else {
                    theme::HOVER_EDGE
                })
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
                                .child(components::mono(
                                    theme::size::MONO_LOG + bump,
                                    theme::ACCENT,
                                    loc,
                                ))
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .bg(status_bg)
                                        .font_family(theme::FONT_MONO)
                                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                        .text_color(status_fg)
                                        .child(status_label),
                                ),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            meta,
                        )),
                )
                .child(actions_row);

            if is_replying {
                let reply_input = ensure_thread_reply_input(&thread_id, cx);
                let reply_input_for_send = reply_input.clone();
                let thread_for_reply = (*thread).clone();
                let head_for_reply = pr_head.clone();
                let env_cancel = env_id.clone();
                let pr_cancel = pr_id.to_owned();
                card = card.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .pt(px(6.0))
                        .border_t_1()
                        .border_color(theme::HAIRLINE)
                        .child(
                            div()
                                .flex_1()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .bg(theme::BG)
                                .border_1()
                                .border_color(theme::INPUT_EDGE)
                                .child(reply_input),
                        )
                        .child(
                            components::primary_button(("pr-thread-reply-send", idx), "Send reply")
                                .h(px(26.0))
                                .px(px(10.0))
                                .on_click(cx.listener(move |session, _, _, cx| {
                                    let body = reply_input_for_send.read(cx).text().to_owned();
                                    reply_to_pr_thread(
                                        session,
                                        &thread_for_reply,
                                        &head_for_reply,
                                        body,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            components::secondary_button(("pr-thread-reply-cancel", idx), "Cancel")
                                .h(px(26.0))
                                .px(px(8.0))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.default_global::<PrFetchState>()
                                        .ui_local
                                        .replying_thread
                                        .remove(&(env_cancel.clone(), pr_cancel.clone()));
                                    cx.notify();
                                })),
                        ),
                );
            }

            list = list.child(card);
        }
    }

    div()
        .id("pr-threads-scroll")
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(10.0))
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::section_label(format!(
                    "REVIEW THREADS ({})",
                    summary.total
                )))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            format!("{} open · {} resolved", summary.open, summary.resolved),
                        ))
                        .child(refresh_btn),
                ),
        )
        .child(list)
        .into_any_element()
}

fn file_change_kind_label(kind: Option<i32>) -> (&'static str, Token) {
    match kind.and_then(|raw| v1::FileChangeKind::try_from(raw).ok()) {
        Some(v1::FileChangeKind::Added) => ("Added", AgentState::Running.color()),
        Some(v1::FileChangeKind::Deleted) => ("Deleted", AgentState::Failed.color()),
        Some(v1::FileChangeKind::Renamed) => ("Renamed", AgentState::Waiting.color()),
        Some(v1::FileChangeKind::Modified) | None => ("Modified", theme::ACCENT),
    }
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

#[allow(clippy::too_many_arguments)]
fn render_changes_list(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    pr_id: &str,
    changes: &[&v1::ChangedFile],
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = session.snapshot.environment_id.clone();
    let loading = cx.try_global::<PrFetchState>().is_some_and(|state| {
        state
            .collections
            .is_loading(&env_id, PrCollectionKind::Changes, pr_id)
    });
    let diffstat = compute_pr_diffstat(changes);

    let refresh_btn: AnyElement = if pr_id.is_empty() {
        components::disabled_cta(
            "pr-changes-refresh-disabled",
            "Refresh changes",
            "No PR selected",
        )
        .h(px(24.0))
        .px(px(8.0))
        .into_any_element()
    } else {
        let refresh_pr = pr_id.to_owned();
        let fp = pr.map(pr_changes_fingerprint).unwrap_or_default();
        components::secondary_button("pr-changes-refresh", "Refresh changes")
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |session, _, _, cx| {
                cx.default_global::<PrFetchState>()
                    .hunk_bodies
                    .clear_unavailable_for_env(&session.snapshot.environment_id);
                request_manual_pr_collection_refresh(
                    session,
                    PrCollectionKind::Changes,
                    &refresh_pr,
                    &fp,
                    cx,
                );
            }))
            .into_any_element()
    };

    let mut list = div().flex().flex_col().gap(px(6.0));
    if changes.is_empty() {
        let empty_msg = if pr.is_none() {
            "Select a PR to view changed files."
        } else if loading {
            "Loading changed files…"
        } else {
            "No changed files projected yet for this PR."
        };
        list = list.child(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::MUTED,
                    empty_msg,
                )),
        );
    } else {
        for (idx, file) in changes.iter().enumerate() {
            let file_id = changed_file_id(file);
            let (kind_label, kind_color) = file_change_kind_label(file.change);
            let display_path = match file.old_path.as_deref().filter(|p| !p.is_empty()) {
                Some(old) if old != file.path => format!("{old} → {}", file.path),
                _ => file.path.clone(),
            };
            let stat = format!("+{} −{}", file.additions, file.deletions);
            let env_click = env_id.clone();
            let pr_click = pr_id.to_owned();
            let fid_click = file_id.clone();
            let hunk_fp = file_hunks_fingerprint(file);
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
                            cx.default_global::<PrFetchState>().ui_local.drawer.insert(
                                (env_click.clone(), pr_click.clone()),
                                PrDrawerSelection {
                                    file_id: Some(fid_click.clone()),
                                    hunk_id: None,
                                    line_range: None,
                                },
                            );
                            spawn_pr_collection_refresh(
                                session,
                                PrCollectionKind::Hunks,
                                &fid_click,
                                &hunk_fp,
                                cx,
                            );
                            diff_target.update(session, cx, |v| {
                                v.pr_diff_open = true;
                            });
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(theme::RAISED)
                                    .font_family(theme::FONT_MONO)
                                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                    .text_color(kind_color)
                                    .child(kind_label),
                            )
                            .child(components::mono(
                                theme::size::MONO_LOG + bump,
                                theme::INK,
                                display_path,
                            )),
                    )
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::TERTIARY,
                        stat,
                    )),
            );
        }
    }

    div()
        .id("pr-changes-scroll")
        .flex()
        .flex_col()
        .size_full()
        .p(px(16.0))
        .gap(px(10.0))
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::section_label(format!(
                    "CHANGED FILES ({})",
                    changes.len()
                )))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            format_pr_diffstat(&diffstat),
                        ))
                        .child(refresh_btn),
                ),
        )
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

#[allow(clippy::too_many_arguments)]
fn render_change_drawer(
    session: &DesktopSession,
    pr: Option<&v1::PullRequest>,
    pr_id: &str,
    changes: &[&v1::ChangedFile],
    target: &PrInteractionTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = session.snapshot.environment_id.clone();
    let head = pr.map(|p| p.head_sha.clone()).unwrap_or_default();
    let active_file = resolve_active_changed_file(cx, &env_id, pr_id, changes);
    let active_file_id = active_file.map(changed_file_id).unwrap_or_default();
    if let Some(file) = active_file
        && !active_file_id.is_empty()
    {
        spawn_pr_collection_refresh(
            session,
            PrCollectionKind::Hunks,
            &active_file_id,
            &file_hunks_fingerprint(file),
            cx,
        );
    }
    let hunks = if active_file_id.is_empty() {
        Vec::new()
    } else {
        session.pr_hunks(&active_file_id)
    };
    let hunks_loading = cx.try_global::<PrFetchState>().is_some_and(|state| {
        state
            .collections
            .is_loading(&env_id, PrCollectionKind::Hunks, &active_file_id)
    });
    let active_hunk = resolve_active_hunk(cx, &env_id, pr_id, &hunks);
    let active_hunk_id = active_hunk.map(hunk_id_of).unwrap_or_default();
    let hunk_body_state = active_hunk.map(|hunk| ensure_hunk_body_fetched(session, hunk, cx));
    let parsed_lines = match (active_hunk, &hunk_body_state) {
        (Some(hunk), Some(HunkBodyState::Ready(body))) => parse_hunk_diff_lines(hunk, body),
        _ => Vec::new(),
    };
    let quote_resolution = active_file.and_then(|file| {
        resolve_drawer_quote_chip(cx, &env_id, pr_id, file, active_hunk, &parsed_lines, &head)
    });
    let selected_range = quote_resolution.as_ref().map(|(s, e, _)| (*s, *e));

    let mut diff_rows = div().flex().flex_col().w_full();
    if active_file.is_none() {
        let msg = if pr.is_none() {
            "Select a PR to inspect diffs."
        } else if cx.try_global::<PrFetchState>().is_some_and(|state| {
            state
                .collections
                .is_loading(&env_id, PrCollectionKind::Changes, pr_id)
        }) {
            "Loading changed files…"
        } else {
            "No changed files projected for this PR."
        };
        diff_rows = diff_rows.child(div().px(px(12.0)).py(px(10.0)).child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            msg,
        )));
    } else if active_hunk.is_none() {
        let msg = if hunks_loading {
            "Loading hunks…"
        } else {
            "No diff hunks projected for this file."
        };
        diff_rows = diff_rows.child(div().px(px(12.0)).py(px(10.0)).child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            msg,
        )));
    } else {
        match &hunk_body_state {
            Some(HunkBodyState::Loading) | None => {
                diff_rows =
                    diff_rows.child(div().px(px(12.0)).py(px(10.0)).child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        "Loading hunk diff…",
                    )));
            }
            Some(HunkBodyState::Unavailable(reason)) => {
                diff_rows =
                    diff_rows.child(div().px(px(12.0)).py(px(10.0)).child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        reason.clone(),
                    )));
            }
            Some(HunkBodyState::Ready(_)) if parsed_lines.is_empty() => {
                diff_rows =
                    diff_rows.child(div().px(px(12.0)).py(px(10.0)).child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        "Hunk diff has no renderable lines.",
                    )));
            }
            Some(HunkBodyState::Ready(_)) => {
                for (idx, line) in parsed_lines.iter().enumerate() {
                    let line_number = line.new_line.or(line.old_line);
                    let is_selected = line_number.is_some_and(|n| {
                        selected_range.is_some_and(|(s, e)| s > 0 && n >= s && n <= e)
                    });
                    let row_bg: Token = if is_selected {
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
                    let line_no_text = line_number.map(|n| n.to_string()).unwrap_or_default();
                    let env_line = env_id.clone();
                    let pr_line = pr_id.to_owned();
                    let fid_line = active_file_id.clone();
                    let hid_line = active_hunk_id.clone();

                    diff_rows = diff_rows.child(
                        div()
                            .id(("pr-diff-line", idx))
                            .flex()
                            .flex_row()
                            .items_center()
                            .w_full()
                            .min_h(px(theme::size::MONO_LOG_LINE))
                            .bg(row_bg)
                            .when_some(line_number, |row, clicked_line| {
                                row.cursor_pointer().on_click(cx.listener(
                                    move |_, event: &gpui::ClickEvent, _, cx| {
                                        let ui = &mut cx.default_global::<PrFetchState>().ui_local;
                                        let entry = ui
                                            .drawer
                                            .entry((env_line.clone(), pr_line.clone()))
                                            .or_default();
                                        entry.file_id = Some(fid_line.clone());
                                        entry.hunk_id = Some(hid_line.clone());
                                        if event.modifiers().shift
                                            && let Some((prev_start, prev_end)) = entry.line_range
                                        {
                                            let lo = prev_start.min(clicked_line);
                                            let hi = prev_end.max(clicked_line);
                                            entry.line_range = Some((lo, hi));
                                        } else {
                                            entry.line_range = Some((clicked_line, clicked_line));
                                        }
                                        cx.notify();
                                    },
                                ))
                            })
                            .child(div().w(px(3.0)).h(px(theme::size::MONO_LOG_LINE)).bg(
                                if is_selected {
                                    AgentState::Waiting.color()
                                } else {
                                    row_bg
                                },
                            ))
                            .child(
                                div()
                                    .w(px(42.0))
                                    .px(px(6.0))
                                    .font_family(theme::FONT_MONO)
                                    .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                                    .text_color(theme::TERTIARY)
                                    .child(line_no_text),
                            )
                            .child(
                                div()
                                    .w(px(14.0))
                                    .font_family(theme::FONT_MONO)
                                    .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                                    .text_color(code_color)
                                    .child(line.prefix.to_string()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .font_family(theme::FONT_MONO)
                                    .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                                    .text_color(code_color)
                                    .child(line.code.clone()),
                            ),
                    );
                }
            }
        }
    }

    let header_path = active_file
        .map(|f| f.path.clone())
        .unwrap_or_else(|| "No file selected".to_owned());
    let header_hunk = active_hunk
        .map(format_hunk_range_header)
        .unwrap_or_else(|| "No hunk".to_owned());

    let mut switcher_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(12.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme::HAIRLINE);
    for (idx, file) in changes.iter().take(8).enumerate() {
        let fid = changed_file_id(file);
        let active = fid == active_file_id;
        let label = file
            .path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&file.path)
            .to_owned();
        let env_f = env_id.clone();
        let pr_f = pr_id.to_owned();
        let hunk_fp = file_hunks_fingerprint(file);
        switcher_row = switcher_row.child(
            components::pill_chip(label, active)
                .id(("pr-drawer-file-pill", idx))
                .cursor_pointer()
                .on_click(cx.listener(move |session, _, _, cx| {
                    cx.default_global::<PrFetchState>().ui_local.drawer.insert(
                        (env_f.clone(), pr_f.clone()),
                        PrDrawerSelection {
                            file_id: Some(fid.clone()),
                            hunk_id: None,
                            line_range: None,
                        },
                    );
                    spawn_pr_collection_refresh(
                        session,
                        PrCollectionKind::Hunks,
                        &fid,
                        &hunk_fp,
                        cx,
                    );
                    cx.notify();
                })),
        );
    }

    let mut hunk_pills = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .px(px(12.0))
        .py(px(4.0))
        .border_b_1()
        .border_color(theme::HAIRLINE);
    for (idx, hunk) in hunks.iter().enumerate() {
        let hid = hunk_id_of(hunk);
        let active = hid == active_hunk_id;
        let env_h = env_id.clone();
        let pr_h = pr_id.to_owned();
        let fid_h = active_file_id.clone();
        hunk_pills = hunk_pills.child(
            components::pill_chip(format_hunk_range_header(hunk), active)
                .id(("pr-drawer-hunk-pill", idx))
                .cursor_pointer()
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.default_global::<PrFetchState>().ui_local.drawer.insert(
                        (env_h.clone(), pr_h.clone()),
                        PrDrawerSelection {
                            file_id: Some(fid_h.clone()),
                            hunk_id: Some(hid.clone()),
                            line_range: None,
                        },
                    );
                    cx.notify();
                })),
        );
    }

    let footer_label = match (active_file, &quote_resolution) {
        (Some(file), Some((start, end, _))) if *start > 0 => {
            let count = end.saturating_sub(*start).saturating_add(1);
            let span = if end > start {
                format!("{}:{start}-{end}", file.path)
            } else {
                format!("{}:{start}", file.path)
            };
            format!(
                "{span} · {count} line{} selected",
                if count == 1 { "" } else { "s" }
            )
        }
        (Some(file), Some(_)) => format!("{} · file quote", file.path),
        _ => "No changed file available to quote".to_owned(),
    };

    let quote_button: AnyElement = match quote_resolution {
        Some((_, _, chip)) => components::primary_button("pr-quote-selection", "Quote selection")
            .on_click(cx.listener({
                let quote_target = target.clone();
                move |session, _, _, cx| {
                    let target_thread_id = quote_target.mission_id(session, cx);
                    session.append_quote_for_mission(&target_thread_id, &chip, cx);
                }
            }))
            .into_any_element(),
        None => components::disabled_cta(
            "pr-quote-selection-disabled",
            "Quote selection",
            "No live changed file selected",
        )
        .into_any_element(),
    };

    div()
        .absolute()
        .left(px(16.0))
        .right(px(16.0))
        .bottom(px(12.0))
        .flex()
        .flex_col()
        .max_h(px(380.0))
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
                            components::mono(theme::size::MONO_LOG + bump, theme::INK, header_path)
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::ACCENT,
                            header_hunk,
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
        .when(changes.len() > 1, |drawer| drawer.child(switcher_row))
        .when(hunks.len() > 1, |drawer| drawer.child(hunk_pills))
        .child(
            div()
                .id("pr-drawer-diff-scroll")
                .flex_1()
                .min_h(px(0.0))
                .max_h(px(220.0))
                .overflow_y_scroll()
                .py(px(6.0))
                .child(diff_rows),
        )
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
                    footer_label,
                ))
                .child(quote_button),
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
            components::primary_button("pr-send-owner", send_label)
                .on_click(cx.listener(move |session, _, _, cx| {
                    open_pr_owner_or_toast(session, Some(owner_id.as_str()), cx);
                }))
                .into_any_element()
        } else {
            components::secondary_button("pr-send-owner", send_label)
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
        for name in [
            "check",
            "x",
            "ban",
            "loader",
            AgentState::Failed.icon_name(),
        ] {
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

        const LEGACY_FIXTURE_AGENT: &str = "agent-map-view";

        let mut agents = BTreeMap::new();
        agents.insert(
            LEGACY_FIXTURE_AGENT.to_owned(),
            v1::Agent {
                title: "Map view".to_owned(),
                ..Default::default()
            },
        );
        agents.insert(
            "agent-live".to_owned(),
            v1::Agent {
                title: "Worker".to_owned(),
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

    #[test]
    fn collection_refresh_is_single_flight_and_coalesces_dirty_updates() {
        reset_prs_fetch_caches_for_tests();
        assert!(claim_pr_collection_refresh(
            "env-1",
            PrCollectionKind::Checks,
            "pr-10",
            "sha1:1:0"
        ));
        assert!(is_pr_collection_loading(
            "env-1",
            PrCollectionKind::Checks,
            "pr-10"
        ));
        assert!(
            !claim_pr_collection_refresh("env-1", PrCollectionKind::Checks, "pr-10", "sha1:1:0"),
            "second concurrent claim for same fingerprint must be deduplicated"
        );
        assert!(
            !claim_pr_collection_refresh("env-1", PrCollectionKind::Checks, "pr-10", "sha2:2:0"),
            "fingerprint change while in flight sets dirty without spawning a second concurrent RPC"
        );
        assert!(
            complete_pr_collection_refresh(
                "env-1",
                PrCollectionKind::Checks,
                "pr-10",
                "sha1:1:0",
                true
            ),
            "completion reports dirty flag so caller runs one coalesced follow-up"
        );
        assert!(claim_pr_collection_refresh(
            "env-1",
            PrCollectionKind::Checks,
            "pr-10",
            "sha2:2:0"
        ));
        assert!(!complete_pr_collection_refresh(
            "env-1",
            PrCollectionKind::Checks,
            "pr-10",
            "sha2:2:0",
            true
        ));
        assert!(
            !claim_pr_collection_refresh("env-1", PrCollectionKind::Checks, "pr-10", "sha2:2:0"),
            "unchanged fingerprint must not re-fetch on snapshot ticks"
        );
        mark_pr_collection_dirty("env-1", PrCollectionKind::Checks, "pr-10");
        assert!(claim_pr_collection_refresh(
            "env-1",
            PrCollectionKind::Checks,
            "pr-10",
            "sha2:2:0"
        ));
        reset_prs_fetch_caches_for_tests();
    }

    #[test]
    fn diffstat_checks_threads_and_hunk_diff_parsing_derive_from_live_rows() {
        let f1 = v1::ChangedFile {
            path: "crates/billing/src/ledger.rs".to_owned(),
            additions: 19,
            deletions: 4,
            ..Default::default()
        };
        let f2 = v1::ChangedFile {
            path: "crates/billing/tests/ledger.rs".to_owned(),
            additions: 31,
            deletions: 2,
            ..Default::default()
        };
        let stat = compute_pr_diffstat(&[&f1, &f2]);
        assert_eq!(stat.file_count, 2);
        assert_eq!(stat.additions, 50);
        assert_eq!(stat.deletions, 6);
        assert_eq!(format_pr_diffstat(&stat), "2 files · +50 −6");

        let hunk = v1::Hunk {
            file_id: "file-ledger".to_owned(),
            ordinal: 0,
            old_start: 40,
            old_lines: 3,
            new_start: 40,
            new_lines: 5,
            ..Default::default()
        };
        let patch = "@@ -40,3 +40,5 @@ fn post_entry\n let a = 1;\n-let b = old();\n+let b = checked();\n+let c = b + a;\n return c;\n";
        let lines = parse_hunk_diff_lines(&hunk, patch);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0].kind, DiffKind::Context);
        assert_eq!(lines[0].new_line, Some(40));
        assert_eq!(lines[1].kind, DiffKind::Removed);
        assert_eq!(lines[1].old_line, Some(41));
        assert_eq!(lines[2].kind, DiffKind::Added);
        assert_eq!(lines[2].new_line, Some(41));
        assert_eq!(lines[3].kind, DiffKind::Added);
        assert_eq!(lines[3].new_line, Some(42));
        assert_eq!(default_hunk_quote_range(&hunk, &lines), (41, 42));
        assert_eq!(
            format_pr_code_quote("crates/billing/src/ledger.rs", 41, 42, "deadbeef").as_deref(),
            Some("[quote crates/billing/src/ledger.rs:41-42 @ deadbeef]")
        );
    }
}
