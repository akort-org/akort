//! Docs loading: per-project caches, single-flight index reads and one-shot lookups.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use gpui::{Context, Entity, EntityId};
use parking_lot::Mutex;

use super::model::parse_file_paths;
use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme;
use crate::v1;

const DOCS_INDEX_PAGE_SIZE: u32 = 100;
const DOCS_SEARCH_PAGE_SIZE: u32 = 50;

#[derive(Debug, Clone, PartialEq, Default)]
pub(super) enum DocsLoadState<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Error(String),
}

#[derive(Debug, Clone, Default)]
pub(super) struct ProjectDocsCache {
    pub(super) index_state: DocsLoadState<Vec<v1::DocMeta>>,
    pub(super) index_completed_rev: Option<(u64, u64)>,
    pub(super) index_in_flight: bool,
    pub(super) index_dirty: bool,
    pub(super) stale_state: DocsLoadState<Vec<v1::DocMeta>>,
    pub(super) stale_completed_rev: Option<(u64, u64)>,
    pub(super) stale_in_flight: bool,
    pub(super) stale_dirty: bool,
    pub(super) search_query: String,
    pub(super) search_state: DocsLoadState<Vec<v1::DocSectionHit>>,
    pub(super) files_paths: Vec<String>,
    pub(super) files_state: DocsLoadState<Vec<v1::DocMeta>>,
    pub(super) read_doc_id: Option<String>,
    pub(super) read_toc_only: bool,
    pub(super) read_section: Option<String>,
    pub(super) read_state: DocsLoadState<v1::DocsReadResponse>,
    pub(super) refresh_epoch: u64,
}

#[derive(Default)]
pub(super) struct DocsUiState {
    pub(super) filter_stale: bool,
    /// The search box looks up docs by file path instead of searching their text.
    pub(super) find_by_path: bool,
    pub(super) repo_form_open: bool,
    pub(super) selected_guide: Option<String>,
    pub(super) search_input: String,
    pub(super) repo_root_input: String,
    pub(super) caches: HashMap<(String, String), ProjectDocsCache>,
}

pub(super) fn docs_ui_state() -> &'static Mutex<DocsUiState> {
    static STATE: OnceLock<Mutex<DocsUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DocsUiState::default()))
}

pub(super) fn docs_subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// A docs text input; `on_submit` runs on Enter with the current text.
pub(super) fn bound_docs_input(
    key: &'static str,
    placeholder: &'static str,
    cx: &mut Context<DesktopSession>,
    on_change: fn(&mut DocsUiState, String),
    on_submit: fn(&mut DesktopSession, &str, &mut Context<DesktopSession>),
) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line(placeholder);
    cfg.font_size = theme::size::NODE_TITLE;
    cfg.line_height = 18.0;
    let input = input_for(key, cfg, cx);
    if docs_subscribed_inputs().lock().insert(input.entity_id()) {
        cx.subscribe(&input, move |session, input, event, cx| match event {
            TextInputEvent::Change(next) => {
                on_change(&mut docs_ui_state().lock(), next.clone());
                cx.notify();
            }
            TextInputEvent::Submit => {
                let text = input.read(cx).text().to_owned();
                on_submit(session, &text, cx);
            }
            _ => {}
        })
        .detach();
    }
    input
}

impl DocsUiState {
    /// Typing ends the last lookup; clearing its key also drops a late reply.
    pub(super) fn edit_search(&mut self, next: String) {
        self.search_input = next;
        for cache in self.caches.values_mut() {
            cache.search_query.clear();
            cache.search_state = DocsLoadState::Idle;
            cache.files_paths.clear();
            cache.files_state = DocsLoadState::Idle;
        }
    }
}

pub(super) fn submit_search(
    session: &mut DesktopSession,
    query: &str,
    cx: &mut Context<DesktopSession>,
) {
    let Some(pid) = active_docs_project_id(session) else {
        return;
    };
    let by_path = docs_ui_state().lock().find_by_path;
    if by_path {
        run_docs_for_files(session, &pid, parse_file_paths(query), cx);
    } else {
        run_docs_search(session, &pid, query, cx);
    }
}

/// Switches what the search box looks up and repeats the current query that way.
pub(super) fn set_find_by_path(
    session: &mut DesktopSession,
    by_path: bool,
    cx: &mut Context<DesktopSession>,
) {
    let query = {
        let mut state = docs_ui_state().lock();
        state.find_by_path = by_path;
        let query = state.search_input.clone();
        state.edit_search(query.clone());
        query
    };
    submit_search(session, &query, cx);
    cx.notify();
}

pub(super) fn close_reader(session: &DesktopSession, project_id: &str) {
    let key = cache_key(session, project_id);
    let mut state = docs_ui_state().lock();
    if let Some(entry) = state.caches.get_mut(&key) {
        entry.read_doc_id = None;
        entry.read_state = DocsLoadState::Idle;
    }
}

pub(super) fn cache_key(session: &DesktopSession, project_id: &str) -> (String, String) {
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

pub(super) fn bump_project_refresh_epoch(session: &DesktopSession, project_id: &str) {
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

pub(super) fn fetch_docs_index(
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

pub(super) fn fetch_docs_stale(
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

pub(super) fn run_docs_search(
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

pub(super) fn run_docs_for_files(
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

pub(super) fn run_docs_read(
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
        state.selected_guide = None;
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
