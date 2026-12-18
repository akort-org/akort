//! Docs: generated PR review guides and their staleness, plus the live project subsystem map.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder as _, px,
};
use parking_lot::Mutex;

use crate::components;
use crate::layout::{self, LayoutRects};
use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, AgentState};
use crate::v1;

const DOCS_SEARCH_INPUT_KEY: &str = "docs-search-query";
const DOCS_FILES_INPUT_KEY: &str = "docs-for-files-query";
const DOCS_REPO_ROOT_INPUT_KEY: &str = "docs-project-repo-root";
const DOCS_INDEX_PAGE_SIZE: u32 = 100;
const DOCS_SEARCH_PAGE_SIZE: u32 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocsServiceStatus {
    Unsupported { reason: String },
    Empty,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSubsystemEntry {
    pub id: String,
    pub kind: v1::DocKind,
    pub title: String,
    pub summary: String,
    pub rel_path: String,
    pub owns_paths: Vec<String>,
    pub stale: bool,
    pub stale_files: Vec<String>,
    pub last_verified_commit: String,
    pub token_estimate: u64,
}

impl From<&v1::DocMeta> for DocSubsystemEntry {
    fn from(meta: &v1::DocMeta) -> Self {
        let kind = meta
            .kind
            .and_then(|raw| v1::DocKind::try_from(raw).ok())
            .unwrap_or(v1::DocKind::Overview);
        Self {
            id: meta.id.clone(),
            kind,
            title: meta.title.clone(),
            summary: meta.summary.clone(),
            rel_path: meta.rel_path.clone(),
            owns_paths: meta.owns_paths.clone(),
            stale: meta.stale,
            stale_files: meta.stale_files.clone(),
            last_verified_commit: meta.last_verified_commit.clone(),
            token_estimate: meta.token_estimate,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrGuideSummaryRow {
    pub pr_id: String,
    pub pr_label: String,
    pub head_sha: String,
    pub entry_count: usize,
    pub stale: bool,
    pub has_witness: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsViewModel {
    pub service_status: DocsServiceStatus,
    pub subsystems: Vec<DocSubsystemEntry>,
    pub stale_subsystem_count: usize,
    pub pr_guides: Vec<PrGuideSummaryRow>,
    pub stale_pr_guide_count: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
enum DocsLoadState<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Error(String),
}

#[derive(Debug, Clone, Default)]
struct ProjectDocsCache {
    index_state: DocsLoadState<Vec<v1::DocMeta>>,
    index_completed_rev: Option<(u64, u64)>,
    index_in_flight: bool,
    index_dirty: bool,
    stale_state: DocsLoadState<Vec<v1::DocMeta>>,
    stale_completed_rev: Option<(u64, u64)>,
    stale_in_flight: bool,
    stale_dirty: bool,
    search_query: String,
    search_state: DocsLoadState<Vec<v1::DocSectionHit>>,
    files_paths: Vec<String>,
    files_state: DocsLoadState<Vec<v1::DocMeta>>,
    read_doc_id: Option<String>,
    read_toc_only: bool,
    read_section: Option<String>,
    read_state: DocsLoadState<v1::DocsReadResponse>,
    refresh_epoch: u64,
}

#[derive(Default)]
struct DocsUiState {
    filter_stale: bool,
    search_input: String,
    files_input: String,
    repo_root_input: String,
    caches: HashMap<(String, String), ProjectDocsCache>,
}

fn docs_ui_state() -> &'static Mutex<DocsUiState> {
    static STATE: OnceLock<Mutex<DocsUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DocsUiState::default()))
}

fn docs_subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn bound_docs_input(
    key: &'static str,
    placeholder: &'static str,
    monospace: bool,
    cx: &mut Context<DesktopSession>,
    on_change: fn(&mut DocsUiState, String),
) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line(placeholder);
    cfg.monospace = monospace;
    cfg.font_size = if monospace {
        theme::size::MONO_LOG
    } else {
        theme::size::CHROME_SMALL
    };
    cfg.line_height = if monospace {
        theme::size::MONO_LOG_LINE
    } else {
        18.0
    };
    let input = input_for(key, cfg, cx);
    let id = input.entity_id();
    if docs_subscribed_inputs().lock().insert(id) {
        cx.subscribe(&input, move |_session, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                on_change(&mut docs_ui_state().lock(), next.clone());
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn cache_key(session: &DesktopSession, project_id: &str) -> (String, String) {
    (
        session.snapshot.environment_id.clone(),
        project_id.to_owned(),
    )
}

pub fn active_docs_project_id(session: &DesktopSession) -> Option<String> {
    if let Some(id) = session
        .active_mission()
        .map(|m| m.project_id.trim())
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    if let Some(id) = session
        .snapshot
        .missions
        .values()
        .map(|m| m.project_id.trim())
        .find(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    crate::views::onboarding::cached_projects_for_env(&session.snapshot.environment_id)
        .into_iter()
        .filter_map(|p| p.r#ref.map(|r| r.id))
        .find(|id| !id.trim().is_empty())
}

fn resolve_verification_commit(
    session: &DesktopSession,
    entry: &DocSubsystemEntry,
) -> Option<String> {
    if let Some(sha) = session
        .snapshot
        .prs
        .get(&session.selected_pr_id)
        .map(|pr| pr.head_sha.trim())
        .filter(|sha| !sha.is_empty())
    {
        return Some(sha.to_owned());
    }
    if let Some(sha) = session
        .snapshot
        .prs
        .values()
        .map(|pr| pr.head_sha.trim())
        .find(|sha| !sha.is_empty())
    {
        return Some(sha.to_owned());
    }
    let verified = entry.last_verified_commit.trim();
    (!verified.is_empty()).then(|| verified.to_owned())
}

fn starter_overview_markdown(project_id: &str) -> Vec<u8> {
    format!(
        "---\ntitle: Project Overview\nkind: overview\nsummary: Subsystem map for {project_id}\n---\n\n# Project Overview\n\nDocument core modules, invariants, and runbooks for `{project_id}`.\n"
    )
    .into_bytes()
}

fn parse_file_paths(raw: &str) -> Vec<String> {
    raw.split([',', '\n', ' '])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

fn bump_project_refresh_epoch(session: &DesktopSession, project_id: &str) {
    let key = cache_key(session, project_id);
    let mut state = docs_ui_state().lock();
    let entry = state.caches.entry(key).or_default();
    entry.refresh_epoch = entry.refresh_epoch.saturating_add(1);
    entry.index_completed_rev = None;
    entry.stale_completed_rev = None;
    if entry.index_in_flight {
        entry.index_dirty = true;
    }
    if entry.stale_in_flight {
        entry.stale_dirty = true;
    }
}

fn fetch_docs_index(
    session: &DesktopSession,
    project_id: &str,
    force: bool,
    cx: &mut Context<DesktopSession>,
) {
    if project_id.trim().is_empty() {
        return;
    }
    let key = cache_key(session, project_id);
    let rev = session.snapshot.revision;
    let started_target = {
        let mut state = docs_ui_state().lock();
        let entry = state.caches.entry(key.clone()).or_default();
        if force {
            entry.refresh_epoch = entry.refresh_epoch.saturating_add(1);
            entry.index_completed_rev = None;
        }
        let target = (rev, entry.refresh_epoch);
        if entry.index_in_flight {
            if force || entry.index_completed_rev != Some(target) {
                entry.index_dirty = true;
            }
            return;
        }
        if !force && entry.index_completed_rev == Some(target) {
            return;
        }
        entry.index_in_flight = true;
        entry.index_dirty = false;
        if matches!(entry.index_state, DocsLoadState::Idle)
            || (force && matches!(entry.index_state, DocsLoadState::Error(_)))
        {
            entry.index_state = DocsLoadState::Loading;
        }
        target
    };

    let project_id_owned = project_id.to_owned();
    let rpc = session.docs_index(
        project_id,
        None,
        v1::PageRequest {
            page_size: DOCS_INDEX_PAGE_SIZE,
            page_token: String::new(),
        },
    );
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        let should_follow_up = {
            let mut state = docs_ui_state().lock();
            let entry = state.caches.entry(key).or_default();
            entry.index_in_flight = false;
            entry.index_completed_rev = Some(started_target);
            entry.index_state = match outcome {
                Ok(Ok(resp)) => DocsLoadState::Ready(resp.rows),
                Ok(Err(err)) => DocsLoadState::Error(err.to_string()),
                Err(join) => DocsLoadState::Error(join.to_string()),
            };
            let dirty = entry.index_dirty;
            entry.index_dirty = false;
            dirty
        };
        let _ = this.update(cx, |session, cx| {
            if should_follow_up {
                fetch_docs_index(session, &project_id_owned, false, cx);
            }
            cx.notify();
        });
    })
    .detach();
}

fn fetch_docs_stale(
    session: &DesktopSession,
    project_id: &str,
    force: bool,
    cx: &mut Context<DesktopSession>,
) {
    if project_id.trim().is_empty() {
        return;
    }
    let key = cache_key(session, project_id);
    let rev = session.snapshot.revision;
    let started_target = {
        let mut state = docs_ui_state().lock();
        let entry = state.caches.entry(key.clone()).or_default();
        if force {
            entry.stale_completed_rev = None;
        }
        let target = (rev, entry.refresh_epoch);
        if entry.stale_in_flight {
            if force || entry.stale_completed_rev != Some(target) {
                entry.stale_dirty = true;
            }
            return;
        }
        if !force && entry.stale_completed_rev == Some(target) {
            return;
        }
        entry.stale_in_flight = true;
        entry.stale_dirty = false;
        if matches!(entry.stale_state, DocsLoadState::Idle)
            || (force && matches!(entry.stale_state, DocsLoadState::Error(_)))
        {
            entry.stale_state = DocsLoadState::Loading;
        }
        target
    };

    let project_id_owned = project_id.to_owned();
    let rpc = session.docs_list_stale(
        project_id,
        v1::PageRequest {
            page_size: DOCS_INDEX_PAGE_SIZE,
            page_token: String::new(),
        },
    );
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        let should_follow_up = {
            let mut state = docs_ui_state().lock();
            let entry = state.caches.entry(key).or_default();
            entry.stale_in_flight = false;
            entry.stale_completed_rev = Some(started_target);
            entry.stale_state = match outcome {
                Ok(Ok(resp)) => DocsLoadState::Ready(resp.rows),
                Ok(Err(err)) => DocsLoadState::Error(err.to_string()),
                Err(join) => DocsLoadState::Error(join.to_string()),
            };
            let dirty = entry.stale_dirty;
            entry.stale_dirty = false;
            dirty
        };
        let _ = this.update(cx, |session, cx| {
            if should_follow_up {
                fetch_docs_stale(session, &project_id_owned, false, cx);
            }
            cx.notify();
        });
    })
    .detach();
}

fn run_docs_search(
    session: &DesktopSession,
    project_id: &str,
    query: &str,
    cx: &mut Context<DesktopSession>,
) {
    let trimmed = query.trim();
    if project_id.trim().is_empty() || trimmed.is_empty() {
        return;
    }
    let key = cache_key(session, project_id);
    let query_owned = trimmed.to_owned();
    {
        let mut state = docs_ui_state().lock();
        let entry = state.caches.entry(key.clone()).or_default();
        entry.search_query = query_owned.clone();
        entry.search_state = DocsLoadState::Loading;
    }
    cx.notify();

    let rpc = session.docs_search(
        project_id,
        &query_owned,
        None,
        v1::PageRequest {
            page_size: DOCS_SEARCH_PAGE_SIZE,
            page_token: String::new(),
        },
    );
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        {
            let mut state = docs_ui_state().lock();
            let entry = state.caches.entry(key).or_default();
            if entry.search_query == query_owned {
                entry.search_state = match outcome {
                    Ok(Ok(resp)) => DocsLoadState::Ready(resp.rows),
                    Ok(Err(err)) => DocsLoadState::Error(err.to_string()),
                    Err(join) => DocsLoadState::Error(join.to_string()),
                };
            }
        }
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

fn run_docs_for_files(
    session: &DesktopSession,
    project_id: &str,
    paths: Vec<String>,
    cx: &mut Context<DesktopSession>,
) {
    if project_id.trim().is_empty() || paths.is_empty() {
        return;
    }
    let key = cache_key(session, project_id);
    let paths_for_check = paths.clone();
    {
        let mut state = docs_ui_state().lock();
        let entry = state.caches.entry(key.clone()).or_default();
        entry.files_paths = paths.clone();
        entry.files_state = DocsLoadState::Loading;
    }
    cx.notify();

    let rpc = session.docs_for_files(project_id, paths);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        {
            let mut state = docs_ui_state().lock();
            let entry = state.caches.entry(key).or_default();
            if entry.files_paths == paths_for_check {
                entry.files_state = match outcome {
                    Ok(Ok(resp)) => DocsLoadState::Ready(resp.rows),
                    Ok(Err(err)) => DocsLoadState::Error(err.to_string()),
                    Err(join) => DocsLoadState::Error(join.to_string()),
                };
            }
        }
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

fn run_docs_read(
    session: &DesktopSession,
    project_id: &str,
    doc_id: &str,
    toc_only: bool,
    section: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    if project_id.trim().is_empty() || doc_id.trim().is_empty() {
        return;
    }
    let key = cache_key(session, project_id);
    let doc_id_owned = doc_id.to_owned();
    let section_for_check = section.clone();
    {
        let mut state = docs_ui_state().lock();
        let entry = state.caches.entry(key.clone()).or_default();
        entry.read_doc_id = Some(doc_id_owned.clone());
        entry.read_toc_only = toc_only;
        entry.read_section = section.clone();
        entry.read_state = DocsLoadState::Loading;
    }
    cx.notify();

    let rpc = session.docs_read(project_id, &doc_id_owned, toc_only, section);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        {
            let mut state = docs_ui_state().lock();
            let entry = state.caches.entry(key).or_default();
            if entry.read_doc_id.as_deref() == Some(doc_id_owned.as_str())
                && entry.read_toc_only == toc_only
                && entry.read_section == section_for_check
            {
                entry.read_state = match outcome {
                    Ok(Ok(resp)) => DocsLoadState::Ready(resp),
                    Ok(Err(err)) => DocsLoadState::Error(err.to_string()),
                    Err(join) => DocsLoadState::Error(join.to_string()),
                };
            }
        }
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

pub fn doc_kind_label(kind: v1::DocKind) -> &'static str {
    match kind {
        v1::DocKind::Overview => "Overview",
        v1::DocKind::Domain => "Domain",
        v1::DocKind::Invariant => "Invariant",
        v1::DocKind::Decision => "Decision",
        v1::DocKind::Runbook => "Runbook",
        v1::DocKind::External => "External",
    }
}

pub fn build_docs_view_model(
    session: &DesktopSession,
    docs_override: Option<&[v1::DocMeta]>,
) -> DocsViewModel {
    if let Some(docs) = docs_override {
        return build_docs_view_model_from_snapshot(&session.snapshot, Some(docs));
    }
    let cached = active_docs_project_id(session).and_then(|project_id| {
        let key = cache_key(session, &project_id);
        let state = docs_ui_state().lock();
        state
            .caches
            .get(&key)
            .map(|entry| entry.index_state.clone())
    });
    match cached {
        Some(DocsLoadState::Ready(docs)) => {
            build_docs_view_model_from_snapshot(&session.snapshot, Some(&docs))
        }
        Some(DocsLoadState::Error(reason)) => {
            let mut model = build_docs_view_model_from_snapshot(&session.snapshot, None);
            model.service_status = DocsServiceStatus::Unsupported { reason };
            model
        }
        _ => build_docs_view_model_from_snapshot(&session.snapshot, None),
    }
}

fn build_docs_view_model_from_snapshot(
    snapshot: &akort_client::StoreSnapshot,
    docs_override: Option<&[v1::DocMeta]>,
) -> DocsViewModel {
    let (service_status, subsystems) = match docs_override {
        Some(docs) if !docs.is_empty() => (
            DocsServiceStatus::Ready,
            docs.iter().map(DocSubsystemEntry::from).collect::<Vec<_>>(),
        ),
        Some(_) => (DocsServiceStatus::Empty, Vec::new()),
        None => (
            DocsServiceStatus::Unsupported {
                reason: "Project docs index has not been loaded yet".to_owned(),
            },
            Vec::new(),
        ),
    };
    let stale_subsystem_count = subsystems.iter().filter(|entry| entry.stale).count();

    let mut guide_pr_ids: BTreeSet<String> = snapshot
        .pr_guides
        .values()
        .map(|entry| entry.pr_id.clone())
        .chain(snapshot.stale_pr_guides.iter().cloned())
        .chain(snapshot.prs.keys().cloned())
        .collect();
    if !snapshot.stale.contains("guides") && guide_pr_ids.is_empty() {
        guide_pr_ids = snapshot.prs.keys().cloned().collect();
    }

    let mut pr_guides = Vec::with_capacity(guide_pr_ids.len());
    for pr_id in guide_pr_ids {
        if pr_id.is_empty() {
            continue;
        }
        let entries = snapshot.pr_guide(&pr_id);
        let has_witness = entries.iter().any(|entry| entry.red_before_green.is_some());
        let stale = snapshot.is_pr_guide_stale(&pr_id);
        let pr = snapshot.prs.get(&pr_id);
        let pr_label = pr.map_or_else(
            || pr_id.clone(),
            |pull| {
                if pull.number > 0 {
                    format!("#{} {}", pull.number, pull.branch)
                } else {
                    pr_id.clone()
                }
            },
        );
        let head_sha = pr.map(|pull| pull.head_sha.clone()).unwrap_or_default();
        pr_guides.push(PrGuideSummaryRow {
            pr_id,
            pr_label,
            head_sha,
            entry_count: entries.len(),
            stale,
            has_witness,
        });
    }
    pr_guides.sort_by(|a, b| a.pr_id.cmp(&b.pr_id));
    let stale_pr_guide_count = pr_guides.iter().filter(|row| row.stale).count();

    DocsViewModel {
        service_status,
        subsystems,
        stale_subsystem_count,
        pr_guides,
        stale_pr_guide_count,
    }
}

// Retained strictly for integration test compatibility; unused by live render_docs.
pub fn docs_initialize_disabled_reason(status: &DocsServiceStatus) -> String {
    match status {
        DocsServiceStatus::Unsupported { reason } => reason.clone(),
        DocsServiceStatus::Empty => {
            "DocsService Upsert is not wired in akort-client yet".to_owned()
        }
        DocsServiceStatus::Ready => {
            "DocsService RebuildIndex is not wired in akort-client yet".to_owned()
        }
    }
}

pub fn stale_reaudit_targets(model: &DocsViewModel) -> Vec<(String, String)> {
    model
        .pr_guides
        .iter()
        .filter(|row| row.stale && !row.head_sha.is_empty())
        .map(|row| (row.pr_id.clone(), row.head_sha.clone()))
        .collect()
}

pub fn render_docs(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_docs_with_meta(session, layout, None, cx)
}

pub fn render_docs_with_meta(
    session: &DesktopSession,
    layout: &LayoutRects,
    docs_override: Option<&[v1::DocMeta]>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let project_id = active_docs_project_id(session);
    let (filter_stale, search_input_text, files_input_text, repo_root_text) = {
        let st = docs_ui_state().lock();
        (
            st.filter_stale,
            st.search_input.clone(),
            st.files_input.clone(),
            st.repo_root_input.clone(),
        )
    };

    if docs_override.is_none()
        && let Some(pid) = project_id.as_deref()
    {
        fetch_docs_index(session, pid, false, cx);
        if filter_stale {
            fetch_docs_stale(session, pid, false, cx);
        }
    }

    let live_cache = project_id.as_deref().and_then(|pid| {
        let key = cache_key(session, pid);
        docs_ui_state().lock().caches.get(&key).cloned()
    });
    let live_index_state = if let Some(docs) = docs_override {
        DocsLoadState::Ready(docs.to_vec())
    } else if let Some(cache) = live_cache.as_ref() {
        if filter_stale {
            match &cache.stale_state {
                DocsLoadState::Ready(rows) => DocsLoadState::Ready(rows.clone()),
                DocsLoadState::Error(err) => DocsLoadState::Error(err.clone()),
                DocsLoadState::Loading => DocsLoadState::Loading,
                DocsLoadState::Idle => cache.index_state.clone(),
            }
        } else {
            cache.index_state.clone()
        }
    } else {
        DocsLoadState::Idle
    };

    let model = match &live_index_state {
        DocsLoadState::Ready(rows) => {
            build_docs_view_model_from_snapshot(&session.snapshot, Some(rows))
        }
        _ => build_docs_view_model(session, docs_override),
    };

    let all_chip = components::pill_chip("All", !filter_stale)
        .id("docs-filter-all")
        .cursor_pointer()
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            docs_ui_state().lock().filter_stale = false;
            cx.notify();
        }));
    let stale_chip_project = project_id.clone();
    let stale_chip = components::pill_chip("Stale only", filter_stale)
        .id("docs-filter-stale")
        .cursor_pointer()
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            docs_ui_state().lock().filter_stale = true;
            if let Some(pid) = stale_chip_project.as_deref() {
                fetch_docs_stale(session, pid, false, cx);
            }
            cx.notify();
        }));

    let initialize_control: AnyElement = match project_id.clone() {
        Some(pid) => {
            let is_empty = match docs_override {
                Some(docs) => docs.is_empty(),
                None => live_cache.as_ref().is_none_or(|c| match &c.index_state {
                    DocsLoadState::Ready(rows) => rows.is_empty(),
                    _ => true,
                }),
            };
            let label = if is_empty {
                "Initialize"
            } else {
                "Rebuild index"
            };
            components::secondary_button("docs-initialize", label)
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    if is_empty {
                        let body = starter_overview_markdown(&pid);
                        session.docs_upsert(&pid, "overview.md", body, 0, cx);
                    } else {
                        session.docs_rebuild_index(&pid, cx);
                    }
                    bump_project_refresh_epoch(session, &pid);
                    fetch_docs_index(session, &pid, true, cx);
                }))
                .into_any_element()
        }
        None => components::disabled_cta(
            "docs-initialize-disabled",
            "Initialize",
            "Select or create a project to initialize .akort/docs/",
        )
        .into_any_element(),
    };

    let pr_ids: Vec<String> = model
        .pr_guides
        .iter()
        .map(|row| row.pr_id.clone())
        .collect();
    let refresh_control: AnyElement = if project_id.is_none() && pr_ids.is_empty() {
        components::disabled_cta(
            "docs-refresh-disabled",
            "Refresh",
            "No active project or linked PR guides to refresh",
        )
        .into_any_element()
    } else {
        let refresh_pid = project_id.clone();
        let refresh_prs = pr_ids.clone();
        components::secondary_button("docs-refresh", "Refresh")
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                if let Some(pid) = refresh_pid.as_deref() {
                    fetch_docs_index(session, pid, true, cx);
                    fetch_docs_stale(session, pid, true, cx);
                }
                for pr_id in &refresh_prs {
                    session.refresh_pr_guide(pr_id, cx);
                }
            }))
            .into_any_element()
    };

    let reaudit_control: AnyElement = if pr_ids.is_empty() {
        components::disabled_cta(
            "docs-reaudit-disabled",
            "Re-audit",
            "No PR review guides available to re-audit",
        )
        .into_any_element()
    } else {
        let stale_targets = stale_reaudit_targets(&model);
        if stale_targets.is_empty() {
            components::disabled_cta(
                "docs-reaudit-disabled",
                "Re-audit",
                "All PR review guides are up to date — use per-row Re-audit to regenerate an individual PR",
            )
            .into_any_element()
        } else {
            let targets = stale_targets;
            components::secondary_button("docs-reaudit", "Re-audit")
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    for (pr_id, head_sha) in &targets {
                        session.generate_pr_guide(pr_id, head_sha, cx);
                    }
                }))
                .into_any_element()
        }
    };

    let toolbar = div()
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
                    components::text(theme::size::CHROME + bump, theme::INK, "Docs")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    format!(
                        "{} subsystems · {} stale · {} PR guide entries",
                        model.subsystems.len(),
                        model.stale_subsystem_count,
                        model
                            .pr_guides
                            .iter()
                            .map(|row| row.entry_count)
                            .sum::<usize>()
                    ),
                ))
                .child(all_chip)
                .child(stale_chip),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(initialize_control)
                .child(refresh_control)
                .child(reaudit_control),
        );

    let search_input = bound_docs_input(
        DOCS_SEARCH_INPUT_KEY,
        "Search project docs…",
        false,
        cx,
        |st, next| st.search_input = next,
    );
    let files_input = bound_docs_input(
        DOCS_FILES_INPUT_KEY,
        "Lookup docs for file paths (e.g. src/lib.rs)…",
        true,
        cx,
        |st, next| st.files_input = next,
    );
    let repo_root_input = bound_docs_input(
        DOCS_REPO_ROOT_INPUT_KEY,
        "Bind repository root (/abs/path/to/repo)…",
        true,
        cx,
        |st, next| st.repo_root_input = next,
    );

    let controls_bar = if let Some(pid) = project_id.clone() {
        let search_pid = pid.clone();
        let search_query = search_input_text.clone();
        let search_btn: AnyElement = if search_query.trim().is_empty() {
            components::disabled_cta("docs-search-disabled", "Search", "Enter a query to search")
                .h(px(26.0))
                .px(px(10.0))
                .into_any_element()
        } else {
            components::secondary_button("docs-search-run", "Search")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    run_docs_search(session, &search_pid, &search_query, cx);
                }))
                .into_any_element()
        };

        let files_pid = pid.clone();
        let parsed_paths = parse_file_paths(&files_input_text);
        let files_btn: AnyElement = if parsed_paths.is_empty() {
            components::disabled_cta(
                "docs-files-disabled",
                "Match files",
                "Enter one or more file paths",
            )
            .h(px(26.0))
            .px(px(10.0))
            .into_any_element()
        } else {
            components::secondary_button("docs-files-run", "Match files")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    run_docs_for_files(session, &files_pid, parsed_paths.clone(), cx);
                }))
                .into_any_element()
        };

        let repo_pid = pid.clone();
        let repo_root_trimmed = repo_root_text.trim().to_owned();
        let bind_repo_btn: AnyElement = if repo_root_trimmed.is_empty() {
            components::disabled_cta(
                "docs-bind-repo-disabled",
                "Bind repo",
                "Enter an absolute repository root path",
            )
            .h(px(26.0))
            .px(px(10.0))
            .into_any_element()
        } else {
            components::secondary_button("docs-bind-repo", "Bind repo")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    session.set_project_repo(&repo_pid, &repo_root_trimmed, cx);
                    bump_project_refresh_epoch(session, &repo_pid);
                    fetch_docs_index(session, &repo_pid, true, cx);
                }))
                .into_any_element()
        };

        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .bg(theme::BG)
                                .border_1()
                                .border_color(theme::INPUT_EDGE)
                                .child(search_input),
                        )
                        .child(search_btn)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .bg(theme::BG)
                                .border_1()
                                .border_color(theme::INPUT_EDGE)
                                .child(files_input),
                        )
                        .child(files_btn),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .bg(theme::BG)
                                .border_1()
                                .border_color(theme::INPUT_EDGE)
                                .child(repo_root_input),
                        )
                        .child(bind_repo_btn),
                ),
        )
    } else {
        None
    };

    let subsystem_section = match &live_index_state {
        DocsLoadState::Idle if project_id.is_none() => div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::text(
                theme::size::CHROME + bump,
                theme::INK,
                "No active project selected.",
            ))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                "Create or open a project to browse and maintain its .akort/docs/ subsystem map.",
            )),
        DocsLoadState::Idle | DocsLoadState::Loading => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::icon("info", 12.0, theme::MUTED))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::BODY,
                "Loading project docs index…",
            )),
        DocsLoadState::Error(reason) => {
            let retry_pid = project_id.clone();
            let retry_btn: AnyElement = match retry_pid {
                Some(pid) => components::secondary_button("docs-retry", "Retry")
                    .h(px(24.0))
                    .px(px(8.0))
                    .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                        fetch_docs_index(session, &pid, true, cx);
                    }))
                    .into_any_element(),
                None => div().into_any_element(),
            };
            div()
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
                                .gap(px(4.0))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(theme::STATUS_WARN)
                                .font_family(theme::FONT_MONO)
                                .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                .text_color(AgentState::NeedsYou.color())
                                .child(components::icon("info", 12.0, AgentState::NeedsYou.color()))
                                .child("DocsService · Unavailable"),
                        )
                        .child(retry_btn),
                )
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    reason.clone(),
                ))
        }
        DocsLoadState::Ready(rows) if rows.is_empty() => div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::text(
                theme::size::CHROME + bump,
                theme::INK,
                if filter_stale {
                    "No stale project docs."
                } else {
                    "No project docs indexed yet."
                },
            ))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                if filter_stale {
                    "All indexed subsystems are verified against the current repository state."
                } else {
                    "Use Initialize to create the .akort/docs/ subsystem map or Bind repo to connect an existing repository."
                },
            )),
        DocsLoadState::Ready(_) => {
            let mut cards = div().flex().flex_col().gap(px(8.0));
            for entry in &model.subsystems {
                if filter_stale && !entry.stale {
                    continue;
                }
                let (badge_label, badge_bg, badge_fg) = if entry.stale {
                    ("Stale", theme::STATUS_WARN, AgentState::NeedsYou.color())
                } else {
                    (
                        "Verified",
                        theme::STATUS_POSITIVE,
                        AgentState::Running.color(),
                    )
                };
                let mut stale_files = div().flex().flex_col().gap(px(2.0));
                for file in &entry.stale_files {
                    stale_files = stale_files.child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        AgentState::NeedsYou.color(),
                        file.clone(),
                    ));
                }
                let owns_paths: Vec<String> = entry.owns_paths.clone();
                let mut row_actions = div().flex().flex_row().items_center().gap(px(6.0));
                if let Some(pid) = project_id.clone() {
                    let read_pid = pid.clone();
                    let read_doc_id = entry.id.clone();
                    let toc_pid = pid.clone();
                    let toc_doc_id = entry.id.clone();
                    row_actions = row_actions
                        .child(
                            components::secondary_button(
                                SharedString::from(format!("docs-read-{}", entry.id)),
                                "Read",
                            )
                            .h(px(22.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                move |session, _: &ClickEvent, _, cx| {
                                    run_docs_read(session, &read_pid, &read_doc_id, false, None, cx);
                                },
                            )),
                        )
                        .child(
                            components::secondary_button(
                                SharedString::from(format!("docs-toc-{}", entry.id)),
                                "Outline",
                            )
                            .h(px(22.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                move |session, _: &ClickEvent, _, cx| {
                                    run_docs_read(session, &toc_pid, &toc_doc_id, true, None, cx);
                                },
                            )),
                        );
                    if let Some(commit) = resolve_verification_commit(session, entry) {
                        let verify_pid = pid;
                        let verify_doc_id = entry.id.clone();
                        row_actions = row_actions.child(
                            components::secondary_button(
                                SharedString::from(format!("docs-verify-{}", entry.id)),
                                "Mark verified",
                            )
                            .h(px(22.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                move |session, _: &ClickEvent, _, cx| {
                                    session.docs_mark_verified(
                                        &verify_pid,
                                        &verify_doc_id,
                                        &commit,
                                        cx,
                                    );
                                    bump_project_refresh_epoch(session, &verify_pid);
                                    fetch_docs_index(session, &verify_pid, true, cx);
                                },
                            )),
                        );
                    }
                }
                cards = cards.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .p(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(if entry.stale {
                            AgentState::NeedsYou.color()
                        } else {
                            theme::CARD_EDGE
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
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(theme::RAISED)
                                                .font_family(theme::FONT_MONO)
                                                .text_size(theme::type_px(
                                                    theme::size::MONO_COUNTER,
                                                    bump,
                                                ))
                                                .text_color(theme::ACCENT)
                                                .child(doc_kind_label(entry.kind)),
                                        )
                                        .child(
                                            components::text(
                                                theme::size::CHROME + bump,
                                                theme::INK,
                                                entry.title.clone(),
                                            )
                                            .font_weight(FontWeight::SEMIBOLD),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(row_actions)
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(badge_bg)
                                                .font_family(theme::FONT_MONO)
                                                .text_size(theme::type_px(
                                                    theme::size::MONO_COUNTER,
                                                    bump,
                                                ))
                                                .text_color(badge_fg)
                                                .child(badge_label),
                                        ),
                                ),
                        )
                        .when(!entry.summary.is_empty(), |card| {
                            card.child(components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::BODY,
                                entry.summary.clone(),
                            ))
                        })
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::ACCENT,
                            entry.rel_path.clone(),
                        ))
                        .when(!owns_paths.is_empty(), |card| {
                            let mut row = div().flex().flex_row().items_center().gap(px(4.0));
                            for path in owns_paths.iter().take(4) {
                                row = row.child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .bg(theme::RAISED)
                                        .font_family(theme::FONT_MONO)
                                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                                        .text_color(theme::MUTED)
                                        .child(path.clone()),
                                );
                            }
                            card.child(row)
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::TERTIARY,
                                    if entry.last_verified_commit.is_empty() {
                                        "unverified".to_owned()
                                    } else {
                                        format!("verified @ {}", entry.last_verified_commit)
                                    },
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::TERTIARY,
                                    format!("~{} tokens", entry.token_estimate),
                                )),
                        )
                        .when(entry.stale && !entry.stale_files.is_empty(), |card| {
                            card.child(stale_files)
                        }),
                );
            }
            if filter_stale && model.stale_subsystem_count == 0 {
                cards = cards.child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "All indexed subsystems are fresh.",
                ));
            }
            cards
        }
    };

    let search_section = live_cache
        .as_ref()
        .and_then(|cache| render_search_results(project_id.as_deref(), cache, bump, cx));
    let files_section = live_cache
        .as_ref()
        .and_then(|cache| render_files_results(project_id.as_deref(), cache, bump, cx));
    let reader_section = live_cache
        .as_ref()
        .and_then(|cache| render_doc_reader(project_id.as_deref(), cache, bump, cx));

    let mut guide_rows = div().flex().flex_col().gap(px(6.0));
    for row in &model.pr_guides {
        if filter_stale && !row.stale {
            continue;
        }
        let refresh_pr = row.pr_id.clone();
        let reaudit_pr = row.pr_id.clone();
        let reaudit_head = row.head_sha.clone();
        let mut badges = div().flex().flex_row().items_center().gap(px(4.0));
        if row.stale {
            badges = badges.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(theme::STATUS_WARN)
                    .font_family(theme::FONT_MONO)
                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                    .text_color(AgentState::NeedsYou.color())
                    .child("Stale"),
            );
        }
        if row.has_witness {
            badges = badges.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(theme::STATUS_POSITIVE)
                    .font_family(theme::FONT_MONO)
                    .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                    .text_color(AgentState::Running.color())
                    .child("Witness"),
            );
        }
        let row_reaudit_control: AnyElement = if row.head_sha.is_empty() {
            components::disabled_cta(
                SharedString::from(format!("docs-pr-reaudit-{}", row.pr_id)),
                "Re-audit",
                "Missing PR head commit SHA",
            )
            .h(px(24.0))
            .px(px(8.0))
            .into_any_element()
        } else {
            components::secondary_button(
                SharedString::from(format!("docs-pr-reaudit-{}", row.pr_id)),
                "Re-audit",
            )
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                session.generate_pr_guide(&reaudit_pr, &reaudit_head, cx);
            }))
            .into_any_element()
        };
        guide_rows = guide_rows.child(
            div()
                .id(SharedString::from(format!("docs-pr-guide-{}", row.pr_id)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(if row.stale {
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
                        .child(components::icon("git-pull-request", 13.0, theme::ACCENT))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::INK,
                                row.pr_label.clone(),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            format!("head {}", row.head_sha),
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            format!("{} entries", row.entry_count),
                        ))
                        .child(badges),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            components::secondary_button(
                                SharedString::from(format!("docs-pr-refresh-{}", row.pr_id)),
                                "Refresh",
                            )
                            .h(px(24.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                move |session, _: &ClickEvent, _, cx| {
                                    session.refresh_pr_guide(&refresh_pr, cx);
                                },
                            )),
                        )
                        .child(row_reaudit_control),
                ),
        );
    }
    if model.pr_guides.is_empty() || (filter_stale && model.stale_pr_guide_count == 0) {
        let note = if model.pr_guides.is_empty() {
            "No PR review guides loaded yet. Select a PR to fetch its guide."
        } else {
            "No stale PR review guides."
        };
        guide_rows = guide_rows.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            note,
        ));
    }

    let mut body = div().flex().flex_col().gap(px(12.0)).p(px(14.0));
    if let Some(controls) = controls_bar {
        body = body.child(controls);
    }
    if let Some(search_el) = search_section {
        body = body.child(search_el);
    }
    if let Some(files_el) = files_section {
        body = body.child(files_el);
    }
    if let Some(reader_el) = reader_section {
        body = body.child(reader_el);
    }
    body = body
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::section_label("SUBSYSTEM MAP"))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            format!("{} stale", model.stale_subsystem_count),
                        )),
                )
                .child(subsystem_section),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::section_label("PR REVIEW GUIDES"))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            if model.stale_pr_guide_count > 0 {
                                AgentState::NeedsYou.color()
                            } else {
                                theme::TERTIARY
                            },
                            format!("{} stale", model.stale_pr_guide_count),
                        )),
                )
                .child(guide_rows),
        );

    if let Some(notice) = session.status_notice.as_ref() {
        let notice_el: Div = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(theme::STATUS_BLUE)
            .border_1()
            .border_color(AgentState::Waiting.color())
            .child(components::icon("info", 12.0, AgentState::Waiting.color()))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                notice.clone(),
            ));
        body = body.child(notice_el);
    }

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(toolbar)
        .child(
            div()
                .id("docs-scroll")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .child(body),
        )
        .into_any_element()
}

fn render_search_results(
    project_id: Option<&str>,
    cache: &ProjectDocsCache,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    match &cache.search_state {
        DocsLoadState::Idle => None,
        DocsLoadState::Loading => Some(
            div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    format!("Searching docs for \"{}\"…", cache.search_query),
                )),
        ),
        DocsLoadState::Error(err) => Some(
            div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(AgentState::NeedsYou.color())
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    format!("Search failed: {err}"),
                )),
        ),
        DocsLoadState::Ready(hits) => {
            let mut list = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::section_label(format!(
                    "SEARCH RESULTS · {}",
                    hits.len()
                )));
            if hits.is_empty() {
                list = list.child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    format!("No sections matched \"{}\".", cache.search_query),
                ));
            } else {
                for (idx, hit) in hits.iter().enumerate() {
                    let open_pid = project_id.map(str::to_owned);
                    let doc_id = hit.doc_id.clone();
                    let section = (!hit.section_slug.is_empty()).then(|| hit.section_slug.clone());
                    let open_btn: AnyElement = match open_pid {
                        Some(pid) => components::secondary_button(
                            SharedString::from(format!("docs-hit-open-{idx}")),
                            "Open",
                        )
                        .h(px(22.0))
                        .px(px(8.0))
                        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                            run_docs_read(session, &pid, &doc_id, false, section.clone(), cx);
                        }))
                        .into_any_element(),
                        None => div().into_any_element(),
                    };
                    list = list.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .p(px(8.0))
                            .rounded(px(6.0))
                            .bg(theme::RAISED)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(components::text(
                                        theme::size::CHROME_SMALL + bump,
                                        theme::INK,
                                        format!("{} · {}", hit.rel_path, hit.heading),
                                    ))
                                    .child(open_btn),
                            )
                            .when(!hit.snippet.is_empty(), |card| {
                                card.child(components::text(
                                    theme::size::CHROME_SMALL + bump,
                                    theme::MUTED,
                                    hit.snippet.clone(),
                                ))
                            }),
                    );
                }
            }
            Some(list)
        }
    }
}

fn render_files_results(
    project_id: Option<&str>,
    cache: &ProjectDocsCache,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    match &cache.files_state {
        DocsLoadState::Idle => None,
        DocsLoadState::Loading => Some(
            div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Matching docs for file paths…",
                )),
        ),
        DocsLoadState::Error(err) => Some(
            div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(AgentState::NeedsYou.color())
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    format!("Docs lookup for files failed: {err}"),
                )),
        ),
        DocsLoadState::Ready(docs) => {
            let mut box_el = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::section_label(format!(
                    "DOCS FOR FILES · {}",
                    docs.len()
                )));
            if docs.is_empty() {
                box_el = box_el.child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "No project docs own the specified paths.",
                ));
            } else {
                for (idx, doc) in docs.iter().enumerate() {
                    let open_pid = project_id.map(str::to_owned);
                    let doc_id = doc.id.clone();
                    let open_btn: AnyElement = match open_pid {
                        Some(pid) => components::secondary_button(
                            SharedString::from(format!("docs-file-match-open-{idx}")),
                            "Read",
                        )
                        .h(px(22.0))
                        .px(px(8.0))
                        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                            run_docs_read(session, &pid, &doc_id, false, None, cx);
                        }))
                        .into_any_element(),
                        None => div().into_any_element(),
                    };
                    box_el = box_el.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .p(px(6.0))
                            .rounded(px(6.0))
                            .bg(theme::RAISED)
                            .child(components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::INK,
                                format!("{} ({})", doc.title, doc.rel_path),
                            ))
                            .child(open_btn),
                    );
                }
            }
            Some(box_el)
        }
    }
}

fn render_doc_reader(
    project_id: Option<&str>,
    cache: &ProjectDocsCache,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    match &cache.read_state {
        DocsLoadState::Idle => None,
        DocsLoadState::Loading => Some(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Loading document…",
                )),
        ),
        DocsLoadState::Error(err) => Some(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(AgentState::NeedsYou.color())
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    format!("Unable to read document: {err}"),
                )),
        ),
        DocsLoadState::Ready(resp) => {
            let title = resp
                .meta
                .as_ref()
                .map(|m| m.title.clone())
                .filter(|t| !t.is_empty())
                .or_else(|| cache.read_doc_id.clone())
                .unwrap_or_else(|| "Document".to_owned());
            let mut card = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::PRIMARY)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            components::text(theme::size::CHROME + bump, theme::INK, title)
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            components::secondary_button("docs-reader-close", "Close")
                                .h(px(22.0))
                                .px(px(8.0))
                                .on_click(cx.listener({
                                    let close_pid = project_id.map(str::to_owned);
                                    move |session, _: &ClickEvent, _, cx| {
                                        if let Some(pid) = close_pid.as_deref() {
                                            let key = cache_key(session, pid);
                                            if let Some(entry) =
                                                docs_ui_state().lock().caches.get_mut(&key)
                                            {
                                                entry.read_doc_id = None;
                                                entry.read_state = DocsLoadState::Idle;
                                            }
                                            cx.notify();
                                        }
                                    }
                                })),
                        ),
                );
            match &resp.content {
                Some(v1::docs_read_response::Content::Body(body)) => {
                    card = card.child(components::mono(
                        theme::size::MONO_LOG + bump,
                        theme::BODY,
                        body.clone(),
                    ));
                }
                Some(v1::docs_read_response::Content::Toc(toc)) => {
                    let mut toc_list = div().flex().flex_col().gap(px(4.0));
                    for (idx, item) in toc.entries.iter().enumerate() {
                        let open_pid = project_id.map(str::to_owned);
                        let open_doc = cache.read_doc_id.clone();
                        let heading = item.heading.clone();
                        toc_list = toc_list.child(
                            div()
                                .id(SharedString::from(format!("docs-toc-entry-{idx}")))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(4.0))
                                .bg(theme::RAISED)
                                .cursor_pointer()
                                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                    if let (Some(pid), Some(doc_id)) =
                                        (open_pid.as_deref(), open_doc.as_deref())
                                    {
                                        run_docs_read(
                                            session,
                                            pid,
                                            doc_id,
                                            false,
                                            Some(heading.clone()),
                                            cx,
                                        );
                                    }
                                }))
                                .child(components::text(
                                    theme::size::CHROME_SMALL + bump,
                                    theme::INK,
                                    item.heading.clone(),
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::TERTIARY,
                                    format!("~{} tok", item.token_estimate),
                                )),
                        );
                    }
                    card = card.child(toc_list);
                }
                None => {
                    card = card.child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        "Document has no content.",
                    ));
                }
            }
            Some(card)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use akort_client::{
        AkortClient, AkortStore, BackendMode, DeviceScope, Inbound, MemoryDeviceStorage, Rpc,
        connect,
    };
    use tokio_stream::wrappers::ReceiverStream;

    #[derive(Default)]
    struct LiveDocsTestState {
        docs: Vec<v1::DocMeta>,
        body_by_id: HashMap<String, String>,
        toc_by_id: HashMap<String, Vec<v1::DocTocEntry>>,
        hits: Vec<v1::DocSectionHit>,
        upserts: Vec<(String, Vec<u8>)>,
        verified: Vec<(String, String)>,
        rebuilt: usize,
        repo_bindings: Vec<(String, String)>,
        index_calls: usize,
        index_gate: Option<Arc<tokio::sync::Notify>>,
    }

    struct LiveDocsTestClient {
        inner: Arc<dyn AkortClient>,
        state: Arc<Mutex<LiveDocsTestState>>,
    }

    macro_rules! forward_docs_test_client {
        ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
            impl AkortClient for LiveDocsTestClient {
                $(
                    fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                        self.inner.$method(request)
                    }
                )*

                fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                    self.inner.sync_events(outbound)
                }

                fn shutdown(&self) {
                    self.inner.shutdown();
                }

                fn docs_index(&self, _request: v1::DocsIndexRequest) -> Rpc<v1::DocsIndexResponse> {
                    let (rows, gate) = {
                        let mut guard = self.state.lock();
                        guard.index_calls += 1;
                        (guard.docs.clone(), guard.index_gate.take())
                    };
                    Box::pin(async move {
                        if let Some(notify) = gate {
                            notify.notified().await;
                        }
                        Ok(v1::DocsIndexResponse {
                            rows,
                            ..Default::default()
                        })
                    })
                }

                fn docs_list_stale(
                    &self,
                    _request: v1::DocsListStaleRequest,
                ) -> Rpc<v1::DocsListStaleResponse> {
                    let rows = self
                        .state
                        .lock()
                        .docs
                        .iter()
                        .filter(|d| d.stale)
                        .cloned()
                        .collect();
                    Box::pin(async move {
                        Ok(v1::DocsListStaleResponse {
                            rows,
                            ..Default::default()
                        })
                    })
                }

                fn docs_for_files(
                    &self,
                    request: v1::DocsForFilesRequest,
                ) -> Rpc<v1::DocsForFilesResponse> {
                    let rows = self
                        .state
                        .lock()
                        .docs
                        .iter()
                        .filter(|d| {
                            d.owns_paths
                                .iter()
                                .any(|owner| request.paths.iter().any(|p| p.starts_with(owner)))
                        })
                        .cloned()
                        .collect();
                    Box::pin(async move {
                        Ok(v1::DocsForFilesResponse {
                            rows,
                            truncated: false,
                        })
                    })
                }

                fn docs_search(
                    &self,
                    request: v1::DocsSearchRequest,
                ) -> Rpc<v1::DocsSearchResponse> {
                    let needle = request.query.to_ascii_lowercase();
                    let rows = self
                        .state
                        .lock()
                        .hits
                        .iter()
                        .filter(|h| {
                            h.heading.to_ascii_lowercase().contains(&needle)
                                || h.snippet.to_ascii_lowercase().contains(&needle)
                        })
                        .cloned()
                        .collect();
                    Box::pin(async move {
                        Ok(v1::DocsSearchResponse {
                            rows,
                            ..Default::default()
                        })
                    })
                }

                fn docs_read(&self, request: v1::DocsReadRequest) -> Rpc<v1::DocsReadResponse> {
                    let guard = self.state.lock();
                    let meta = guard.docs.iter().find(|d| d.id == request.doc_id).cloned();
                    let content = if request.toc_only {
                        let entries = guard
                            .toc_by_id
                            .get(&request.doc_id)
                            .cloned()
                            .unwrap_or_default();
                        Some(v1::docs_read_response::Content::Toc(v1::DocToc { entries }))
                    } else {
                        let body = guard
                            .body_by_id
                            .get(&request.doc_id)
                            .cloned()
                            .unwrap_or_default();
                        Some(v1::docs_read_response::Content::Body(body))
                    };
                    Box::pin(async move { Ok(v1::DocsReadResponse { meta, content }) })
                }

                fn docs_upsert(&self, request: v1::DocsUpsertRequest) -> Rpc<v1::Receipt> {
                    self.state
                        .lock()
                        .upserts
                        .push((request.rel_path, request.body));
                    Box::pin(async move {
                        Ok(v1::Receipt {
                            phase: Some(v1::ReceiptPhase::Completed as i32),
                            ..Default::default()
                        })
                    })
                }

                fn docs_mark_verified(
                    &self,
                    request: v1::DocsMarkVerifiedRequest,
                ) -> Rpc<v1::Receipt> {
                    self.state
                        .lock()
                        .verified
                        .push((request.doc_id, request.commit));
                    Box::pin(async move {
                        Ok(v1::Receipt {
                            phase: Some(v1::ReceiptPhase::Completed as i32),
                            ..Default::default()
                        })
                    })
                }

                fn docs_rebuild_index(
                    &self,
                    _request: v1::DocsRebuildIndexRequest,
                ) -> Rpc<v1::Receipt> {
                    self.state.lock().rebuilt += 1;
                    Box::pin(async move {
                        Ok(v1::Receipt {
                            phase: Some(v1::ReceiptPhase::Completed as i32),
                            ..Default::default()
                        })
                    })
                }

                fn set_project_repo(&self, request: v1::SetProjectRepoRequest) -> Rpc<v1::Receipt> {
                    self.state
                        .lock()
                        .repo_bindings
                        .push((request.project_id, request.repo_root));
                    Box::pin(async move {
                        Ok(v1::Receipt {
                            phase: Some(v1::ReceiptPhase::Completed as i32),
                            ..Default::default()
                        })
                    })
                }
            }
        };
    }

    forward_docs_test_client! {
        list_projects(ListProjectsRequest) -> ListProjectsResponse;
        list_imports(ListImportsRequest) -> ListImportsResponse;
        list_import_items(ListImportItemsRequest) -> ListImportItemsResponse;
        list_missions(ListMissionsRequest) -> ListMissionsResponse;
        list_waves(ListWavesRequest) -> ListWavesResponse;
        list_transcript(ListTranscriptRequest) -> ListTranscriptResponse;
        list_markers(ListMarkersRequest) -> ListMarkersResponse;
        list_queue(ListQueueRequest) -> ListQueueResponse;
        list_stages(ListStagesRequest) -> ListStagesResponse;
        list_checks(ListChecksRequest) -> ListChecksResponse;
        list_todos(ListTodosRequest) -> ListTodosResponse;
        list_requests(ListRequestsRequest) -> ListRequestsResponse;
        list_blockers(ListBlockersRequest) -> ListBlockersResponse;
        list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
        list_chunks(ListChunksRequest) -> ListChunksResponse;
        list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
        stage_batch(StageBatchRequest) -> Receipt;
        get_receipt(ReceiptQuery) -> ReceiptLookup;
        create_project(CreateProjectRequest) -> Receipt;
        preview_import(PreviewImportRequest) -> Receipt;
        stage_import(StageImportRequest) -> Receipt;
        commit_import(CommitImportRequest) -> Receipt;
        cancel_import(CancelImportRequest) -> Receipt;
        remove_import(RemoveImportRequest) -> Receipt;
        create_mission(CreateMissionRequest) -> Receipt;
        archive_mission(ArchiveMissionRequest) -> Receipt;
        send(SendRequest) -> Receipt;
        queue(QueueRequest) -> Receipt;
        edit_queue(EditQueueRequest) -> Receipt;
        steer(SteerRequest) -> Receipt;
        answer_request(AnswerRequestRequest) -> Receipt;
        update_stage(UpdateStageRequest) -> Receipt;
        update_todo(UpdateTodoRequest) -> Receipt;
        ask_parent(AskParentRequest) -> Receipt;
        escalate(EscalateRequest) -> Receipt;
        set_permissions(SetPermissionsRequest) -> Receipt;
        create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt;
        revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt;
        list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
        list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
        list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse;
        list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse;
        list_watchers(ListWatchersRequest) -> ListWatchersResponse;
        list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
        list_processes(ListProcessesRequest) -> ListProcessesResponse;
        list_logs(ListLogsRequest) -> ListLogsResponse;
        spawn(SpawnRequest) -> Receipt;
        stop_agent(StopAgentRequest) -> Receipt;
        stop_subtree(StopSubtreeRequest) -> Receipt;
        stop_all(StopAllRequest) -> Receipt;
        resume_agent(ResumeAgentRequest) -> Receipt;
        restart_agent(RestartAgentRequest) -> Receipt;
        pause_tree(PauseTreeRequest) -> Receipt;
        resume_tree(ResumeTreeRequest) -> Receipt;
        set_watcher(SetWatcherRequest) -> Receipt;
        kill_process(KillProcessRequest) -> Receipt;
        open_wave(OpenWaveRequest) -> Receipt;
        seal_wave(SealWaveRequest) -> Receipt;
        notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt;
        list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
        list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
        resume_all(ResumeAllRequest) -> ResumeAllResponse;
        list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
        list_nodes(ListNodesRequest) -> ListNodesResponse;
        list_edges(ListEdgesRequest) -> ListEdgesResponse;
        list_delta(ListDeltaRequest) -> ListDeltaResponse;
        list_findings(ListFindingsRequest) -> ListFindingsResponse;
        list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
        list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
        list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse;
        list_contracts(ListContractsRequest) -> ListContractsResponse;
        list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse;
        get_lane_gate(Target) -> LaneGate;
        lane_inspect(Target) -> LaneInspection;
        get_scope(Target) -> LeadScope;
        check_scope_criteria(Target) -> ScopeCriteriaReport;
        edit_node(EditNodeRequest) -> Receipt;
        review_delta(ReviewDeltaRequest) -> Receipt;
        run_ready(RunReadyRequest) -> Receipt;
        grant_files(GrantFilesRequest) -> Receipt;
        release_files(ReleaseFilesRequest) -> Receipt;
        publish_contract(PublishContractRequest) -> Receipt;
        plan_verify_lane(PlanVerifyLaneRequest) -> Receipt;
        review_submit(ReviewSubmitRequest) -> Receipt;
        triage_finding(TriageFindingRequest) -> Receipt;
        update_finding(UpdateFindingRequest) -> Receipt;
        mark_done(MarkDoneRequest) -> Receipt;
        land_lane(LandLaneRequest) -> Receipt;
        retry_landing(RetryLandingRequest) -> Receipt;
        compact_plan(CompactPlanRequest) -> Receipt;
        update_scope(UpdateScopeRequest) -> Receipt;
        adopt_agent(AdoptAgentRequest) -> Receipt;
        attach_design(AttachDesignRequest) -> Receipt;
        get_design_gate(Target) -> DesignGate;
        approve_design(ApproveDesignRequest) -> Receipt;
        revise_design(ReviseDesignRequest) -> Receipt;
        waive_design_gate(WaiveDesignGateRequest) -> Receipt;
        list_prs(ListPrsRequest) -> ListPrsResponse;
        list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
        list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
        list_threads(ListThreadsRequest) -> ListThreadsResponse;
        list_changes(ListChangesRequest) -> ListChangesResponse;
        list_hunks(ListHunksRequest) -> ListHunksResponse;
        link_pr(LinkPrRequest) -> Receipt;
        unlink_pr(UnlinkPrRequest) -> Receipt;
        watch_pr(WatchPrRequest) -> Receipt;
        generate_guide(GenerateGuideRequest) -> Receipt;
        reply(ReplyRequest) -> Receipt;
        resolve_thread(ResolveThreadRequest) -> Receipt;
        approve_pr(ApprovePrRequest) -> Receipt;
        withdraw_merge(WithdrawMergeRequest) -> Receipt;
        list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse;
        list_models(ListModelsRequest) -> ListModelsResponse;
        list_pools(ListPoolsRequest) -> ListPoolsResponse;
        list_accounts(ListAccountsRequest) -> ListAccountsResponse;
        list_pins(ListPinsRequest) -> ListPinsResponse;
        list_quotas(ListQuotasRequest) -> ListQuotasResponse;
        list_usage(ListUsageRequest) -> ListUsageResponse;
        get_mission_roi_summary(Target) -> MissionRoiSummary;
        list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
        list_policies(ListPoliciesRequest) -> ListPoliciesResponse;
        list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
        list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse;
        list_roles(ListRolesRequest) -> ListRolesResponse;
        list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse;
        register_harness(RegisterHarnessRequest) -> Receipt;
        discover_models(DiscoverModelsRequest) -> Receipt;
        connect_account(ConnectAccountRequest) -> Receipt;
        set_fallback_policy(SetFallbackPolicyRequest) -> Receipt;
        failback(FailbackRequest) -> Receipt;
        update_role(UpdateRoleRequest) -> Receipt;
        set_mcp_server(SetMcpServerRequest) -> Receipt;
        set_account_status(SetAccountStatusRequest) -> Receipt;
        set_agent_route(SetAgentRouteRequest) -> Receipt;
        get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
        set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
        approve_model(ApproveModelRequest) -> Receipt;
        deny_model(DenyModelRequest) -> Receipt;
        list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse;
        add_account_source(AddAccountSourceRequest) -> Receipt;
        update_account_source(UpdateAccountSourceRequest) -> Receipt;
        remove_account_source(RemoveAccountSourceRequest) -> Receipt;
        reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt;
        list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
        list_routes(ListRoutesRequest) -> ListRoutesResponse;
        list_devices(ListDevicesRequest) -> ListDevicesResponse;
        list_leases(ListLeasesRequest) -> ListLeasesResponse;
        list_waiters(ListWaitersRequest) -> ListWaitersResponse;
        list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse;
        list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
        begin_pairing(BeginPairingRequest) -> Receipt;
        pair_device(PairDeviceRequest) -> Receipt;
        revoke_device(RevokeDeviceRequest) -> Receipt;
        link_environment(LinkEnvironmentRequest) -> Receipt;
        unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
        dispatch_branch(DispatchBranchRequest) -> Receipt;
        handoff_mission(HandoffMissionRequest) -> Receipt;
        prepare_transfer(PrepareTransferRequest) -> Receipt;
        deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
        acquire_lease(AcquireLeaseRequest) -> Receipt;
        release_lease(ReleaseLeaseRequest) -> Receipt;
        cancel_wait(CancelWaitRequest) -> Receipt;
        force_release(ForceReleaseRequest) -> Receipt;
        declare_resource(DeclareResourceRequest) -> Receipt;
        search(SearchRequest) -> SearchResponse;
        list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse;
        bind_tab(BindTabRequest) -> Receipt;
        unbind_tab(UnbindTabRequest) -> Receipt;
        invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
        mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
        revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt;
        get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
        check_for_update(CheckForUpdateRequest) -> Receipt;
        stage_update(StageUpdateRequest) -> Receipt;
        apply_update(ApplyUpdateRequest) -> Receipt;
        cancel_update(CancelUpdateRequest) -> Receipt;
        set_update_policy(SetUpdatePolicyRequest) -> Receipt;
    }

    #[test]
    fn docs_view_model_reports_unsupported_without_override() {
        let snapshot = akort_client::StoreSnapshot::default();
        let model = build_docs_view_model_from_snapshot(&snapshot, None);
        assert!(matches!(
            model.service_status,
            DocsServiceStatus::Unsupported { .. }
        ));
        assert!(model.subsystems.is_empty());
        assert_eq!(model.stale_subsystem_count, 0);
    }

    #[test]
    fn docs_view_model_projects_override_and_stale_subsystems() {
        let snapshot = akort_client::StoreSnapshot::default();
        let docs = [
            v1::DocMeta {
                id: "doc-1".to_owned(),
                kind: Some(v1::DocKind::Invariant as i32),
                title: "Pure reducer".to_owned(),
                summary: "Store stays pure".to_owned(),
                rel_path: ".akort/docs/invariants/store.md".to_owned(),
                owns_paths: vec!["crates/akort-client".to_owned()],
                stale: true,
                stale_files: vec!["crates/akort-client/src/store.rs".to_owned()],
                last_verified_commit: "abc1234".to_owned(),
                token_estimate: 420,
                ..Default::default()
            },
            v1::DocMeta {
                id: "doc-2".to_owned(),
                kind: Some(v1::DocKind::Overview as i32),
                title: "Overview".to_owned(),
                rel_path: ".akort/docs/overview.md".to_owned(),
                stale: false,
                ..Default::default()
            },
        ];
        let model = build_docs_view_model_from_snapshot(&snapshot, Some(&docs));
        assert_eq!(model.service_status, DocsServiceStatus::Ready);
        assert_eq!(model.subsystems.len(), 2);
        assert_eq!(model.stale_subsystem_count, 1);
        assert_eq!(model.subsystems[0].kind, v1::DocKind::Invariant);
        assert_eq!(model.subsystems[0].stale_files.len(), 1);
        assert_eq!(doc_kind_label(v1::DocKind::Invariant), "Invariant");
        assert_eq!(doc_kind_label(v1::DocKind::Runbook), "Runbook");
    }

    #[test]
    fn docs_view_model_projects_pr_guides_with_stale_and_witness_flags() {
        let snapshot = akort_client::StoreSnapshot {
            prs: Arc::new(BTreeMap::from([(
                "pr-248".to_owned(),
                v1::PullRequest {
                    number: 248,
                    branch: "feat/map".to_owned(),
                    head_sha: "deadbeef".to_owned(),
                    ..Default::default()
                },
            )])),
            pr_guides: Arc::new(BTreeMap::from([
                (
                    "g1".to_owned(),
                    v1::GuideEntry {
                        pr_id: "pr-248".to_owned(),
                        ordinal: 0,
                        title: "Marker".to_owned(),
                        red_before_green: Some(v1::RedBeforeGreen {
                            test_command: "cargo test".to_owned(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ),
                (
                    "g2".to_owned(),
                    v1::GuideEntry {
                        pr_id: "pr-248".to_owned(),
                        ordinal: 1,
                        title: "Replay".to_owned(),
                        ..Default::default()
                    },
                ),
            ])),
            stale_pr_guides: Arc::new(BTreeSet::from(["pr-248".to_owned()])),
            ..Default::default()
        };
        let model = build_docs_view_model_from_snapshot(&snapshot, None);
        assert_eq!(model.pr_guides.len(), 1);
        let row = &model.pr_guides[0];
        assert_eq!(row.pr_id, "pr-248");
        assert_eq!(row.pr_label, "#248 feat/map");
        assert_eq!(row.head_sha, "deadbeef");
        assert_eq!(row.entry_count, 2);
        assert!(row.stale);
        assert!(row.has_witness);
        assert_eq!(model.stale_pr_guide_count, 1);
    }

    #[test]
    fn docs_production_source_contains_no_not_wired_in_client_banner() {
        let src = include_str!("docs.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            !prod.contains("Not wired in client"),
            "production docs.rs must not render 'Not wired in client'"
        );
        for forbidden in [
            "Atlas",
            "Codex-North",
            "NODE_LOCATION_STREAM",
            "MILESTONE_01",
            "ENV_STUDIO",
        ] {
            assert!(
                !prod.contains(forbidden),
                "production docs.rs must not contain {forbidden}"
            );
        }
    }

    #[gpui::test]
    fn docs_wires_all_live_docs_service_rpcs_and_has_zero_atlas_fixtures_on_empty_store(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::AppContext as _;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let state = Arc::new(Mutex::new(LiveDocsTestState {
            docs: vec![
                v1::DocMeta {
                    id: "doc-core".to_owned(),
                    kind: Some(v1::DocKind::Domain as i32),
                    title: "Core Engine".to_owned(),
                    summary: "Live scheduler domain".to_owned(),
                    rel_path: ".akort/docs/domain/core.md".to_owned(),
                    owns_paths: vec!["crates/engine".to_owned()],
                    stale: true,
                    stale_files: vec!["crates/engine/src/lib.rs".to_owned()],
                    last_verified_commit: "1122334".to_owned(),
                    token_estimate: 512,
                    ..Default::default()
                },
                v1::DocMeta {
                    id: "doc-overview".to_owned(),
                    kind: Some(v1::DocKind::Overview as i32),
                    title: "Workspace Overview".to_owned(),
                    rel_path: ".akort/docs/overview.md".to_owned(),
                    stale: false,
                    last_verified_commit: "5566778".to_owned(),
                    token_estimate: 256,
                    ..Default::default()
                },
            ],
            body_by_id: HashMap::from([(
                "doc-core".to_owned(),
                "# Core Engine\nLive markdown body".to_owned(),
            )]),
            toc_by_id: HashMap::from([(
                "doc-core".to_owned(),
                vec![v1::DocTocEntry {
                    heading: "Core Engine".to_owned(),
                    level: 1,
                    token_estimate: 512,
                }],
            )]),
            hits: vec![v1::DocSectionHit {
                doc_id: "doc-core".to_owned(),
                rel_path: ".akort/docs/domain/core.md".to_owned(),
                heading: "Core Engine".to_owned(),
                snippet: "Live scheduler invariants".to_owned(),
                score: 0.98,
                section_slug: "core-engine".to_owned(),
                token_estimate: 120,
            }],
            upserts: Vec::new(),
            verified: Vec::new(),
            rebuilt: 0,
            repo_bindings: Vec::new(),
            index_calls: 0,
            index_gate: None,
        }));
        let (store, shadow) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client: Arc<dyn AkortClient> = Arc::new(LiveDocsTestClient {
                inner: connected.client,
                state: state.clone(),
            });
            let scope = DeviceScope {
                environment_id: "env-docs-live".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let store =
                AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
            (store, connected.shadow)
        });

        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx)
        });

        // Empty store with no mission has no active project and zero Atlas fallbacks.
        session.read_with(cx, |s, _| {
            assert_eq!(active_docs_project_id(s), None);
            let empty_model = build_docs_view_model(s, None);
            assert!(empty_model.subsystems.is_empty());
            assert!(empty_model.pr_guides.is_empty());
        });

        // Bind a non-Atlas project via live mission snapshot.
        session.update(cx, |s, _| {
            let mut snap = (*s.snapshot).clone();
            snap.environment_id = "env-docs-live".to_owned();
            snap.missions = Arc::new(BTreeMap::from([(
                "mission-engine".to_owned(),
                v1::Mission {
                    r#ref: Some(v1::Ref {
                        kind: "mission".to_owned(),
                        id: "mission-engine".to_owned(),
                        revision: 1,
                        environment_id: "env-docs-live".to_owned(),
                    }),
                    project_id: "proj-engine".to_owned(),
                    title: "Engine work".to_owned(),
                    ..Default::default()
                },
            )]));
            s.snapshot = Arc::new(snap);
            s.active_mission_id = "mission-engine".to_owned();
        });

        // Exercise all live read RPCs through DesktopSession helpers.
        session.update(cx, |s, cx| {
            fetch_docs_index(s, "proj-engine", true, cx);
            fetch_docs_stale(s, "proj-engine", true, cx);
            run_docs_search(s, "proj-engine", "scheduler", cx);
            run_docs_for_files(
                s,
                "proj-engine",
                vec!["crates/engine/src/lib.rs".to_owned()],
                cx,
            );
            run_docs_read(s, "proj-engine", "doc-core", false, None, cx);
        });

        for _ in 0..20 {
            rt.block_on(async {
                tokio::task::yield_now().await;
            });
            cx.run_until_parked();
        }

        session.read_with(cx, |s, _| {
            let model = build_docs_view_model(s, None);
            assert_eq!(model.service_status, DocsServiceStatus::Ready);
            assert_eq!(model.subsystems.len(), 2);
            assert_eq!(model.stale_subsystem_count, 1);
            assert_eq!(model.subsystems[0].title, "Core Engine");
            for entry in &model.subsystems {
                assert!(!entry.title.contains("Atlas"));
            }

            let key = cache_key(s, "proj-engine");
            let guard = docs_ui_state().lock();
            let cache = guard.caches.get(&key).expect("project docs cache");
            assert!(matches!(
                &cache.stale_state,
                DocsLoadState::Ready(rows) if rows.len() == 1 && rows[0].id == "doc-core"
            ));
            assert!(matches!(
                &cache.search_state,
                DocsLoadState::Ready(hits) if hits.len() == 1 && hits[0].doc_id == "doc-core"
            ));
            assert!(matches!(
                &cache.files_state,
                DocsLoadState::Ready(docs) if docs.len() == 1 && docs[0].id == "doc-core"
            ));
            assert!(matches!(
                &cache.read_state,
                DocsLoadState::Ready(resp)
                    if matches!(&resp.content, Some(v1::docs_read_response::Content::Body(b)) if b.contains("Live markdown body"))
            ));
        });

        // Exercise TOC read mode as well as all 4 write mutations.
        session.update(cx, |s, cx| {
            run_docs_read(s, "proj-engine", "doc-core", true, None, cx);
            s.docs_upsert("proj-engine", "overview.md", b"# Live".to_vec(), 0, cx);
            s.docs_mark_verified("proj-engine", "doc-core", "abcdef1", cx);
            s.docs_rebuild_index("proj-engine", cx);
            s.set_project_repo("proj-engine", "/tmp/engine-repo", cx);
        });

        for _ in 0..20 {
            rt.block_on(async {
                tokio::task::yield_now().await;
            });
            cx.run_until_parked();
        }

        session.read_with(cx, |s, _| {
            let key = cache_key(s, "proj-engine");
            let guard = docs_ui_state().lock();
            let cache = guard.caches.get(&key).expect("project docs cache");
            assert!(matches!(
                &cache.read_state,
                DocsLoadState::Ready(resp)
                    if matches!(&resp.content, Some(v1::docs_read_response::Content::Toc(t)) if t.entries.len() == 1)
            ));
        });

        let recorded = state.lock();
        assert_eq!(recorded.upserts.len(), 1);
        assert_eq!(recorded.upserts[0].0, "overview.md");
        assert_eq!(recorded.verified.len(), 1);
        assert_eq!(
            recorded.verified[0],
            ("doc-core".to_owned(), "abcdef1".to_owned())
        );
        assert_eq!(recorded.rebuilt, 1);
        assert_eq!(
            recorded.repo_bindings,
            vec![("proj-engine".to_owned(), "/tmp/engine-repo".to_owned())]
        );
    }

    #[gpui::test]
    fn docs_index_single_flight_applies_first_reply_even_while_snapshot_revision_advances(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::AppContext as _;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let gate = Arc::new(tokio::sync::Notify::new());
        let state = Arc::new(Mutex::new(LiveDocsTestState {
            docs: vec![v1::DocMeta {
                id: "doc-stream".to_owned(),
                kind: Some(v1::DocKind::Overview as i32),
                title: "Streaming Docs".to_owned(),
                rel_path: ".akort/docs/overview.md".to_owned(),
                ..Default::default()
            }],
            index_gate: Some(gate.clone()),
            ..Default::default()
        }));
        let (store, shadow) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client: Arc<dyn AkortClient> = Arc::new(LiveDocsTestClient {
                inner: connected.client,
                state: state.clone(),
            });
            let scope = DeviceScope {
                environment_id: "env-docs-f928".to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-test".to_owned(),
            };
            let store =
                AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
            (store, connected.shadow)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx)
        });

        // First fetch starts at rev 1 and blocks on gate; two newer snapshot revisions
        // arrive while it is still in flight (F928).
        session.update(cx, |s, cx| {
            let mut snap = (*s.snapshot).clone();
            snap.environment_id = "env-docs-f928".to_owned();
            snap.revision = 1;
            s.snapshot = Arc::new(snap);
            fetch_docs_index(s, "proj-f928", false, cx);

            let mut snap2 = (*s.snapshot).clone();
            snap2.revision = 2;
            s.snapshot = Arc::new(snap2);
            fetch_docs_index(s, "proj-f928", false, cx);

            let mut snap3 = (*s.snapshot).clone();
            snap3.revision = 3;
            s.snapshot = Arc::new(snap3);
            fetch_docs_index(s, "proj-f928", false, cx);
        });

        for _ in 0..5 {
            rt.block_on(async {
                tokio::task::yield_now().await;
            });
            cx.run_until_parked();
        }
        // Single-flight: only 1 RPC was dispatched while in flight, not 3.
        assert_eq!(state.lock().index_calls, 1);

        // Release first reply: it MUST apply immediately (not starved on Loading)
        // and trigger exactly one dirty follow-up fetch for rev 3.
        gate.notify_one();
        for _ in 0..20 {
            rt.block_on(async {
                tokio::task::yield_now().await;
            });
            cx.run_until_parked();
        }

        session.read_with(cx, |s, _| {
            let key = cache_key(s, "proj-f928");
            let guard = docs_ui_state().lock();
            let cache = guard.caches.get(&key).expect("project docs cache");
            assert!(matches!(
                &cache.index_state,
                DocsLoadState::Ready(rows) if rows.len() == 1 && rows[0].id == "doc-stream"
            ));
            assert!(!cache.index_in_flight);
            assert!(!cache.index_dirty);
        });
        assert_eq!(state.lock().index_calls, 2);
    }
}
