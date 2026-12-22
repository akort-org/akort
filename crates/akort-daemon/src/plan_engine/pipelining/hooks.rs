//! Reconcile triggers and the evidence each event carries forward or drops.
#![allow(dead_code)]

use super::ExplicitRequest;
use crate::error::Rejection;
use crate::state::DaemonState;
use crate::storage::Tx;

/// Returns the intent key.
pub(crate) fn enqueue(_tx: &mut Tx, _node_id: &str, _explicit: Option<ExplicitRequest>) -> String {
    String::new()
}

pub(crate) fn on_done(
    _tx: &mut Tx,
    _node_id: &str,
    _final_sha: Option<&str>,
) -> Result<(), Rejection> {
    Ok(())
}

pub(crate) fn on_attested(_tx: &mut Tx, _node_id: &str) -> Result<(), Rejection> {
    Ok(())
}

pub(crate) fn on_contract_published(
    _tx: &mut Tx,
    _mission_id: &str,
    _name: &str,
) -> Result<(), Rejection> {
    Ok(())
}

/// `(evidence_revision, ownership_version)`.
pub(crate) fn scope_stamp(_state: &DaemonState, _node_id: &str) -> (u64, u64) {
    (0, 0)
}

pub(crate) fn carry_attestation(_tx: &mut Tx, _node_id: &str, _before: (u64, u64)) {}

pub(crate) fn drop_attestation(_tx: &mut Tx, _node_id: &str) -> Result<(), Rejection> {
    Ok(())
}

pub(crate) fn drop_stale_evidence(
    _tx: &mut Tx,
    _node_id: &str,
    _tip: &str,
    _moved: bool,
) -> Result<(), Rejection> {
    Ok(())
}
