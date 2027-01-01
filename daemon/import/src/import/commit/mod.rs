// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot commit: item eligibility and projects, then threads, MCP servers and preferences.

pub(super) mod batch;
pub(super) mod mcp;
mod plan;
#[cfg(test)]
mod tests;
mod threads;
pub(super) mod tree;

use std::collections::{BTreeMap, HashMap, HashSet};

use akort_daemon_workspace::harness::workspace::{DIR_BINDING_KIND, IMPORTED_WORKSPACE_KIND};
use akort_proto::v1;

use super::consistency::{check_preview, has_drifted, is_reloaded_otherwise};
use super::preview::{
    OwnedThreads, committed_thread_identities, find_existing_project_for_root,
    project_display_name, project_lookup_workspace_id, record_and_find_owned,
    rooted_plan_project_root, rootless_workspace_id, verify_snapshot_existing_copy,
};
use super::source::{Scan, ScannedItem, SourceKind};
use super::store::{self, ImportRow, State};
use super::worktree_collapse::{is_classified_elsewhere, leads_elsewhere};
use super::{
    MCP_SERVERS, MISSIONS, PROJECTS, WorkspaceClassification, drifted, manifest_ref, save,
};
use crate::clock::ts;
use crate::docs::{REPO_BINDING_KIND, bind_repo};
use crate::error::{Rejection, invalid};
use crate::import::snapshots::{LoadedThreadTurns, MigrationPlan, MigrationThread};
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

fn covers(scope: Option<&HashSet<&str>>, source_path: &str) -> bool {
    scope.is_none_or(|scope| scope.contains(source_path))
}

/// What one transaction of a commit was given, and how far its checks look.
#[derive(Clone, Copy)]
struct Loads<'a> {
    turns: &'a BTreeMap<String, LoadedThreadTurns>,
    /// The items this transaction may write; `None` for everything left.
    scope: Option<&'a HashSet<&'a str>>,
    /// The threads that must be in `turns`; `None` for every one still to be written.
    loaded: Option<&'a [String]>,
    /// Checks every item still to be written, also outside `scope`.
    checks_all: bool,
    /// State entities that earlier batches of this run wrote.
    entities: usize,
}

struct Checked {
    /// By item index; only what this transaction writes.
    eligible: Vec<bool>,
    /// State entities of the trees this transaction writes.
    entities: usize,
}

fn item_index(row: &ImportRow) -> HashMap<String, usize> {
    let items = row.record.items.iter().enumerate();
    items
        .map(|(index, item)| (item.source_path.clone(), index))
        .collect()
}

pub(super) fn source_display_name(kind: SourceKind) -> &'static str {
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
    created.push(project_ref);
    *cached = Some(id.clone());
    id
}

/// Deselected or skipped by the stage.
fn is_left_out(item: &v1::ImportItem) -> bool {
    item.selected == Some(false)
        || item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
}

/// Every check of a commit that is not about one written row; runs before the first write of a transaction.
fn check_commit(
    tx: &Tx,
    row: &ImportRow,
    plan: &MigrationPlan,
    owned: &OwnedThreads,
    loads: Loads<'_>,
    workspace_kinds: &BTreeMap<String, WorkspaceClassification>,
    keep_both: bool,
) -> Result<Checked, Rejection> {
    let copied = store::copied_item_paths(tx.sql(), row.kind)?;
    // What Umcode owns is not written, so a change in it stops nothing; nor does one in what a batch wrote.
    let is_pending = |item: &v1::ImportItem| {
        item.copy_ref.is_none() && !is_left_out(item) && !owned.contains(&item.source_path)
    };
    let items = &row.record.items;
    let mut eligible: Vec<bool> = items
        .iter()
        .map(|item| {
            if !is_pending(item) {
                return Ok(false);
            }
            if let Some(root) = rooted_plan_project_root(plan, &item.source_path) {
                // The lookup reads folders, so a batch does it for its own projects only.
                return Ok(covers(loads.scope, &item.source_path)
                    && (keep_both || find_existing_project_for_root(tx, root)?.is_none()));
            }
            Ok(keep_both || !copied.contains(&item.source_path))
        })
        .collect::<Result<_, Rejection>>()?;
    if row.kind == SourceKind::T3Code {
        let selected = |index: usize, _: &v1::ImportItem| eligible[index];
        check_preview(items, selected, plan, loads.turns)?;
    }
    // Also the loads without content, which `scope` leaves out: an emptied file is no longer what was shown.
    let batch: Option<HashSet<&str>> = loads
        .loaded
        .map(|paths| paths.iter().map(String::as_str).collect());
    let is_loaded = |path: &str| batch.as_ref().is_some_and(|batch| batch.contains(path));
    let is_checked = |item: &&v1::ImportItem| {
        let path = item.source_path.as_str();
        let is_due = loads.checks_all || covers(loads.scope, path) || is_loaded(path);
        is_due && is_pending(item)
    };
    let selected = || items.iter().filter(is_checked);
    let paths: HashSet<&str> = selected().map(|item| item.source_path.as_str()).collect();
    let loaded: HashSet<&str> = match &batch {
        Some(batch) => paths.intersection(batch).copied().collect(),
        None => paths.clone(),
    };
    if has_drifted(selected(), plan)
        || is_reloaded_otherwise(&loaded, plan, loads.turns)
        || is_classified_elsewhere(&paths, plan, workspace_kinds)
        || leads_elsewhere(&paths, plan, loads.turns)
    {
        return Err(drifted(row));
    }
    for (flag, item) in eligible.iter_mut().zip(items) {
        *flag &= covers(loads.scope, &item.source_path);
    }
    let index = item_index(row);
    let due = CommitItems {
        plan,
        item_index_by_path: &index,
        eligible_flags: &eligible,
        keep_both,
    };
    let trees = due
        .eligible_threads()
        .filter_map(|(_, thread)| loads.turns.get(&thread.source_path)?.tree.as_deref());
    let entities = tree::check_trees(row.kind, loads.entities, trees)?;
    Ok(Checked { eligible, entities })
}

/// Writes everything no batch wrote: projects, continuable missions, external MCP servers and preferences.
pub(super) fn commit_snapshot(
    tx: &mut Tx,
    mut row: ImportRow,
    from: State,
    scan: &Scan,
    admitted_turns: &BTreeMap<String, LoadedThreadTurns>,
    workspace_kinds: &BTreeMap<String, WorkspaceClassification>,
    keep_both: bool,
) -> Decision {
    let plan = scan.migration.as_ref().ok_or_else(invalid)?;
    let same_source_copied = store::copied_item_paths_for_source(tx.sql(), row.kind, &row.path)?;
    let committed_threads = committed_thread_identities(tx, row.kind)?;
    let owned = record_and_find_owned(tx, plan, &committed_threads, Some(&row.record.items))?;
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
            let Some(scanned) = scanned_by_path.get(item.source_path.as_str()) else {
                return Ok(false);
            };
            if scanned.skipped {
                return Ok(false);
            }
            verify_snapshot_existing_copy(
                tx,
                item,
                plan,
                &same_source_copied,
                &committed_threads,
                &owned,
            )
        })
        .collect::<Result<Vec<_>, Rejection>>()?;
    let loads = Loads {
        turns: admitted_turns,
        scope: None,
        loaded: None,
        checks_all: true,
        entities: 0,
    };
    let checked = check_commit(tx, &row, plan, &owned, loads, workspace_kinds, keep_both)?;
    let item_index_by_path = item_index(&row);
    let items = CommitItems {
        plan,
        item_index_by_path: &item_index_by_path,
        eligible_flags: &checked.eligible,
        keep_both,
    };

    let unwritten = row.record.items.iter_mut();
    for item in unwritten.filter(|item| item.copy_ref.is_none()) {
        item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
        item.verified_existing_copy = None;
    }

    let project_ids = commit_projects(tx, &mut row, items, None, workspace_kinds)?;
    threads::commit_threads(tx, &mut row, items, admitted_turns, &project_ids)?;
    mcp::commit_mcp_servers(tx, &mut row, items)?;
    mcp::commit_preferences(tx, &mut row, items)?;

    for (idx, item) in row.record.items.iter_mut().enumerate() {
        if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
            && already_copied_flags[idx]
        {
            item.verified_existing_copy = Some(true);
        }
    }

    let primary = primary_ref(&row, items);
    let accepted = save(tx, &row, from)?;
    Ok(Accepted::completed(accepted.revision, primary))
}

/// The newest mission of the import, whichever transaction wrote it, else its first project or MCP server.
fn primary_ref(row: &ImportRow, items: CommitItems<'_>) -> Option<v1::Ref> {
    let missions = items.plan.threads.iter().filter_map(|thread| {
        let index = *items.item_index_by_path.get(&thread.source_path)?;
        let copy = row.record.items[index].copy_ref.as_ref();
        copy.filter(|copy| copy.kind == MISSIONS)
    });
    let created = |kind: &str| row.record.created.iter().find(|made| made.kind == kind);
    missions
        .chain(created(MISSIONS))
        .next()
        .or_else(|| created(PROJECTS))
        .or_else(|| created(MCP_SERVERS))
        .cloned()
        .or_else(|| manifest_ref(row))
}

/// Creates or finds the project of every project item in scope, and returns their ids by project key.
fn commit_projects(
    tx: &mut Tx,
    row: &mut ImportRow,
    items: CommitItems<'_>,
    scope: Option<&HashSet<&str>>,
    workspace_kinds: &BTreeMap<String, WorkspaceClassification>,
) -> Result<HashMap<String, String>, Rejection> {
    let CommitItems {
        plan,
        item_index_by_path,
        eligible_flags,
        keep_both,
    } = items;
    let mut project_ids: HashMap<String, String> = HashMap::new();
    for proj in &plan.projects {
        let Some(&idx) = item_index_by_path.get(&proj.source_path) else {
            continue;
        };
        if !covers(scope, &proj.source_path) {
            continue;
        }
        if let Some(copy) = &row.record.items[idx].copy_ref {
            if tx.get::<v1::Project>(&copy.id).is_some() {
                project_ids.insert(proj.project_key.clone(), copy.id.clone());
                continue;
            }
            tracing::warn!(
                reason = "import_project_gone",
                import = %row.id,
                project = %copy.id,
                "a project that this import wrote is gone; its threads go to another one"
            );
        }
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
                bind_repo(tx, &id, &workspace_ref.kind, &canonical, None)?;
            }
            tx.put(v1::Project {
                r#ref: Some(project_ref.clone()),
                name,
                workspace_ref: Some(workspace_ref),
                created_at: Some(ts(tx.now)),
                settings: None,
            });
            row.record.created.push(project_ref.clone());
            project_ids.insert(proj.project_key.clone(), id);
            row.record.items[idx].copy_ref = Some(project_ref);
            row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
        } else if let Some(root) = proj.workspace_root.as_deref()
            && let Some((existing_id, _)) = find_existing_project_for_root(tx, root)?
        {
            project_ids.insert(proj.project_key.clone(), existing_id);
        } else if proj.workspace_root.is_none() {
            let ws_id = rootless_workspace_id(row.kind, &proj.project_key);
            if let Some((existing_id, _)) = find_existing_project_for_root(tx, &ws_id)? {
                project_ids.insert(proj.project_key.clone(), existing_id);
            }
        }
    }
    Ok(project_ids)
}
