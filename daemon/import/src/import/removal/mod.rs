// SPDX-License-Identifier: AGPL-3.0-only
//! RemoveImport: deletes what a committed import created once `verify` finds it untouched.

mod footprint;
mod verify;

use akort_daemon_authz::mcp_config::{
    MCP_SERVER_CONFIG_META_PREFIX, MCP_SERVER_GENERATION_META_PREFIX,
};
use akort_daemon_kernel::outbox::{
    McpServerDrainAction, McpServerDrainEvent, OUTBOX_KIND_MCP_SERVER_DRAIN,
};
use akort_daemon_kernel::session::delete_migrated_thread_meta;
use akort_proto::v1;

use super::store::{self, ImportRow, State};
use super::{
    AGENTS, IMPORT_PREFERENCES_META_KEY, MANIFESTS, MCP_SERVERS, MISSIONS, PROJECTS, THREADS,
    TRANSCRIPT, advance, save,
};
use crate::docs::unbind_repo;
use crate::error::{Rejection, invalid, unsupported};
use crate::state::Entity;
use crate::storage::{Decision, Tx, read_meta, set_meta};
use verify::{ids_of, verify_removable};

/// Undoes exactly the entities a committed import created, refusing once any was changed, rebound or gained
/// work; it never touches the source on disk.
#[doc(hidden)]
pub fn remove_import(tx: &mut Tx, request: &v1::RemoveImportRequest) -> Decision {
    let copy = request
        .copy_ref
        .as_ref()
        .filter(|copy| {
            matches!(
                copy.kind.as_str(),
                PROJECTS | MISSIONS | THREADS | MCP_SERVERS | MANIFESTS
            ) && !copy.id.is_empty()
        })
        .ok_or_else(invalid)?;
    let mut row = if copy.kind == MANIFESTS {
        store::load_committed(tx.sql(), &copy.id, tx.actor)?
    } else {
        store::find_by_copy(tx.sql(), copy, tx.actor)?
    };
    let from = advance(&mut row, &request.meta, State::Removed)?;
    verify_removable(tx, &row, copy)?;

    let created = &row.record.created;
    remove_work(tx, created);
    remove_transcripts(tx, created)?;
    remove_agents(tx, created)?;
    for id in ids_of(created, MISSIONS) {
        tx.remove::<v1::Mission>(id);
        tx.internal().missions.remove(id);
    }
    remove_projects(tx, created)?;
    remove_mcp_servers(tx, created)?;
    remove_preferences(tx, &row)?;
    remove_activity(tx, &row.id);
    save(tx, &row, from)
}

/// Goes before the agents and nodes it hangs on, so each deletion event still finds its scope.
fn remove_work(tx: &mut Tx, created: &[v1::Ref]) {
    for id in ids_of(created, v1::Finding::KIND) {
        tx.remove::<v1::Finding>(id);
    }
    for id in ids_of(created, v1::PullRequest::KIND) {
        tx.remove::<v1::PullRequest>(id);
    }
    for id in ids_of(created, v1::Edge::KIND) {
        tx.remove::<v1::Edge>(id);
    }
    for id in ids_of(created, v1::PlanNode::KIND) {
        tx.remove::<v1::PlanNode>(id);
        tx.internal().nodes.remove(id);
    }
    for id in ids_of(created, v1::Todo::KIND) {
        tx.remove::<v1::Todo>(id);
    }
}

fn remove_transcripts(tx: &mut Tx, created: &[v1::Ref]) -> Result<(), Rejection> {
    let ids: Vec<&str> = ids_of(created, TRANSCRIPT).collect();
    for id in &ids {
        tx.remove::<v1::TranscriptItem>(id);
    }
    let ids = serde_json::to_string(&ids).map_err(|_| unsupported())?;
    tx.sql()
        .execute(
            "DELETE FROM transcript_attachments WHERE item_id IN (SELECT value FROM json_each(?1))",
            [ids],
        )
        .map_err(|_| unsupported())?;
    Ok(())
}

/// Commit writes parents first, so the reverse order removes children first.
fn remove_agents(tx: &mut Tx, created: &[v1::Ref]) -> Result<(), Rejection> {
    for id in ids_of(created, AGENTS).rev() {
        tx.remove::<v1::Agent>(id);
        tx.internal().agents.remove(id);
        delete_migrated_thread_meta(tx.sql(), id).map_err(|_| unsupported())?;
        tx.sql()
            .execute(
                "DELETE FROM resource_scopes WHERE agent_id = ?1 AND ended_at IS NOT NULL",
                [id],
            )
            .map_err(|_| unsupported())?;
    }
    Ok(())
}

/// The docs index stays: the daemon derives it from the repo and it holds the owner's verifications.
fn remove_projects(tx: &mut Tx, created: &[v1::Ref]) -> Result<(), Rejection> {
    for id in ids_of(created, PROJECTS) {
        unbind_repo(tx, id)?;
        crate::projects::delete_project_settings(tx.sql(), id).map_err(|_| unsupported())?;
        tx.sql()
            .execute(
                "DELETE FROM resource_scopes WHERE project_id = ?1 AND ended_at IS NOT NULL",
                [id],
            )
            .map_err(|_| unsupported())?;
        tx.remove::<v1::Project>(id);
    }
    Ok(())
}

fn delete_meta(tx: &Tx, key: &str) -> Result<(), Rejection> {
    tx.sql()
        .execute("DELETE FROM meta WHERE key = ?1", [key])
        .map_err(|_| unsupported())?;
    Ok(())
}

fn remove_mcp_servers(tx: &mut Tx, created: &[v1::Ref]) -> Result<(), Rejection> {
    for server in created.iter().filter(|entity| entity.kind == MCP_SERVERS) {
        let key = &server.id;
        let next_rev = server.revision + 1;
        tx.remove::<v1::McpServer>(key);
        delete_meta(tx, &format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}"))?;
        set_meta(
            tx.sql(),
            &format!("{MCP_SERVER_GENERATION_META_PREFIX}{key}"),
            &next_rev.to_string(),
        )
        .map_err(|_| unsupported())?;
        let event = McpServerDrainEvent {
            server_key: key.clone(),
            action: McpServerDrainAction::Remove,
            revision: next_rev,
        };
        tx.enqueue(
            format!("mcp_drain:{key}:{next_rev}"),
            OUTBOX_KIND_MCP_SERVER_DRAIN,
            (MCP_SERVERS, key),
            serde_json::to_vec(&event).unwrap_or_default(),
        );
    }
    Ok(())
}

/// Deletes the imported preferences unless a later import replaced them.
fn remove_preferences(tx: &Tx, row: &ImportRow) -> Result<(), Rejection> {
    let imported = row.record.items.iter().any(|item| {
        item.item_kind.as_deref() == Some("preferences")
            && item.disposition == Some(v1::ImportItemDisposition::Imported as i32)
    });
    if !imported {
        return Ok(());
    }
    let stored = read_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY).map_err(|_| unsupported())?;
    let stored: Option<serde_json::Value> = stored.and_then(|raw| serde_json::from_str(&raw).ok());
    let owner = stored
        .as_ref()
        .and_then(|value| value.get("import_id")?.as_str());
    if owner == Some(row.id.as_str()) {
        delete_meta(tx, IMPORT_PREFERENCES_META_KEY)?;
    }
    Ok(())
}

/// Deletes the journal rows this import owns; no eviction, so the floor stays as it is.
fn remove_activity(tx: &mut Tx, import_id: &str) {
    let rows = tx.rows::<v1::ActivityEvent>().iter();
    let owned = rows.filter(|(_, row)| row.owning_manifest_id.as_deref() == Some(import_id));
    let owned: Vec<String> = owned.map(|(id, _)| id.clone()).collect();
    for id in owned {
        tx.remove::<v1::ActivityEvent>(&id);
    }
}

#[cfg(test)]
mod tests;
