// SPDX-License-Identifier: AGPL-3.0-only
//! Removal of auxiliary design `meta` keys.

use rusqlite::params;

use super::native::native_root_key;
use super::revocation::revocation_key;
use super::sql_failed;
use crate::error::Rejection;
use crate::storage::Tx;

/// Cleans up auxiliary `meta` keys for compacted nodes using exact revision keys (never wildcard `LIKE`).
#[doc(hidden)]
pub fn cleanup_compacted_node_meta(
    tx: &mut Tx,
    plan_id: &str,
    node_id: &str,
) -> Result<(), Rejection> {
    let revisions: Vec<u64> = {
        let mut stmt = tx
            .sql
            .prepare("SELECT revision FROM design_approvals WHERE plan_id = ?1 AND node_id = ?2")
            .map_err(sql_failed)?;
        let rows = stmt
            .query_map(params![plan_id, node_id], |row| row.get::<_, i64>(0))
            .map_err(sql_failed)?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(rev) = u64::try_from(row.map_err(sql_failed)?) {
                out.push(rev);
            }
        }
        out
    };
    tx.sql
        .execute(
            "DELETE FROM meta WHERE key = ?1",
            params![revocation_key(plan_id, node_id)],
        )
        .map_err(sql_failed)?;
    for rev in revisions {
        tx.sql
            .execute(
                "DELETE FROM meta WHERE key = ?1",
                params![native_root_key(plan_id, node_id, rev)],
            )
            .map_err(sql_failed)?;
    }
    Ok(())
}
