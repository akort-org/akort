// SPDX-License-Identifier: AGPL-3.0-only
//! Worktree collapsing and workspace path canonicalization for snapshot migrators.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use akort_host_fs::discovery::{is_raw_project_key_title, normalize_workspace_key};
use akort_host_fs::worktree::{
    GitCheckoutKind, ResolvedWorkspace, collect_known_workspace_roots, inspect_git_checkout,
    is_ephemeral_worktree_path, legacy_posix_cwd_project_key, resolve_workspace_path,
    workspace_basename,
};

use super::snapshots::{
    MAX_DETAIL_BYTES, MigrationPlan, MigrationProject, UNTITLED_PROJECT_TITLE, clip_clean,
    project_key_from_cwd,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CollapsedT3Project {
    pub target: Option<MigrationProject>,
    pub source_default_model: Option<String>,
    pub original_workspace_root: Option<String>,
}

pub(super) fn append_workspace_provenance(detail: &mut String, raw_ws: &str) {
    let trimmed = raw_ws.trim();
    if trimmed.is_empty() || detail.contains(trimmed) {
        return;
    }
    if let Some((_, tail)) = detail.rsplit_once(" · ")
        && !tail.is_empty()
        && trimmed.starts_with(tail)
    {
        return;
    }
    if detail.is_empty() {
        *detail = clip_clean(trimmed, MAX_DETAIL_BYTES);
    } else {
        *detail = clip_clean(&format!("{detail} · {trimmed}"), MAX_DETAIL_BYTES);
    }
}

fn record_cwd_project_alias(
    aliases: &mut BTreeMap<String, String>,
    raw_ws: &str,
    canonical_root: &str,
    canonical_source_path: &str,
) {
    let mut insert_alias = |key: String| {
        let source = format!("project:{key}");
        if source != canonical_source_path {
            aliases.insert(source, canonical_source_path.to_owned());
        }
    };
    if raw_ws != canonical_root {
        let (old_key, _) = project_key_from_cwd(raw_ws);
        insert_alias(old_key);
    }
    if let Some(legacy_key) = legacy_posix_cwd_project_key(raw_ws) {
        insert_alias(legacy_key);
    }
    if canonical_root != raw_ws
        && let Some(legacy_root_key) = legacy_posix_cwd_project_key(canonical_root)
    {
        insert_alias(legacy_root_key);
    }
    if let Some(norm_raw) = normalize_workspace_key(raw_ws)
        && norm_raw != raw_ws
        && norm_raw != canonical_root
    {
        let (norm_key, _) = project_key_from_cwd(&norm_raw);
        insert_alias(norm_key);
        if let Some(legacy_norm_key) = legacy_posix_cwd_project_key(&norm_raw) {
            insert_alias(legacy_norm_key);
        }
    }
}

pub(super) fn resolve_thread_workspaces(plan: &mut MigrationPlan) {
    let known_roots = collect_known_workspace_roots(
        plan.threads
            .iter()
            .filter_map(|t| t.workspace_root.as_deref()),
    );
    let mut projects_by_cwd: BTreeMap<String, MigrationProject> = BTreeMap::new();
    for thread in &mut plan.threads {
        let Some(raw_ws) = thread.workspace_root.clone() else {
            thread.project_key = None;
            continue;
        };
        match resolve_workspace_path(&raw_ws, &known_roots) {
            ResolvedWorkspace::Canonical(root) => {
                let entry = projects_by_cwd.entry(root.clone()).or_insert_with(|| {
                    let (key, title) = project_key_from_cwd(&root);
                    MigrationProject {
                        source_path: format!("project:{key}"),
                        project_key: key,
                        title,
                        workspace_root: Some(root.clone()),
                        default_model: None,
                        updated_at: None,
                    }
                });
                record_cwd_project_alias(
                    &mut plan.project_source_aliases,
                    &raw_ws,
                    &root,
                    &entry.source_path,
                );
                thread.project_key = Some(entry.project_key.clone());
                thread.workspace_root = Some(root);
            }
            ResolvedWorkspace::LinkedWithoutParent => {
                tracing::debug!(
                    reason = "linked_without_parent",
                    cwd = %raw_ws,
                    thread_id = %thread.thread_id,
                    "dropping unresolvable worktree workspace root"
                );
                thread.project_key = None;
                thread.workspace_root = None;
                append_workspace_provenance(&mut thread.detail, &raw_ws);
            }
            ResolvedWorkspace::UnresolvedEphemeral => {
                tracing::debug!(
                    reason = "unresolved_ephemeral",
                    cwd = %raw_ws,
                    thread_id = %thread.thread_id,
                    "dropping unresolvable worktree workspace root"
                );
                thread.project_key = None;
                thread.workspace_root = None;
                append_workspace_provenance(&mut thread.detail, &raw_ws);
            }
            ResolvedWorkspace::InspectionError(err) => {
                tracing::warn!(
                    cwd = %raw_ws,
                    thread_id = %thread.thread_id,
                    ?err,
                    "git checkout inspection failed; leaving workspace unbound"
                );
                thread.project_key = None;
                thread.workspace_root = None;
                append_workspace_provenance(&mut thread.detail, &raw_ws);
            }
        }
    }
    plan.projects = projects_by_cwd.into_values().collect();
}

fn roots_match_normalized(a: &str, b: &str) -> bool {
    a == b
        || (normalize_workspace_key(a).is_some()
            && normalize_workspace_key(a) == normalize_workspace_key(b))
}

pub(super) fn collapse_t3_projects(
    raw_projects: Vec<MigrationProject>,
) -> (
    Vec<MigrationProject>,
    HashMap<String, CollapsedT3Project>,
    BTreeMap<String, String>,
) {
    let known_roots = collect_known_workspace_roots(
        raw_projects
            .iter()
            .filter_map(|p| p.workspace_root.as_deref()),
    );
    let mut normal = Vec::new();
    let mut worktrees = Vec::new();
    for proj in raw_projects {
        let needs_resolution = proj.workspace_root.as_deref().is_some_and(|ws| {
            matches!(
                inspect_git_checkout(Path::new(ws)),
                Ok(GitCheckoutKind::LinkedWorktree { .. }
                    | GitCheckoutKind::DanglingLinkedWorktree)
                    | Err(_)
            ) || is_ephemeral_worktree_path(ws)
        });
        if needs_resolution {
            worktrees.push(proj);
        } else {
            normal.push(proj);
        }
    }

    let mut collapsed_projects: Vec<MigrationProject> = Vec::with_capacity(normal.len());
    let mut project_remap: HashMap<String, CollapsedT3Project> = HashMap::new();
    let mut project_source_aliases: BTreeMap<String, String> = BTreeMap::new();

    for proj in normal {
        project_remap.insert(
            proj.project_key.clone(),
            CollapsedT3Project {
                source_default_model: proj.default_model.clone(),
                original_workspace_root: proj.workspace_root.clone(),
                target: Some(proj.clone()),
            },
        );
        collapsed_projects.push(proj);
    }

    for mut proj in worktrees {
        let old_id = proj.project_key.clone();
        let old_source_path = proj.source_path.clone();
        let source_default_model = proj.default_model.clone();
        let original_workspace_root = proj.workspace_root.clone();
        let Some(ws) = proj.workspace_root.clone() else {
            project_remap.insert(
                old_id,
                CollapsedT3Project {
                    source_default_model,
                    original_workspace_root,
                    target: Some(proj.clone()),
                },
            );
            collapsed_projects.push(proj);
            continue;
        };
        match resolve_workspace_path(&ws, &known_roots) {
            ResolvedWorkspace::Canonical(resolved) => {
                if resolved != ws {
                    if let Some(existing) = collapsed_projects.iter().find(|p| {
                        p.workspace_root
                            .as_deref()
                            .is_some_and(|r| roots_match_normalized(r, &resolved))
                    }) {
                        if old_source_path != existing.source_path {
                            project_source_aliases
                                .insert(old_source_path, existing.source_path.clone());
                        }
                        project_remap.insert(
                            old_id,
                            CollapsedT3Project {
                                target: Some(existing.clone()),
                                source_default_model,
                                original_workspace_root,
                            },
                        );
                        continue;
                    }
                    let old_base = workspace_basename(&ws);
                    if (old_base == Some(proj.title.as_str())
                        || proj.title == UNTITLED_PROJECT_TITLE
                        || is_raw_project_key_title(&proj.title, Some(&proj.project_key)))
                        && let Some(new_base) = workspace_basename(&resolved)
                    {
                        proj.title = new_base.to_owned();
                    }
                    proj.workspace_root = Some(resolved);
                }
                project_remap.insert(
                    old_id,
                    CollapsedT3Project {
                        target: Some(proj.clone()),
                        source_default_model,
                        original_workspace_root,
                    },
                );
                collapsed_projects.push(proj);
            }
            ResolvedWorkspace::LinkedWithoutParent => {
                tracing::debug!(
                    reason = "linked_without_parent",
                    workspace_root = %ws,
                    project_id = %proj.project_key,
                    "dropping unresolvable T3 worktree project"
                );
                project_remap.insert(
                    old_id,
                    CollapsedT3Project {
                        target: None,
                        source_default_model,
                        original_workspace_root,
                    },
                );
            }
            ResolvedWorkspace::UnresolvedEphemeral => {
                tracing::debug!(
                    reason = "unresolved_ephemeral",
                    workspace_root = %ws,
                    project_id = %proj.project_key,
                    "dropping unresolvable T3 worktree project"
                );
                project_remap.insert(
                    old_id,
                    CollapsedT3Project {
                        target: None,
                        source_default_model,
                        original_workspace_root,
                    },
                );
            }
            ResolvedWorkspace::InspectionError(err) => {
                tracing::warn!(
                    workspace_root = %ws,
                    project_id = %proj.project_key,
                    ?err,
                    "git checkout inspection failed; leaving workspace unbound"
                );
                project_remap.insert(
                    old_id,
                    CollapsedT3Project {
                        target: None,
                        source_default_model,
                        original_workspace_root,
                    },
                );
            }
        }
    }

    (collapsed_projects, project_remap, project_source_aliases)
}

pub(super) fn resolve_t3_thread_project(
    project_id: Option<String>,
    project_remap: &HashMap<String, CollapsedT3Project>,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let Some(id) = project_id.filter(|s| !s.is_empty()) else {
        return (None, None, None, None);
    };
    match project_remap.get(&id) {
        Some(collapsed) => match &collapsed.target {
            Some(target) => (
                Some(target.project_key.clone()),
                target.workspace_root.clone(),
                collapsed
                    .source_default_model
                    .clone()
                    .or_else(|| target.default_model.clone()),
                None,
            ),
            None => (
                None,
                None,
                collapsed.source_default_model.clone(),
                collapsed.original_workspace_root.clone(),
            ),
        },
        None => (Some(id), None, None, None),
    }
}
