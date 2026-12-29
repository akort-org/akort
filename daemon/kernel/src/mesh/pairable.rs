//! Whether a device id may be paired.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::params;

use crate::error::{invalid, issue};
use crate::storage::Tx;

fn is_reserved_device_id(device_id: &str) -> bool {
    let lower = device_id.to_ascii_lowercase();
    matches!(lower.as_str(), "desktop-local" | "local" | "owner" | "host")
        || lower.starts_with("agent-")
        || lower.starts_with("agent:")
        || lower.starts_with(crate::mesh::PEER_DEVICE_PREFIX)
}

/// Shared by legacy and S2 pairing: neither may shadow a live device, legacy credential or mesh key row.
pub fn ensure_device_pairable(tx: &Tx, device_id: &str) -> Result<(), crate::error::Rejection> {
    if device_id.trim().is_empty() || device_id == tx.device || is_reserved_device_id(device_id) {
        return Err(invalid());
    }
    let has_mesh_key: bool = tx
        .sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM device_keys WHERE device_id = ?1)",
            params![device_id],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if has_mesh_key {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let requires_repair = tx
        .internal_ref()
        .devices_requiring_repair
        .contains(device_id);
    if let Some(existing) = tx.get::<v1::Device>(device_id)
        && !existing.revoked
        && !requires_repair
    {
        return Err(crate::error::conflict_with(
            IssueCode::RevisionConflict,
            existing.r#ref.clone().unwrap_or_default(),
        ));
    }
    if tx.internal_ref().device_credentials.contains_key(device_id)
        && !tx
            .get::<v1::Device>(device_id)
            .is_some_and(|device| device.revoked)
    {
        return Err(issue(IssueCode::RevisionConflict));
    }
    Ok(())
}
