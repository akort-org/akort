use std::collections::BTreeSet;

use akort_proto::v1;

pub(crate) use super::git::test_support::Repo;
use super::tip::TipAdmission;
use super::{Locator, UnlockOn, gate, hooks, launch, store};
use crate::error::Rejection;
use crate::state::{Attestation, DaemonState};
use crate::storage::Tx;

pub(crate) fn locator(state: &DaemonState, node: &v1::PlanNode) -> Option<Locator> {
    super::locate::locator(state, node)
}

pub(crate) fn completion_head(
    tx: &Tx,
    node: &v1::PlanNode,
    tip: &TipAdmission,
) -> Result<Option<String>, Rejection> {
    gate::completion_head(tx, node, tip)
}

pub(crate) fn attestation<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a Attestation> {
    hooks::test_support::attestation(state, node_id)
}

pub(crate) fn scope_stamp(state: &DaemonState, node_id: &str) -> (u64, u64) {
    hooks::scope_stamp(state, node_id)
}

pub(crate) fn carry_attestation(tx: &mut Tx, node_id: &str, before: (u64, u64)) {
    hooks::carry_attestation(tx, node_id, before);
}

pub(crate) fn on_attested(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    hooks::on_attested(tx, node_id)
}

pub(crate) fn on_contract_published(
    tx: &mut Tx,
    mission_id: &str,
    name: &str,
) -> Result<(), Rejection> {
    hooks::on_contract_published(tx, mission_id, name)
}

pub(crate) fn on_done(
    tx: &mut Tx,
    node_id: &str,
    final_sha: Option<&str>,
) -> Result<(), Rejection> {
    hooks::on_done(tx, node_id, final_sha)
}

pub(crate) fn edge_unlocked(state: &DaemonState, edge: &v1::Edge) -> bool {
    launch::edge_unlocked(state, edge)
}

pub(crate) fn compaction_blockers(tx: &Tx, ids: &BTreeSet<String>) -> Result<u64, Rejection> {
    launch::compaction_blockers(tx, ids)
}

pub(crate) fn on_compacted(tx: &mut Tx, ids: &BTreeSet<String>) -> Result<(), Rejection> {
    launch::on_compacted(tx, ids)
}

pub(crate) fn put_edge_policy(
    tx: &mut Tx,
    edge_id: &str,
    policy: UnlockOn,
) -> Result<(), Rejection> {
    store::put_edge_policy(tx, edge_id, policy)
}

pub(crate) fn remove_edge_policies(
    tx: &mut Tx,
    edge_ids: &BTreeSet<String>,
) -> Result<(), Rejection> {
    store::remove_edge_policies(tx, edge_ids)
}

pub(crate) fn remove_nodes(tx: &mut Tx, node_ids: &BTreeSet<String>) -> Result<(), Rejection> {
    store::remove_nodes(tx, node_ids)
}
