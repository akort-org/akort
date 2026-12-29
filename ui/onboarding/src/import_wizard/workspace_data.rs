use std::collections::{HashMap, HashSet};

use akort_host_fs::discovery::{
    DiscoveredWorkspace, RecencyBucket, WorkspaceCandidate, WorkspaceSourceKind,
    is_raw_project_key_title, merge_and_deduplicate_workspaces, normalize_workspace_key,
};
use akort_host_fs::worktree::{
    ResolvedWorkspace, collect_known_workspace_roots, resolve_workspace_path, workspace_basename,
};
use gpui::{App, Context};

use crate::v1;
use akort_ui_session::session::{DesktopSession, OnboardingBatchPhase};

use super::detect::{DetectedLocalRepo, looks_like_folder_path};
use super::discovery::{DiscoveryProgress, discovery_progress, discovery_settled};
use super::items::{
    ImportItemGroup, classify_import_item_group, item_id, parse_skipped_cap_summary,
};
use super::model::{ImportSourceKind, expand_leading_tilde};
use super::scan::{cached_local_git_repos, cached_root_aliases};
use super::state::{ensure_session_selection, ui_state};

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
    /// Discovery has not settled, so nothing is counted yet.
    pub scanning: bool,
    pub discovery: DiscoveryProgress,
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

pub(super) fn canonical_source_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = expand_leading_tilde(trimmed).ok()?;
    normalize_workspace_key(&expanded)
}

pub(super) fn is_active_import_status(status: Option<i32>) -> bool {
    matches!(
        status.and_then(|raw| v1::ImportStatus::try_from(raw).ok()),
        Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged | v1::ImportStatus::Committed)
    )
}

pub(super) fn manifest_covers_local_source(
    manifest: &v1::ImportManifest,
    items: &[&v1::ImportItem],
) -> bool {
    match manifest
        .status
        .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
    {
        Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged) => true,
        Some(v1::ImportStatus::Committed) => !items.iter().any(|item| {
            item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
                && parse_skipped_cap_summary(&item.source_path).is_none()
        }),
        _ => false,
    }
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
    canonical_source_path(raw)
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

pub(super) fn apply_root_aliases(path: &str, aliases: &[(String, String)]) -> String {
    for (alias, primary) in aliases {
        let alias = alias.trim_end_matches(['/', '\\']);
        let primary = primary.trim_end_matches(['/', '\\']);
        if alias.is_empty() || alias == primary {
            continue;
        }
        if path == alias {
            return primary.to_owned();
        }
        if let Some(rest) = path.strip_prefix(alias)
            && rest.starts_with(['/', '\\'])
        {
            return format!("{primary}{rest}");
        }
    }
    path.to_owned()
}

#[cfg(test)]
pub(super) fn discover_workspaces_from_parts<'a>(
    manifests: &[&'a v1::ImportManifest],
    items_for: impl Fn(&str) -> Vec<&'a v1::ImportItem>,
    local_repos: &[DetectedLocalRepo],
    manual_folders: &[String],
    now_ms: i64,
) -> Vec<DiscoveredWorkspace> {
    discover_workspaces_from_parts_with_aliases(
        manifests,
        items_for,
        local_repos,
        manual_folders,
        &[],
        now_ms,
    )
}

fn clean_project_display_name(item: &v1::ImportItem) -> Option<String> {
    let title = item.title.as_deref()?.trim();
    (!title.is_empty() && !is_raw_project_key_title(title, item.project_key.as_deref()))
        .then(|| title.to_owned())
}

pub(super) fn display_item_label(item: &v1::ImportItem, group: ImportItemGroup) -> String {
    if group == ImportItemGroup::Projects {
        clean_project_display_name(item)
            .or_else(|| {
                item.workspace_root
                    .as_deref()
                    .and_then(workspace_basename)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "Untitled project".to_owned())
    } else {
        item.title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(&item.source_path)
            .to_owned()
    }
}

fn resolve_item_raw_path(
    manifest: &v1::ImportManifest,
    item: &v1::ImportItem,
    source_kind: ImportSourceKind,
    project_roots: &HashMap<&str, String>,
) -> Option<String> {
    extract_item_workspace_path(manifest, item, source_kind).or_else(|| {
        (classify_import_item_group(item) == ImportItemGroup::Threads)
            .then(|| {
                item.project_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|pk| project_roots.get(pk).cloned())
            })
            .flatten()
    })
}

pub(super) fn discover_workspaces_from_parts_with_aliases<'a>(
    manifests: &[&'a v1::ImportManifest],
    items_for: impl Fn(&str) -> Vec<&'a v1::ImportItem>,
    local_repos: &[DetectedLocalRepo],
    manual_folders: &[String],
    root_aliases: &[(String, String)],
    now_ms: i64,
) -> Vec<DiscoveredWorkspace> {
    let mut candidates = Vec::new();
    for manifest in manifests {
        if !is_active_import_status(manifest.status) {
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
        let items = items_for(manifest_id);

        // Join legacy thread rows lacking `workspace_root` onto their manifest project's root.
        let mut project_roots: HashMap<&str, String> = HashMap::new();
        for item in &items {
            if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
                || parse_skipped_cap_summary(&item.source_path).is_some()
                || classify_import_item_group(item) != ImportItemGroup::Projects
            {
                continue;
            }
            if let Some(project_key) = item
                .project_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(root) = extract_item_workspace_path(manifest, item, source_kind)
            {
                project_roots.entry(project_key).or_insert(root);
            }
        }

        // Scope known roots strictly to this manifest so onboarding matches daemon resolution.
        let mut raw_aliased: Vec<String> = Vec::new();
        let mut seen_raw: HashSet<String> = HashSet::new();
        let mut item_paths = Vec::with_capacity(items.len());
        for item in items {
            if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
                || parse_skipped_cap_summary(&item.source_path).is_some()
            {
                continue;
            }
            let Some(raw_path) = resolve_item_raw_path(manifest, item, source_kind, &project_roots)
            else {
                continue;
            };
            let aliased = apply_root_aliases(&raw_path, root_aliases);
            if seen_raw.insert(aliased.clone()) {
                raw_aliased.push(aliased.clone());
            }
            item_paths.push((item, aliased));
        }
        let mut seen_known: HashSet<String> = HashSet::new();
        let manifest_known_roots: Vec<String> =
            collect_known_workspace_roots(raw_aliased.iter().map(String::as_str))
                .into_iter()
                .map(|root| apply_root_aliases(&root, root_aliases))
                .filter(|root| seen_known.insert(root.clone()))
                .collect();

        let mut resolved_cache: HashMap<String, ResolvedWorkspace> = HashMap::new();
        for (item, aliased) in item_paths {
            let resolved = resolved_cache
                .entry(aliased.clone())
                .or_insert_with(|| resolve_workspace_path(&aliased, &manifest_known_roots));
            let canonical_path = match resolved {
                ResolvedWorkspace::LinkedWithoutParent | ResolvedWorkspace::UnresolvedEphemeral => {
                    tracing::debug!(
                        path = %aliased,
                        manifest_id,
                        "hiding unresolved/unparented worktree item from onboarding"
                    );
                    continue;
                }
                ResolvedWorkspace::InspectionError(err) => {
                    tracing::warn!(
                        path = %aliased,
                        ?err,
                        "skipping workspace with git inspection error in onboarding"
                    );
                    continue;
                }
                ResolvedWorkspace::Canonical(path) => apply_root_aliases(path, root_aliases),
            };
            let remapped_from_worktree = canonical_path != aliased;
            let group = classify_import_item_group(item);
            let display_name = if group == ImportItemGroup::Projects && !remapped_from_worktree {
                clean_project_display_name(item)
            } else {
                None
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
    let mut repo_resolved_cache: HashMap<String, ResolvedWorkspace> = HashMap::new();
    for repo in local_repos {
        let aliased = apply_root_aliases(&repo.canonical_path, root_aliases);
        let resolved = repo_resolved_cache
            .entry(aliased.clone())
            .or_insert_with(|| resolve_workspace_path(&aliased, &[]));
        let canonical_path = match resolved {
            ResolvedWorkspace::LinkedWithoutParent | ResolvedWorkspace::UnresolvedEphemeral => {
                continue;
            }
            ResolvedWorkspace::InspectionError(err) => {
                tracing::warn!(
                    path = %aliased,
                    ?err,
                    "skipping workspace with git inspection error in onboarding"
                );
                continue;
            }
            ResolvedWorkspace::Canonical(path) => apply_root_aliases(path, root_aliases),
        };
        let remapped = canonical_path != aliased;
        candidates.push(WorkspaceCandidate {
            canonical_path,
            display_name: (!remapped).then(|| repo.display_name.clone()),
            source: WorkspaceSourceKind::LocalRepo,
            thread_count: 0,
            latest_activity_ms: repo.modified_at_ms,
            archived: false,
            manifest_id: None,
            item_ids: Vec::new(),
        });
    }
    for folder in manual_folders {
        let aliased = apply_root_aliases(folder, root_aliases);
        let canonical_path = match resolve_workspace_path(&aliased, &[]) {
            ResolvedWorkspace::Canonical(resolved) => apply_root_aliases(&resolved, root_aliases),
            ResolvedWorkspace::LinkedWithoutParent | ResolvedWorkspace::UnresolvedEphemeral => {
                tracing::debug!(path = %aliased, "hiding unresolved manual worktree folder from onboarding");
                continue;
            }
            ResolvedWorkspace::InspectionError(err) => {
                tracing::warn!(path = %aliased, ?err, "hiding manual folder with git inspection error from onboarding");
                continue;
            }
        };
        candidates.push(WorkspaceCandidate {
            canonical_path,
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

pub fn discover_workspaces_from_session(
    session: &DesktopSession,
    cx: &mut App,
) -> Vec<DiscoveredWorkspace> {
    let manifests = session.import_manifests();
    let (local_repos, root_aliases) = if session.is_shadow() {
        (Vec::new(), Vec::new())
    } else {
        (cached_local_git_repos(cx), cached_root_aliases(cx))
    };
    let manual_folders = ui_state(cx).manual_folders.clone();
    let now_ms = reference_now_ms(session);
    discover_workspaces_from_parts_with_aliases(
        &manifests,
        |id| session.import_items(id),
        &local_repos,
        &manual_folders,
        &root_aliases,
        now_ms,
    )
}

/// Nothing before discovery settles: resolving paths reads the disk, and the counts would be incomplete.
pub(super) fn settled_workspaces(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Vec<DiscoveredWorkspace> {
    if !discovery_settled(session, cx) {
        return Vec::new();
    }
    let workspaces = discover_workspaces_from_session(session, cx);
    ensure_session_selection(session, &workspaces, cx);
    workspaces
}

pub(super) fn summarize_workspaces(
    session: &DesktopSession,
    workspaces: &[DiscoveredWorkspace],
    cx: &mut Context<DesktopSession>,
) -> WorkspacePickerSummary {
    let scanning = !discovery_settled(session, cx);
    let discovery = discovery_progress(session, cx);
    let st = ui_state(cx);
    let mut summary = WorkspacePickerSummary {
        total_discovered: workspaces.len(),
        keep_older_history_background: st.keep_older_history_background,
        import_in_progress: session.onboarding_workspaces_batch.phase
            == OnboardingBatchPhase::Running,
        scanning,
        discovery,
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

pub fn workspace_picker_summary(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> WorkspacePickerSummary {
    let workspaces = settled_workspaces(session, cx);
    summarize_workspaces(session, &workspaces, cx)
}

pub fn add_manual_folder_path(
    session: &mut DesktopSession,
    raw: &str,
    cx: &mut Context<DesktopSession>,
) -> bool {
    try_add_folder_path(session, raw, cx)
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
    let root_aliases = cached_root_aliases(cx);
    let canonical = apply_root_aliases(&canonical, &root_aliases);
    let canonical = match resolve_workspace_path(&canonical, &[]) {
        ResolvedWorkspace::Canonical(resolved) => apply_root_aliases(&resolved, &root_aliases),
        ResolvedWorkspace::LinkedWithoutParent => {
            session.last_error = Some(
                "That folder is a linked git worktree without a resolvable main repository checkout."
                    .to_owned(),
            );
            cx.notify();
            return false;
        }
        ResolvedWorkspace::UnresolvedEphemeral => {
            session.last_error = Some(
                "That folder is an ephemeral worktree path whose parent repository could not be resolved."
                    .to_owned(),
            );
            cx.notify();
            return false;
        }
        ResolvedWorkspace::InspectionError(err) => {
            tracing::warn!(path = %canonical, ?err, "rejecting manual folder after git inspection error");
            session.last_error =
                Some("Could not safely inspect git metadata for that folder.".to_owned());
            cx.notify();
            return false;
        }
    };
    let settled = discovery_settled(session, cx);
    let st = ui_state(cx);
    if !st.manual_folders.contains(&canonical) {
        st.manual_folders.push(canonical.clone());
    }
    st.selected_paths.insert(canonical);
    // Until discovery settles, the folder joins the default selection instead of replacing it.
    if settled {
        st.selection_initialized = true;
        st.user_edited_selection = true;
    }
    st.active_bucket = RecencyBucket::Active14d;
    session.last_error = None;
    true
}
