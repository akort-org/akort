// SPDX-License-Identifier: AGPL-3.0-only
//! Durable waiver revocations kept in `meta`.

use rusqlite::types::Type;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

const DESIGN_REVOCATION_PREFIX: &str = "design.revocation.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WaiverRevocation {
    pub(super) revision: u64,
    pub(super) revoked_waiver_revision: u64,
    pub(super) approver: String,
    pub(super) decided_at_ms: i64,
    pub(super) node_revision: u64,
}

pub(super) fn revocation_key(plan_id: &str, node_id: &str) -> String {
    format!(
        "{DESIGN_REVOCATION_PREFIX}{}:{}:{}:{}",
        plan_id.len(),
        plan_id,
        node_id.len(),
        node_id
    )
}

pub(super) fn read_waiver_revocation(
    sql: &rusqlite::Connection,
    plan_id: &str,
    node_id: &str,
) -> Result<Option<WaiverRevocation>, rusqlite::Error> {
    let raw: Option<String> = sql
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![revocation_key(plan_id, node_id)],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(json) => serde_json::from_str(&json).map(Some).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
        }),
        None => Ok(None),
    }
}
