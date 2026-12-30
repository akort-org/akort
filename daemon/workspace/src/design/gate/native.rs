// SPDX-License-Identifier: AGPL-3.0-only
//! Native design binding metadata and the artifact verification against it.

use std::path::PathBuf;

use akort_proto::v1;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::sql_failed;
use crate::design::engine::{artifact_sha256, read_artifact};
use crate::error::{Rejection, unsupported};
use crate::state::DaemonState;
use crate::storage::Tx;

const DESIGN_NATIVE_ROOT_PREFIX: &str = "design.native_root.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct NativeBindingMeta {
    pub(super) project_id: String,
    pub(super) root: String,
    pub(super) workspace_id: Option<String>,
    pub(super) from_repo_binding: bool,
}

pub(super) fn native_root_key(plan_id: &str, node_id: &str, revision: u64) -> String {
    format!(
        "{DESIGN_NATIVE_ROOT_PREFIX}{}:{}:{}:{}:{revision}",
        plan_id.len(),
        plan_id,
        node_id.len(),
        node_id
    )
}

pub(super) fn read_native_binding(
    sql: &rusqlite::Connection,
    plan_id: &str,
    node_id: &str,
    revision: u64,
) -> Result<Option<NativeBindingMeta>, rusqlite::Error> {
    let stored: Option<String> = sql
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![native_root_key(plan_id, node_id, revision)],
            |row| row.get(0),
        )
        .optional()?;
    match stored {
        Some(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|_| rusqlite::Error::InvalidQuery),
        None => Ok(None),
    }
}

pub(super) fn write_native_binding(
    tx: &Tx,
    plan_id: &str,
    node_id: &str,
    revision: u64,
    binding: &NativeBindingMeta,
) -> Result<(), Rejection> {
    let encoded = serde_json::to_string(binding).map_err(|_| unsupported())?;
    tx.sql
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![native_root_key(plan_id, node_id, revision), encoded],
        )
        .map_err(sql_failed)?;
    Ok(())
}

pub(super) struct NativeAttachment<'a> {
    pub(super) plan_id: &'a str,
    pub(super) node_id: &'a str,
    pub(super) revision: u64,
    pub(super) artifact_kind: Option<&'a str>,
    pub(super) artifact_ref: Option<&'a str>,
    pub(super) expected_digest: Option<&'a str>,
}

/// Verifies a native `.akort.design.json` attachment against BOTH its recorded project/repo/workspace binding
/// AND the current file's SHA-256 on disk. Fails closed whenever metadata is missing, project binding moved,
/// or file content changed.
pub(super) fn verify_native_attachment_digest(
    state: &DaemonState,
    sql: &rusqlite::Connection,
    attachment: &NativeAttachment<'_>,
) -> Result<bool, rusqlite::Error> {
    if attachment.artifact_kind != Some("akort_design") {
        return Ok(true);
    }
    let (Some(rel_path), Some(expected)) = (attachment.artifact_ref, attachment.expected_digest)
    else {
        return Ok(false);
    };
    let Some(stored) = read_native_binding(
        sql,
        attachment.plan_id,
        attachment.node_id,
        attachment.revision,
    )?
    else {
        return Ok(false);
    };
    let current_project = state
        .get::<v1::Mission>(attachment.plan_id)
        .map(|m| m.project_id.as_str());
    if current_project != Some(stored.project_id.as_str()) {
        return Ok(false);
    }
    let current_bound = crate::docs::bound_root(sql, &stored.project_id)?;
    let root = PathBuf::from(&stored.root);
    if stored.from_repo_binding {
        if current_bound.as_deref() != Some(root.as_path()) {
            return Ok(false);
        }
    } else {
        if current_bound.is_some() {
            return Ok(false);
        }
        let current_ws = state
            .get::<v1::Project>(&stored.project_id)
            .and_then(|p| p.workspace_ref.as_ref())
            .map(|ws| ws.id.as_str())
            .filter(|id| !id.trim().is_empty());
        if current_ws != stored.workspace_id.as_deref() {
            return Ok(false);
        }
    }
    let Ok(bytes) = read_artifact(&root, rel_path) else {
        return Ok(false);
    };
    Ok(artifact_sha256(&bytes) == expected)
}
