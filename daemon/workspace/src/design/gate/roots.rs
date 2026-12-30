// SPDX-License-Identifier: AGPL-3.0-only
//! The configured workspace folders of this run, kept in `meta` so that every gate check can apply launch's rule.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};

use super::sql_failed;
use crate::error::{Rejection, unsupported};
use crate::harness::workspace::{ConfiguredFolders, WorkspaceResolver};

#[cfg(test)]
mod tests;

const WORKSPACE_ROOTS_KEY: &str = "design.workspace_roots";

/// Replaces the folders of the last run. The boot writer calls it before anything can ask for a gate.
pub fn record_workspace_roots(
    sql: &Connection,
    workspaces: Option<&WorkspaceResolver>,
) -> Result<(), Rejection> {
    let configured = workspaces
        .into_iter()
        .flat_map(WorkspaceResolver::configured);
    let roots: BTreeMap<&str, Option<&str>> = configured
        .map(|(id, root)| {
            if root.to_str().is_none() {
                tracing::warn!(
                    code = "design_workspace_not_utf8",
                    workspace_id = id,
                    path = %root.display(),
                    "design gates of this workspace stay closed: its path cannot be recorded"
                );
            }
            (id, root.to_str())
        })
        .collect();
    let encoded = serde_json::to_string(&roots).map_err(|_| unsupported())?;
    sql.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![WORKSPACE_ROOTS_KEY, encoded],
    )
    .map_err(sql_failed)?;
    Ok(())
}

/// The configured folders of this run; `None` closes the gate, because launch may use one that nobody can name.
pub(super) fn configured_folders(
    sql: &Connection,
) -> Result<Option<ConfiguredFolders>, rusqlite::Error> {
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
            "design gate stays closed: no workspace folders were recorded at start"
        );
        return Ok(None);
    };
    Ok(serde_json::from_str(&stored)
        .inspect_err(|error| {
            tracing::warn!(
                code = "design_workspace_roots_unreadable",
                %error,
                "design gate stays closed: the recorded workspace folders cannot be read"
            );
        })
        .ok())
}
