// SPDX-License-Identifier: AGPL-3.0-only
//! Where a native design was read from, and whether that still holds.

use std::path::PathBuf;

use akort_daemon_kernel::fsutil::strip_windows_verbatim;
use akort_design_host::SourceWitness;
use akort_proto::v1;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::pass::{WitnessCheck, WitnessPass};
use super::roots::configured_folders;
use super::sql_failed;
use crate::error::{Rejection, unsupported};
use crate::harness::workspace::{agent_mission_project, launch_folder};
use crate::state::DaemonState;
use crate::storage::Tx;

#[cfg(test)]
mod tests;

const DESIGN_NATIVE_ROOT_PREFIX: &str = "design.native_root.";

/// The project and folder a design was captured from, and what the capture saw there.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeBindingMeta {
    pub project_id: String,
    /// The folder launch used for the mission.
    pub root: PathBuf,
    /// The project's repo binding, which may name another folder; any rebind closes the gate. Never left out, so `null` is a statement.
    #[serde(deserialize_with = "Option::deserialize")]
    pub repo_root: Option<PathBuf>,
    pub witness: SourceWitness,
}

/// Whose session works on the node; launch takes the folder from the mission of that session.
#[derive(Debug, Clone, Copy)]
pub(super) enum Runner<'a> {
    Agent(&'a str),
    /// No agent yet: one of this mission.
    Mission(&'a str),
}

impl<'a> Runner<'a> {
    /// The node's owner, who may belong to another mission than the node.
    pub(super) fn of_node(node: &'a v1::PlanNode, node_mission_id: &'a str) -> Self {
        if node.owner.is_empty() {
            Self::Mission(node_mission_id)
        } else {
            Self::Agent(&node.owner)
        }
    }

    fn mission_and_project(self, state: &'a DaemonState) -> Option<(&'a str, &'a str)> {
        match self {
            Self::Agent(id) => agent_mission_project(state, id),
            Self::Mission(id) => {
                let mission = state.get::<v1::Mission>(id)?;
                Some((id, mission.project_id.as_str()))
            }
        }
    }
}

impl NativeBindingMeta {
    /// Whether launch would use `root` for `runner`, and the owner has not rebound the repo of the node's project.
    pub(super) fn is_current(
        &self,
        state: &DaemonState,
        sql: &rusqlite::Connection,
        node_mission_id: &str,
        runner: Runner<'_>,
    ) -> Result<bool, rusqlite::Error> {
        let project_id = state
            .get::<v1::Mission>(node_mission_id)
            .map(|mission| mission.project_id.as_str());
        if project_id != Some(self.project_id.as_str())
            || crate::docs::bound_root(sql, &self.project_id)? != self.repo_root
        {
            return Ok(false);
        }
        let Some(configured) = configured_folders(sql)? else {
            return Ok(false);
        };
        let Some((mission_id, project_id)) = runner.mission_and_project(state) else {
            tracing::warn!(
                code = "design_runner_unknown",
                ?runner,
                "design gate stays closed: launch has no mission for this session"
            );
            return Ok(false);
        };
        let folder = launch_folder(state, sql, &configured, project_id, mission_id)?;
        Ok(folder == Some(strip_windows_verbatim(&self.root)))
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
    pub(super) runner: Runner<'a>,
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
                && binding.is_current(state, sql, attachment.plan_id, attachment.runner)? =>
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
