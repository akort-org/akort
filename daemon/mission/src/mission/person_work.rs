//! Tracks when a person starts work in a mission and fences stop commands against newer person work.

use akort_proto::v1;

use crate::error::Rejection;
use crate::storage::Tx;

/// Records that a person started work in `mission_id`; answers the mission's new revision, or `None` when nothing was
/// recorded. A command whose receipt carries the mission must report that revision, or the next Stop armed with it
/// conflicts. No effect yet; lane N11 fills it.
pub fn stamp(_tx: &mut Tx, _mission_id: &str) -> Result<Option<u64>, Rejection> {
    Ok(None)
}

/// Refuses a stop whose `expected_revision` is older than the last person's work; `0` or no `meta` is no check.
/// No effect yet; lane N11 fills it.
pub fn fence_stop(
    _tx: &Tx,
    _mission_id: &str,
    _meta: &Option<v1::CommandMeta>,
) -> Result<(), Rejection> {
    Ok(())
}
