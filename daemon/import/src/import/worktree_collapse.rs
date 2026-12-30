// SPDX-License-Identifier: AGPL-3.0-only
//! Worktree collapsing and workspace path canonicalization for snapshot migrators.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use akort_host_fs::discovery::{is_raw_project_key_title, normalize_workspace_key};
use akort_host_fs::worktree::{
    GitCheckoutKind, ResolvedWorkspace, collect_known_workspace_roots, inspect_git_checkout,
    is_agent_scratch_spelling, is_agent_scratch_workspace, is_ephemeral_worktree_path,
    resolve_workspace_path, workspace_basename,
};

use super::WorkspaceClassification;
use super::snapshots::{
    LoadedThreadTurns, MAX_DETAIL_BYTES, MigrationPlan, MigrationProject, UNTITLED_PROJECT_TITLE,
    canonical_or_trimmed_cwd, clip_clean, project_key_from_cwd,
};
use super::source::SourceKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CollapsedT3Project {
    pub target: Option<MigrationProject>,
    pub source_default_model: Option<String>,
    pub original_workspace_root: Option<String>,
    pub folder: Option<String>,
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

pub(super) fn resolve_thread_workspaces(plan: &mut MigrationPlan) {
    let known_roots = collect_known_workspace_roots(
        plan.threads
            .iter()
            .filter_map(|t| t.workspace_root.as_deref()),
    );
    plan.folders = plan
        .threads
        .iter()
        .filter_map(|thread| thread.folder.clone())
        .collect();
    let mut projects_by_cwd: BTreeMap<String, MigrationProject> = BTreeMap::new();
    let mut resolved_cache: HashMap<String, ResolvedWorkspace> = HashMap::new();
    for thread in &mut plan.threads {
        let Some(raw_ws) = thread.workspace_root.clone() else {
            thread.project_key = None;
            continue;
        };
        let resolved = if thread
            .folder
            .as_deref()
            .is_some_and(is_agent_scratch_spelling)
        {
            ResolvedWorkspace::AgentScratch
        } else {
            resolved_cache
                .entry(raw_ws.clone())
                .or_insert_with(|| resolve_workspace_path(&raw_ws, &known_roots))
                .clone()
        };
        match resolved {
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
                        folders: Vec::new(),
                    }
                });
                entry.folders.extend(thread.folder.clone());
                thread.project_key = Some(entry.project_key.clone());
                thread.workspace_root = Some(root);
            }
            resolved @ (ResolvedWorkspace::LinkedWithoutParent
            | ResolvedWorkspace::UnresolvedEphemeral
            | ResolvedWorkspace::AgentScratch) => {
                tracing::debug!(
                    reason = dropped_workspace_reason(&resolved),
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

fn dropped_workspace_reason(resolved: &ResolvedWorkspace) -> &'static str {
    match resolved {
        ResolvedWorkspace::LinkedWithoutParent => "linked_without_parent",
        ResolvedWorkspace::UnresolvedEphemeral => "unresolved_ephemeral",
        ResolvedWorkspace::AgentScratch => "agent_scratch",
        ResolvedWorkspace::Canonical(_) | ResolvedWorkspace::InspectionError(_) => "",
    }
}

/// The other T3 projects keep their folder as it is.
fn is_worktree_candidate(ws: &str) -> bool {
    is_agent_scratch_workspace(ws)
        || is_ephemeral_worktree_path(ws)
        || matches!(
            inspect_git_checkout(Path::new(ws)),
            Ok(GitCheckoutKind::LinkedWorktree { .. } | GitCheckoutKind::DanglingLinkedWorktree)
                | Err(_)
        )
}

/// Resolves the named folders again as the scan did, and remembers each answer.
struct Resolver<'a> {
    flavor: SourceKind,
    known_roots: Vec<String>,
    seen: HashMap<&'a str, Option<String>>,
}

impl<'a> Resolver<'a> {
    fn new(plan: &MigrationPlan) -> Self {
        let named: BTreeSet<&str> = plan.folders.iter().map(String::as_str).collect();
        let named: Vec<String> = named
            .into_iter()
            .filter_map(canonical_or_trimmed_cwd)
            .collect();
        Self {
            flavor: plan.flavor,
            known_roots: collect_known_workspace_roots(named.iter().map(String::as_str)),
            seen: HashMap::new(),
        }
    }

    fn leads_to(&mut self, folder: Option<&'a str>, root: Option<&str>) -> bool {
        let now = folder.and_then(|folder| {
            let (flavor, known) = (self.flavor, &self.known_roots);
            let now = self.seen.entry(folder);
            now.or_insert_with(|| destination(flavor, folder, known))
                .as_deref()
        });
        match (now, root) {
            (Some(now), Some(root)) => roots_match_normalized(now, root),
            (now, root) => now.is_none() && root.is_none(),
        }
    }
}

fn destination(flavor: SourceKind, folder: &str, known_roots: &[String]) -> Option<String> {
    if is_agent_scratch_spelling(folder) {
        return None;
    }
    let path = canonical_or_trimmed_cwd(folder)?;
    if flavor == SourceKind::T3Code && !is_worktree_candidate(&path) {
        return Some(path);
    }
    match resolve_workspace_path(&path, known_roots) {
        ResolvedWorkspace::Canonical(root) => Some(root),
        ResolvedWorkspace::LinkedWithoutParent
        | ResolvedWorkspace::UnresolvedEphemeral
        | ResolvedWorkspace::AgentScratch
        | ResolvedWorkspace::InspectionError(_) => None,
    }
}

/// True when the folder of a selected thread or project no longer leads where the scan of `plan` bound it.
pub(super) fn leads_elsewhere(
    selected: &HashSet<&str>,
    plan: &MigrationPlan,
    loaded: &BTreeMap<String, LoadedThreadTurns>,
) -> bool {
    let mut resolver = Resolver::new(plan);
    let is_selected = |path: &str| selected.contains(path);
    for thread in plan.threads.iter().filter(|t| is_selected(&t.source_path)) {
        // The file of the turns decides; it can name another folder than the scanned one.
        let session = loaded
            .get(&thread.source_path)
            .and_then(|turns| turns.session.as_ref());
        let folder = session.map_or(&thread.folder, |session| &session.folder);
        if !resolver.leads_to(folder.as_deref(), thread.workspace_root.as_deref()) {
            return true;
        }
    }
    let projects = plan.projects.iter().filter(|p| is_selected(&p.source_path));
    for project in projects {
        let root = project.workspace_root.as_deref();
        let mut folders = project.folders.iter();
        if root.is_some() && !folders.any(|folder| resolver.leads_to(Some(folder), root)) {
            return true;
        }
    }
    false
}

/// True when `root` is on disk what `contained_repo` (with `.git`) or `contained_dir` (without) admitted.
fn is_still(root: &str, repo: bool) -> bool {
    let root = Path::new(root);
    std::fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir())
        && std::fs::symlink_metadata(root.join(".git")).is_ok() == repo
}

/// True when a selected root was classified as another folder than the scan bound, or is no longer
/// what the classification found. A root that was already missing then has no binding to check.
pub(super) fn is_classified_elsewhere(
    selected: &HashSet<&str>,
    plan: &MigrationPlan,
    kinds: &BTreeMap<String, WorkspaceClassification>,
) -> bool {
    let projects = plan.projects.iter();
    let mut roots = projects
        .filter(|project| selected.contains(project.source_path.as_str()))
        .filter_map(|project| project.workspace_root.as_deref());
    roots.any(|root| match kinds.get(root) {
        Some(WorkspaceClassification::Repo(bound)) => {
            !roots_match_normalized(bound, root) || !is_still(bound, true)
        }
        Some(WorkspaceClassification::Dir(bound)) => {
            !roots_match_normalized(bound, root) || !is_still(bound, false)
        }
        Some(WorkspaceClassification::Imported) | None => false,
    })
}

pub(super) fn collapse_t3_projects(
    raw_projects: Vec<MigrationProject>,
) -> (Vec<MigrationProject>, HashMap<String, CollapsedT3Project>) {
    let known_roots = collect_known_workspace_roots(
        raw_projects
            .iter()
            .filter_map(|p| p.workspace_root.as_deref()),
    );
    let mut normal = Vec::new();
    let mut worktrees = Vec::new();
    for proj in raw_projects {
        if proj.folders.iter().any(|f| is_agent_scratch_spelling(f))
            || proj
                .workspace_root
                .as_deref()
                .is_some_and(is_worktree_candidate)
        {
            worktrees.push(proj);
        } else {
            normal.push(proj);
        }
    }

    let mut collapsed_projects: Vec<MigrationProject> = Vec::with_capacity(normal.len());
    let mut project_remap: HashMap<String, CollapsedT3Project> = HashMap::new();

    for proj in normal {
        project_remap.insert(
            proj.project_key.clone(),
            CollapsedT3Project {
                source_default_model: proj.default_model.clone(),
                original_workspace_root: proj.workspace_root.clone(),
                folder: proj.folders.first().cloned(),
                target: Some(proj.clone()),
            },
        );
        collapsed_projects.push(proj);
    }

    for mut proj in worktrees {
        let old_id = proj.project_key.clone();
        let source_default_model = proj.default_model.clone();
        let original_workspace_root = proj.workspace_root.clone();
        let folder = proj.folders.first().cloned();
        let Some(ws) = proj.workspace_root.clone() else {
            project_remap.insert(
                old_id,
                CollapsedT3Project {
                    source_default_model,
                    original_workspace_root,
                    folder,
                    target: Some(proj.clone()),
                },
            );
            collapsed_projects.push(proj);
            continue;
        };
        let resolved = if proj.folders.iter().any(|f| is_agent_scratch_spelling(f)) {
            ResolvedWorkspace::AgentScratch
        } else {
            resolve_workspace_path(&ws, &known_roots)
        };
        match resolved {
            ResolvedWorkspace::Canonical(resolved) => {
                if resolved != ws {
                    if let Some(existing) = collapsed_projects.iter().find(|p| {
                        p.workspace_root
                            .as_deref()
                            .is_some_and(|r| roots_match_normalized(r, &resolved))
                    }) {
                        project_remap.insert(
                            old_id,
                            CollapsedT3Project {
                                target: Some(existing.clone()),
                                source_default_model,
                                original_workspace_root,
                                folder,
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
                        folder,
                    },
                );
                collapsed_projects.push(proj);
            }
            resolved @ (ResolvedWorkspace::LinkedWithoutParent
            | ResolvedWorkspace::UnresolvedEphemeral
            | ResolvedWorkspace::AgentScratch) => {
                tracing::debug!(
                    reason = dropped_workspace_reason(&resolved),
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
                        folder,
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
                        folder,
                    },
                );
            }
        }
    }

    (collapsed_projects, project_remap)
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
