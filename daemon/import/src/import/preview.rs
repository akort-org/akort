// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot preview and the project, copy and disposition lookups it shares with stage and commit.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use akort_daemon_kernel::session::MigratedThreadMeta;
use akort_proto::v1;

use super::commit::mcp::normalize_mcp_server_key;
use super::source::{Scan, ScannedItem, SourceKind};
use super::store::{self, ImportRecord, State};
use super::{
    IMPORT_PREFERENCES_META_KEY, ITEMS, MANIFESTS, PROJECTS, disposition, insert_previewed,
    snapshots,
};
use crate::clock::ts;
use crate::docs::project_bound_to;
use crate::error::{DaemonError, Rejection, invalid, unsupported};
use crate::import::UNSCRUBBED_MIGRATION_REDACTED;
use crate::import::snapshots::{MigrationPlan, MigrationProject, OwnedSession, ProviderFamily};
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
    let committed_threads = committed_thread_identities(tx, kind)?;
    let plan = scan.migration.as_ref().ok_or_else(invalid)?;
    let owned = record_and_find_owned(tx, plan, &committed_threads, None)?;
    let mut items = Vec::with_capacity(scan.items.len());
    for (index, item) in scan.items.iter().enumerate() {
        let disp = snapshot_item_disposition(tx, item, plan, &copied, &owned)?;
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
    proj: &'a MigrationProject,
) -> Cow<'a, str> {
    match proj.workspace_root.as_deref() {
        Some(root) => Cow::Borrowed(root),
        None => Cow::Owned(rootless_workspace_id(kind, &proj.project_key)),
    }
}

pub(super) fn rooted_plan_project_root<'a>(
    plan: &'a MigrationPlan,
    source_path: &str,
) -> Option<&'a str> {
    plan.projects
        .iter()
        .find(|p| p.source_path == source_path)
        .and_then(|p| p.workspace_root.as_deref())
}

pub(super) fn project_display_name(proj: &MigrationProject) -> String {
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

/// An agent that an Umcode import wrote for a native session.
#[derive(Debug)]
struct T3Agent {
    owner: OwnedSession,
    thread_id: String,
    imported_through: u64,
}

impl T3Agent {
    /// True when the import itself wrote a turn of the source; notes, redacted turns and later turns are no copy.
    fn has_real_turn(&self, tx: &Tx) -> Result<bool, Rejection> {
        let transcripts = tx.transcripts();
        let unreadable = |error: DaemonError| {
            tracing::error!(
                reason = "import_copy_unreadable",
                %error,
                "a transcript cannot be read to confirm a copy; the import is refused"
            );
            unsupported()
        };
        let last = transcripts
            .max_ordinal(&self.thread_id)
            .map_err(unreadable)?
            .min(self.imported_through);
        for ordinal in 1..=last {
            let turns = transcripts
                .thread_range(&self.thread_id, ordinal..=ordinal)
                .map_err(unreadable)?;
            if turns.iter().any(is_real_turn) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn is_real_turn(item: &v1::TranscriptItem) -> bool {
    use v1::TranscriptSpeakerRole::{TranscriptSpeakerAgent, TranscriptSpeakerOwner};
    let Some(v1::transcript_item::Body::Text(text)) = &item.body else {
        return false;
    };
    let is_spoken = [TranscriptSpeakerAgent, TranscriptSpeakerOwner]
        .iter()
        .any(|role| text.author_role == Some(*role as i32));
    is_spoken && !text.text.trim().is_empty() && text.text != UNSCRUBBED_MIGRATION_REDACTED
}

#[derive(Debug, Default)]
pub(super) struct CommittedThreadIdentities {
    pub(super) thread_ids: HashSet<String>,
    pub(super) native_ids: HashSet<String>,
    /// By native session id.
    t3_agents: HashMap<String, Vec<T3Agent>>,
    /// The native session of every Claude Code and Codex thread that was imported on its own.
    native_roots: Vec<(SourceKind, String)>,
}

impl CommittedThreadIdentities {
    /// The index and the committed Umcode agents together; the one source of every ownership decision.
    fn owner_of(&self, tx: &Tx, native_id: &str) -> Result<Option<OwnedSession>, Rejection> {
        let mut owner = store::owned_session(tx.sql(), native_id)?;
        for agent in self.t3_agents.get(native_id).into_iter().flatten() {
            match &mut owner {
                Some(owner) => owner.merge(agent.owner.clone()),
                None => owner = Some(agent.owner.clone()),
            }
        }
        Ok(owner)
    }

    /// True when an Umcode import holds turns of the session; owning it is never enough.
    fn has_t3_copy(
        &self,
        tx: &Tx,
        kind: SourceKind,
        owner: &OwnedSession,
    ) -> Result<bool, Rejection> {
        for agent in self.t3_agents.get(&owner.native_id).into_iter().flatten() {
            // One id can name a session of each provider, so only the agent's own known provider counts.
            let is_same_session = !agent.owner.families.is_empty() && agent.owner.owns(kind);
            if is_same_session && agent.has_real_turn(tx)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The items of one Claude Code or Codex import that belong to Umcode, by source path.
#[derive(Debug, Default)]
pub(super) struct OwnedThreads {
    /// Scanned threads whose native session Umcode ran.
    sessions: HashMap<String, OwnedSession>,
    /// Threads the scan itself left out as Umcode's, and projects with owned threads only.
    left_out: HashSet<String>,
}

impl OwnedThreads {
    pub(super) fn contains(&self, source_path: &str) -> bool {
        self.sessions.contains_key(source_path) || self.left_out.contains(source_path)
    }

    /// Adds every project that shows threads, all of them owned: imported on its own it would be empty.
    fn add_projects(&mut self, shown: &[ShownItem<'_>]) {
        let mut all_owned: HashMap<&str, bool> = HashMap::new();
        for item in shown.iter().filter(|item| item.kind == Some("thread")) {
            if let Some(key) = item.project_key {
                *all_owned.entry(key).or_insert(true) &= self.contains(item.source_path);
            }
        }
        let owned = shown.iter().filter(|item| {
            let key = item.project_key.filter(|_| item.kind == Some("project"));
            key.is_some_and(|key| all_owned.get(key) == Some(&true))
        });
        self.left_out
            .extend(owned.map(|project| project.source_path.to_owned()));
    }
}

/// What the ownership decision reads of an item that a preview shows.
struct ShownItem<'a> {
    source_path: &'a str,
    kind: Option<&'a str>,
    project_key: Option<&'a str>,
}

/// The items of the stored preview, or those of `plan` while its preview is being made.
fn shown_items<'a>(
    plan: &'a MigrationPlan,
    previewed: Option<&'a [v1::ImportItem]>,
) -> Vec<ShownItem<'a>> {
    let Some(previewed) = previewed else {
        let items = plan.item_meta.iter().map(|(source_path, meta)| ShownItem {
            source_path,
            kind: Some(&meta.item_kind),
            project_key: meta.project_key.as_deref(),
        });
        return items.collect();
    };
    let items = previewed.iter().map(|item| ShownItem {
        source_path: &item.source_path,
        kind: item.item_kind.as_deref(),
        project_key: item.project_key.as_deref(),
    });
    items.collect()
}

/// Decides for preview, stage and commit alike what belongs to Umcode; `previewed` is `None` while the preview is made.
pub(super) fn find_owned_items(
    tx: &Tx,
    plan: &MigrationPlan,
    committed: &CommittedThreadIdentities,
    previewed: Option<&[v1::ImportItem]>,
) -> Result<OwnedThreads, Rejection> {
    let mut owned = OwnedThreads::default();
    if !matches!(plan.flavor, SourceKind::ClaudeCode | SourceKind::Codex) {
        return Ok(owned);
    }
    for thread in &plan.threads {
        let native_id = thread.native_session_id.as_deref();
        let Some(native_id) = native_id.filter(|id| !id.is_empty()) else {
            continue;
        };
        if let Some(owner) = committed.owner_of(tx, native_id)?
            && owner.owns(plan.flavor)
        {
            owned.sessions.insert(thread.source_path.clone(), owner);
        }
    }
    owned.left_out.extend(plan.managed_paths.iter().cloned());
    // The scan has already logged the managed sessions, so only those a preview showed count here.
    let shown = shown_items(plan, previewed);
    let managed = shown
        .iter()
        .filter(|item| owned.left_out.contains(item.source_path));
    let count = owned.sessions.len() + managed.count();
    owned.add_projects(&shown);
    if count > 0 {
        tracing::info!(
            reason = "import_umcode_owned_skipped",
            count,
            source = plan.flavor.as_str(),
            "sessions that Umcode ran are not imported on their own"
        );
    }
    Ok(owned)
}

/// Preview and commit: stores what an Umcode scan owns, then finds what Umcode owns of any other scan.
pub(super) fn record_and_find_owned(
    tx: &Tx,
    plan: &MigrationPlan,
    committed: &CommittedThreadIdentities,
    previewed: Option<&[v1::ImportItem]>,
) -> Result<OwnedThreads, Rejection> {
    if plan.flavor == SourceKind::T3Code {
        store::record_owned_sessions(tx.sql(), &plan.owned_sessions)?;
        report_imported_natively(tx, committed)?;
    }
    find_owned_items(tx, plan, committed, previewed)
}

/// Sessions imported on their own before anything showed that Umcode ran them; their missions stay as they are.
fn report_imported_natively(
    tx: &Tx,
    committed: &CommittedThreadIdentities,
) -> Result<(), Rejection> {
    let mut count = 0u32;
    for (kind, native_id) in &committed.native_roots {
        let owner = committed.owner_of(tx, native_id)?;
        count += u32::from(owner.is_some_and(|owner| owner.owns(*kind)));
    }
    if count > 0 {
        tracing::warn!(
            reason = "import_umcode_session_already_imported",
            count,
            "threads imported from Claude Code or Codex are sessions of Umcode; they are kept"
        );
    }
    Ok(())
}

pub(super) fn committed_thread_identities(
    tx: &Tx,
    kind: SourceKind,
) -> Result<CommittedThreadIdentities, Rejection> {
    let prefix = akort_daemon_kernel::session::MIGRATED_THREAD_META_PREFIX;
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
    let mut identities = CommittedThreadIdentities::default();
    for row in rows {
        let (key, raw) = row.map_err(|_| unsupported())?;
        let Some(agent_id) = key.strip_prefix(prefix) else {
            continue;
        };
        let Some(agent) = tx.get::<v1::Agent>(agent_id) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<MigratedThreadMeta>(&raw) else {
            continue;
        };
        let native = meta.native_session_id.filter(|id| !id.is_empty());
        let is_root = agent.parent_id.is_none();
        if is_root && meta.source_flavor == kind.as_str() {
            if !meta.source_thread_id.is_empty() {
                identities.thread_ids.insert(meta.source_thread_id);
            }
            identities.native_ids.extend(native.clone());
        }
        let Some(native) = native else {
            continue;
        };
        match SourceKind::parse(&meta.source_flavor) {
            Some(SourceKind::T3Code) => {
                let family = ProviderFamily::of(meta.source_provider.as_deref());
                let agents = identities.t3_agents.entry(native.clone()).or_default();
                agents.push(T3Agent {
                    owner: OwnedSession {
                        native_id: native,
                        families: family.into_iter().collect(),
                        is_unknown: family.is_none(),
                    },
                    thread_id: agent.thread_id.clone(),
                    imported_through: meta.imported_through_ordinal,
                });
            }
            Some(source @ (SourceKind::ClaudeCode | SourceKind::Codex)) if is_root => {
                identities.native_roots.push((source, native));
            }
            _ => {}
        }
    }
    Ok(identities)
}

pub(super) fn verify_snapshot_existing_copy(
    tx: &Tx,
    item: &v1::ImportItem,
    plan: &MigrationPlan,
    same_source_copied: &HashSet<String>,
    committed_threads: &CommittedThreadIdentities,
    owned: &OwnedThreads,
) -> Result<bool, Rejection> {
    let kind = plan
        .item_meta
        .get(&item.source_path)
        .map(|m| m.item_kind.as_str())
        .or(item.item_kind.as_deref());
    match kind {
        Some("thread") => {
            if let Some(owner) = owned.sessions.get(&item.source_path)
                && committed_threads.has_t3_copy(tx, plan.flavor, owner)?
            {
                return Ok(true);
            }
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
                    .is_some_and(|id| committed_threads.native_ids.contains(id));
            if native_match {
                return Ok(true);
            }
            let thread_match = !thread.thread_id.is_empty()
                && committed_threads.thread_ids.contains(&thread.thread_id);
            Ok(same_source_copied.contains(&item.source_path) && thread_match)
        }
        Some("project") => {
            if let Some(project) = plan
                .projects
                .iter()
                .find(|p| p.source_path == item.source_path)
            {
                if let Some(root) = project.workspace_root.as_deref() {
                    return Ok(find_existing_project_for_root(tx, root)?.is_some());
                }
                let lookup_id = project_lookup_workspace_id(plan.flavor, project);
                if find_existing_project_for_root(tx, &lookup_id)?.is_some() {
                    return Ok(true);
                }
            }
            Ok(same_source_copied.contains(&item.source_path))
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
    owned: &OwnedThreads,
) -> Result<v1::ImportItemDisposition, Rejection> {
    if item.skipped || owned.contains(&item.source_path) {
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
