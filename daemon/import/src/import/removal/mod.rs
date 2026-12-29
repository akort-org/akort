// SPDX-License-Identifier: AGPL-3.0-only
//! RemoveImport: deletes what a committed import created once `verify` finds it untouched.

mod footprint;
mod verify;

use akort_proto::v1;

use super::store::{self, State};
use super::{
    AGENTS, IMPORT_PREFERENCES_META_KEY, MANIFESTS, MCP_SERVERS, MISSIONS, PINS, PROJECTS, THREADS,
    TRANSCRIPT, advance, save,
};
use crate::docs::{bound_root, unbind_repo};
use crate::error::{invalid, unsupported};
use crate::harness::session_store::delete_migrated_thread_meta;
use crate::harness::{
    MCP_SERVER_GENERATION_META_PREFIX, McpServerDrainAction, McpServerDrainEvent,
    OUTBOX_KIND_MCP_SERVER_DRAIN,
};
use crate::mcp::pool::MCP_SERVER_CONFIG_META_PREFIX;
use crate::storage::{Decision, Tx, read_meta, set_meta};
use verify::verify_removable;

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

    for created in &row.record.created {
        if created.kind == TRANSCRIPT {
            tx.remove::<v1::TranscriptItem>(&created.id);
            tx.sql()
                .execute(
                    "DELETE FROM transcript_attachments WHERE item_id = ?1",
                    rusqlite::params![&created.id],
                )
                .map_err(|_| unsupported())?;
        }
    }
    for created in &row.record.created {
        if created.kind == PINS {
            tx.remove::<v1::Pin>(&created.id);
        }
    }
    for created in &row.record.created {
        if created.kind == AGENTS {
            tx.remove::<v1::Agent>(&created.id);
            tx.internal().agents.remove(&created.id);
            delete_migrated_thread_meta(tx.sql(), &created.id).map_err(|_| unsupported())?;
        }
    }
    for created in &row.record.created {
        if created.kind == MISSIONS {
            tx.remove::<v1::Mission>(&created.id);
            tx.internal().missions.remove(&created.id);
        }
    }
    for created in &row.record.created {
        if created.kind == PROJECTS {
            if bound_root(tx.sql(), &created.id)
                .map_err(|_| unsupported())?
                .is_some()
            {
                unbind_repo(tx, &created.id)?;
            }
            crate::projects::delete_project_settings(tx.sql(), &created.id)
                .map_err(|_| unsupported())?;
            tx.remove::<v1::Project>(&created.id);
        }
    }
    for created in &row.record.created {
        if created.kind == MCP_SERVERS {
            let key = &created.id;
            let next_rev = created.revision + 1;
            tx.remove::<v1::McpServer>(key);
            tx.sql()
                .execute(
                    "DELETE FROM meta WHERE key = ?1",
                    rusqlite::params![format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}")],
                )
                .map_err(|_| unsupported())?;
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
    }
    let imported_prefs = row.record.items.iter().any(|item| {
        item.item_kind.as_deref() == Some("preferences")
            && item.disposition == Some(v1::ImportItemDisposition::Imported as i32)
    });
    if imported_prefs
        && let Some(raw) =
            read_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY).map_err(|_| unsupported())?
        && serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| {
                v.get("import_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            == Some(row.id.as_str())
    {
        tx.sql()
            .execute(
                "DELETE FROM meta WHERE key = ?1",
                rusqlite::params![IMPORT_PREFERENCES_META_KEY],
            )
            .map_err(|_| unsupported())?;
    }
    save(tx, &row, from)
}

#[cfg(test)]
mod tests;
