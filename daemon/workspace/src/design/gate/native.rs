// SPDX-License-Identifier: AGPL-3.0-only
//! Where a native design was read from, and whether that still holds.

use std::path::PathBuf;

use akort_design_host::SourceWitness;
use akort_proto::v1;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::pass::{WitnessCheck, WitnessPass};
use super::roots::configured_root;
use super::sql_failed;
use crate::error::{Rejection, unsupported};
use crate::state::DaemonState;
use crate::storage::Tx;

const DESIGN_NATIVE_ROOT_PREFIX: &str = "design.native_root.";

/// The project and folder a design was captured from, and what the capture saw there.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeBindingMeta {
    pub project_id: String,
    pub root: PathBuf,
    pub workspace_id: Option<String>,
    pub from_repo_binding: bool,
    pub witness: SourceWitness,
}

impl NativeBindingMeta {
    /// Whether the mission still belongs to this project, and the project to this repo or configured folder.
    pub(super) fn is_current(
        &self,
        state: &DaemonState,
        sql: &rusqlite::Connection,
        mission_id: &str,
    ) -> Result<bool, rusqlite::Error> {
        let project_id = state
            .get::<v1::Mission>(mission_id)
            .map(|mission| mission.project_id.as_str());
        if project_id != Some(self.project_id.as_str()) {
            return Ok(false);
        }
        let bound_root = crate::docs::bound_root(sql, &self.project_id)?;
        if self.from_repo_binding {
            return Ok(bound_root.as_ref() == Some(&self.root));
        }
        let workspace_id = state
            .get::<v1::Project>(&self.project_id)
            .and_then(|project| project.workspace_ref.as_ref())
            .map(|workspace| workspace.id.as_str())
            .filter(|id| !id.trim().is_empty());
        let (None, Some(workspace_id)) = (bound_root, workspace_id) else {
            return Ok(false);
        };
        Ok(self.workspace_id.as_deref() == Some(workspace_id)
            && configured_root(sql, workspace_id)?.as_ref() == Some(&self.root))
    }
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

/// An unreadable binding counts as missing, which closes the gate.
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
    Ok(stored.and_then(|json| {
        serde_json::from_str(&json)
            .inspect_err(|error| {
                tracing::warn!(
                    code = "design_binding_unreadable",
                    node_id,
                    revision,
                    %error,
                    "the stored source of an attached design cannot be read"
                );
            })
            .ok()
    }))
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

/// What the ledger alone says about the files behind an attachment.
pub(super) enum SourceClaim {
    /// The attachment has no files in a workspace.
    NoFiles,
    /// The binding is missing, unreadable or no longer current.
    Broken,
    /// Everything but the files themselves has been checked.
    Unchecked(NativeBindingMeta),
}

pub(super) fn source_claim(
    state: &DaemonState,
    sql: &rusqlite::Connection,
    attachment: &NativeAttachment<'_>,
) -> Result<SourceClaim, rusqlite::Error> {
    if attachment.artifact_kind != Some("akort_design") {
        return Ok(SourceClaim::NoFiles);
    }
    let (Some(path), Some(_)) = (attachment.artifact_ref, attachment.expected_digest) else {
        return Ok(SourceClaim::Broken);
    };
    let stored = read_native_binding(
        sql,
        attachment.plan_id,
        attachment.node_id,
        attachment.revision,
    )?;
    match stored {
        Some(binding)
            if binding.witness.files.contains_key(path)
                && binding.is_current(state, sql, attachment.plan_id)? =>
        {
            Ok(SourceClaim::Unchecked(binding))
        }
        _ => Ok(SourceClaim::Broken),
    }
}

/// Run it after every cheaper check: it may read the workspace.
pub(super) fn check_native_source(
    tx: &Tx,
    attachment: &NativeAttachment<'_>,
    pass: &mut WitnessPass,
) -> Result<WitnessCheck, Rejection> {
    match source_claim(tx.state(), tx.sql, attachment).map_err(sql_failed)? {
        SourceClaim::NoFiles => Ok(WitnessCheck::Unchanged),
        SourceClaim::Broken => Ok(WitnessCheck::Changed),
        SourceClaim::Unchecked(binding) => Ok(pass.check(&binding.root, &binding.witness)),
    }
}
