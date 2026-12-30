// SPDX-License-Identifier: AGPL-3.0-only
//! The configured workspace folders of this run, kept in `meta` so that every gate check can compare them.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, params};

use super::sql_failed;
use crate::error::{Rejection, unsupported};
use crate::harness::workspace::WorkspaceResolver;

#[cfg(test)]
mod tests;

const WORKSPACE_ROOTS_KEY: &str = "design.workspace_roots";

/// Replaces the folders of the last run. The boot writer calls it before anything can ask for a gate.
pub fn record_workspace_roots(
    sql: &Connection,
    workspaces: Option<&WorkspaceResolver>,
) -> Result<(), Rejection> {
    let mut roots = BTreeMap::new();
    if let Some(workspaces) = workspaces {
        for id in workspaces.ids() {
            // `resolve` also names the root of an attached design, so both sides spell a folder the same way.
            let root = workspaces
                .resolve(id)
                .map_err(|error| error.to_string())
                .and_then(|root| match root.to_str() {
                    Some(_) => Ok(root),
                    None => Err(format!("{} is not UTF-8", root.display())),
                });
            match root {
                Ok(root) => {
                    roots.insert(id, root);
                }
                Err(reason) => tracing::warn!(
                    code = "design_workspace_left_out",
                    workspace_id = id,
                    %reason,
                    "design gates of this workspace stay closed: its folder is not usable"
                ),
            }
        }
    }
    let encoded = serde_json::to_string(&roots).map_err(|_| unsupported())?;
    sql.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![WORKSPACE_ROOTS_KEY, encoded],
    )
    .map_err(sql_failed)?;
    Ok(())
}

/// The folder this run has for `workspace_id`; `None` closes the gate.
pub(super) fn configured_root(
    sql: &Connection,
    workspace_id: &str,
) -> Result<Option<PathBuf>, rusqlite::Error> {
    let stored: Option<String> = sql
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![WORKSPACE_ROOTS_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        tracing::warn!(
            code = "design_workspace_roots_missing",
            workspace_id,
            "design gate stays closed: no workspace folders were recorded at start"
        );
        return Ok(None);
    };
    match serde_json::from_str::<BTreeMap<String, PathBuf>>(&stored) {
        Ok(mut roots) => Ok(roots.remove(workspace_id)),
        Err(error) => {
            tracing::warn!(
                code = "design_workspace_roots_unreadable",
                workspace_id,
                %error,
                "design gate stays closed: the recorded workspace folders cannot be read"
            );
            Ok(None)
        }
    }
}
