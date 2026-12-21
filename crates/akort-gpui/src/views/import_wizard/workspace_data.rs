use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use akort_proto::onboarding::{
    DiscoveredWorkspace, RecencyBucket, WorkspaceCandidate, WorkspaceSourceKind,
    merge_and_deduplicate_workspaces, normalize_workspace_key,
};
use gpui::Context;

use crate::session::DesktopSession;
use crate::v1;

use super::detect::{DetectedImportSource, DetectedLocalRepo, looks_like_folder_path};
use super::items::{
    ImportItemGroup, classify_import_item_group, item_id, parse_skipped_cap_summary,
};
use super::model::{ImportSourceKind, expand_leading_tilde};
use super::state::{
    cached_detected_sources, cached_local_git_repos, ensure_selection_initialized, ui_state,
};

#[derive(Debug, Clone)]
pub struct WorkspacePickerOptions {
    pub show_primary_action: bool,
    pub max_grid_height_px: f32,
    pub compact: bool,
}

impl Default for WorkspacePickerOptions {
    fn default() -> Self {
        Self {
            show_primary_action: false,
            max_grid_height_px: 340.0,
            compact: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspacePickerSummary {
    pub total_discovered: usize,
    pub selected_count: usize,
    pub selected_threads: u32,
    pub active_count: usize,
    pub older_count: usize,
    pub stale_count: usize,
    pub keep_older_history_background: bool,
    pub import_in_progress: bool,
}

fn source_kind_to_workspace_source(kind: ImportSourceKind) -> WorkspaceSourceKind {
    match kind {
        ImportSourceKind::T3Code => WorkspaceSourceKind::T3Code,
        ImportSourceKind::ClaudeCode => WorkspaceSourceKind::ClaudeCode,
        ImportSourceKind::Codex => WorkspaceSourceKind::Codex,
        ImportSourceKind::Repo | ImportSourceKind::Session => WorkspaceSourceKind::LocalRepo,
    }
}

fn item_updated_at_ms(item: &v1::ImportItem) -> Option<i64> {
    let ts = item.updated_at.as_ref()?;
    Some(
        ts.seconds
            .saturating_mul(1000)
            .saturating_add(i64::from(ts.nanos / 1_000_000)),
    )
}

fn extract_item_workspace_path(
    manifest: &v1::ImportManifest,
    item: &v1::ImportItem,
    source_kind: ImportSourceKind,
) -> Option<String> {
    let raw = item
        .workspace_root
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (classify_import_item_group(item) == ImportItemGroup::Projects)
                .then(|| item.detail.as_deref().map(str::trim))
                .flatten()
                .filter(|s| looks_like_folder_path(s))
        })
        .or_else(|| {
            (source_kind == ImportSourceKind::Repo)
                .then(|| manifest.source_ref.as_ref().map(|r| r.id.trim()))
                .flatten()
                .filter(|s| !s.is_empty())
        })?;
    let expanded = expand_leading_tilde(raw).ok()?;
    normalize_workspace_key(&expanded)
}

pub(super) fn reference_now_ms(session: &DesktopSession) -> i64 {
    if session.is_shadow() {
        // Shadow fixtures anchor recency to `atlas::epoch_time()`, not wall-clock time.
        let mut max_ms = akort_client::shadow::atlas::epoch_time().timestamp_millis();
        for item in session.snapshot.import_items.values() {
            if let Some(ms) = item_updated_at_ms(item) {
                max_ms = max_ms.max(ms);
            }
        }
        max_ms
    } else {
        chrono::Utc::now().timestamp_millis()
    }
}

pub(super) fn discover_workspaces_from_parts<'a>(
    manifests: &[&'a v1::ImportManifest],
    items_for: impl Fn(&str) -> Vec<&'a v1::ImportItem>,
    local_repos: &[DetectedLocalRepo],
    manual_folders: &[String],
    now_ms: i64,
) -> Vec<DiscoveredWorkspace> {
    let mut candidates = Vec::new();
    for manifest in manifests {
        let status = manifest
            .status
            .and_then(|raw| v1::ImportStatus::try_from(raw).ok());
        if matches!(
            status,
            Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed)
        ) {
            continue;
        }
        let Some(manifest_id) = manifest.r#ref.as_ref().map(|r| r.id.as_str()) else {
            continue;
        };
        let source_kind = manifest
            .source_ref
            .as_ref()
            .and_then(|r| ImportSourceKind::from_ref_kind(&r.kind))
            .unwrap_or(ImportSourceKind::Repo);
        let ws_source = source_kind_to_workspace_source(source_kind);
        for item in items_for(manifest_id) {
            if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
                || parse_skipped_cap_summary(&item.source_path).is_some()
            {
                continue;
            }
            let Some(canonical_path) = extract_item_workspace_path(manifest, item, source_kind)
            else {
                continue;
            };
            let group = classify_import_item_group(item);
            let display_name = if group == ImportItemGroup::Projects {
                item.title.clone().or_else(|| item.project_key.clone())
            } else {
                item.project_key.clone()
            };
            let id = item_id(item);
            candidates.push(WorkspaceCandidate {
                canonical_path,
                display_name,
                source: ws_source,
                thread_count: u32::from(group == ImportItemGroup::Threads),
                latest_activity_ms: item_updated_at_ms(item),
                archived: false,
                manifest_id: Some(manifest_id.to_owned()),
                item_ids: (!id.is_empty())
                    .then(|| id.to_owned())
                    .into_iter()
                    .collect(),
            });
        }
    }
    for repo in local_repos {
        candidates.push(WorkspaceCandidate {
            canonical_path: repo.canonical_path.clone(),
            display_name: Some(repo.display_name.clone()),
            source: WorkspaceSourceKind::LocalRepo,
            thread_count: 0,
            latest_activity_ms: repo.modified_at_ms,
            archived: false,
            manifest_id: None,
            item_ids: Vec::new(),
        });
    }
    for folder in manual_folders {
        candidates.push(WorkspaceCandidate {
            canonical_path: folder.clone(),
            display_name: None,
            source: WorkspaceSourceKind::LocalRepo,
            thread_count: 0,
            latest_activity_ms: Some(now_ms),
            archived: false,
            manifest_id: None,
            item_ids: Vec::new(),
        });
    }
    merge_and_deduplicate_workspaces(candidates, now_ms)
}

pub fn discover_workspaces_from_session(session: &DesktopSession) -> Vec<DiscoveredWorkspace> {
    let manifests = session.import_manifests();
    let local_repos = if session.is_shadow() {
        Vec::new()
    } else {
        cached_local_git_repos()
    };
    let manual_folders = ui_state().lock().manual_folders.clone();
    let now_ms = reference_now_ms(session);
    discover_workspaces_from_parts(
        &manifests,
        |id| session.import_items(id),
        &local_repos,
        &manual_folders,
        now_ms,
    )
}

pub(super) fn summarize_workspaces(workspaces: &[DiscoveredWorkspace]) -> WorkspacePickerSummary {
    let st = ui_state().lock();
    let mut summary = WorkspacePickerSummary {
        total_discovered: workspaces.len(),
        keep_older_history_background: st.keep_older_history_background,
        import_in_progress: st.import_in_progress,
        ..WorkspacePickerSummary::default()
    };
    for ws in workspaces {
        match ws.bucket {
            RecencyBucket::Active14d => summary.active_count += 1,
            RecencyBucket::Older15To90d => summary.older_count += 1,
            RecencyBucket::ArchivedStale => summary.stale_count += 1,
        }
        if st.selected_paths.contains(&ws.canonical_path) {
            summary.selected_count += 1;
            summary.selected_threads = summary.selected_threads.saturating_add(ws.thread_count);
        }
    }
    summary
}

pub fn workspace_picker_summary(session: &DesktopSession) -> WorkspacePickerSummary {
    let workspaces = discover_workspaces_from_session(session);
    ensure_selection_initialized(&workspaces);
    summarize_workspaces(&workspaces)
}

pub(super) fn unpreviewed_local_sources(session: &DesktopSession) -> Vec<DetectedImportSource> {
    if session.is_shadow() {
        return Vec::new();
    }
    let manifests = session.import_manifests();
    cached_detected_sources()
        .into_iter()
        .filter(|src| {
            !manifests.iter().any(|m| {
                m.source_ref
                    .as_ref()
                    .and_then(|r| ImportSourceKind::from_ref_kind(&r.kind))
                    == Some(src.kind)
            })
        })
        .collect()
}

pub(super) fn try_add_folder_path(
    session: &mut DesktopSession,
    raw: &str,
    cx: &mut Context<DesktopSession>,
) -> bool {
    let trimmed = raw.trim();
    if !looks_like_folder_path(trimmed) {
        return false;
    }
    let expanded = match expand_leading_tilde(trimmed) {
        Ok(p) => p,
        Err(msg) => {
            session.last_error = Some(msg);
            cx.notify();
            return false;
        }
    };
    let Some(canonical) = normalize_workspace_key(&expanded) else {
        session.last_error =
            Some("Enter a valid absolute folder path without `.` or `..` segments.".to_owned());
        cx.notify();
        return false;
    };
    let mut st = ui_state().lock();
    if !st.manual_folders.contains(&canonical) {
        st.manual_folders.push(canonical.clone());
    }
    st.selected_paths.insert(canonical);
    st.selection_initialized = true;
    st.active_bucket = RecencyBucket::Active14d;
    session.last_error = None;
    true
}

pub fn trigger_workspace_import(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> usize {
    let workspaces = discover_workspaces_from_session(session);
    ensure_selection_initialized(&workspaces);
    let selected_paths = ui_state().lock().selected_paths.clone();
    let selected: Vec<&DiscoveredWorkspace> = workspaces
        .iter()
        .filter(|ws| selected_paths.contains(&ws.canonical_path))
        .collect();
    if selected.is_empty() {
        return 0;
    }

    let mut previewed_items: BTreeMap<String, (v1::Ref, BTreeSet<String>)> = BTreeMap::new();
    let mut staged_refs: BTreeMap<String, v1::Ref> = BTreeMap::new();
    let mut local_paths: Vec<String> = Vec::new();
    let existing_projects: HashSet<String> = session
        .all_projects()
        .into_iter()
        .filter_map(|p| p.workspace_ref.as_ref().map(|r| r.id.clone()))
        .collect();

    for ws in &selected {
        let mut had_manifest = false;
        for binding in &ws.manifest_bindings {
            let Some(manifest) = session.import_manifest(&binding.manifest_id) else {
                continue;
            };
            let Some(m_ref) = manifest.r#ref.clone() else {
                continue;
            };
            match manifest
                .status
                .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
            {
                Some(v1::ImportStatus::Previewed) => {
                    had_manifest = true;
                    previewed_items
                        .entry(m_ref.id.clone())
                        .or_insert_with(|| (m_ref, BTreeSet::new()))
                        .1
                        .extend(binding.item_ids.iter().cloned());
                }
                Some(v1::ImportStatus::Staged) => {
                    had_manifest = true;
                    staged_refs.entry(m_ref.id.clone()).or_insert(m_ref);
                }
                Some(v1::ImportStatus::Committed) => {
                    had_manifest = true;
                }
                _ => {}
            }
        }
        if !had_manifest && !existing_projects.contains(&ws.canonical_path) {
            local_paths.push(ws.canonical_path.clone());
        }
    }

    let plans: Vec<(v1::Ref, Vec<String>, v1::DuplicatePolicy)> = previewed_items
        .into_values()
        .map(|(m_ref, ids)| (m_ref, ids.into_iter().collect(), v1::DuplicatePolicy::Skip))
        .collect();
    let commit_refs: Vec<v1::Ref> = staged_refs.into_values().collect();
    {
        let mut st = ui_state().lock();
        st.pending_manifest_ids = plans
            .iter()
            .map(|(r, _, _)| r.id.clone())
            .chain(commit_refs.iter().map(|r| r.id.clone()))
            .collect();
        st.pending_project_paths = local_paths.iter().cloned().collect();
        st.import_in_progress =
            !st.pending_manifest_ids.is_empty() || !st.pending_project_paths.is_empty();
    }
    session.last_error = None;
    if !plans.is_empty() {
        session.orchestrate_workspace_imports(plans, cx);
    }
    for m_ref in commit_refs {
        session.commit_import(m_ref, cx);
    }
    let env_id = session.snapshot.environment_id.clone();
    for path in local_paths {
        let kind = if Path::new(&path).join(".git").exists() {
            "local_repo"
        } else {
            "workspace"
        };
        session.create_project(
            v1::Ref {
                kind: kind.to_owned(),
                id: path,
                revision: 0,
                environment_id: env_id.clone(),
            },
            cx,
        );
    }
    cx.notify();
    selected.len()
}
