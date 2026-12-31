//! Tracks when a person starts work in a mission and fences stop commands against newer person work.

use crate::error::Rejection;
use crate::storage::Tx;

/// Records that a person started work in `mission_id`. No effect yet; lane N11 fills it.
pub fn stamp(_tx: &mut Tx, _mission_id: &str) -> Result<(), Rejection> {
    Ok(())
}

/// Refuses a stop whose `expected_revision` is older than the last person's work. No effect yet; lane N11 fills it.
pub fn fence_stop(_tx: &Tx, _mission_id: &str, _expected_revision: u64) -> Result<(), Rejection> {
    Ok(())
}
