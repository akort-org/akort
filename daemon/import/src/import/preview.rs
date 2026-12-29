// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot preview and the project, copy and disposition lookups it shares with stage and commit.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use akort_proto::v1;

use super::commit::mcp::normalize_mcp_server_key;
use super::source::{self, MigrationPlan, Scan, ScannedItem, SourceKind};
use super::store::{self, ImportRecord, State};
use super::{
    IMPORT_PREFERENCES_META_KEY, ITEMS, MANIFESTS, PROJECTS, disposition, insert_previewed,
    snapshots,
};
use crate::clock::ts;
use crate::docs::project_bound_to;
use crate::error::{Rejection, invalid, unsupported};
use crate::harness::session_store::MigratedThreadMeta;
use crate::storage::{Decision, Tx, read_meta};

#[cfg(test)]
mod tests;

/// One `ImportItem` per scanned item, enriched with migration metadata and live duplicate detection.
pub(super) fn preview_snapshot(
    tx: &mut Tx,
    kind: SourceKind,
    id: String,
    scan: Scan,
    mission_id: Option<String>,
) -> Decision {
    let copied = store::copied_item_paths(tx.sql(), kind)?;
    let plan = scan.migration.as_ref().ok_or_else(invalid)?;
    let mut items = Vec::with_capacity(scan.items.len());
    for (index, item) in scan.items.iter().enumerate() {
        let disp = snapshot_item_disposition(tx, item, plan, &copied)?;
        let meta = plan.item_meta.get(&item.source_path);
        items.push(v1::ImportItem {
            r#ref: Some(tx.make_ref(ITEMS, &format!("{id}:{index:06}"), 1)),
            manifest_id: id.clone(),
            source_path: item.source_path.clone(),
            disposition: Some(disp as i32),
            copy_ref: None,
            item_kind: meta.map(|m| m.item_kind.clone()),
            title: meta.map(|m| m.title.clone()),
            detail: meta.map(|m| m.detail.clone()),
            project_key: meta.and_then(|m| m.project_key.clone()),
            message_count: meta.and_then(|m| m.message_count),
            selected: Some(disp != v1::ImportItemDisposition::Skipped),
            workspace_root: meta.and_then(|m| m.workspace_root.clone()),
            updated_at: meta
                .and_then(|m| m.updated_at_ms)
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(akort_proto::utc_to_timestamp),
            verified_existing_copy: None,
        });
    }
    let record = ImportRecord {
        manifest: Some(v1::ImportManifest {
            r#ref: Some(tx.make_ref(MANIFESTS, &id, 1)),
            source_ref: Some(tx.make_ref(kind.as_str(), &scan.path, 0)),
            status: Some(State::Previewed.status() as i32),
            item_count: items.len() as u64,
            duplicate_count: duplicates(&items),
            created_at: Some(ts(tx.now)),
        }),
        items,
        duplicate_policy: None,
        fingerprint: Some(scan.fingerprint),
        created: Vec::new(),
        mission_id,
        snapshot_flavor: kind.stored_flavor().map(str::to_owned),
        selected_item_ids: Vec::new(),
        resolved_workspace_root: None,
        resolved_fingerprint: None,
    };
    insert_previewed(tx, id, kind, scan.path, record)
}

fn same_existing_dir(a: &str, b: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (pa, pb) = (Path::new(a), Path::new(b));
        if pa.is_absolute()
            && pb.is_absolute()
            && let (Ok(ma), Ok(mb)) = (std::fs::metadata(pa), std::fs::metadata(pb))
            && ma.is_dir()
            && mb.is_dir()
        {
            return (ma.dev(), ma.ino()) == (mb.dev(), mb.ino());
        }
    }
    let _ = (a, b);
    false
}

fn workspace_roots_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if let (Some(na), Some(nb)) = (
        akort_host_fs::discovery::normalize_workspace_key(a),
        akort_host_fs::discovery::normalize_workspace_key(b),
    ) && na == nb
    {
        return true;
    }
    same_existing_dir(a, b)
}

pub(super) fn find_existing_project_for_root(
    tx: &Tx,
    root: &str,
) -> Result<Option<(String, v1::Ref)>, Rejection> {
    if let Some(project_id) = project_bound_to(tx.sql(), root)?
        && let Some(project) = tx.get::<v1::Project>(&project_id)
    {
        let project_ref = project
            .r#ref
            .clone()
            .unwrap_or_else(|| tx.make_ref(PROJECTS, &project_id, 1));
        return Ok(Some((project_id, project_ref)));
    }
    if let Some(norm) = akort_host_fs::discovery::normalize_workspace_key(root)
        && norm != root
        && let Some(project_id) = project_bound_to(tx.sql(), &norm)?
        && let Some(project) = tx.get::<v1::Project>(&project_id)
    {
        let project_ref = project
            .r#ref
            .clone()
            .unwrap_or_else(|| tx.make_ref(PROJECTS, &project_id, 1));
        return Ok(Some((project_id, project_ref)));
    }
    for (project_id, project) in tx.rows::<v1::Project>() {
        if project
            .workspace_ref
            .as_ref()
            .is_some_and(|w| workspace_roots_match(&w.id, root))
        {
            let project_ref = project
                .r#ref
                .clone()
                .unwrap_or_else(|| tx.make_ref(PROJECTS, project_id, 1));
            return Ok(Some((project_id.clone(), project_ref)));
        }
    }
    Ok(None)
}

pub(super) fn rootless_workspace_id(kind: SourceKind, project_key: &str) -> String {
    format!("{}:{project_key}", kind.as_str())
}

pub(super) fn project_lookup_workspace_id<'a>(
    kind: SourceKind,
    proj: &'a source::MigrationProject,
) -> Cow<'a, str> {
    match proj.workspace_root.as_deref() {
        Some(root) => Cow::Borrowed(root),
        None => Cow::Owned(rootless_workspace_id(kind, &proj.project_key)),
    }
}

pub(super) fn resolve_aliased_source_path<'a>(
    plan: &'a MigrationPlan,
    source_path: &'a str,
) -> &'a str {
    plan.project_source_aliases
        .get(source_path)
        .map(String::as_str)
        .unwrap_or(source_path)
}

pub(super) fn rooted_plan_project_root<'a>(
    plan: &'a MigrationPlan,
    canonical_path: &str,
) -> Option<&'a str> {
    plan.projects
        .iter()
        .find(|p| p.source_path == canonical_path)
        .and_then(|p| p.workspace_root.as_deref())
}

pub(super) fn project_display_name(proj: &source::MigrationProject) -> String {
    let trimmed = proj.title.trim();
    if !trimmed.is_empty()
        && !akort_host_fs::discovery::is_raw_project_key_title(trimmed, Some(&proj.project_key))
    {
        return proj.title.clone();
    }
    proj.workspace_root
        .as_deref()
        .and_then(akort_host_fs::worktree::workspace_basename)
        .map(str::to_owned)
        .unwrap_or_else(|| snapshots::UNTITLED_PROJECT_TITLE.to_owned())
}

pub(super) fn committed_thread_identities(
    tx: &Tx,
    source_flavor: &str,
) -> Result<(HashSet<String>, HashSet<String>), Rejection> {
    let prefix = crate::harness::session_store::MIGRATED_THREAD_META_PREFIX;
    let pattern = format!("{prefix}%");
    let mut stmt = tx
        .sql()
        .prepare("SELECT key, value FROM meta WHERE key LIKE ?1")
        .map_err(|_| unsupported())?;
    let rows = stmt
        .query_map(rusqlite::params![pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| unsupported())?;
    let mut thread_ids = HashSet::new();
    let mut native_ids = HashSet::new();
    for row in rows {
        let (key, raw) = row.map_err(|_| unsupported())?;
        let Some(agent_id) = key.strip_prefix(prefix) else {
            continue;
        };
        if tx
            .get::<v1::Agent>(agent_id)
            .is_none_or(|agent| agent.parent_id.is_some())
        {
            continue;
        }
        let Ok(meta) = serde_json::from_str::<MigratedThreadMeta>(&raw) else {
            continue;
        };
        if meta.source_flavor != source_flavor {
            continue;
        }
        if !meta.source_thread_id.is_empty() {
            thread_ids.insert(meta.source_thread_id);
        }
        if let Some(native) = meta.native_session_id.filter(|s| !s.is_empty()) {
            native_ids.insert(native);
        }
    }
    Ok((thread_ids, native_ids))
}

pub(super) fn find_prior_committed_project_id(
    tx: &Tx,
    kind: SourceKind,
    source_root: &str,
    item_source_path: &str,
) -> Result<Option<String>, Rejection> {
    let Some(copy_ref) =
        store::copied_item_copy_ref_for_source(tx.sql(), kind, source_root, item_source_path)?
    else {
        return Ok(None);
    };
    if copy_ref.kind == PROJECTS && tx.get::<v1::Project>(&copy_ref.id).is_some() {
        return Ok(Some(copy_ref.id));
    }
    Ok(None)
}

pub(super) fn verify_snapshot_existing_copy(
    tx: &Tx,
    source_root: &str,
    item: &v1::ImportItem,
    plan: &MigrationPlan,
    same_source_copied: &HashSet<String>,
    committed_threads: &(HashSet<String>, HashSet<String>),
) -> Result<bool, Rejection> {
    let canonical_path = resolve_aliased_source_path(plan, &item.source_path);
    let kind = plan
        .item_meta
        .get(canonical_path)
        .map(|m| m.item_kind.as_str())
        .or(item.item_kind.as_deref());
    match kind {
        Some("thread") => {
            let Some(thread) = plan
                .threads
                .iter()
                .find(|t| t.source_path == item.source_path)
            else {
                return Ok(false);
            };
            // Umcode threads can share one native session, so only their source identity counts.
            let native_match = plan.flavor != SourceKind::T3Code
                && thread
                    .native_session_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .is_some_and(|id| committed_threads.1.contains(id));
            if native_match {
                return Ok(true);
            }
            let thread_match =
                !thread.thread_id.is_empty() && committed_threads.0.contains(&thread.thread_id);
            Ok(same_source_copied.contains(&item.source_path) && thread_match)
        }
        Some("project") => {
            if let Some(project) = plan
                .projects
                .iter()
                .find(|p| p.source_path == canonical_path)
            {
                if let Some(root) = project.workspace_root.as_deref() {
                    return Ok(find_existing_project_for_root(tx, root)?.is_some());
                }
                let lookup_id = project_lookup_workspace_id(plan.flavor, project);
                if find_existing_project_for_root(tx, &lookup_id)?.is_some()
                    || find_prior_committed_project_id(
                        tx,
                        plan.flavor,
                        source_root,
                        canonical_path,
                    )?
                    .is_some()
                {
                    return Ok(true);
                }
            }
            Ok(same_source_copied.contains(&item.source_path)
                || same_source_copied.contains(canonical_path))
        }
        Some("mcp_server") => {
            let exists = plan
                .mcp_servers
                .iter()
                .find(|s| s.source_path == item.source_path)
                .is_some_and(|server| {
                    let key = normalize_mcp_server_key(&server.server_key);
                    tx.get::<v1::McpServer>(&key).is_some()
                });
            Ok(exists)
        }
        Some("preferences") => Ok(read_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY)
            .map_err(|_| unsupported())?
            .is_some()),
        _ => Ok(same_source_copied.contains(&item.source_path)),
    }
}

pub(super) fn snapshot_item_disposition(
    tx: &Tx,
    item: &ScannedItem,
    plan: &MigrationPlan,
    copied: &HashSet<String>,
) -> Result<v1::ImportItemDisposition, Rejection> {
    if item.skipped {
        return Ok(v1::ImportItemDisposition::Skipped);
    }
    if let Some(meta) = plan.item_meta.get(&item.source_path)
        && meta.item_kind == "project"
        && let Some(root) = rooted_plan_project_root(plan, &item.source_path)
    {
        return Ok(disposition(
            find_existing_project_for_root(tx, root)?.is_some(),
        ));
    }
    let mut is_dup = copied.contains(&item.source_path);
    if !is_dup && let Some(meta) = plan.item_meta.get(&item.source_path) {
        match meta.item_kind.as_str() {
            "project" => {
                if let Some(project) = plan
                    .projects
                    .iter()
                    .find(|p| p.source_path == item.source_path)
                {
                    let lookup_id = project_lookup_workspace_id(plan.flavor, project);
                    if find_existing_project_for_root(tx, &lookup_id)?.is_some() {
                        is_dup = true;
                    }
                }
            }
            "mcp_server" => {
                if let Some(server) = plan
                    .mcp_servers
                    .iter()
                    .find(|s| s.source_path == item.source_path)
                {
                    let key = normalize_mcp_server_key(&server.server_key);
                    if tx.get::<v1::McpServer>(&key).is_some() {
                        is_dup = true;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(disposition(is_dup))
}

pub(super) fn duplicates(items: &[v1::ImportItem]) -> u64 {
    items
        .iter()
        .filter(|item| item.disposition == Some(v1::ImportItemDisposition::Duplicate as i32))
        .count() as u64
}
