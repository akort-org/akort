// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot commit: item eligibility and projects, then threads, MCP servers and preferences.

pub(super) mod mcp;
mod plan;
#[cfg(test)]
mod tests;
mod threads;
pub(super) mod tree;

use std::collections::{BTreeMap, HashMap};

use akort_proto::v1;

use super::consistency::check_preview;
use super::preview::{
    committed_thread_identities, find_existing_project_for_root, find_prior_committed_project_id,
    project_display_name, project_lookup_workspace_id, resolve_aliased_source_path,
    rooted_plan_project_root, rootless_workspace_id, verify_snapshot_existing_copy,
};
use super::source::{self, MigrationPlan, MigrationThread, Scan, ScannedItem, SourceKind};
use super::store::{self, ImportRow, State};
use super::{PROJECTS, WorkspaceClassification, manifest_ref, save};
use crate::clock::ts;
use crate::docs::{REPO_BINDING_KIND, bind_repo};
use crate::error::{Rejection, invalid};
use crate::harness::workspace::{DIR_BINDING_KIND, IMPORTED_WORKSPACE_KIND};
use crate::storage::{Accepted, Decision, Tx};

/// The plan and per-item verdicts every commit step reads.
#[derive(Clone, Copy)]
struct CommitItems<'a> {
    plan: &'a MigrationPlan,
    item_index_by_path: &'a HashMap<String, usize>,
    eligible_flags: &'a [bool],
    keep_both: bool,
}

impl<'a> CommitItems<'a> {
    /// Threads to commit, with the index of their item.
    fn eligible_threads(self) -> impl Iterator<Item = (usize, &'a MigrationThread)> {
        self.plan.threads.iter().filter_map(move |thread| {
            let index = *self.item_index_by_path.get(&thread.source_path)?;
            self.eligible_flags[index].then_some((index, thread))
        })
    }
}

fn source_display_name(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::T3Code => "T3 Code",
        SourceKind::ClaudeCode => "Claude Code",
        SourceKind::Codex => "Codex",
        SourceKind::Session => "Session",
        SourceKind::Repo => "Repo",
        SourceKind::Dir => "Folder",
    }
}

fn ensure_fallback_project(
    tx: &mut Tx,
    kind: SourceKind,
    cached: &mut Option<String>,
    created: &mut Vec<v1::Ref>,
    created_projects: &mut Vec<v1::Ref>,
) -> String {
    if let Some(id) = cached.as_ref() {
        return id.clone();
    }
    let fallback_name = format!("Imported ({})", source_display_name(kind));
    let fallback_workspace_id = format!("imported:{}", kind.as_str());
    for (project_id, project) in tx.rows::<v1::Project>() {
        if project.name == fallback_name
            || project
                .workspace_ref
                .as_ref()
                .is_some_and(|w| w.kind == IMPORTED_WORKSPACE_KIND && w.id == fallback_workspace_id)
        {
            *cached = Some(project_id.clone());
            return project_id.clone();
        }
    }
    let id = crate::projects::next_project_id(tx);
    let project_ref = tx.make_ref(PROJECTS, &id, 1);
    tx.put(v1::Project {
        r#ref: Some(project_ref.clone()),
        name: fallback_name,
        workspace_ref: Some(tx.make_ref(IMPORTED_WORKSPACE_KIND, &fallback_workspace_id, 0)),
        created_at: Some(ts(tx.now)),
        settings: None,
    });
    created.push(project_ref.clone());
    created_projects.push(project_ref);
    *cached = Some(id.clone());
    id
}

/// Materializes real projects, continuable missions, external MCP servers, and preferences atomically.
pub(super) fn commit_snapshot(
    tx: &mut Tx,
    mut row: ImportRow,
    from: State,
    scan: &Scan,
    admitted_turns: &BTreeMap<String, source::LoadedThreadTurns>,
    workspace_kinds: &BTreeMap<String, WorkspaceClassification>,
    keep_both: bool,
) -> Decision {
    let plan = scan.migration.as_ref().ok_or_else(invalid)?;
    let copied = store::copied_item_paths(tx.sql(), row.kind)?;
    let same_source_copied = store::copied_item_paths_for_source(tx.sql(), row.kind, &row.path)?;
    let committed_threads = committed_thread_identities(tx, row.kind.as_str())?;
    let item_index_by_path: HashMap<String, usize> = row
        .record
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.source_path.clone(), index))
        .collect();
    let scanned_by_path: HashMap<&str, &ScannedItem> = scan
        .items
        .iter()
        .map(|item| (item.source_path.as_str(), item))
        .collect();
    let already_copied_flags: Vec<bool> = row
        .record
        .items
        .iter()
        .map(|item| {
            let canonical_path = resolve_aliased_source_path(plan, item.source_path.as_str());
            let Some(scanned) = scanned_by_path.get(canonical_path) else {
                return Ok(false);
            };
            if scanned.skipped {
                return Ok(false);
            }
            verify_snapshot_existing_copy(
                tx,
                &row.path,
                item,
                plan,
                &same_source_copied,
                &committed_threads,
            )
        })
        .collect::<Result<Vec<_>, Rejection>>()?;
    let eligible_flags: Vec<bool> = row
        .record
        .items
        .iter()
        .map(|item| {
            let canonical_path = resolve_aliased_source_path(plan, item.source_path.as_str());
            let rooted_project = rooted_plan_project_root(plan, canonical_path);
            let explicitly_deselected = !row.record.selected_item_ids.is_empty()
                && !item
                    .r#ref
                    .as_ref()
                    .is_some_and(|r| row.record.selected_item_ids.contains(&r.id))
                && !row.record.selected_item_ids.contains(&item.source_path);
            let stale_worktree_duplicate = rooted_project.is_some()
                && !explicitly_deselected
                && item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
                && scanned_by_path
                    .get(canonical_path)
                    .is_some_and(|scanned| !scanned.skipped)
                && (copied.contains(&item.source_path) || copied.contains(canonical_path));
            if !stale_worktree_duplicate
                && (item.selected == Some(false)
                    || item.disposition == Some(v1::ImportItemDisposition::Skipped as i32))
            {
                return Ok(false);
            }
            if keep_both {
                return Ok(true);
            }
            if let Some(root) = rooted_project {
                return Ok(find_existing_project_for_root(tx, root)?.is_none());
            }
            Ok(!copied.contains(&item.source_path) && !copied.contains(canonical_path))
        })
        .collect::<Result<Vec<_>, Rejection>>()?;
    if row.kind == SourceKind::T3Code {
        let selected = |index: usize, _: &v1::ImportItem| eligible_flags[index];
        check_preview(&row.record.items, selected, plan, admitted_turns)?;
    }
    let items = CommitItems {
        plan,
        item_index_by_path: &item_index_by_path,
        eligible_flags: &eligible_flags,
        keep_both,
    };
    let trees = items
        .eligible_threads()
        .filter_map(|(_, thread)| admitted_turns.get(&thread.source_path)?.tree.as_deref());
    tree::check_trees(trees)?;

    let mut aliased_indices_by_canonical: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, item) in row.record.items.iter().enumerate() {
        if let Some(canonical_path) = plan.project_source_aliases.get(&item.source_path) {
            aliased_indices_by_canonical
                .entry(canonical_path.as_str())
                .or_default()
                .push(index);
        }
    }
    let prior_copy_refs: Vec<Option<v1::Ref>> = row
        .record
        .items
        .iter()
        .map(|item| item.copy_ref.clone())
        .collect();
    for item in &mut row.record.items {
        item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
        item.copy_ref = None;
        item.verified_existing_copy = None;
    }

    let mut project_ids: HashMap<String, String> = HashMap::new();
    let mut created_projects: Vec<v1::Ref> = Vec::new();

    for proj in &plan.projects {
        let direct_idx = item_index_by_path.get(&proj.source_path).copied();
        let aliased = aliased_indices_by_canonical
            .get(proj.source_path.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let idx = if let Some(d) = direct_idx
            && eligible_flags[d]
        {
            d
        } else if let Some(&a) = aliased.iter().find(|&&i| eligible_flags[i]) {
            a
        } else if let Some(d) = direct_idx {
            d
        } else if let Some(&a) = aliased.first() {
            a
        } else {
            continue;
        };
        if eligible_flags[idx] {
            let lookup_id = project_lookup_workspace_id(row.kind, proj);
            if !keep_both
                && let Some((existing_id, existing_ref)) =
                    find_existing_project_for_root(tx, &lookup_id)?
            {
                project_ids.insert(proj.project_key.clone(), existing_id);
                row.record.items[idx].copy_ref = Some(existing_ref);
                row.record.items[idx].disposition =
                    Some(v1::ImportItemDisposition::Imported as i32);
                continue;
            }
            let id = crate::projects::next_project_id(tx);
            let name = project_display_name(proj);
            let (workspace_ref, bind_target) = match proj.workspace_root.as_deref() {
                Some(root) => match workspace_kinds.get(root) {
                    Some(WorkspaceClassification::Repo(canonical)) => (
                        tx.make_ref(REPO_BINDING_KIND, canonical, 0),
                        Some(canonical.clone()),
                    ),
                    Some(WorkspaceClassification::Dir(canonical)) => (
                        tx.make_ref(DIR_BINDING_KIND, canonical, 0),
                        Some(canonical.clone()),
                    ),
                    Some(WorkspaceClassification::Imported) | None => {
                        (tx.make_ref(IMPORTED_WORKSPACE_KIND, root, 0), None)
                    }
                },
                None => (
                    tx.make_ref(
                        IMPORTED_WORKSPACE_KIND,
                        &rootless_workspace_id(row.kind, &proj.project_key),
                        0,
                    ),
                    None,
                ),
            };
            let project_ref = tx.make_ref(PROJECTS, &id, 1);
            if let Some(canonical) = bind_target {
                bind_repo(tx, &id, &canonical)?;
            }
            tx.put(v1::Project {
                r#ref: Some(project_ref.clone()),
                name,
                workspace_ref: Some(workspace_ref),
                created_at: Some(ts(tx.now)),
                settings: None,
            });
            row.record.created.push(project_ref.clone());
            created_projects.push(project_ref.clone());
            project_ids.insert(proj.project_key.clone(), id);
            row.record.items[idx].copy_ref = Some(project_ref);
            row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
        } else if let Some(root) = proj.workspace_root.as_deref()
            && let Some((existing_id, _)) = find_existing_project_for_root(tx, root)?
        {
            project_ids.insert(proj.project_key.clone(), existing_id);
        } else if proj.workspace_root.is_none() {
            let ws_id = rootless_workspace_id(row.kind, &proj.project_key);
            if let Some(copy_ref) = prior_copy_refs[idx].as_ref()
                && copy_ref.kind == PROJECTS
                && tx.get::<v1::Project>(&copy_ref.id).is_some()
            {
                project_ids.insert(proj.project_key.clone(), copy_ref.id.clone());
            } else if let Some(existing_id) =
                find_prior_committed_project_id(tx, row.kind, &row.path, &proj.source_path)?
            {
                project_ids.insert(proj.project_key.clone(), existing_id);
            } else if let Some((existing_id, _)) = find_existing_project_for_root(tx, &ws_id)? {
                project_ids.insert(proj.project_key.clone(), existing_id);
            }
        }
    }

    let created_missions = threads::commit_threads(
        tx,
        &mut row,
        items,
        admitted_turns,
        &project_ids,
        &mut created_projects,
    )?;
    let created_mcp_servers = mcp::commit_mcp_servers(tx, &mut row, items)?;
    mcp::commit_preferences(tx, &mut row, items)?;

    for (idx, item) in row.record.items.iter_mut().enumerate() {
        if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
            && already_copied_flags[idx]
        {
            item.verified_existing_copy = Some(true);
        }
    }

    let primary = created_missions
        .first()
        .or_else(|| created_projects.first())
        .or_else(|| created_mcp_servers.first())
        .cloned()
        .or_else(|| manifest_ref(&row));
    let accepted = save(tx, &row, from)?;
    Ok(Accepted::completed(accepted.revision, primary))
}
